//! The interpreter entrypoint: `nus <script> [args...]`, what a `#!/usr/bin/env nus` line runs when anything outside Nushell executes the script.
//!
//! usage's own parser reads the arguments against the script's header, so help, errors, defaults and `negate` are usage's.
//! The `$usage` record is built from the parse, and the script runs in the `nu` on PATH, as Nushell runs any script: what nusage hands it is the definitions of the scripts it calls ([`crate::calls`]), from a file of their own, then `let usage = ...; $in | run <script>`.
//! A script inside a tree (a `mod.nu` beside it) is parsed as that tree's command, with its siblings as providers and its ancestors' globals; a script on its own is its own root.
//! The interpreter becomes that `nu`, so the script's value is shown as Nushell shows it, an error reported as Nushell reports it, and the exit code the script's.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use nu_protocol::{Record, Span, Value};
use nusage_model::{
    Command, Encoder, Framing, Param, ParamKind, Structured, StructuredInput, TaskType,
    value_from_text,
};
use nusage_spec::{Diagnostic, SpecContext, Texts};
use usage::parse::{ParseOutput, ParseValue};

/// What usage made of a script's arguments.
pub enum Parsed {
    /// The `$usage` record the script will see.
    Record(Value),
    /// The arguments asked for help; this is the page.
    Help(String),
    /// usage rejected the arguments; this is why.
    Rejected(String),
}

/// Parse the arguments against the script's header, as usage does, into the record a shim would build.
/// In a tree, the arguments may select a subcommand of the script's command, as usage routes them, by name, alias or `default_subcommand`: the record is then that command's, and [`interpret`] runs its script.
pub fn parse(script: &Path, args: &[String]) -> Result<Parsed, Diagnostic> {
    parse_with_context(script, args, None)
}

/// [`parse`], with explicitly supplied host [`SpecContext`] facts (suppressing live `mise` resolution).
pub fn parse_with_context(
    script: &Path,
    args: &[String],
    context: Option<&SpecContext>,
) -> Result<Parsed, Diagnostic> {
    Ok(route_offline(script, args, context)?.0)
}

/// The selected command and its original input declaration for planning.
/// Both come from the assembled tree, including sidecars and inherited contracts.
pub(crate) struct Selected {
    pub command: Command,
    pub input: Option<nusage_spec::InputSpec>,
}

pub(crate) fn route_offline(
    script: &Path,
    args: &[String],
    context: Option<&SpecContext>,
) -> Result<(Parsed, Option<Selected>), Diagnostic> {
    let (parsed, _, command) = route_with(script, args, false, context)?;
    Ok((parsed, command))
}

/// [`parse`], with the script of the command the arguments selected: the one to run.
pub fn route(script: &Path, args: &[String]) -> Result<(Parsed, PathBuf), Diagnostic> {
    let (parsed, run, _) = route_with(script, args, true, None)?;
    Ok((parsed, run))
}

/// Rewrite caller-relative script paths in `choices run=` (e.g. `./list.nu`) against `script_dir` when they name an executable/nusage script beside the caller, matching `calls.rs` path resolution.
fn resolve_relative_choices(cmd: &mut usage::SpecCommand, script_dir: &Path) {
    let rewrite = |choices: &mut Option<usage::SpecChoices>| {
        let Some(c) = choices.as_mut() else { return };
        let Some(run) = c.run.as_deref() else { return };
        let mut parts = run.split_whitespace();
        let Some(first) = parts.next() else { return };
        let candidate = if first.starts_with("./") || first.starts_with("../") {
            Some((first, parts.collect::<Vec<_>>()))
        } else {
            None
        };
        if let Some((rel, rest)) = candidate {
            let abs =
                std::path::absolute(script_dir.join(rel)).unwrap_or_else(|_| script_dir.join(rel));
            if abs.is_file() && crate::calls::is_nusage_script(&abs) {
                let mut rebuilt = nusage_nu::word(&abs.to_string_lossy());
                for arg in rest {
                    rebuilt.push(' ');
                    rebuilt.push_str(arg);
                }
                c.run = Some(rebuilt);
            }
        }
    };
    for arg in &mut cmd.args {
        rewrite(&mut arg.choices);
    }
    for flag in &mut cmd.flags {
        if let Some(arg) = flag.arg.as_mut() {
            rewrite(&mut arg.choices);
        }
    }
    for sub in cmd.subcommands.values_mut() {
        resolve_relative_choices(sub, script_dir);
    }
}

fn route_with(
    script: &Path,
    args: &[String],
    run_choices: bool,
    context: Option<&SpecContext>,
) -> Result<(Parsed, PathBuf, Option<Selected>), Diagnostic> {
    let (root, path) = crate::calls::place_in_tree(script)?;
    let (mut assembled, tree) =
        crate::mise_host::assemble_for_command(&root, &path, &Texts::new(), context)?;
    tree.commands
        .iter()
        .find(|command| command.path == path)
        .ok_or_else(|| {
            Diagnostic::new(
                script,
                format!("the tree at {} has no command `{path}`", root.display()),
            )
        })?;
    if run_choices
        && assembled.providers.is_empty()
        && let Some(dir) = script.parent()
    {
        resolve_relative_choices(&mut assembled.spec.cmd, dir);
    }
    let mut argv = vec![assembled.spec.bin.clone()];
    argv.extend(path.words().iter().cloned());
    argv.extend(args.iter().cloned());
    // `parse` inspects argv offline without running `choices run=` commands; `interpret` runs them
    // unless the tree resolves `choices run=` to sibling `.nu` providers.
    let parser = usage::parse::Parser::new(&assembled.spec);
    let parser = if run_choices && assembled.providers.is_empty() {
        parser
    } else {
        parser.without_running_commands()
    };
    let parsed = match parser.parse(&argv) {
        Ok(parsed) => parsed,
        // usage renders help as the error for `--help`; anything else is a usage error.
        Err(err) if args.iter().any(|arg| arg == "--help" || arg == "-h") => {
            return Ok((Parsed::Help(err.to_string()), script.to_path_buf(), None));
        }
        Err(err) => {
            return Ok((
                Parsed::Rejected(err.to_string()),
                script.to_path_buf(),
                None,
            ));
        }
    };
    // The command usage selected, which the script's own when nothing routed deeper.
    let mut selected: &[String] = &parsed.cmd.full_cmd;
    if selected.first() == Some(&assembled.spec.bin) {
        selected = &selected[1..];
    }
    let command = tree
        .commands
        .iter()
        .find(|candidate| candidate.path.words() == selected)
        .ok_or_else(|| {
            Diagnostic::new(script, format!("no command for `{}`", selected.join(" ")))
        })?;
    let record =
        usage_record(command, &parsed).map_err(|message| Diagnostic::new(script, message))?;
    let run = command
        .execution
        .script()
        .ok_or_else(|| Diagnostic::new(script, format!("`{}` needs a subcommand", command.path)))?
        .to_path_buf();
    let selected = Selected {
        command: command.clone(),
        input: assembled.input(&command.path),
    };
    Ok((Parsed::Record(record), run, Some(selected)))
}

/// Run the script with the arguments; the exit code is the script's, or 0 after printing help, or 2 when usage rejects the arguments.
pub fn interpret(script: &Path, args: &[String]) -> Result<i32, Diagnostic> {
    let (parsed, run, command) = route_with(script, args, true, None)?;
    let command = command.map(|selected| selected.command);
    let record = match parsed {
        Parsed::Help(page) => {
            println!("{page}");
            return Ok(0);
        }
        Parsed::Rejected(why) => {
            eprintln!("{why}");
            return Ok(2);
        }
        Parsed::Record(record) => record,
    };
    let has_stdin = stdin_is_stream() || (!cfg!(unix) && !std::io::stdin().is_terminal());
    if let Some(input) = command.as_ref().and_then(|c| c.input.as_ref())
        && input.required
        && !has_stdin
    {
        eprintln!(
            "missing required stdin input `{}`: no input stream provided",
            input.name
        );
        return Ok(2);
    }
    let path = std::path::absolute(&run)
        .map_err(|err| Diagnostic::new(script, format!("cannot resolve: {err}")))?;
    let mut nu = Process::new(crate::nu::real_nu());
    let mise = crate::mise_host::task_binding().map_err(|msg| Diagnostic::new(script, msg))?;
    let mut code = String::new();
    if let Some(binding) = mise {
        // Keep values out of the command line and the content-addressed definitions file.
        // Definitions that close over $mise must be sourced after the binding.
        nu.env("__NUS_MISE", serde_json::Value::Object(binding).to_string());
        code.push_str("let __nus_mise = ($env.__NUS_MISE | from json --strict)\nhide-env __NUS_MISE\nlet mise = $__nus_mise\n");
    }
    code.push_str(&program(&path, &record, command.as_ref(), has_stdin)?);
    // The script's `$in` is standard input when something is piped in, read only if the
    // script reads it. A terminal, a socket or a closed descriptor gives the script no input.
    if has_stdin {
        nu.arg("--stdin");
    }
    nu.arg("-c").arg(code);
    crate::nu::replace_with(&mut nu).map_err(|err| {
        Diagnostic::new(
            script,
            format!("cannot run the `nu` on PATH, which nusage runs scripts in: {err}"),
        )
    })
}

fn task_parse_call(tt: &TaskType, raw_var: &str) -> String {
    let module = nusage_nu::word(&tt.module.to_string_lossy());
    match &tt.kind_arg {
        Some(kind) => {
            let kind_word = nusage_nu::word(kind);
            format!("(do {{ use {module} parse; parse {kind_word} {raw_var} }})")
        }
        None => format!("(do {{ use {module} parse; parse {raw_var} }})"),
    }
}

fn resolve_task_value_block(task_types: &[TaskType], raw_var: &str) -> String {
    if task_types.len() == 1 {
        return task_parse_call(&task_types[0], raw_var);
    }
    let branches: Vec<String> = task_types
        .iter()
        .map(|tt| {
            let call = task_parse_call(tt, raw_var);
            format!(
                "(try {{ {{ok: true, val: {call}}} }} catch {{|__e| {{ok: false, err: $__e.msg}} }})"
            )
        })
        .collect();
    format!(
        "(do {{ let __res = [{}]; let __hits = ($__res | where ok); if ($__hits | length) == 1 {{ $__hits.0.val }} else if ($__hits | length) > 1 {{ error make --unspanned {{msg: $\"ambiguous value ({raw_var}) matched multiple task types\"}} }} else {{ error make --unspanned {{msg: ($__res | get err | str join '; ')}} }} }})",
        branches.join(" ")
    )
}

fn emit_task_resolution(code: &mut String, section: &str, param: &Param) {
    if param.task_types.is_empty() {
        return;
    }
    let field = &param.var;
    let is_list = matches!(param.kind, ParamKind::Rest | ParamKind::Repeated);
    if is_list {
        let parsed = resolve_task_value_block(&param.task_types, "$__item");
        code.push_str(&format!(
            "let usage = ($usage | upsert {section}.{field} ($usage.{section}.{field} | each {{|__item| {parsed} }}))\n"
        ));
    } else {
        let parsed = resolve_task_value_block(&param.task_types, "$__v");
        code.push_str(&format!(
            "let usage = ($usage | upsert {section}.{field} (let __v = $usage.{section}.{field}; if $__v != null {{ {parsed} }} else {{ null }}))\n"
        ));
    }
}

/// What the interpreter hands `nu` for the script at `script` with `record` as its `$usage`: the modules its calls get ([`crate::modules`]), the definitions of the scripts it calls, `source`d from a file named by its contents, then the record (with task-backed KDL types resolved in-process) and the script `run` with the input.
fn program(
    script: &Path,
    record: &Value,
    command: Option<&Command>,
    has_stdin: bool,
) -> Result<String, Diagnostic> {
    let mut code = String::new();
    let definitions = crate::prelude::runtime(script)?;
    if !definitions.is_empty() {
        let file = written(&definitions).map_err(|err| {
            Diagnostic::new(script, format!("cannot keep its definitions: {err}"))
        })?;
        code.push_str(&format!(
            "source {}\n",
            nusage_nu::word(&file.to_string_lossy())
        ));
    }
    code.push_str(&format!("let usage = {}\n", nusage_nu::nuon(record)));
    if let Some(cmd) = command {
        for param in &cmd.positionals {
            emit_task_resolution(&mut code, "args", param);
        }
        for param in &cmd.flags {
            emit_task_resolution(&mut code, "flags", param);
        }
    }
    let mut stdin_var = "in";
    if has_stdin
        && let Some(cmd) = command
        && let Some(input) = cmd.input.as_ref()
    {
        emit_input_boundary(&mut code, script, cmd, input)?;
        stdin_var = "__nusage_in";
    }
    let source =
        std::fs::read_to_string(script).map_err(|err| Diagnostic::new(script, err.to_string()))?;
    let takes_arg = nusage_nu::script_bindings_at(script, &source)
        .map_err(|err| Diagnostic::new(script, err.to_string()))?
        .main_takes_arg;
    let invocation = crate::calls::invocation(
        script.to_string_lossy().into_owned(),
        command.and_then(|cmd| cmd.execution.handler()),
        takes_arg,
        stdin_var,
    )
    .map_err(|why| Diagnostic::new(script, why.to_string()))?;
    let run_expr = nusage_nu::print(&nusage_nu::Module {
        preamble: invocation,
        items: Vec::new(),
    });
    let run_expr = run_expr.trim();
    if let Some(structured) = command.and_then(|cmd| active_schema(cmd, record))
        && let Some(schema) = structured.schema.as_deref()
    {
        let schema_file = written_schema(schema).map_err(|err| {
            Diagnostic::new(script, format!("cannot keep its output schema: {err}"))
        })?;
        let nus_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "nus".to_string());
        let is_jsonl = structured.framing == Framing::Jsonl;
        let doc_expr = if is_jsonl {
            "if ($__nusage_out | describe) == \"string\" { $__nusage_out } else { $__nusage_out | each { to json --raw } | str join (char nl) }"
        } else {
            "if ($__nusage_out | describe) == \"string\" { $__nusage_out } else { $__nusage_out | to json --raw }"
        };
        let lines_flag = if is_jsonl { " --lines" } else { "" };
        code.push_str(&format!(
            "let __nusage_out = ({run_expr})\n\
             if $__nusage_out != null {{\n\
               let __nusage_doc = ({doc_expr})\n\
               let __nusage_chk = ($__nusage_doc | ^{nus} validate{lines_flag} {schema} - | complete)\n\
               if $__nusage_chk.exit_code != 0 {{\n\
                 error make --unspanned {{msg: $\"output does not match declared schema:\\n($__nusage_chk.stderr | str trim)\"}}\n\
               }}\n\
             }}\n\
             $__nusage_out\n",
            nus = nusage_nu::word(&nus_exe),
            schema = nusage_nu::word(&schema_file.to_string_lossy()),
        ));
    } else {
        code.push_str(run_expr);
        code.push('\n');
    }
    Ok(code)
}

/// Decode and validate standard input at the interpreter runtime boundary according to the command's declared `nusage-input` contract (framing, requiredness, JSON Schema, and Nu type).
///
/// Distinguishes missing required stream (handled before exec), empty pipe, malformed wire input, schema violations, type mismatches, and valid finite values including JSON `null`.
fn emit_input_boundary(
    code: &mut String,
    script: &Path,
    command: &Command,
    input: &StructuredInput,
) -> Result<(), Diagnostic> {
    let input_ty = command.input_type();
    let ty_str = input_ty.as_str();
    let check_type = ty_str != "any";
    if check_type {
        code.push_str(&format!(
            "def __nusage_check_input []: {ty_str} -> any {{ $in }}\n"
        ));
    }

    let name_lit = serde_json::to_string(&input.name).unwrap_or_else(|_| "\"stdin\"".into());
    let ty_lit = serde_json::to_string(ty_str).unwrap_or_else(|_| "\"any\"".into());
    code.push_str("let __nusage_in_raw = ($in | into string)\n");

    let (empty_expr, format_label, decode_expr, validate_lines, validate_from_decoded) = match (
        input.framing,
        &input.encoder,
    ) {
        (Framing::Json, _) => (
            "($__nusage_in_raw | str trim | is-empty)",
            "json".to_string(),
            format!(
                "try {{ $__nusage_in_raw | from json }} catch {{|__e| print --stderr (\"malformed json on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
            ),
            false,
            false,
        ),
        (Framing::Jsonl, _) => (
            "($__nusage_in_raw | str trim | is-empty)",
            "jsonl".to_string(),
            format!(
                "$__nusage_in_raw | lines | where {{ ($in | str trim | is-not-empty) }} | each {{|__line| try {{ $__line | from json }} catch {{|__e| print --stderr (\"malformed jsonl on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }} }}"
            ),
            true,
            false,
        ),
        (
            Framing::Text,
            Encoder::To {
                format,
                lines: false,
            },
        ) => (
            "($__nusage_in_raw | str trim | is-empty)",
            format.clone(),
            format!(
                "try {{ $__nusage_in_raw | from {format} }} catch {{|__e| print --stderr (\"malformed {format} on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
            ),
            false,
            true,
        ),
        (Framing::Text, _) => {
            let (empty, label, decode, from_decoded) = match input.ty.as_str() {
                "int" => (
                    "($__nusage_in_raw | str trim | is-empty)",
                    "int".to_string(),
                    format!(
                        "try {{ $__nusage_in_raw | str trim | into int }} catch {{|__e| print --stderr (\"malformed int on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
                    ),
                    true,
                ),
                "float" => (
                    "($__nusage_in_raw | str trim | is-empty)",
                    "float".to_string(),
                    format!(
                        "try {{ $__nusage_in_raw | str trim | into float }} catch {{|__e| print --stderr (\"malformed float on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
                    ),
                    true,
                ),
                "bool" => (
                    "($__nusage_in_raw | str trim | is-empty)",
                    "bool".to_string(),
                    format!(
                        "try {{ $__nusage_in_raw | str trim | into bool }} catch {{|__e| print --stderr (\"malformed bool on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
                    ),
                    true,
                ),
                _ => (
                    "($__nusage_in_raw | is-empty)",
                    "text".to_string(),
                    "$__nusage_in_raw".to_string(),
                    false,
                ),
            };
            (empty, label, decode, false, from_decoded)
        }
    };

    code.push_str(&format!("let __nusage_in_empty = {empty_expr}\n"));
    if input.required {
        let hint = if format_label == "json" {
            " (expected json value; pass `null` explicitly for JSON null)"
        } else {
            ""
        };
        let empty_msg = serde_json::to_string(&format!(
            "empty stdin pipe for required input `{}`{hint}",
            input.name
        ))
        .unwrap_or_else(|_| "\"empty stdin pipe\"".into());
        code.push_str(&format!(
            "if $__nusage_in_empty {{\n  print --stderr {empty_msg}\n  exit 2\n}}\n"
        ));
        code.push_str(&format!("let __nusage_in = ({decode_expr})\n"));
    } else {
        code.push_str(&format!(
            "let __nusage_in = if $__nusage_in_empty {{ null }} else {{ {decode_expr} }}\n"
        ));
    }

    if let Some(schema) = input.schema.as_deref() {
        let schema_file = written_schema(schema).map_err(|err| {
            Diagnostic::new(script, format!("cannot keep its input schema: {err}"))
        })?;
        let nus_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "nus".to_string());
        let lines_flag = if validate_lines { " --lines" } else { "" };
        let doc_expr = if validate_from_decoded {
            "$__nusage_in | to json --raw"
        } else {
            "$__nusage_in_raw"
        };
        code.push_str(&format!(
            "if not $__nusage_in_empty {{\n\
               let __nusage_in_chk = (({doc_expr}) | ^{nus} validate{lines_flag} {schema} - | complete)\n\
               if $__nusage_in_chk.exit_code != 0 {{\n\
                 print --stderr (\"input \" + {name_lit} + \" does not match declared schema:\\n\" + ($__nusage_in_chk.stderr | str trim))\n\
                 exit 2\n\
               }}\n\
             }}\n",
            nus = nusage_nu::word(&nus_exe),
            schema = nusage_nu::word(&schema_file.to_string_lossy()),
        ));
    }

    if check_type {
        code.push_str(&format!(
            "let __nusage_in = (try {{ $__nusage_in | __nusage_check_input }} catch {{|__e|\n\
               print --stderr (\"invalid input type for \" + {name_lit} + \": expected \" + {ty_lit} + \", got \" + ($__nusage_in | describe))\n\
               exit 2\n\
             }})\n"
        ));
    }

    Ok(())
}

/// Whether `command`'s schema-backed structured output is active for the parsed `$usage` record.
fn active_schema<'a>(command: &'a Command, record: &Value) -> Option<&'a Structured> {
    let structured = command.structured.as_ref()?;
    structured.schema.as_ref()?;
    if structured.args.is_empty() {
        return Some(structured);
    }
    let flags_val = record.get_data_by_key("flags")?;
    let selector = structured.args[0].trim_start_matches('-');
    let flag = command.flags.iter().find(|f| {
        f.long.as_deref() == Some(selector)
            || (selector.chars().count() == 1 && f.short == selector.chars().next())
    })?;
    let val = flags_val.get_data_by_key(&flag.key)?;
    match structured.args.as_slice() {
        [_] => matches!(val, Value::Bool { val: true, .. }).then_some(structured),
        [_, expected] => (val.as_str().ok() == Some(expected.as_str())).then_some(structured),
        _ => None,
    }
}

/// Write a script's output JSON Schema into the content-addressed cache for runtime validation.
fn written_schema(text: &str) -> std::io::Result<PathBuf> {
    let dir = crate::common::cache_dir().join("nusage").join("schemas");
    let name = crate::common::fnv1a(text.bytes());
    let file = dir.join(format!("{name}.schema.json"));
    if std::fs::read_to_string(&file).ok().as_deref() == Some(text) {
        return Ok(file);
    }
    std::fs::create_dir_all(&dir)?;
    let partial = dir.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &file)?;
    Ok(file)
}

/// `text` in the user's cache, in a file named by what it holds: written when no file holds it yet, beside it first and then moved, so a run reading it never sees half of it.
fn written(text: &str) -> std::io::Result<PathBuf> {
    let dir = crate::common::cache_dir()
        .join("nusage")
        .join("definitions");
    let name = crate::common::fnv1a(text.bytes());
    let file = dir.join(format!("{name}.nu"));
    if std::fs::read_to_string(&file).ok().as_deref() == Some(text) {
        return Ok(file);
    }
    std::fs::create_dir_all(&dir)?;
    let partial = dir.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &file)?;
    Ok(file)
}

/// Whether standard input is a pipe or a regular file: what `/dev/stdin` opens as a stream.
#[cfg(unix)]
fn stdin_is_stream() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata("/dev/stdin")
        .map(|meta| meta.file_type().is_fifo() || meta.file_type().is_file())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn stdin_is_stream() -> bool {
    false
}

/// The `$usage` record: `{cmd, args, flags}`, as the shim builds it.
fn usage_record(command: &nusage_model::Command, parsed: &ParseOutput) -> Result<Value, String> {
    let span = Span::unknown();
    // A clause's instances are flattened: a repeated positional collects every instance's
    // values, any other parameter takes the first instance's.
    let clause = command.clause.as_deref().unwrap_or_default();
    let instances = parsed.clauses.get(clause).into_iter().flatten();
    let instance_flags = parsed.clause_flags.get(clause).into_iter().flatten();
    let mut args = Record::new();
    for param in &command.positionals {
        let found = if param.clause {
            let mut found: Vec<&ParseValue> = instances
                .clone()
                .filter_map(|instance| {
                    instance
                        .iter()
                        .find(|(arg, _)| arg.name == param.usage_name)
                        .map(|(_, value)| value)
                })
                .collect();
            if param.kind == ParamKind::Rest {
                let items: Vec<String> = found
                    .iter()
                    .flat_map(|value| match value {
                        ParseValue::MultiString(items) => items.clone(),
                        ParseValue::String(item) => vec![item.clone()],
                        _ => Vec::new(),
                    })
                    .collect();
                args.push(
                    param.var.clone(),
                    positional_value(param, Some(&ParseValue::MultiString(items)))?,
                );
                continue;
            }
            found.drain(..).next()
        } else {
            parsed
                .args
                .iter()
                .find(|(arg, _)| arg.name == param.usage_name)
                .map(|(_, value)| value)
        };
        args.push(param.var.clone(), positional_value(param, found)?);
    }
    let mut flags = Record::new();
    for param in &command.flags {
        let found = if param.clause {
            instance_flags.clone().find_map(|instance| {
                instance
                    .iter()
                    .find(|(flag, _)| flag.name == param.usage_name)
                    .map(|(_, value)| value)
            })
        } else {
            parsed
                .flags
                .iter()
                .find(|(flag, _)| flag.name == param.usage_name)
                .map(|(_, value)| value)
        };
        flags.push(param.var.clone(), flag_value(param, found)?);
    }
    // Whatever else the call bound on the way to the command, as usage reports it: an
    // ancestor's own flag before a default subcommand's word, a sigil argument. A declared
    // parameter is typed and defaulted above; these are as bound.
    for (arg, value) in &parsed.args {
        let name = nusage_model::identifier(&arg.name).var;
        if !args.contains(&name) {
            args.push(name, as_bound(value));
        }
    }
    for (flag, value) in &parsed.flags {
        let name = nusage_model::identifier(&flag.name).var;
        if !flags.contains(&name) {
            flags.push(name, as_bound(value));
        }
    }
    let mut record = Record::new();
    record.push(
        "cmd",
        Value::list(
            command
                .path
                .words()
                .iter()
                .map(|word| Value::string(word, span))
                .collect(),
            span,
        ),
    );
    record.push("args", Value::record(args, span));
    record.push("flags", Value::record(flags, span));
    // The words after an `external_subcommand`, when the command declares one and the call
    // reached it.
    if let Some(external) = &parsed.external {
        record.push(
            "external",
            Value::list(
                external
                    .iter()
                    .map(|word| Value::string(word, span))
                    .collect(),
                span,
            ),
        );
    }
    Ok(Value::record(record, span))
}

fn positional_value(param: &Param, found: Option<&ParseValue>) -> Result<Value, String> {
    let span = Span::unknown();
    let typed = |text: &str| {
        if !param.task_types.is_empty() {
            Ok(Value::string(text, span))
        } else {
            value_from_text(text, &param.ty)
        }
    };
    Ok(match (param.kind, found) {
        (ParamKind::Rest, None) => Value::list(Vec::new(), span),
        (ParamKind::Rest, Some(ParseValue::MultiString(items))) => Value::list(
            items
                .iter()
                .map(|item| typed(item))
                .collect::<Result<_, _>>()?,
            span,
        ),
        (ParamKind::Rest, Some(ParseValue::String(item))) => Value::list(vec![typed(item)?], span),
        (_, None) => Value::nothing(span),
        (_, Some(ParseValue::String(text))) => typed(text)?,
        (_, Some(ParseValue::MultiString(items))) => match items.first() {
            Some(text) => typed(text)?,
            None => Value::nothing(span),
        },
        (_, Some(other)) => {
            return Err(format!(
                "usage parsed `{}` as {other:?}, not a value",
                param.usage_name
            ));
        }
    })
}

/// A value as usage bound it, untyped: text, a list of text, a switch, a count.
fn as_bound(value: &ParseValue) -> Value {
    let span = Span::unknown();
    match value {
        ParseValue::String(text) => Value::string(text, span),
        ParseValue::MultiString(items) => Value::list(
            items.iter().map(|item| Value::string(item, span)).collect(),
            span,
        ),
        ParseValue::Bool(flag) => Value::bool(*flag, span),
        ParseValue::MultiBool(flags) => {
            Value::int(flags.iter().filter(|on| **on).count() as i64, span)
        }
    }
}

fn flag_value(param: &Param, found: Option<&ParseValue>) -> Result<Value, String> {
    let span = Span::unknown();
    let typed = |text: &str| {
        if !param.task_types.is_empty() {
            Ok(Value::string(text, span))
        } else {
            value_from_text(text, &param.ty)
        }
    };
    Ok(match (param.kind, found) {
        (ParamKind::Switch, None) => Value::bool(false, span),
        (ParamKind::Switch, Some(ParseValue::Bool(on))) => Value::bool(*on, span),
        (ParamKind::Count, None) => Value::int(0, span),
        (ParamKind::Count, Some(ParseValue::MultiBool(each))) => {
            Value::int(each.len() as i64, span)
        }
        (ParamKind::Count, Some(ParseValue::Bool(on))) => Value::int(i64::from(*on), span),
        (ParamKind::Repeated, None) => Value::list(Vec::new(), span),
        (ParamKind::Repeated, Some(ParseValue::MultiString(items))) => Value::list(
            items
                .iter()
                .map(|item| typed(item))
                .collect::<Result<_, _>>()?,
            span,
        ),
        (ParamKind::Repeated, Some(ParseValue::String(item))) => {
            Value::list(vec![typed(item)?], span)
        }
        (ParamKind::Valued, None) => Value::nothing(span),
        (ParamKind::Valued, Some(ParseValue::String(text))) => typed(text)?,
        (_, Some(other)) => {
            return Err(format!(
                "usage parsed `--{}` as {other:?}, which its kind does not take",
                param.usage_name
            ));
        }
        (kind, _) => return Err(format!("`{}` is a {kind:?}, not a flag", param.usage_name)),
    })
}
