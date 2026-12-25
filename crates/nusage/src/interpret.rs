//! The interpreter entrypoint: `nus <script> [args...]`, what a `#!/usr/bin/env nus` line runs when anything outside Nushell executes the script, and what `nus nu` runs a command or a script file by ([`crate::nu`]).
//!
//! usage's own parser reads the arguments against the script's header, so help, errors, defaults and `negate` are usage's.
//! The `$usage` record is built from the parse, and the script runs in the `nu` on PATH, as Nushell runs any script: what nusage hands it is the modules its calls name ([`crate::modules`]) and the definitions of the scripts it calls ([`crate::calls`]), from a file of their own, then `let usage = ...; $in | run <script>`.
//! A script inside a tree (a `mod.nu` beside it) is parsed as that tree's command, with its siblings as providers and its ancestors' globals; a script on its own is its own root.
//! The interpreter becomes that `nu`, so the script's value is shown as Nushell shows it, an error reported as Nushell reports it, and the exit code the script's.

use std::path::{Path, PathBuf};
use std::process::Command as Process;

use nu_protocol::{Span, Value};
use nusage_model::{
    Command, Encoder, Framing, OutputContract, Param, ParamKind, StructuredInput, TaskType,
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
    /// The command as it is [`called`].
    pub name: String,
    pub input: Option<nusage_spec::InputSpec>,
    /// Resolved output contract for the parsed invocation, when declared.
    pub output: Option<OutputContract>,
    /// Only an offline argv parse can say which occurrences still need a provider.
    pub argv_checks: Option<Vec<crate::route::Pending>>,
}

/// The command as it is called: the name of the program and the words after it.
pub(crate) fn called(bin: &str, command: &Command) -> String {
    format!("{bin} {}", command.path).trim_end().to_string()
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

fn route_with(
    script: &Path,
    args: &[String],
    run_choices: bool,
    context: Option<&SpecContext>,
) -> Result<(Parsed, PathBuf, Option<Selected>), Diagnostic> {
    let texts = Texts::new();
    let mut host = crate::mise_host::Resolver::default();
    route_with_host(script, args, run_choices, context, &texts, &mut host)
}

fn route_with_host(
    script: &Path,
    args: &[String],
    run_choices: bool,
    context: Option<&SpecContext>,
    texts: &Texts,
    host: &mut crate::mise_host::Resolver,
) -> Result<(Parsed, PathBuf, Option<Selected>), Diagnostic> {
    let (root, path) = crate::calls::place_in_tree_in(script, texts)?;
    let mut route =
        crate::route::select_with_host(&root, &path, args, texts, context, run_choices, host)?
            .for_binding();
    nusage_spec::command_at(&route.assembled.spec.cmd, &path).ok_or_else(|| {
        Diagnostic::new(
            script,
            format!("the tree at {} has no command `{path}`", root.display()),
        )
    })?;
    route_parsed(script, &mut route, run_choices)
}

fn route_inline(
    source: &str,
    base_dir: &Path,
    args: &[String],
    run_choices: bool,
    context: Option<&SpecContext>,
) -> Result<(Parsed, PathBuf, Option<Selected>), Diagnostic> {
    let mut route =
        crate::route::select_inline(source, base_dir, args, context, run_choices)?.for_binding();
    let anchor = route
        .assembled
        .body(&nusage_spec::CommandPath::root())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| base_dir.join("<inline>"));
    route_parsed(&anchor, &mut route, run_choices)
}

fn route_parsed(
    script: &Path,
    route: &mut crate::route::Route,
    run_choices: bool,
) -> Result<(Parsed, PathBuf, Option<Selected>), Diagnostic> {
    let parsed = match route.explain()? {
        crate::route::RouteExplain::Parsed(parsed) => {
            if let Some(err) = parsed.errors.iter().find(|err| {
                matches!(
                    err,
                    usage::error::UsageErr::Help(_) | usage::error::UsageErr::Version(_)
                )
            }) {
                return Ok((Parsed::Help(err.to_string()), script.to_path_buf(), None));
            }
            if !parsed.errors.is_empty() {
                let message = parsed
                    .errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok((Parsed::Rejected(message), script.to_path_buf(), None));
            }
            *parsed
        }
        crate::route::RouteExplain::MissingMount(run) => {
            return Err(route.missing_mount(&run));
        }
        crate::route::RouteExplain::Help(help) => {
            return Ok((Parsed::Help(help), script.to_path_buf(), None));
        }
        crate::route::RouteExplain::Rejected(message) => {
            return Ok((Parsed::Rejected(message), script.to_path_buf(), None));
        }
    };
    // The command usage selected, which the script's own when nothing routed deeper.
    let tree = route.model(&parsed)?;
    let selected = crate::route::command_path(&parsed);
    let command = tree
        .commands
        .iter()
        .find(|candidate| candidate.path == selected)
        .ok_or_else(|| Diagnostic::new(script, format!("no command for `{selected}`")))?;
    let record = usage_record_in(
        command,
        &parsed,
        Some(&tree),
        Some(&route.assembled.headers),
    )
    .map_err(|message| Diagnostic::new(script, message))?;
    let run = command
        .execution
        .script()
        .ok_or_else(|| Diagnostic::new(script, format!("`{}` needs a subcommand", command.path)))?
        .to_path_buf();
    let output = command
        .selected_output_contract(&parsed)
        .map_err(|message| Diagnostic::new(script, message))?;
    let selected = Selected {
        command: command.clone(),
        name: called(&tree.bin, command),
        input: route.assembled.input(&command.path),
        output,
        argv_checks: (!run_choices).then(|| crate::route::pending_argv(&parsed)),
    };
    Ok((Parsed::Record(record), run, Some(selected)))
}

enum Target<'a> {
    File {
        diagnostic: &'a Path,
        run: PathBuf,
        source: &'a str,
    },
    Inline {
        anchor: &'a Path,
        source: &'a str,
    },
}

impl Target<'_> {
    fn diagnostic_path(&self) -> &Path {
        match self {
            Self::File { diagnostic, .. } => diagnostic,
            Self::Inline { anchor, .. } => anchor,
        }
    }

    fn definitions(
        &self,
        texts: &Texts,
        host: &mut crate::mise_host::Resolver,
    ) -> Result<crate::prelude::RuntimePrepared, Diagnostic> {
        match self {
            Self::File { run, source, .. } => {
                crate::prelude::runtime_with(run, source, texts, host)
            }
            Self::Inline { anchor, source } => {
                crate::prelude::runtime_with(anchor, source, texts, host)
            }
        }
    }

    /// The entry `handler` names, or nothing for a script whose text rules out a `main`, unless it is `needed` anyway.
    fn entry(
        &self,
        handler: Option<&str>,
        needed: bool,
    ) -> Result<Option<nusage_nu::ScriptEntry>, Diagnostic> {
        let (path, source) = match self {
            Self::File { run, source, .. } => (run.as_path(), source),
            Self::Inline { anchor, source } => (*anchor, source),
        };
        let may_have_main = handler.is_none()
            && ["main", "source", "use", "run", "overlay"]
                .iter()
                .any(|word| source.contains(word));
        (needed || may_have_main)
            .then(|| nusage_nu::script_entry_at(path, source, handler))
            .transpose()
            .map_err(|err| Diagnostic::new(self.diagnostic_path(), err.to_string()))
    }

    fn invocation_parts(
        &self,
        handler: Option<&str>,
        entry: Option<&nusage_nu::ScriptEntry>,
        stdin_var: Option<&str>,
    ) -> Result<(Vec<nusage_nu::Stmt>, nusage_nu::Expr), Diagnostic> {
        let has_main = entry.is_some_and(|entry| entry.bindings.has_main);
        let main_takes_arg = entry.is_some_and(|entry| entry.bindings.main_takes_arg);
        match self {
            Self::File { run, .. } => crate::calls::invocation_parts(
                run.to_string_lossy().into_owned(),
                handler,
                main_takes_arg,
                stdin_var,
            ),
            Self::Inline { source, .. } => {
                inline_invocation_parts(source, handler, has_main, main_takes_arg, stdin_var)
            }
        }
        .map_err(|why| Diagnostic::new(self.diagnostic_path(), why.to_string()))
    }
}

/// Run the script with the arguments; the exit code is the script's, or 0 after printing help, or 2 when usage rejects the arguments.
pub fn interpret(script: &Path, args: &[String]) -> Result<i32, Diagnostic> {
    interpret_file(script, args, &bare(), false)
}

/// [`interpret`] for `nus nu [flags] <script> [args...]`, with those flags of Nushell's, or `None` when the script is for Nushell to run as it is ([`asks_for_nusage`]).
/// A shebang is not needed, as Nushell needs none; only a script whose shebang names nusage is the command of the tree it is in.
pub(crate) fn interpret_as_nu(
    script: &Path,
    args: &[String],
    flags: &[String],
) -> Result<Option<i32>, Diagnostic> {
    let path = std::path::absolute(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot resolve: {err}")))?;
    let Ok(source) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    asks_for_nusage(&path, &source)
        .then(|| interpret_file(script, args, flags, !crate::calls::names_nusage(&source)))
        .transpose()
}

/// Whether a script `nus nu` is given asks for nusage; any other is Nushell's to run as it is.
/// It asks by a shebang that names nusage, by what it declares, or, in a Mise task, by reading the `$mise` nusage binds there.
pub(crate) fn asks_for_nusage(path: &Path, source: &str) -> bool {
    crate::calls::names_nusage(source)
        || nusage_spec::declares_usage(path, source, &Texts::new())
        || (source.contains("$mise")
            && crate::mise_host::has_task_context()
            && nusage_nu::script_bindings_at(path, source).is_ok_and(|found| found.captures_mise))
}

/// The flags Nushell runs a script with where its caller names none.
fn bare() -> [String; 1] {
    ["-n".to_string()]
}

/// Run a script file in a Nushell with these flags: as the command of the tree it is in, or, `alone`, as its own root.
fn interpret_file(
    script: &Path,
    args: &[String],
    flags: &[String],
    alone: bool,
) -> Result<i32, Diagnostic> {
    if let Some(code) = crate::trace::run() {
        return Ok(code);
    }
    let mut texts = Texts::new();
    if let Ok(abs) = std::path::absolute(script)
        && abs.is_file()
        && let Ok(src) = std::fs::read_to_string(&abs)
    {
        texts.insert(abs, src);
    }
    let mut host = crate::mise_host::Resolver::default();
    let (parsed, run, selected) = if alone {
        let path = std::path::absolute(script)
            .map_err(|err| Diagnostic::new(script, format!("cannot resolve: {err}")))?;
        let mut route = crate::route::select_script(&path, args, &texts, &mut host)?.for_binding();
        route_parsed(script, &mut route, true)?
    } else {
        route_with_host(script, args, true, None, &texts, &mut host)?
    };
    let path = std::path::absolute(&run)
        .map_err(|err| Diagnostic::new(script, format!("cannot resolve: {err}")))?;
    let source = match texts.get(&path) {
        Some(src) => src.clone(),
        None if path.is_file() => {
            let src = std::fs::read_to_string(&path)
                .map_err(|err| Diagnostic::new(&path, err.to_string()))?;
            texts.insert(path.clone(), src.clone());
            src
        }
        None => String::new(),
    };
    execute(
        Target::File {
            diagnostic: script,
            run: path,
            source: &source,
        },
        flags,
        parsed,
        selected,
        &texts,
        &mut host,
    )
}

/// Run an inline Nushell script with the arguments; exit codes and contract enforcement match [`interpret`].
pub fn interpret_inline(script: &str, args: &[String]) -> Result<i32, Diagnostic> {
    interpret_source(script, args, &bare())
}

/// [`interpret_inline`] for `nus nu [flags] -c <script> [args...]`, with those flags of Nushell's, or `None` when the script is for Nushell to run as it is ([`asks_for_nusage`]).
pub(crate) fn interpret_inline_as_nu(
    script: &str,
    args: &[String],
    flags: &[String],
) -> Result<Option<i32>, Diagnostic> {
    asks_for_nusage(&current_dir().join("<inline>"), script)
        .then(|| interpret_source(script, args, flags))
        .transpose()
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Run a script that is in no file in a Nushell with these flags.
fn interpret_source(script: &str, args: &[String], flags: &[String]) -> Result<i32, Diagnostic> {
    if let Some(code) = crate::trace::run() {
        return Ok(code);
    }
    let base_dir = current_dir();
    let texts = Texts::new();
    let mut host = crate::mise_host::Resolver::default();
    let (parsed, anchor, selected) = route_inline(script, &base_dir, args, true, None)?;
    execute(
        Target::Inline {
            anchor: &anchor,
            source: script,
        },
        flags,
        parsed,
        selected,
        &texts,
        &mut host,
    )
}

fn execute(
    target: Target<'_>,
    flags: &[String],
    parsed: Parsed,
    selected: Option<Selected>,
    texts: &Texts,
    host: &mut crate::mise_host::Resolver,
) -> Result<i32, Diagnostic> {
    let diag = target.diagnostic_path();
    let (command, name, output_contract) = match selected {
        Some(sel) => (Some(sel.command), sel.name, sel.output),
        None => (None, String::new(), None),
    };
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
    let unmet: Vec<String> = command
        .iter()
        .flat_map(|command| &command.requirements)
        .filter(|req| {
            req.variable()
                .is_some_and(|name| std::env::var_os(name).is_none())
        })
        .filter_map(|req| req.unmet())
        .collect();
    if !unmet.is_empty() {
        eprintln!("{}", unmet.join("\n"));
        return Ok(2);
    }
    let asked_stdin = flags.iter().any(|flag| flag == "--stdin");
    let has_stdin = asked_stdin || stdin_is_stream();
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
    let mut nu = crate::nu::nushell();
    let mise = crate::mise_host::task_binding().map_err(|msg| Diagnostic::new(diag, msg))?;
    // Nushell is reached, so the script may `exec` a `nus nu` of its own.
    let mut code = format!("hide-env --ignore-errors {}\n", crate::nu::RAN);
    if let Some(binding) = mise {
        // Keep values out of the command line and the content-addressed definitions file.
        // Definitions that close over $mise must be sourced after the binding.
        nu.env("__NUS_MISE", serde_json::Value::Object(binding).to_string());
        code.push_str("let __nus_mise = ($env.__NUS_MISE | from json --strict)\nhide-env __NUS_MISE\nlet mise = $__nus_mise\n");
    }
    code.push_str(&program(
        &target,
        texts,
        host,
        &record,
        command.as_ref(),
        output_contract.as_ref(),
        has_stdin,
        flags,
    )?);
    nu.args(flags);
    // The script's `$in` is standard input when something is piped in (a pipe, regular file,
    // or Unix socket), read only if the script reads it. A terminal, character device (such
    // as `/dev/null` or `NUL`), or closed descriptor gives the script no input.
    if has_stdin && !asked_stdin {
        nu.arg("--stdin");
    }
    nu.arg("-c").arg(code);
    crate::trace::begin(&mut nu, &name);
    crate::nu::become_nushell(&mut nu).map_err(|err| {
        Diagnostic::new(
            diag,
            format!("cannot run the `nu` on PATH, which nusage runs scripts in: {err}"),
        )
    })
}

fn inline_invocation_parts(
    source: &str,
    handler: Option<&str>,
    has_main: bool,
    main_takes_arg: bool,
    input: Option<&str>,
) -> Result<(Vec<nusage_nu::Stmt>, nusage_nu::Expr), nusage_nu::SyntaxError> {
    let mut body = source.to_string();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    let call_target = match handler {
        Some(name) => Some((name, true)),
        None if has_main => Some(("main", main_takes_arg)),
        None => None,
    };
    if let Some((name, pass_usage)) = call_target {
        let cmd_name = nusage_nu::CommandName::new(name)?;
        if input.is_some() {
            body.push_str("$in | ");
        }
        body.push_str(cmd_name.as_str());
        if pass_usage {
            body.push_str(" $usage");
        }
        body.push('\n');
    }
    let do_expr = nusage_nu::Expr::Raw(format!("do {{\n{body}}}"));
    let expr = match input {
        Some(var) => nusage_nu::Expr::Pipeline(vec![
            nusage_nu::Expr::Var(nusage_nu::Ident::new(var)?),
            do_expr,
        ]),
        None => do_expr,
    };
    Ok((Vec::new(), expr))
}

fn task_call(tt: &TaskType, export: &str, value: &str) -> String {
    let module = nusage_nu::word(&tt.module.to_string_lossy());
    let kind = tt
        .kind_arg
        .as_deref()
        .map(nusage_nu::word)
        .unwrap_or_default();
    format!("(do {{ use {module} {export}; {export} {kind} {value} }})")
}

/// Search may return a partial page of suggestions.
/// The exact resolver determines membership for every ID.
pub(crate) fn search(tt: &TaskType, prefix: &str) -> Result<(), String> {
    let value = search_value(tt, prefix)?;
    println!("{}", nusage_nu::nuon(&value));
    Ok(())
}

/// [`search`], returning the parsed native Nushell value directly (used by `nu_plugin_nus`).
pub(crate) fn search_value(tt: &TaskType, prefix: &str) -> Result<Value, String> {
    search_value_in(tt, prefix, None, None)
}

/// [`search_value`], running the provider script in caller `cwd` and environment when supplied.
pub(crate) fn search_value_in(
    tt: &TaskType,
    prefix: &str,
    cwd: Option<&Path>,
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Value, String> {
    let output = tt
        .search
        .as_ref()
        .ok_or_else(|| format!("task type {} has no search export", tt.task))?;
    let call = task_call(tt, "search", "$env.NUS_SEARCH_PREFIX");
    let code = format!(
        r#"
let rows: {output} = {call}
if ($rows | each {{|row| $row.id }} | uniq | length) != ($rows | length) {{
    error make --unspanned {{msg: "search returned duplicate IDs"}}
}}
$rows | to nuon"#
    );
    let nu_bin = match env.and_then(|vars| {
        vars.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| v.as_str())
    }) {
        Some(path) => crate::nu::real_nu_from_path(Some(path)),
        None => crate::nu::real_nu(),
    };
    let mut cmd = Process::new(nu_bin);
    cmd.args(["-n", "-c", &code]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(vars) = env {
        cmd.env_clear().envs(vars);
    }
    let out = cmd
        .env("NUS_SEARCH_PREFIX", prefix)
        .output()
        .map_err(|why| why.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("search failed for {} ({})", tt.task, out.status)
        } else {
            format!("search failed for {}: {stderr}", tt.task)
        });
    }
    let stdout = String::from_utf8(out.stdout)
        .map_err(|err| format!("search output for {} was not UTF-8: {err}", tt.task))?;
    nuon::from_nuon(stdout.trim(), None)
        .map_err(|err| format!("search output for {} was not valid NUON: {err}", tt.task))
}

/// Resolve each ID once per provider across ordinary fields and clause rows.
/// Emit one line per statement to preserve source locations in the editor prelude.
pub(crate) fn task_resolutions(command: &Command) -> Vec<String> {
    let mut statements = Vec::new();
    let clause = command
        .clause
        .as_deref()
        .map(|name| format!("clauses.{}", nusage_model::identifier(name).key));
    let fields = command
        .positionals
        .iter()
        .map(|p| ("args", p))
        .chain(command.flags.iter().map(|p| ("flags", p)))
        .filter(|(_, p)| !p.task_types.is_empty())
        .map(|(section, p)| {
            (
                p,
                format!("{section}.{}", p.key),
                clause.as_deref().filter(|_| p.clause),
            )
        })
        .collect::<Vec<_>>();
    let mut providers = std::collections::BTreeMap::new();
    for (param, path, rows) in &fields {
        for tt in &param.task_types {
            let (_, inputs) = providers
                .entry(&tt.task)
                .or_insert_with(|| (tt, Vec::new()));
            inputs.push(match rows {
                Some(rows) => {
                    format!("($usage.{rows} | each {{|__row| $__row.{path} }} | flatten)")
                }
                None => format!("$usage.{path}"),
            });
        }
    }
    let mut refs = std::collections::BTreeMap::new();
    for (index, (task, (tt, inputs))) in providers.into_iter().enumerate() {
        let call = task_call(tt, tt.lookup, "$__id");
        // A provider can return early. Check the collected result at the caller,
        // where Nu enforces nested record fields as well.
        let output = &tt.output;
        let require_id = if tt.lookup == "lookup" {
            r#"if $__val.id != $__id { error make --unspanned {msg: "lookup returned a different ID"} }; "#
        } else {
            ""
        };
        let values = inputs.join(" ");
        let name = format!("__nus_refs_{index}");
        refs.insert(task, name.clone());
        statements.push(format!(
            "let {name} = ([{values}] | flatten | compact | uniq | reduce -f {{}} {{|__id, __cache| \
                let __entry = (try {{ \
                    let __val: {output} = {call}; {require_id}{{ok: true, val: $__val}} \
                }} catch {{|__e| {{ok: false, err: $__e.msg}} }}); \
                $__cache | insert $__id $__entry \
            }})"
        ));
    }
    for (param, path, rows) in fields {
        let branches = param
            .task_types
            .iter()
            .map(|tt| format!("(${} | get $__id)", refs[&tt.task]))
            .collect::<Vec<_>>()
            .join(" ");
        let resolve = format!(
            "let __results = [{branches}]; \
            let __hits = ($__results | where ok); \
            if ($__hits | length) == 1 {{ $__hits.0.val }} \
            else if ($__hits | length) > 1 {{ \
                error make --unspanned {{msg: $\"ambiguous value ($__id) matched multiple task types\"}} \
            }} else {{ error make --unspanned {{msg: ($__results | get err | str join '; ')}} }}"
        );
        let root = if rows.is_some() { "$__row" } else { "$usage" };
        let expr = if param.is_list() {
            format!("{root}.{path} | each {{|__id| {resolve} }}")
        } else {
            format!("let __id = {root}.{path}; if $__id != null {{ {resolve} }}")
        };
        let update = format!("{root} | upsert {path} ({expr})");
        let value = match rows {
            Some(rows) => {
                format!("$usage | upsert {rows} ($usage.{rows} | each {{|__row| {update} }})")
            }
            None => update,
        };
        statements.push(format!("let usage: record = ({value})"));
    }
    statements
}

/// What the interpreter hands `nu` for `target` with `record` as its `$usage`: the modules its calls get ([`crate::modules`]), the definitions of the scripts it calls, `source`d from a file named by its contents, then the record (with task-backed KDL types resolved in-process) and the script executed with the input.
#[allow(clippy::too_many_arguments)]
fn program(
    target: &Target<'_>,
    texts: &Texts,
    host: &mut crate::mise_host::Resolver,
    record: &Value,
    command: Option<&Command>,
    output_contract: Option<&OutputContract>,
    has_stdin: bool,
    flags: &[String],
) -> Result<String, Diagnostic> {
    let diag = target.diagnostic_path();
    let mut code = String::new();
    let mut prepared = target.definitions(texts, host)?;
    let handler = command.and_then(|cmd| cmd.execution.handler());
    let entry = target.entry(
        handler,
        prepared.needs_mise_output || !prepared.definitions.is_empty(),
    )?;
    let handles_uncaught =
        !prepared.definitions.is_empty() || entry.is_some_and(|entry| entry.reports_exit_codes);
    if handles_uncaught {
        prepared.definitions.push_str(include_str!("uncaught.nu"));
    }
    if prepared.needs_mise_output {
        let exe = std::env::current_exe().map_err(|why| Diagnostic::new(diag, why.to_string()))?;
        code.push_str(&crate::mise_output::module(&exe));
    }
    if !prepared.definitions.is_empty() {
        let file = written(&prepared.definitions)
            .map_err(|err| Diagnostic::new(diag, format!("cannot keep its definitions: {err}")))?;
        code.push_str(&format!(
            "source {}\n",
            nusage_nu::word(&file.to_string_lossy())
        ));
    }
    // Bound as a bare `record`: from the literal Nushell types an omitted optional parameter as
    // `nothing`, and rejects a script that passes it on after checking it.
    code.push_str(&format!(
        "let usage: record = {}\n",
        nusage_nu::nuon(record)
    ));
    if let Some(cmd) = command {
        for statement in task_resolutions(cmd) {
            code.push_str(&statement);
            code.push('\n');
        }
    }
    let mut stdin_var = has_stdin.then_some("in");
    if has_stdin
        && let Some(cmd) = command
        && let Some(input) = cmd.input.as_ref()
    {
        emit_input_boundary(&mut code, diag, cmd, input)?;
        stdin_var = Some("__nusage_in");
    }
    let (preamble, mut run_expr) = target.invocation_parts(handler, entry.as_ref(), stdin_var)?;
    // `$in` is empty inside a `try`, which hands its input to its first command instead.
    let mut piped = "";
    if handles_uncaught
        && stdin_var == Some("in")
        && let nusage_nu::Expr::Pipeline(elements) = &mut run_expr
    {
        elements.remove(0);
        piped = "$in | ";
    }
    let mut stmts = Vec::new();
    if let Some(cmd) = command {
        let runner = crate::script_contract::SchemaRunner::runtime();
        let enforced = crate::script_contract::output_stmts(
            cmd,
            run_expr,
            crate::script_contract::BoundaryMode::Process,
            output_contract,
            &runner,
        )
        .map_err(|why| Diagnostic::new(diag, why.to_string()))?;
        stmts.extend(enforced);
    } else {
        stmts.push(nusage_nu::Stmt::Pipeline(vec![run_expr]));
    }
    // A result that no output contract collects is printed inside the `try`, so that a slow list
    // still shows as it arrives. Flags may change how Nushell prints it, so then it is left to that.
    if handles_uncaught
        && entry.is_some_and(|entry| !entry.keeps_stdout)
        && flags
            .iter()
            .all(|flag| ["-n", "--no-config-file", "--stdin"].contains(&flag.as_str()))
        && let [nusage_nu::Stmt::Pipeline(elements)] = stmts.as_mut_slice()
    {
        elements.push(nusage_nu::Expr::Raw("__nus_show".to_string()));
    }
    let render = |preamble| {
        let module = nusage_nu::Module {
            preamble,
            items: Vec::new(),
        };
        nusage_nu::print(&module).trim().to_string()
    };
    if handles_uncaught {
        if !preamble.is_empty() {
            code.push_str(&render(preamble));
            code.push('\n');
        }
        code.push_str(&format!(
            "{piped}try {{\n{}\n}} catch {{|error| __nus_uncaught $error }}\n",
            render(stmts)
        ));
    } else {
        code.push_str(&render(preamble.into_iter().chain(stmts).collect()));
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
    let raw_binary = is_binary_text_input(input);
    if raw_binary {
        code.push_str("let __nusage_in_raw = ($in | into binary)\n");
    } else {
        code.push_str("let __nusage_in_raw = ($in | into string)\n");
    }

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
                "$__nusage_in_raw | lines | where {{ ($in | str trim | is-not-empty) }} | each --keep-empty {{|__line| try {{ $__line | from json }} catch {{|__e| print --stderr (\"malformed jsonl on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }} }}"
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
                "int" | "float" | "bool" | "datetime" | "duration" | "filesize" => {
                    let ty = input.ty.as_str();
                    (
                        "($__nusage_in_raw | str trim | is-empty)",
                        ty.to_string(),
                        format!(
                            "try {{ $__nusage_in_raw | str trim | into {ty} }} catch {{|__e| print --stderr (\"malformed {ty} on stdin for input \" + {name_lit} + \": \" + $__e.msg); exit 2 }}"
                        ),
                        true,
                    )
                }
                _ if raw_binary => (
                    "($__nusage_in_raw | is-empty)",
                    "binary".to_string(),
                    "$__nusage_in_raw".to_string(),
                    false,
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

    // Validate the wire document before applying the same conversions and optional-field fills as a
    // schema-backed output. JSONL has one document (and one shape) per row.
    if let Some(shape) = input
        .shape
        .as_ref()
        .filter(|s| !s.conversions.is_empty() || !s.fills.is_empty())
    {
        let value = if validate_lines {
            "$__row"
        } else {
            "$__nusage_in"
        };
        let stages = crate::binary::decode_pipeline(
            &nusage_model::Decoder::Pipeline(value.into()),
            nusage_model::Framing::Json,
            &shape.fills,
            &shape.conversions,
        )
        .map_err(|why| Diagnostic::new(script, why.to_string()))?;
        let pipeline = nusage_nu::print(&nusage_nu::Module {
            preamble: vec![nusage_nu::Stmt::Pipeline(stages)],
            items: vec![],
        });
        let decode = if validate_lines {
            format!("$__nusage_in | each --keep-empty {{|__row| {pipeline} }}")
        } else {
            pipeline
        };
        code.push_str(&format!(
            "let __nusage_in = if $__nusage_in_empty {{ null }} else {{ try {{ {decode} }} catch {{|__e|\n\
               print --stderr (\"invalid input for \" + {name_lit} + \": \" + $__e.msg)\n\
               exit 2\n\
             }} }}\n"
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

/// Maximum number of content-addressed entries retained per cache subdirectory.
const MAX_CACHE_ENTRIES: usize = 256;
/// Maximum age of cached entries before pruning on a cache miss (30 days).
const MAX_CACHE_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);
/// Minimum age before a cache entry becomes eligible for LRU eviction, protecting active and current-invocation files.
const ACTIVE_CACHE_GRACE: std::time::Duration = std::time::Duration::from_secs(60);
/// Stale orphan temporary files older than this are pruned on a cache miss.
const ORPHAN_TMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Write a script's output JSON Schema into the content-addressed cache for runtime validation.
pub(crate) fn written_schema(text: &str) -> std::io::Result<PathBuf> {
    let dir = crate::common::cache_dir().join("nusage").join("schemas");
    written_cached(
        &dir,
        ".schema.json",
        text,
        MAX_CACHE_ENTRIES,
        MAX_CACHE_AGE,
        ACTIVE_CACHE_GRACE,
    )
}

/// `text` in the user's cache, in a file named by its BLAKE3 digest: written atomically when no matching file exists yet, without re-reading the file on cache hits, with bounded retention pruned on misses.
fn written(text: &str) -> std::io::Result<PathBuf> {
    let dir = crate::common::cache_dir()
        .join("nusage")
        .join("definitions");
    written_cached(
        &dir,
        ".nu",
        text,
        MAX_CACHE_ENTRIES,
        MAX_CACHE_AGE,
        ACTIVE_CACHE_GRACE,
    )
}

fn written_cached(
    dir: &Path,
    suffix: &str,
    text: &str,
    max_entries: usize,
    max_age: std::time::Duration,
    min_prune_age: std::time::Duration,
) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let hash = blake3::hash(text.as_bytes()).to_hex();
    let file = dir.join(format!("{hash}{suffix}"));
    // With 256-bit BLAKE3 addressing, checking file existence and exact byte length avoids
    // reading back the entire cached file on every cache hit. Refresh mtime so hot entries stay
    // active and survive LRU eviction.
    if let Ok(meta) = std::fs::metadata(&file)
        && meta.is_file()
        && meta.len() == text.len() as u64
    {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        return Ok(file);
    }
    std::fs::create_dir_all(dir)?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let partial = dir.join(format!(".{hash}.{}.{seq}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &file)?;
    prune_cache_dir(dir, suffix, &file, max_entries, max_age, min_prune_age);
    Ok(file)
}

/// Prune expired and excess entries (plus old orphan temp files) from a cache directory, never removing `keep` or entries within `min_prune_age`.
fn prune_cache_dir(
    dir: &Path,
    suffix: &str,
    keep: &Path,
    max_entries: usize,
    max_age: std::time::Duration,
    min_prune_age: std::time::Duration,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut active_count: usize = 1; // `keep` itself
    let mut evictable: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let age = now.duration_since(modified).unwrap_or_default();
        if name_str.starts_with('.') {
            if age > ORPHAN_TMP_AGE {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !name_str.ends_with(suffix) {
            continue;
        }
        if age > max_age {
            let _ = std::fs::remove_file(&path);
        } else if age < min_prune_age {
            active_count += 1;
        } else {
            evictable.push((path, modified));
        }
    }
    let allowed_evictable = max_entries.saturating_sub(active_count);
    if evictable.len() > allowed_evictable {
        evictable.sort_by_key(|(_, modified)| *modified);
        let remove_count = evictable.len() - allowed_evictable;
        for (path, _) in evictable.into_iter().take(remove_count) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Whether a `Framing::Text` input expects raw binary bytes rather than UTF-8 text.
fn is_binary_text_input(input: &StructuredInput) -> bool {
    if input.framing != Framing::Text || matches!(input.encoder, Encoder::To { lines: false, .. }) {
        return false;
    }
    match nusage_model::nu_type(&input.ty) {
        Ok(nu_protocol::Type::Binary) => true,
        Ok(nu_protocol::Type::OneOf(arms)) => {
            arms.iter().any(|t| matches!(t, nu_protocol::Type::Binary))
                && !arms
                    .iter()
                    .any(|t| matches!(t, nu_protocol::Type::String | nu_protocol::Type::Any))
        }
        _ => input.ty.as_str().trim() == "binary",
    }
}

/// Whether standard input is a pipe, regular file, or Unix socket: what `/dev/stdin` exposes as a readable stream.
#[cfg(unix)]
pub(crate) fn stdin_is_stream() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata("/dev/stdin")
        .map(|meta| {
            let ft = meta.file_type();
            ft.is_fifo() || ft.is_file() || ft.is_socket()
        })
        .unwrap_or(false)
}

/// Whether standard input is a pipe or file, and not a terminal, `NUL` or a closed handle.
#[cfg(windows)]
pub(crate) fn stdin_is_stream() -> bool {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    // A terminal can be a pipe as well: the one of Git Bash is.
    !stdin.is_terminal()
        && winapi_util::file::typ(&stdin).is_ok_and(|kind| kind.is_pipe() || kind.is_disk())
}

/// The `$usage` record: `{cmd, args, flags}`, as the shim builds it.
pub(crate) fn usage_record(
    command: &nusage_model::Command,
    parsed: &ParseOutput,
) -> Result<Value, String> {
    usage_record_in(command, parsed, None, None)
}

pub(crate) fn usage_record_in(
    command: &nusage_model::Command,
    parsed: &ParseOutput,
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Result<Value, String> {
    use crate::binding::Usage;
    let mut record = Usage::bind(
        command,
        |p| {
            let v = parsed.args.iter().find(|(a, _)| a.name == p.usage_name);
            positional_value(p, v.map(|(_, v)| v))
        },
        |p| {
            let v = parsed.flags.iter().find(|(f, _)| f.name == p.usage_name);
            flag_value(p, v.map(|(_, v)| v))
        },
    )?;
    if let Some(name) = &command.clause {
        let key = nusage_model::identifier(name).key;
        let mut rows = Vec::new();
        for (i, args) in parsed.clauses.get(name).into_iter().flatten().enumerate() {
            let flags = parsed.clause_flags.get(name).and_then(|v| v.get(i));
            let row = Usage::row(command, |section, p| {
                let found = if section == "args" {
                    let v = args.iter().find(|(a, _)| a.name == p.usage_name);
                    positional_value(p, v.map(|(_, v)| v))
                } else {
                    let v = flags.and_then(|m| m.iter().find(|(f, _)| f.name == p.usage_name));
                    flag_value(p, v.map(|(_, v)| v))
                };
                found.map_err(|why| format!("$usage.clauses.{key}.{i}.{section}.{}: {why}", p.key))
            })?;
            rows.push(row);
        }
        record.clause = Some((key, Value::list(rows, Span::unknown())));
    }
    // Whatever else the call bound on the way to the command: non-global ancestor
    // parameters, hidden flags, or sigil arguments. Apply any declared KDL type
    // annotation from the declaring command before falling back to untyped values.
    let chain = path_chain(&command.path);
    for (arg, value) in &parsed.args {
        let name = nusage_model::identifier(&arg.name).key;
        if !record.args.iter().any(|(key, _)| *key == name) {
            let bound = bind_extra_arg(command, arg, value, &chain, tree, headers)?;
            record.args.push((name, bound));
        }
    }
    for (flag, value) in &parsed.flags {
        let name = nusage_model::identifier(&flag.name).key;
        if !record.flags.iter().any(|(key, _)| *key == name) {
            let bound = bind_extra_flag(command, flag, value, &chain, tree, headers)?;
            record.flags.push((name, bound));
        }
    }
    record.external = parsed
        .external
        .clone()
        .or_else(|| command.usage.external_subcommand.then(Vec::new));
    Ok(record.value())
}

/// Command paths from `selected` up to the root, innermost first.
fn path_chain(selected: &nusage_spec::CommandPath) -> Vec<nusage_spec::CommandPath> {
    let words = selected.words();
    (0..=words.len())
        .rev()
        .map(|len| nusage_spec::CommandPath(words[..len].to_vec()))
        .collect()
}

fn bind_extra_arg(
    selected: &nusage_model::Command,
    arg: &usage::SpecArg,
    value: &ParseValue,
    chain: &[nusage_spec::CommandPath],
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Result<Value, String> {
    for path in chain {
        if *path != selected.path
            && let Some(param) = tree
                .and_then(|t| t.commands.iter().find(|c| &c.path == path))
                .and_then(|c| c.positionals.iter().find(|p| p.usage_name == arg.name))
        {
            return positional_value(param, Some(value));
        }
        if let Some(node) = headers
            .and_then(|h| h.get(path))
            .and_then(|header| arg_header_node(header, arg))
        {
            let ty = declared_nu_type(node);
            return as_bound_arg(arg, value, ty.as_ref());
        }
    }
    as_bound_arg(arg, value, None)
}

fn bind_extra_flag(
    selected: &nusage_model::Command,
    flag: &usage::SpecFlag,
    value: &ParseValue,
    chain: &[nusage_spec::CommandPath],
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Result<Value, String> {
    for path in chain {
        if *path != selected.path
            && let Some(param) = tree
                .and_then(|t| t.commands.iter().find(|c| &c.path == path))
                .and_then(|c| c.flags.iter().find(|p| p.usage_name == flag.name))
        {
            return flag_value(param, Some(value));
        }
        if let Some(node) = headers
            .and_then(|h| h.get(path))
            .and_then(|header| flag_header_node(header, flag))
        {
            let ty = declared_nu_type(node);
            return as_bound_flag(flag, value, ty.as_ref());
        }
    }
    as_bound_flag(flag, value, None)
}

fn declared_nu_type(node: &nusage_spec::HeaderNode) -> Option<nusage_model::NuType> {
    let raw = node.value_type()?.trim();
    if raw.is_empty() || is_task_type_annotation(raw) {
        return None;
    }
    Some(nusage_model::NuType(raw.to_string()))
}

fn is_task_type_annotation(raw: &str) -> bool {
    if nusage_spec::is_task_type_name(raw) {
        return true;
    }
    let Some(inner) = raw.strip_prefix("oneof<").and_then(|s| s.strip_suffix('>')) else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if nusage_spec::is_task_type_name(inner[start..i].trim()) {
                    return true;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    nusage_spec::is_task_type_name(inner[start..].trim())
}

fn arg_header_node<'a>(
    header: &'a nusage_spec::Header,
    arg: &usage::SpecArg,
) -> Option<&'a nusage_spec::HeaderNode> {
    header.all_nodes().rfind(|node| {
        node.name == "arg"
            && node.first.as_deref().is_some_and(|first| {
                first
                    .trim()
                    .trim_end_matches("...")
                    .trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'))
                    .trim_start_matches("-- ")
                    .trim()
                    == arg.name
            })
    })
}

fn flag_header_node<'a>(
    header: &'a nusage_spec::Header,
    flag: &usage::SpecFlag,
) -> Option<&'a nusage_spec::HeaderNode> {
    header.all_nodes().rfind(|node| {
        node.name == "flag"
            && node.first.as_deref().is_some_and(|first| {
                first.split_whitespace().any(|word| {
                    let word = word.split('=').next().unwrap_or(word);
                    flag.long.iter().any(|long| word == format!("--{long}"))
                        || flag.short.iter().any(|short| word == format!("-{short}"))
                })
            })
    })
}

fn as_bound_arg(
    arg: &usage::SpecArg,
    value: &ParseValue,
    ty: Option<&nusage_model::NuType>,
) -> Result<Value, String> {
    let span = Span::unknown();
    let convert = |text: &str| match ty {
        Some(ty) => value_from_text(text, ty),
        None => Ok(Value::string(text, span)),
    };
    Ok(match value {
        ParseValue::String(text) if arg.var => Value::list(vec![convert(text)?], span),
        ParseValue::String(text) => convert(text)?,
        ParseValue::MultiString(items) => Value::list(
            items
                .iter()
                .map(|item| convert(item))
                .collect::<Result<_, _>>()?,
            span,
        ),
        ParseValue::Bool(flag) => Value::bool(*flag, span),
        ParseValue::MultiBool(flags) => {
            Value::int(flags.iter().filter(|on| **on).count() as i64, span)
        }
    })
}

fn as_bound_flag(
    flag: &usage::SpecFlag,
    value: &ParseValue,
    ty: Option<&nusage_model::NuType>,
) -> Result<Value, String> {
    let span = Span::unknown();
    let convert = |text: &str| match ty {
        Some(ty) => value_from_text(text, ty),
        None => Ok(Value::string(text, span)),
    };
    let repeated = flag.var || flag.arg.as_ref().is_some_and(|a| a.var);
    Ok(match value {
        ParseValue::String(text) if repeated => Value::list(vec![convert(text)?], span),
        ParseValue::String(text) => convert(text)?,
        ParseValue::MultiString(items) if !repeated && flag.value_optional && items.is_empty() => {
            Value::nothing(span)
        }
        ParseValue::MultiString(items) => Value::list(
            items
                .iter()
                .map(|item| convert(item))
                .collect::<Result<_, _>>()?,
            span,
        ),
        ParseValue::Bool(on) if flag.count => Value::int(i64::from(*on), span),
        ParseValue::Bool(on) => Value::bool(*on, span),
        ParseValue::MultiBool(flags) if flag.count => Value::int(flags.len() as i64, span),
        ParseValue::MultiBool(flags) => {
            Value::int(flags.iter().filter(|on| **on).count() as i64, span)
        }
    })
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
        (ParamKind::Valued, Some(ParseValue::MultiString(items)))
            if items.is_empty()
                && matches!(
                    &param.usage,
                    Some(nusage_model::ParamUsage::Flag(flag)) if flag.value_optional
                ) =>
        {
            Value::nothing(span)
        }
        (_, Some(other)) => {
            return Err(format!(
                "usage parsed `--{}` as {other:?}, which its kind does not take",
                param.usage_name
            ));
        }
        (kind, _) => return Err(format!("`{}` is a {kind:?}, not a flag", param.usage_name)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn route_inline_handles_plain_scripts_and_ignores_usage_inside_code() {
        let dir = std::env::temp_dir();
        let plain = "1 + 2";
        let (parsed, _, selected) = route_inline(plain, &dir, &[], false, None).unwrap();
        assert!(matches!(parsed, Parsed::Record(_)));
        assert!(selected.is_some());

        let with_embedded_string = "let text = \"\n#USAGE arg \\\"<not-a-header>\\\"\n\"\n$text";
        let (parsed, _, selected) =
            route_inline(with_embedded_string, &dir, &[], false, None).unwrap();
        let Parsed::Record(record) = parsed else {
            panic!("expected Record for plain script with #USAGE inside string literal");
        };
        assert_eq!(
            record
                .get_data_by_key("args")
                .unwrap()
                .as_record()
                .unwrap()
                .len(),
            0
        );
        assert!(selected.unwrap().command.positionals.is_empty());
    }

    #[test]
    fn route_inline_parses_headers_without_shebang_including_help_and_version() {
        let dir = std::env::temp_dir();
        let script = r#"
#USAGE about "Inline greeter"
#USAGE version "2.3.4"
#USAGE arg "<name>"
#USAGE flag (int)"--count <n>" default="3"
#USAGE output ("record<name: string, count: int>")"json" default=#true
#NUSAGE nusage-input ("record<x: int>")"payload" framing="json" required=#true
#NUSAGE nusage-error "BadName"
{_tag: "Ok", value: {name: $usage.args.name, count: $usage.flags.count}}
"#;

        let (parsed, anchor, selected) =
            route_inline(script, &dir, &words(&["ada", "--count", "5"]), false, None).unwrap();
        let Parsed::Record(record) = parsed else {
            panic!("expected parsed Record");
        };
        let args = record.get_data_by_key("args").unwrap();
        let flags = record.get_data_by_key("flags").unwrap();
        assert_eq!(
            args.get_data_by_key("name").unwrap().as_str().unwrap(),
            "ada"
        );
        assert_eq!(flags.get_data_by_key("count").unwrap().as_int().unwrap(), 5);

        let sel = selected.unwrap();
        assert!(sel.input.as_ref().is_some_and(|i| i.required));
        assert!(sel.output.is_some());
        assert_eq!(sel.command.errors.len(), 1);
        assert_eq!(sel.command.errors[0].tag, "BadName");

        let texts = Texts::new();
        let mut host = crate::mise_host::Resolver::default();
        let code = program(
            &Target::Inline {
                anchor: &anchor,
                source: script,
            },
            &texts,
            &mut host,
            &record,
            Some(&sel.command),
            sel.output.as_ref(),
            true,
            &bare(),
        )
        .unwrap();
        assert!(code.contains("let usage: record = "), "{code}");
        assert!(code.contains("let __nusage_in ="), "{code}");
        assert!(code.contains("do {"), "{code}");
        assert!(code.contains("BadName"), "{code}");

        let (help, _, _) = route_inline(script, &dir, &words(&["--help"]), false, None).unwrap();
        match help {
            Parsed::Help(page) => {
                assert!(page.contains("Inline greeter"), "{page}");
                assert!(page.contains("--count"), "{page}");
            }
            _ => panic!("expected Parsed::Help for --help"),
        }

        let (version, _, _) =
            route_inline(script, &dir, &words(&["--version"]), false, None).unwrap();
        match version {
            Parsed::Help(text) => assert!(text.contains("2.3.4"), "{text}"),
            _ => panic!("expected Parsed::Help for --version"),
        }

        let (rejected, _, _) = route_inline(script, &dir, &[], false, None).unwrap();
        assert!(matches!(rejected, Parsed::Rejected(_)));
    }

    #[test]
    fn inline_program_dispatches_main_and_subcommand_handlers() {
        let dir = std::env::temp_dir();
        let texts = Texts::new();
        let mut host = crate::mise_host::Resolver::default();

        let with_main = "#USAGE arg \"<who>\"\ndef main [usage] { $usage.args.who }";
        let (Parsed::Record(record), anchor, selected) =
            route_inline(with_main, &dir, &words(&["world"]), false, None).unwrap()
        else {
            panic!("expected Record");
        };
        let sel = selected.unwrap();
        let code = program(
            &Target::Inline {
                anchor: &anchor,
                source: with_main,
            },
            &texts,
            &mut host,
            &record,
            Some(&sel.command),
            sel.output.as_ref(),
            false,
            &bare(),
        )
        .unwrap();
        assert!(code.contains("main $usage"), "{code}");

        let with_sub = "#USAGE subcommand_required #true\n#USAGE cmd \"hi\" { arg \"<who>\" }\nexport def hi [usage] { $usage.args.who }";
        let (Parsed::Record(record), anchor, selected) =
            route_inline(with_sub, &dir, &words(&["hi", "ada"]), false, None).unwrap()
        else {
            panic!("expected Record");
        };
        let sel = selected.unwrap();
        let code = program(
            &Target::Inline {
                anchor: &anchor,
                source: with_sub,
            },
            &texts,
            &mut host,
            &record,
            Some(&sel.command),
            sel.output.as_ref(),
            false,
            &bare(),
        )
        .unwrap();
        assert!(code.contains("hi $usage"), "{code}");
    }

    #[test]
    fn blake3_cache_hits_and_prunes_to_bounded_retention() {
        let dir = std::env::temp_dir().join(format!("nusage-cache-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let first = written_cached(
            &dir,
            ".schema.json",
            r#"{"type":"string"}"#,
            3,
            MAX_CACHE_AGE,
            std::time::Duration::ZERO,
        )
        .unwrap();
        let stem = first
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix(".schema.json")
            .unwrap();
        assert_eq!(stem.len(), 64, "expected 64-hex-char BLAKE3 digest: {stem}");
        assert_eq!(
            stem,
            blake3::hash(br#"{"type":"string"}"#).to_hex().as_str()
        );

        // Cache hit returns the exact same path without error.
        let hit = written_cached(
            &dir,
            ".schema.json",
            r#"{"type":"string"}"#,
            3,
            MAX_CACHE_AGE,
            std::time::Duration::ZERO,
        )
        .unwrap();
        assert_eq!(hit, first);

        // Write 5 distinct entries with `max_entries = 3`: oldest entries are pruned cleanly.
        let mut last = hit;
        for i in 0..5 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let doc = format!(r#"{{"const":{i}}}"#);
            last = written_cached(
                &dir,
                ".schema.json",
                &doc,
                3,
                MAX_CACHE_AGE,
                std::time::Duration::ZERO,
            )
            .unwrap();
        }
        assert!(last.is_file());
        let remaining: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".schema.json"))
            .collect();
        assert!(
            remaining.len() <= 3,
            "expected bounded cache <= 3 entries, found {}",
            remaining.len()
        );

        // Touching on cache hit refreshes mtime so a hot older entry survives LRU eviction, and
        // active entries within `min_prune_age` are never pruned even when exceeding `max_entries`.
        let active_dir =
            std::env::temp_dir().join(format!("nusage-cache-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&active_dir);
        std::fs::create_dir_all(&active_dir).unwrap();

        let hot = written_cached(
            &active_dir,
            ".schema.json",
            r#"{"const":"hot"}"#,
            2,
            MAX_CACHE_AGE,
            std::time::Duration::ZERO,
        )
        .unwrap();
        let cold = written_cached(
            &active_dir,
            ".schema.json",
            r#"{"const":"cold"}"#,
            2,
            MAX_CACHE_AGE,
            std::time::Duration::ZERO,
        )
        .unwrap();
        // Age both back well past the active grace window, with `hot` older than `cold`.
        let old_hot = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let old_cold = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&hot)
            .unwrap()
            .set_modified(old_hot)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cold)
            .unwrap()
            .set_modified(old_cold)
            .unwrap();
        // Hitting `hot` refreshes its mtime to now, so inserting a 3rd entry evicts `cold`, not `hot`.
        let _ = written_cached(
            &active_dir,
            ".schema.json",
            r#"{"const":"hot"}"#,
            2,
            MAX_CACHE_AGE,
            ACTIVE_CACHE_GRACE,
        )
        .unwrap();
        let third = written_cached(
            &active_dir,
            ".schema.json",
            r#"{"const":"third"}"#,
            2,
            MAX_CACHE_AGE,
            ACTIVE_CACHE_GRACE,
        )
        .unwrap();
        assert!(
            hot.is_file(),
            "cache hit should protect hot entry from eviction"
        );
        assert!(third.is_file());
        assert!(!cold.exists(), "cold older entry should be evicted");

        // Writing a 4th entry while `hot` and `third` are within `ACTIVE_CACHE_GRACE` keeps all active files.
        let fourth = written_cached(
            &active_dir,
            ".schema.json",
            r#"{"const":"fourth"}"#,
            2,
            MAX_CACHE_AGE,
            ACTIVE_CACHE_GRACE,
        )
        .unwrap();
        assert!(hot.is_file() && third.is_file() && fourth.is_file());

        std::fs::remove_dir_all(&active_dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
