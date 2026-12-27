//! Select a reader from the active task's Usage declaration.
//! Mise handles freshness, dependency expansion and stderr.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use crate::SpecContext;
use crate::task::{self, Failed, Lookup, TaskUsage};
use nusage_model::{Command, CommandPath, CommandTree, Decoder, Structured, identifier};
use nusage_nu::plan::{MiseTaskContext, MiseTaskDep};
use nusage_spec::Diagnostic;
use serde::Serialize;
use serde_json::{Value, json};
use usage::parse::{ParseOutput, ParseValue};

/// Structured output-negotiation plan emitted by `nus mise-output` (`mise-output.schema.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct MiseOutputPlan {
    pub argv: Vec<String>,
    pub format: Option<String>,
    pub objects: bool,
    pub pipeline: Option<String>,
    pub schema: Option<String>,
    pub error_tags: Vec<String>,
    /// The task that prints the output, by the name Mise's run report has for it.
    pub task: String,
    /// Whether Mise prints the task's last output again when it skips the task.
    pub cached: bool,
    /// Where the caller has Mise write its run report.
    pub report: Option<PathBuf>,
}

pub(crate) fn module(nus: &Path) -> String {
    format!(
        "const __nus_reader = {}\n{}\n{}",
        json!(nus.to_string_lossy()),
        crate::binary::OUTPUT_HELPERS,
        include_str!("mise-run.nu")
    )
}

/// The output that a task declares, and the tags of its errors.
type Declared = (Option<Structured>, Vec<String>);

/// Extracted task contract and live parse output for one resolved Mise task.
struct ResolvedTask {
    spec: usage::Spec,
    prefix: CommandPath,
    call: Option<TaskUsage>,
    parsed: ParseOutput,
    command: Option<Command>,
    effective_outputs: Vec<usage::SpecOutput>,
    output: Option<Structured>,
    error_tags: Vec<String>,
}

fn usage_spec_is_empty(usage_spec: Option<&Value>) -> bool {
    let Some(spec) = usage_spec else {
        return true;
    };
    let empty_arr = |v: Option<&Value>| {
        v.is_none_or(|x| x.is_null() || x.as_array().is_some_and(Vec::is_empty))
    };
    let empty_obj = |v: Option<&Value>| {
        v.is_none_or(|x| x.is_null() || x.as_object().is_some_and(serde_json::Map::is_empty))
    };
    let Some(cmd) = spec.get("cmd") else {
        return empty_arr(spec.get("outputs"));
    };
    empty_arr(spec.get("outputs"))
        && empty_arr(cmd.get("args"))
        && empty_arr(cmd.get("flags"))
        && empty_arr(cmd.get("outputs"))
        && empty_arr(cmd.get("mounts"))
        && empty_obj(cmd.get("subcommands"))
}

fn live_parser<'a>(
    spec: &'a usage::Spec,
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> usage::parse::Parser<'a> {
    let parser = usage::parse::Parser::new(spec);
    match env {
        Some(vars) => parser.with_env(vars.clone().into_iter().collect()),
        None => parser,
    }
}

/// Whether the command has errors to return, also when they can't be read.
fn declares_errors(script: &nusage_spec::Assembled, path: &CommandPath) -> bool {
    script
        .errors(path)
        .map_or(true, |errors| !errors.is_empty())
}

/// The command of a call in the model of its task.
/// Usage alone can tell how to read the output, but only the model has the errors, so without it a call that declares errors can't be read.
fn selected_command(
    tree: Result<CommandTree, Diagnostic>,
    selected: &CommandPath,
    has_errors: bool,
) -> Result<Option<Command>, String> {
    match tree {
        Ok(tree) => Ok(tree.commands.into_iter().find(|c| c.path == *selected)),
        Err(why) if has_errors => Err(why.to_string()),
        Err(_) => Ok(None),
    }
}

fn error_tags(command: Option<&Command>) -> Vec<String> {
    command
        .map(|cmd| cmd.errors.iter().map(|err| err.tag.clone()).collect())
        .unwrap_or_default()
}

fn merge_error_tags(mut own: Vec<String>, dep: Vec<String>) -> Vec<String> {
    for tag in dep {
        if !own.contains(&tag) {
            own.push(tag);
        }
    }
    own
}

impl ResolvedTask {
    fn resolve(
        task: &MiseTaskContext,
        raw_usage: Option<&str>,
        args: &[String],
        root: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Option<Self>, String> {
        let mut facts = SpecContext::default();
        if let Some(vars) = env {
            facts.usage_env = Some(vars.clone());
        }
        let file = task::backing(task, root);
        let script_backing = if let Some(path) = file {
            let source = std::fs::read_to_string(&path).ok();
            match source {
                Some(src)
                    if crate::calls::names_nusage(&src)
                        || crate::calls::has_script_parent(&path) =>
                {
                    task::supply_template(&mut facts, task, &path, &src);
                    match crate::task_surface::backing_declarations(&path, &facts) {
                        Ok(backing) => backing,
                        // Another program still runs a script of a tree that nus can't read and refuses.
                        Err(_) if crate::calls::names_other_program(&src) => None,
                        Err(why) => return Err(why.to_string()),
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        // File-backed task whose Usage header was not mirrored into `usage_spec` (or whose
        // `#USAGE` used `nusage-decode` / `nusage-args`, causing raw `mise` to emit an empty spec).
        if usage_spec_is_empty(task.usage_spec.as_ref())
            && let Some((script_assembled, prefix)) = script_backing
        {
            let mut argv = vec![script_assembled.spec.bin.clone()];
            argv.extend(prefix.words().iter().cloned());
            argv.extend(args.iter().cloned());
            let Ok(parsed) = live_parser(&script_assembled.spec, env).parse(&argv) else {
                return Ok(None);
            };
            let selected = crate::route::command_path(&parsed);
            let command = selected_command(
                nusage_model::model_with_context(&script_assembled, Some(&facts)),
                &selected,
                declares_errors(&script_assembled, &selected),
            )?;
            let effective_outputs = command
                .as_ref()
                .map(|c| c.usage.outputs.clone())
                .unwrap_or_else(|| usage::effective_outputs(&script_assembled.spec, &parsed.cmds));
            let output = match &command {
                Some(cmd) => cmd.automatic_output(&parsed)?,
                None => nusage_model::invocation_output(&script_assembled.spec, &parsed)?,
            };
            let error_tags = error_tags(command.as_ref());
            return Ok(Some(Self {
                spec: script_assembled.spec,
                prefix,
                call: None,
                parsed,
                command,
                effective_outputs,
                output,
                error_tags,
            }));
        }

        if task.usage_spec.is_none() {
            return Ok(None);
        }
        let mut call = TaskUsage::new(task, args).map_err(|why| why.message)?;
        if let Some(backing) = &script_backing {
            crate::task_surface::normalize_sibling_choices(&mut call.spec, backing);
        }
        let Ok(parsed) = live_parser(&call.spec, env).parse(&call.argv) else {
            return Ok(None);
        };
        let inline_backing = if script_backing.is_none() {
            raw_usage
                .filter(|u| !u.contains("{{") && !u.contains("{%") && !u.contains("include"))
                .and_then(|u| nusage_spec::assemble_text(&task.name, u).ok())
                .map(|assembled| (assembled, CommandPath::root()))
        } else {
            None
        };
        let backing = script_backing.or(inline_backing);
        let selected = crate::route::command_path(&parsed);
        let typed = backing.as_ref().is_some_and(|(script, prefix)| {
            declares_errors(
                script,
                &CommandPath([prefix.words(), selected.words()].concat()),
            )
        });
        let command = selected_command(call.model(&facts, backing), &selected, typed)?;
        let effective_outputs = usage::effective_outputs(&call.spec, &parsed.cmds);
        let output = match &command {
            Some(cmd) => cmd.automatic_output(&parsed)?,
            None => nusage_model::invocation_output(&call.spec, &parsed)?,
        };
        let error_tags = error_tags(command.as_ref());
        Ok(Some(Self {
            spec: call.spec.clone(),
            prefix: CommandPath::root(),
            call: Some(call),
            parsed,
            command,
            effective_outputs,
            output,
            error_tags,
        }))
    }

    /// Resolve a task whose dependency arguments contain unexpanded non-usage Tera.
    /// Safe only when the target declares a single unconditional default output and no subcommands.
    fn unconditional_default(
        task: &MiseTaskContext,
        raw_usage: Option<&str>,
        root: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Option<Declared>, String> {
        let Some(resolved) = Self::resolve(task, raw_usage, &[], root, env)? else {
            return Ok(None);
        };
        let has_subcommands = !resolved.spec.cmd.subcommands.is_empty();
        let has_select = resolved
            .command
            .as_ref()
            .and_then(|c| c.usage.select.as_ref())
            .is_some()
            || usage::effective_select(&resolved.spec, &resolved.parsed.cmds).is_some();
        let single_default = resolved.effective_outputs.len() == 1
            && resolved.effective_outputs[0].default
            && resolved.effective_outputs[0].select.is_none();
        if has_subcommands || has_select {
            return Ok(None);
        }
        if single_default {
            let output = resolved.output.filter(|o| o.args.is_empty());
            if output.is_some() || !resolved.error_tags.is_empty() {
                return Ok(Some((output, resolved.error_tags)));
            }
            return Ok(Some((None, Vec::new())));
        }
        if resolved.effective_outputs.is_empty() && !resolved.error_tags.is_empty() {
            return Ok(Some((None, resolved.error_tags)));
        }
        Ok(None)
    }
}

/// What `mise run` prints for a task: the output and errors of the task itself, or of the one a facade ends at.
struct Contract {
    output: Option<Structured>,
    error_tags: Vec<String>,
    task: String,
    cached: bool,
}

/// What `nus mise-output` says about a call (`mise-output.schema.json`).
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum Answer {
    /// How to run the task and read its result, or null for a call that returns text.
    Known(Option<MiseOutputPlan>),
    /// The call returns text because nobody could find out what the task declares.
    Unread {
        /// A line for stderr that says so and why.
        warning: String,
    },
}

/// Find out how to run a call and read its result, asking `mise` in `cwd`.
/// Callers in a plugin have variables of their own in `env`.
pub(crate) fn answer(
    words: Vec<String>,
    cwd: &Path,
    env: Option<&std::collections::BTreeMap<String, String>>,
    lookup: Lookup,
) -> Answer {
    match select_in(words, cwd, env, lookup) {
        Ok(plan) => Answer::Known(plan),
        Err(warning) => Answer::Unread { warning },
    }
}

/// Negotiate output for a single task, or say in one line why its declared result can't be read.
/// Pass through runner modes with different output or discovery rules and leave syntax diagnostics to Mise.
fn select_in(
    words: Vec<String>,
    cwd: &Path,
    env: Option<&std::collections::BTreeMap<String, String>>,
    lookup: Lookup,
) -> Result<Option<MiseOutputPlan>, String> {
    if words.iter().any(|w| w == ":::") {
        return Ok(None);
    }
    let mut context: Vec<String> = Vec::new();
    let mut cd_dir: Option<PathBuf> = None;
    let mut quiet = false;
    let mut skip_deps = false;
    let var = |name: &str| match env {
        Some(vars) => vars.get(name).cloned(),
        None => std::env::var(name).ok(),
    };
    let mut report = var("MISE_TASK_REPORT_FILE").filter(|path| !path.is_empty());
    let mut cache_mode = var("MISE_TASK_CACHE");
    // Mise reads `-E` only up to the first word that is neither a flag nor a profile, which can also be the value of another flag.
    let is_profile = |flag: &str| matches!(flag, "-E" | "--env" | "-P" | "--profile");
    let profiles_end = (0..words.len())
        .find(|&at| !words[at].starts_with('-') && !(at > 0 && is_profile(&words[at - 1])))
        .unwrap_or(words.len());
    let mut iter = words.iter().enumerate();
    let index = loop {
        let Some((index, word)) = iter.next() else {
            return Ok(None);
        };
        match word.as_str() {
            // What follows are arguments of the default task, not the name of one.
            "--" => return Ok(None),
            "-q" | "--quiet" => quiet = true,
            "-n" | "--dry-run" | "-S" | "--silent" => return Ok(None),
            "-C" | "--cd" => {
                let Some((_, value)) = iter.next() else {
                    return Ok(None);
                };
                cd_dir = Some(PathBuf::from(value));
                context.push("-C".into());
                context.push(value.clone());
            }
            flag if is_profile(flag) => {
                let Some((_, value)) = iter.next() else {
                    return Ok(None);
                };
                if index < profiles_end {
                    context.push("-E".into());
                    context.push(value.clone());
                }
            }
            w if w.starts_with("--cd=") || w.starts_with("-C=") => {
                let value = w.split_once('=').unwrap().1;
                cd_dir = Some(PathBuf::from(value));
                context.push("-C".into());
                context.push(value.to_string());
            }
            w if w.starts_with("--env=")
                || w.starts_with("-E=")
                || w.starts_with("--profile=")
                || w.starts_with("-P=") =>
            {
                if index < profiles_end {
                    let value = w.split_once('=').unwrap().1;
                    context.push("-E".into());
                    context.push(value.to_string());
                }
            }
            "-o" | "--output" => {
                let Some((_, value)) = iter.next() else {
                    return Ok(None);
                };
                match value.as_str() {
                    "interleave" => {}
                    "quiet" => quiet = true,
                    _ => return Ok(None),
                }
            }
            w if w.starts_with("--output=") || w.starts_with("-o=") => {
                let value = w.split_once('=').unwrap().1;
                match value {
                    "interleave" => {}
                    "quiet" => quiet = true,
                    _ => return Ok(None),
                }
            }
            "--skip-deps" => skip_deps = true,
            // This one is about `[deps]` providers, not the dependencies of a task.
            "--no-deps"
            | "-f"
            | "--force"
            | "-r"
            | "--raw"
            | "-c"
            | "--continue-on-error"
            | "--skip-tools"
            | "--no-cache"
            | "--timings"
            | "--no-timings"
            | "--fresh-env"
            | "--locked"
            | "-y"
            | "--yes" => (),
            "--task-cache" | "--report-file" => {
                let Some((_, value)) = iter.next() else {
                    return Ok(None);
                };
                let kept = if word == "--report-file" {
                    &mut report
                } else {
                    &mut cache_mode
                };
                *kept = Some(value.clone());
            }
            w if w.starts_with("--report-file=") => {
                report = w.split_once('=').map(|(_, path)| path.to_string());
            }
            w if w.starts_with("--task-cache=") => {
                cache_mode = w.split_once('=').map(|(_, mode)| mode.to_string());
            }
            "-j" | "--jobs" | "-t" | "--tool" | "-s" | "--shell" | "--timeout" | "--retry"
            | "--lock-timeout" => {
                if iter.next().is_none() {
                    return Ok(None);
                }
            }
            w if w.starts_with("-j=")
                || w.starts_with("--jobs=")
                || w.starts_with("-t=")
                || w.starts_with("--tool=")
                || w.starts_with("-s=")
                || w.starts_with("--shell=")
                || w.starts_with("--timeout=")
                || w.starts_with("--retry=")
                || w.starts_with("--lock-timeout=") => {}
            w if w.starts_with('-') => return Ok(None),
            _ => break index,
        }
    };

    let context_refs: Vec<&str> = context.iter().map(String::as_str).collect();
    let root_buf = match &cd_dir {
        Some(cd) if cd.is_absolute() => cd.clone(),
        Some(cd) => cwd.join(cd),
        None => cwd.to_path_buf(),
    };
    let root = root_buf.as_path();
    let word = words[index].clone();
    let word = word.as_str();
    // Mise runs all tasks that a pattern matches, or the script at a path, so there is no single task to ask for.
    if task::task_name(Path::new(word)).is_err() || task::is_script_path(word, root) {
        return Ok(None);
    }
    // Mise doesn't trust a project for the help of its task.
    let asks_help = words[index + 1..]
        .iter()
        .take_while(|word| *word != "--")
        .any(|word| word == "-h" || word == "--help");
    let lookup = if asks_help { Lookup::Inspect } else { lookup };
    let caller = Caller {
        task: word,
        cwd,
        context: &context_refs,
        env,
        lookup,
    };
    let unread = |why: String| caller.unread(None, &why);
    let found = caller.ask(word).map_err(|why| unread(why.in_one_line()))?;
    let task = &found.task;
    let Some(resolved) =
        ResolvedTask::resolve(task, found.usage.as_deref(), &words[index + 1..], root, env)
            .map_err(unread)?
    else {
        return Ok(None);
    };

    let own = |output| Contract {
        output,
        error_tags: resolved.error_tags.clone(),
        task: task.name.clone(),
        cached: found.cached,
    };
    let contract = match resolved.output.clone() {
        Some(output) => own(Some(output)),
        None if !skip_deps && resolved.effective_outputs.is_empty() => {
            let end = match resolve_depends_facade(task, &resolved.parsed, &caller, root) {
                Ok(None) => None,
                // Only a dependency that Mise runs prints a result.
                _ if task::skips_dependencies(cwd, &context_refs, env) => None,
                end => end?,
            };
            if let Some(end) = end {
                Contract {
                    error_tags: merge_error_tags(resolved.error_tags.clone(), end.error_tags),
                    ..end
                }
            } else if !resolved.error_tags.is_empty() {
                own(None)
            } else {
                return Ok(None);
            }
        }
        None if !resolved.error_tags.is_empty() => own(None),
        None => return Ok(None),
    };
    let replays = !matches!(cache_mode.as_deref(), Some("off" | "write-only"));

    let (format, objects, pipeline, schema, selector_args, output_name) = match contract.output {
        Some(out) => {
            let pipeline = output_pipeline(&out).map_err(unread)?;
            let (format, objects) = match out.decoder {
                Decoder::From { format, objects } => (Some(format), objects),
                Decoder::Pipeline(_) => (None, false),
            };
            (
                format,
                objects,
                pipeline,
                out.schema,
                out.args,
                Some(out.name),
            )
        }
        None => (None, false, None, None, Vec::new(), None),
    };

    let mut argv = words;
    // A selector belongs after the selected subcommand and before any literal tail.
    let at = argv
        .iter()
        .enumerate()
        .skip(index + 1)
        .find(|(_, s)| *s == "--")
        .map_or(argv.len(), |(i, _)| i);
    if !selector_args.is_empty() {
        let Some(first) = selector_args.first() else {
            return Ok(None);
        };
        let flag = first.split('=').next().unwrap();
        if !resolved.parsed.available_flags.contains_key(flag) {
            return Ok(None);
        }
        let mut selector_keys = BTreeSet::new();
        for word in &selector_args {
            if word.starts_with('-')
                && let Some(spec_flag) = resolved
                    .parsed
                    .available_flags
                    .get(word.split('=').next().unwrap())
            {
                selector_keys.insert(identifier(&spec_flag.name).key);
            }
        }
        argv.splice(at..at, selector_args.iter().cloned());
        // A selector may conflict with, override or be swallowed by other
        // arguments. Ask Usage about the proposed call before changing it.
        let mut proposed = if let Some(call) = &resolved.call {
            vec![call.argv[0].clone()]
        } else {
            let mut words = vec![resolved.spec.bin.clone()];
            words.extend(resolved.prefix.words().iter().cloned());
            words
        };
        proposed.extend_from_slice(&argv[index + 1..]);
        let next = if let Some(call) = &resolved.call {
            let Ok(next) = live_parser(&call.spec, env).parse(&proposed) else {
                return Ok(None);
            };
            next
        } else {
            let Ok(next) = live_parser(&resolved.spec, env).parse(&proposed) else {
                return Ok(None);
            };
            next
        };
        let comparable = |out: &ParseOutput| -> Option<Value> {
            let mut fields = if let Some(call) = &resolved.call {
                Value::Object(call.bound(out, &Default::default()).ok()?)
            } else if let Some(cmd) = &resolved.command {
                let record = crate::interpret::usage_record(cmd, out).ok()?;
                nusage_plugin::value::to_json(&record).ok()?
            } else {
                return None;
            };
            if let Some(Value::Object(flags)) = fields.get_mut("flags") {
                for key in &selector_keys {
                    flags.remove(key);
                }
            }
            Some(fields)
        };
        let Some(original) = comparable(&resolved.parsed) else {
            return Ok(None);
        };
        let next_output = match &resolved.command {
            Some(cmd) => cmd.automatic_output(&next),
            None => nusage_model::invocation_output(&resolved.spec, &next),
        }
        .map_err(unread)?;
        let same_cmd = resolved
            .parsed
            .cmds
            .iter()
            .map(|c| c.name.as_str())
            .eq(next.cmds.iter().map(|c| c.name.as_str()));
        // Usage lists even absent flags as overridden. Losing an actual
        // occurrence matters, including a supplied false equal to omission.
        if !same_cmd
            || resolved
                .parsed
                .flags
                .keys()
                .any(|flag| !next.flags.contains_key(flag))
            || comparable(&next) != Some(original)
            || !next_output.is_some_and(|r| Some(r.name) == output_name && r.args.is_empty())
        {
            return Ok(None);
        }
    }
    if !quiet {
        argv.insert(0, "--quiet".into());
    }
    Ok(Some(MiseOutputPlan {
        argv,
        format,
        objects,
        pipeline,
        schema,
        error_tags: contract.error_tags,
        task: contract.task,
        cached: contract.cached && replays,
        report: report.map(|path| root.join(path)),
    }))
}

/// Extract scalar `usage.<key>` bindings from a [`ParseOutput`] for Tera facade expansion.
fn extract_usage_scalars(parsed: &ParseOutput) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for (flag, value) in &parsed.flags {
        if let Some(scalar) = parse_value_scalar(value) {
            map.insert(flag.name.clone(), scalar.clone());
            map.insert(identifier(&flag.name).key, scalar);
        }
    }
    for (arg, value) in &parsed.args {
        if let Some(scalar) = parse_value_scalar(value) {
            map.insert(arg.name.clone(), scalar.clone());
            map.insert(identifier(&arg.name).key, scalar);
        }
    }
    map
}

/// Expand simple `{{ usage.<key> }}` Tera expressions using bound scalar values.
/// Returns `(expanded, has_remaining_tera)`.
fn expand_usage_tera(
    template: &str,
    scalars: &std::collections::BTreeMap<String, String>,
) -> (String, bool) {
    if !template.contains("{{") && !template.contains("{%") {
        return (template.to_string(), false);
    }
    if template.contains("{%") {
        return (template.to_string(), true);
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    let mut remaining = false;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            remaining = true;
            return (out, remaining);
        };
        let expr = after[..end].trim();
        let resolved = expr
            .strip_prefix("usage.")
            .filter(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
            .and_then(|name| {
                scalars
                    .get(name)
                    .or_else(|| scalars.get(&identifier(name).key))
            });
        if let Some(value) = resolved {
            out.push_str(value);
        } else {
            out.push_str(&rest[start..start + 2 + end + 2]);
            remaining = true;
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    (out, remaining)
}

fn parse_value_scalar(value: &ParseValue) -> Option<String> {
    match value {
        ParseValue::String(s) => Some(s.clone()),
        ParseValue::Bool(b) => Some(b.to_string()),
        ParseValue::MultiBool(items) => Some(items.len().to_string()),
        ParseValue::MultiString(_) => None,
    }
}

/// How to ask Mise what a call would run: where, with which options and variables, and whether it may trust the project.
#[derive(Clone, Copy)]
struct Caller<'a> {
    /// The task as the call names it.
    task: &'a str,
    cwd: &'a Path,
    /// `-C` and `-E` as the call has them.
    context: &'a [&'a str],
    env: Option<&'a std::collections::BTreeMap<String, String>>,
    lookup: Lookup,
}

impl Caller<'_> {
    /// The line for a call whose declared result, or the one of the `dependency` it comes from, can't be read.
    fn unread(&self, dependency: Option<&str>, why: &str) -> String {
        let of = dependency.map_or(String::new(), |name| {
            format!(", which is that of its dependency `{name}`")
        });
        format!(
            "nus: cannot read the declared result of `{}`{of}, so this call returns text: {why}",
            self.task
        )
    }

    fn ask(&self, name: &str) -> Result<task::Resolved, Failed> {
        task::query_in(name, self.cwd, self.context, self.env, self.lookup)
    }

    /// Ask from another directory, in the same config environments.
    fn ask_in(&self, dir: &Path, name: &str) -> Result<task::Resolved, Failed> {
        let context: Vec<&str> = self
            .context
            .chunks(2)
            .filter(|option| option[0] != "-C")
            .flatten()
            .copied()
            .collect();
        task::query_in(name, dir, &context, self.env, self.lookup)
    }

    /// The task that `parent` means by `name`.
    fn dependency(&self, name: &str, parent: &MiseTaskContext) -> Result<task::Resolved, Failed> {
        let found = self.ask(&task::dependency_name(name, &parent.name));
        let in_project = task::names_project(&parent.name);
        let bare = !name.starts_with([':', '.', '/']) && !task::names_project(name);
        let elsewhere = match &found {
            Ok(found) => task::names_project(&found.task.name) != in_project,
            Err(Failed::Refused(_)) => true,
            Err(Failed::Unanswered(_)) => false,
        };
        let Some(project) = task::project(parent).filter(|_| bare && elsewhere) else {
            return found;
        };
        // A name without a project is also that of a global task.
        // Mise finds that one from the parent's project, while the project of the caller can have another task of the name.
        match self.ask_in(project, name) {
            Ok(global) if !task::names_project(&global.task.name) => Ok(global),
            Err(why @ Failed::Unanswered(_)) => Err(why),
            _ => found,
        }
    }
}

fn has_template(text: &str) -> bool {
    text.contains("{{") || text.contains("{%")
}

/// The task and arguments of a dependency after its templates are filled in from the arguments of its parent.
struct DependencyCall {
    name: String,
    args: Vec<String>,
    /// Whether a template is left that only Mise can fill in, so `args` isn't what the task gets.
    unfilled: bool,
}

impl DependencyCall {
    /// Nothing when the name isn't certain.
    fn new(
        dependency: &MiseTaskDep,
        scalars: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Option<Self> {
        let (task, raw_args) = dependency.split()?;
        let fill = |text: &str| match scalars {
            Some(scalars) => expand_usage_tera(text, scalars),
            None => (text.to_owned(), has_template(text)),
        };
        let (mut name, name_unfilled) = fill(task);
        let mut args = Vec::with_capacity(raw_args.len());
        let mut unfilled = name_unfilled;
        for arg in raw_args {
            let (filled, left) = fill(arg);
            unfilled |= left;
            // Mise leaves out an argument that its template makes empty.
            if !filled.is_empty() || !has_template(arg) {
                args.push(filled);
            }
        }
        // In `depends = ["arg {{ usage.val }}"]` the text is one string until Mise has filled it in, and is split only then.
        // Mise's JSON already has any other string in parts.
        if has_template(task) && args.is_empty() {
            let known = if name_unfilled {
                &name[..name.find("{{").into_iter().chain(name.find("{%")).min()?]
            } else {
                name.as_str()
            };
            let mut words = shell_words::split(known)
                .unwrap_or_else(|_| known.split_whitespace().map(str::to_owned).collect());
            if name_unfilled && !known.ends_with(char::is_whitespace) {
                // The template goes on in this word.
                words.pop();
            }
            // `NAME=value` in front of the task is a variable for it.
            if words.len() > 1 || name_unfilled {
                let variables = words
                    .iter()
                    .take_while(|word| {
                        word.split_once('=').is_some_and(|(name, _)| {
                            !name.is_empty()
                                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        })
                    })
                    .count();
                words.drain(..variables);
            }
            let mut words = words.into_iter();
            name = words.next()?;
            args = words.collect();
        } else if name_unfilled {
            return None;
        }
        Some(Self {
            name,
            args,
            unfilled,
        })
    }
}

/// Follow a pure single-dependency `depends` facade across multi-step chains and simple `{{ usage.<key> }}` Tera templates.
/// Resolves to the target task's name, already-active structured output (`args.is_empty()`) and typed errors.
fn resolve_depends_facade(
    initial: &MiseTaskContext,
    initial_parse: &ParseOutput,
    caller: &Caller,
    root: &Path,
) -> Result<Option<Contract>, String> {
    let mut visited = BTreeSet::from([initial.name.clone()]);
    let mut current = initial.clone();
    let mut current_scalars = Some(extract_usage_scalars(initial_parse));
    for _ in 0..16 {
        if !current.run.is_empty()
            || current.file.is_some()
            || !current.depends_post.is_empty()
            || !current.wait_for.is_empty()
            || current.depends.len() != 1
        {
            return Ok(None);
        }
        let Some(call) = DependencyCall::new(&current.depends[0], current_scalars.as_ref()) else {
            return Ok(None);
        };
        if task::task_name(Path::new(&call.name)).is_err() {
            return Ok(None);
        }
        let task::Resolved {
            task: dep_task,
            usage: dep_raw_usage,
            cached,
        } = match caller.dependency(&call.name, &current) {
            Ok(found) => found,
            // Mise runs the facade without an optional task that doesn't exist.
            Err(Failed::Refused(_)) if current.depends[0].is_optional() => return Ok(None),
            Err(why) => return Err(caller.unread(Some(&call.name), &why.in_one_line())),
        };
        let contract = |output, error_tags| Contract {
            output,
            error_tags,
            task: dep_task.name.clone(),
            cached,
        };
        if !visited.insert(dep_task.name.clone()) {
            return Ok(None);
        }

        if call.unfilled {
            if let Some((output, error_tags)) = ResolvedTask::unconditional_default(
                &dep_task,
                dep_raw_usage.as_deref(),
                root,
                caller.env,
            )
            .map_err(|why| caller.unread(Some(&call.name), &why))?
            {
                return Ok(Some(contract(output, error_tags)));
            }
            // If `dep_task` itself declares no outputs and is another facade, keep walking without
            // bound args for the next hop.
            current = dep_task;
            current_scalars = None;
            continue;
        }

        if let Some(dep_resolved) = ResolvedTask::resolve(
            &dep_task,
            dep_raw_usage.as_deref(),
            &call.args,
            root,
            caller.env,
        )
        .map_err(|why| caller.unread(Some(&call.name), &why))?
        {
            if !dep_resolved.effective_outputs.is_empty() {
                let output = dep_resolved.output.filter(|o| o.args.is_empty());
                if output.is_some() || !dep_resolved.error_tags.is_empty() {
                    return Ok(Some(contract(output, dep_resolved.error_tags)));
                }
                // Explicit opaque/text output stops inheritance cleanly.
                return Ok(None);
            }
            if !dep_resolved.error_tags.is_empty()
                && (!dep_task.run.is_empty()
                    || dep_task.file.is_some()
                    || dep_task.depends.len() != 1)
            {
                return Ok(Some(contract(None, dep_resolved.error_tags)));
            }
            current_scalars = Some(extract_usage_scalars(&dep_resolved.parsed));
        } else {
            current_scalars = None;
        }
        current = dep_task;
    }
    Ok(None)
}

/// Schema validation restores its own types and plain formats run in the caller's Nushell.
/// Only custom readers and annotated conversions need a separate pipeline.
fn output_pipeline(out: &Structured) -> Result<Option<String>, String> {
    let without_null = matches!(
        &out.decoder,
        Decoder::From { format, .. } if matches!(format.as_str(), "csv" | "tsv" | "toml")
    );
    // A reader gives bytes where its format has them, and `into binary` can't read the list of numbers that others print.
    // CSV, TSV and TOML have no null. Nushell prints it as text, which is no date or size, so a value that may be null stays as it is.
    let conversions: Vec<_> = out
        .conversions
        .iter()
        .filter(|c| c.ty != "binary" && !(without_null && !c.nullable.is_empty()))
        .cloned()
        .collect();
    if out.schema.is_some() || (out.fills.is_empty() && conversions.is_empty()) {
        return Ok(match &out.decoder {
            Decoder::Pipeline(pipe) => Some(pipe.clone()),
            Decoder::From { .. } => None,
        });
    }
    let mut stages =
        crate::binary::decode_pipeline(&out.decoder, out.framing, &out.fills, &conversions)
            .map_err(|why| why.to_string())?;
    // Keep the strict JSON reader of mise-run.nu when the annotation adds stages.
    if out.decoder.is_json()
        && let Some(nusage_nu::Expr::Call { args, .. }) = stages.first_mut()
    {
        args.push(nusage_nu::Expr::Str("--strict".into()));
    }
    let code = nusage_nu::print(&nusage_nu::Module {
        preamble: vec![nusage_nu::Stmt::Pipeline(stages)],
        items: vec![],
    });
    Ok(Some(code.trim_end().to_owned()))
}

fn decode_text_as_json(format: &str, text: &str) -> Result<Value, String> {
    match format {
        "json" => serde_json::from_str(text).map_err(|e| e.to_string()),
        "nuon" => {
            let nu_val = nuon::from_nuon(text, None).map_err(|e| e.to_string())?;
            nusage_plugin::value::to_json(&nu_val).map_err(|e| e.to_string())
        }
        "yaml" | "toml" | "csv" | "tsv" | "xml" => {
            let infer = if nusage_model::reader_infers(format) {
                " --infer"
            } else {
                ""
            };
            let script = format!("from {format}{infer} | to json --raw");
            let mut child = Process::new(crate::nu::real_nu())
                .args(["-n", "--stdin", "-c", &script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("failed to spawn nu for `{format}` decoding: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(text.as_bytes())
                    .map_err(|e| format!("failed to write `{format}` input: {e}"))?;
            }
            let out = child
                .wait_with_output()
                .map_err(|e| format!("failed to read `{format}` decoding output: {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if stderr.is_empty() {
                    format!("failed to decode `{format}` output")
                } else {
                    stderr
                });
            }
            serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
        }
        other => Err(format!("unsupported schema-backed output format `{other}`")),
    }
}

pub(crate) fn decode_value(input: Value) -> Result<nu_protocol::Value, String> {
    let schema = input["schema"].as_str().ok_or("missing output schema")?;
    let shape = nushell_schema::shape(schema).map_err(|e| e.to_string())?;
    let document = serde_json::from_str(schema).map_err(|e| e.to_string())?;
    let validator = nushell_schema::validate::Schema::new(&document).map_err(|e| e.to_string())?;
    let validate_and_decode = |value: Value| -> Result<nu_protocol::Value, String> {
        if let Some(first) = validator.findings(&value).first() {
            return Err(format!(
                "invalid task output at {}: {}",
                first.path, first.what
            ));
        }
        nusage_plugin::value::decode_document(value, &shape)
    };
    let lines = input["lines"] == true;
    if let Some(value) = input.get("value").cloned() {
        if lines {
            let Value::Array(items) = value else {
                return Err("expected array value for line-framed output".into());
            };
            let rows = items
                .into_iter()
                .map(validate_and_decode)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(nu_protocol::Value::list(rows, nu_protocol::Span::unknown()))
        } else {
            validate_and_decode(value)
        }
    } else {
        let format = input
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("json");
        let text = input["text"]
            .as_str()
            .ok_or("expected encoded output text")?;
        if lines && format == "json" {
            let rows = text
                .lines()
                .filter(|s| !s.trim().is_empty())
                .map(|line| {
                    let value = decode_text_as_json("json", line)?;
                    validate_and_decode(value)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(nu_protocol::Value::list(rows, nu_protocol::Span::unknown()))
        } else {
            let value = decode_text_as_json(format, text)?;
            if lines {
                let Value::Array(items) = value else {
                    return Err("expected array value for line-framed output".into());
                };
                let rows = items
                    .into_iter()
                    .map(validate_and_decode)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(nu_protocol::Value::list(rows, nu_protocol::Span::unknown()))
            } else {
                validate_and_decode(value)
            }
        }
    }
}

pub(crate) fn run(decode: bool, words: Vec<String>, lookup: Lookup) -> Result<(), String> {
    if !decode {
        let answer = answer(words, Path::new("."), None, lookup);
        println!(
            "{}",
            serde_json::to_string(&answer).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    let input = std::io::stdin().lock();
    let input: Value = serde_json::from_reader(input).map_err(|e| e.to_string())?;
    let result = decode_value(input)?;
    println!("{}", nusage_nu::nuon(&result));
    Ok(())
}
