//! Resolve public tasks through Mise or a supplied snapshot.
//! Project-relative files belong to the declaring config even when the task runs elsewhere.
use nusage_nu::plan::{MiseContext, MiseContextKind, MiseTaskContext, MiseTool};
use nusage_spec::Diagnostic;
use std::path::{Path, PathBuf};
use usage::parse::ParseOutput;
use usage::{
    Spec, SpecArg, SpecChoices, SpecClause, SpecCommand, SpecCommandEffect, SpecComplete,
    SpecDefaultIf, SpecDoubleDashChoices, SpecEnv, SpecExitCode, SpecFlag, SpecFlagAction,
    SpecGroup, SpecOutput, SpecRequiredIfEq, SpecRequiresIf, SpecUnknownEnv, UnknownFlags,
};

/// Mise can expand a pattern into several task roots even without `:::`.
pub(crate) fn task_name(target: &Path) -> Result<&str, Diagnostic> {
    let name = target
        .to_str()
        .ok_or_else(|| Diagnostic::new(target, "invalid task name"))?;
    if name.is_empty()
        || name.starts_with('-')
        || name == ":::"
        || name.contains(['*', '?', '[', '{'])
        || name.contains("...")
    {
        return Err(Diagnostic::new(
            target,
            "expected one literal Mise task name or alias",
        ));
    }
    Ok(name)
}

/// Whether `mise run` takes this word for the path of a script instead of a task's name.
/// It does for a word that starts like a path, if there is a file.
pub(crate) fn is_script_path(word: &str, dir: &Path) -> bool {
    // Mise reads `//` as `/` here, before it looks for a task of a monorepo.
    let word = match word.strip_prefix("//") {
        Some(rest) => format!("/{rest}"),
        None => word.to_owned(),
    };
    let mut chars = word.chars();
    let drive = chars
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
        && chars.as_str().starts_with(":\\");
    let below = word
        .strip_prefix('~')
        .unwrap_or_else(|| word.trim_start_matches('.'));
    (drive || below.starts_with(['/', '\\'])) && dir.join(&word).exists()
}

/// Whether a name says which project the task is in, as `//web:build` and `npm:web#build` do.
pub(crate) fn names_project(name: &str) -> bool {
    name.starts_with("//") || workspace_project(name).is_some()
}

/// The project of a workspace task, `npm:web` in `npm:web#build`.
fn workspace_project(name: &str) -> Option<&str> {
    let (project, task) = name.split_once('#')?;
    (!project.starts_with(['/', ':']) && project.contains(':') && !task.is_empty())
        .then_some(project)
}

/// The full name of a dependency, which Mise reads from the task that declares it.
/// In `//web:all`, `build`, `:build` and `./:build` are all `//web:build`.
/// `mise tasks info` reads them from the current directory instead, which can be in another project.
pub(crate) fn dependency_name(name: &str, parent: &str) -> String {
    let below = name.strip_prefix("./");
    let sibling = name.starts_with(':') && !name.starts_with("::");
    let bare = below.is_none() && !name.starts_with(':') && !names_project(name);
    if let Some(project) = workspace_project(parent) {
        if sibling || bare {
            return format!("{project}#{}", name.strip_prefix(':').unwrap_or(name));
        }
    } else if let Some((project, _)) = parent
        .strip_prefix("//")
        .and_then(|parent| parent.split_once(':'))
    {
        if let Some(below) = below {
            let slash = if project.is_empty() || below.starts_with(':') {
                ""
            } else {
                "/"
            };
            return format!("//{project}{slash}{below}");
        }
        if sibling {
            return format!("//{project}{name}");
        }
        if bare {
            return format!("//{project}:{name}");
        }
    } else if sibling && let Some((group, _)) = parent.rsplit_once(':') {
        return format!("{group}{name}");
    }
    name.to_owned()
}

/// Preserve the task's checked argv through the separate `mise run` parser.
pub(crate) fn for_observed_run(
    mut args: Vec<String>,
    command: &nusage_model::Command,
    file: bool,
) -> Result<Vec<String>, String> {
    let Some(at) = args.iter().position(|word| word == "--") else {
        return Ok(args);
    };
    let tail = &args[at + 1..];
    if tail
        .iter()
        .any(|word| matches!(word.as_str(), "-h" | "--help"))
    {
        return Err("Mise bypasses task Usage for a help flag after `--`".into());
    }
    // Mise consumes the first --. Task::args_for_usage_parser restores it
    // only for required/preserved boundaries with nonempty trailing args.
    // A file must receive the checked argv too. When only the script contract
    // is available, we cannot assume that Mise will restore its boundary.
    let restores = command.positionals.iter().any(|p| {
        !p.clause
            && matches!(
                p.double_dash,
                SpecDoubleDashChoices::Required | SpecDoubleDashChoices::Preserve
            )
    });
    if !restores {
        args.insert(at, "--".into());
    } else if file || tail.is_empty() {
        return Err(
            "Mise cannot preserve this `--` in both task arguments and Usage binding".into(),
        );
    }
    Ok(args)
}

/// Mise starts another task at a standalone separator even in a variadic argument.
pub(crate) fn single_task(args: &[String]) -> Result<(), &'static str> {
    if args.iter().any(|arg| arg == ":::") {
        return Err("expected one Mise task, `:::` starts another task");
    }
    Ok(())
}

pub(crate) fn resolve_in_env(
    target: &Path,
    supplied: Option<&MiseContext>,
    dir: &Path,
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<MiseTaskContext, Diagnostic> {
    let name = task_name(target)?;
    if let Some(context) = supplied {
        let task = context.task.as_ref().ok_or_else(|| {
            let kind = context.kind.map(MiseContextKind::as_str).unwrap_or("explicit");
            Diagnostic::new(target, format!("context task missing: requested task `{name}`, but supplied `{kind}` context contains no task definition (supply a native `mise tasks info --json` object or an explicit context with `task`)"))
        })?;
        if task.name != name && !task.aliases.iter().any(|a| a == name) {
            return Err(Diagnostic::new(
                target,
                format!(
                    "context task mismatch: requested task `{name}`, but supplied Mise context describes `{}`",
                    task.name
                ),
            ));
        }
        return Ok(task.clone());
    }
    query_in(name, dir, &[], env, Lookup::Inspect)
        .map(|found| found.task)
        .map_err(|why| {
            Diagnostic::new(
                target,
                match why {
                    Failed::Refused(said) => {
                        format!("not an existing script file or active mise task ({said})")
                    }
                    Failed::Unanswered(why) => why,
                },
            )
        })
}

/// A task as Mise resolves it, with what `mise run` needs to know beyond its context.
pub(crate) struct Resolved {
    pub task: MiseTaskContext,
    /// Its `usage` as written, before Mise parses it.
    pub usage: Option<String>,
    /// Whether it has an artifact cache, from which Mise prints its output again.
    pub cached: bool,
}

/// What follows a lookup, which decides whether it may trust a project that Mise doesn't trust yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// Nothing runs, so the project stays untrusted and the lookup fails.
    Inspect,
    /// `mise run` of the task, which trusts the project by itself, so the lookup does too.
    Run,
}

impl Lookup {
    pub(crate) fn trusting(trust: bool) -> Self {
        if trust { Self::Run } else { Self::Inspect }
    }

    /// `--yes` answers Mise's question about trust the way `mise run` does.
    /// Neither trusts a project in paranoid mode or one that is ignored.
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::Inspect => &[],
            Self::Run => &["--yes"],
        }
    }
}

/// Why a lookup gave no task.
#[derive(Debug)]
pub(crate) enum Failed {
    /// What Mise printed, for example that it doesn't know the task or doesn't trust the project.
    Refused(String),
    /// Mise didn't start, or nusage can't read its answer.
    Unanswered(String),
}

impl Failed {
    /// The reason in one line, without what Mise adds to every error: its version and how to see more.
    pub(crate) fn in_one_line(&self) -> String {
        match self {
            Self::Refused(said) => mise_error(said),
            Self::Unanswered(why) => words(why),
        }
    }
}

/// Text in one line, without the lines and dots that Mise draws around the source of an error.
fn words(text: &str) -> String {
    let drawn = |c: char| matches!(c, '\u{2500}'..='\u{257f}' | '·');
    text.replace(drawn, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The errors in what Mise printed to stderr, from the outer one to its cause.
fn mise_error(said: &str) -> String {
    let said = nu_utils::strip_ansi_string_unlikely(said.to_owned());
    let mut errors = vec![String::new()];
    let mut warning = false;
    for line in said.lines() {
        if line.starts_with("mise WARN") {
            warning = true;
        } else if let Some(error) = line.strip_prefix("mise ERROR") {
            warning = false;
            errors.push(error.to_owned());
        } else if line.trim().is_empty() {
            warning = false;
        } else if !warning && let Some(error) = errors.last_mut() {
            error.push(' ');
            error.push_str(line);
        }
    }
    let errors: Vec<String> = errors
        .iter()
        .map(|error| words(error))
        .filter(|error| {
            !error.is_empty()
                && !error.starts_with("Version: ")
                && !error.starts_with("Run with --verbose")
        })
        .collect();
    if errors.is_empty() {
        words(&said)
    } else {
        errors.join(": ")
    }
}

fn mise(
    dir: &Path,
    context: &[&str],
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new("mise");
    cmd.args(context).current_dir(dir);
    if let Some(vars) = env {
        cmd.env_clear().envs(vars);
    }
    cmd
}

/// Whether Mise runs tasks without their dependencies, by its setting or the variable for it.
pub(crate) fn skips_dependencies(
    dir: &Path,
    context: &[&str],
    env: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    mise(dir, context, env)
        .args(["settings", "get", "task.skip_depends"])
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"true")
}

/// Ask Mise for a task by a name that [`task_name`] accepts.
pub(crate) fn query_in(
    name: &str,
    dir: &Path,
    context: &[&str],
    env: Option<&std::collections::BTreeMap<String, String>>,
    lookup: Lookup,
) -> Result<Resolved, Failed> {
    let output = mise(dir, context, env)
        .args(["tasks", "info", "--json"])
        .args(lookup.options())
        .args(["--", name])
        .output()
        .map_err(|e| {
            Failed::Unanswered(format!(
                "cannot resolve Mise task `{name}`: `mise` is not available on PATH or could not start ({e})"
            ))
        })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(match said.trim() {
            "" => Failed::Unanswered(format!(
                "cannot resolve Mise task `{name}`: `mise tasks info` ended with {}",
                output.status
            )),
            said => Failed::Refused(said.to_owned()),
        });
    }
    let unreadable = |e: serde_json::Error| {
        Failed::Unanswered(format!("invalid `mise tasks info --json` output: {e}"))
    };
    let raw: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(unreadable)?;
    let usage = raw
        .get("usage")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let cached = raw["cache"]["enabled"] == true;
    let task: MiseTaskContext = serde_json::from_value(raw).map_err(unreadable)?;
    Ok(Resolved {
        task,
        usage,
        cached,
    })
}

pub(crate) fn activate(context: &mut MiseContext, task: MiseTaskContext) {
    context.kind = Some(MiseContextKind::TaskInfo);
    for (k, v) in &task.tools {
        context
            .selected_tools
            .entry(k.clone())
            .or_insert_with(|| MiseTool::version(v.clone()));
    }
    // A task that names none, also with an empty string, runs in the environments of the caller.
    let chosen = task.profiles();
    if !chosen.is_empty() {
        context.active_profiles = chosen;
    }
    context.task = Some(task);
}

// Native tasks info supplies source and execution dir, but omits config_root.
// Match Mise's project config and file-task layouts without searching for or reading TOML.
pub(crate) fn config_root(source: &Path) -> Option<&Path> {
    let parent = source.parent()?;
    let file = source.file_name()?.to_str()?;
    let is_toml = file.ends_with(".toml");
    for ancestor in parent.ancestors() {
        for suffix in [
            ".config/mise/tasks",
            ".mise/tasks",
            "mise/tasks",
            ".mise-tasks",
            "mise-tasks",
        ] {
            if ancestor.ends_with(suffix) {
                return ancestor
                    .ancestors()
                    .nth(Path::new(suffix).components().count());
            }
        }
        if is_toml {
            for suffix in [".config/mise/conf.d", ".mise/conf.d", "mise/conf.d"] {
                if ancestor.ends_with(suffix) {
                    return ancestor
                        .ancestors()
                        .nth(Path::new(suffix).components().count());
                }
            }
        }
    }
    if is_toml {
        if file.starts_with("config.") || file.starts_with("mise.") {
            for suffix in [".config/mise", ".mise", "mise"] {
                if parent.ends_with(suffix) {
                    return parent
                        .ancestors()
                        .nth(Path::new(suffix).components().count());
                }
            }
        }
        if parent.ends_with(".config") {
            return parent.parent();
        }
        return Some(parent);
    }
    None
}

/// A task's `file` without a leading `{{config_root}}/`, which Mise's JSON has as it is written.
/// A relative `file` is relative to that directory anyway.
pub(crate) fn in_config_root(file: &Path) -> &Path {
    let below = file.to_str().and_then(|text| {
        let (variable, rest) = text.strip_prefix("{{")?.split_once("}}")?;
        (variable.trim() == "config_root").then(|| rest.trim_start_matches(['/', '\\']))
    });
    below.map_or(file, Path::new)
}

/// The directory of the project that declares a task.
pub(crate) fn project(task: &MiseTaskContext) -> Option<&Path> {
    task.source
        .iter()
        .chain(&task.config_sources)
        .find_map(|source| config_root(Path::new(source)))
        .or(task.dir.as_deref())
}

pub(crate) fn backing(task: &MiseTaskContext, base: &Path) -> Option<PathBuf> {
    let file = in_config_root(task.file.as_ref()?);
    if file.is_absolute() {
        return Some(std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf()));
    }
    let source_direct = task.source.as_deref().and_then(|source| {
        let source_path = Path::new(source);
        if !source.ends_with(".toml") && source_path.ends_with(file) {
            let resolved = if source_path.is_absolute() {
                source_path.to_path_buf()
            } else {
                base.join(source_path)
            };
            Some(std::path::absolute(&resolved).unwrap_or(resolved))
        } else {
            None
        }
    });
    if let Some(ref direct) = source_direct
        && direct.exists()
    {
        return Some(direct.clone());
    }
    let root = project(task).unwrap_or(base);
    let joined = root.join(file);
    let resolved = std::path::absolute(&joined).unwrap_or(joined);
    if resolved.exists() || source_direct.is_none() {
        Some(resolved)
    } else {
        source_direct
    }
}

/// A task snapshot can supply an inherited template without asking Mise again.
/// Explicit KDL preserves annotations that are absent from task metadata.
pub(crate) fn supply_template(
    facts: &mut nusage_spec::SpecContext,
    task: &MiseTaskContext,
    script: &Path,
    source: &str,
) {
    if let Some((name, _)) = nusage_spec::script_mise_extends(source)
        && !facts.templates.contains_key(&name)
        && let Some(spec) = &task.usage_spec
        && let Ok(template) =
            crate::mise_host::template_from_usage_spec_json(script, source, spec, &task.name, None)
    {
        facts.templates.insert(name, template);
    }
}

use serde_json::Value as JVal;
pub(crate) struct TaskUsage {
    pub spec: Spec,
    pub argv: Vec<String>,
}
impl TaskUsage {
    pub fn new(task: &MiseTaskContext, cli_args: &[String]) -> Result<Self, Diagnostic> {
        let Some(spec_json) = task.usage_spec.as_ref() else {
            return Err(Diagnostic::new(
                Path::new(&task.name),
                format!("Mise task `{}` has no `usage_spec` in context", task.name),
            ));
        };
        let spec = spec_from_usage_json(spec_json, &task.name)
            .map_err(|msg| Diagnostic::new(Path::new(&task.name), msg))?;
        let bin = if spec.bin.is_empty() {
            task.name.clone()
        } else {
            spec.bin.clone()
        };
        let mut argv = Vec::with_capacity(cli_args.len() + 1);
        argv.push(bin);
        argv.extend(cli_args.iter().cloned());
        Ok(Self { spec, argv })
    }
    pub fn parser(&self, facts: &nusage_spec::SpecContext) -> usage::parse::Parser<'_> {
        facts.offline_parser(&self.spec)
    }
    /// Bind fileless tasks like scripts.
    /// Use the canonical command path after resolving aliases and defaults.
    pub fn command(
        &self,
        facts: &nusage_spec::SpecContext,
        path: &nusage_model::CommandPath,
    ) -> Result<nusage_model::Command, Diagnostic> {
        self.model(facts, None)?
            .commands
            .into_iter()
            .find(|cmd| {
                &cmd.path == path && !matches!(cmd.execution, nusage_model::Execution::Group)
            })
            .ok_or_else(|| {
                Diagnostic::new(
                    Path::new(&self.argv[0]),
                    format!("expected an invocable task command at `{path}`"),
                )
            })
    }

    pub fn bound(
        &self,
        parsed: &ParseOutput,
        facts: &nusage_spec::SpecContext,
    ) -> Result<serde_json::Map<String, JVal>, Diagnostic> {
        let target = Path::new(&self.argv[0]);
        let command = self.command(facts, &crate::route::command_path(parsed))?;
        let record = crate::interpret::usage_record(&command, parsed)
            .map_err(|why| Diagnostic::new(target, why))?;
        crate::binding::usage_json(target, &record)
    }
}

/// Hydrate a native [`usage::Spec`] from Mise's serialized `usage_spec` JSON so argument parsing uses `usage::parse::Parser` directly.
pub(crate) fn spec_from_usage_json(val: &JVal, fallback_name: &str) -> Result<Spec, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "task `usage_spec` must be a JSON object".to_string())?;
    let mut spec = Spec::default();
    spec.name = opt_str_field(obj, "name")?.unwrap_or_else(|| fallback_name.to_string());
    spec.bin = opt_str_field(obj, "bin")?.unwrap_or_else(|| spec.name.clone());
    spec.version = opt_str_field(obj, "version")?;
    spec.long_version = opt_str_field(obj, "long_version")?;
    spec.usage = opt_str_field(obj, "usage")?.unwrap_or_default();
    spec.about = opt_str_field(obj, "about")?;
    spec.about_long = opt_str_field(obj, "about_long")?;
    spec.about_md = opt_str_field(obj, "about_md")?;
    spec.author = opt_str_field(obj, "author")?;
    spec.license = opt_str_field(obj, "license")?;
    spec.repository = opt_str_field(obj, "repository")?;
    spec.source_code_link_template = opt_str_field(obj, "source_code_link_template")?;
    spec.before_help = opt_str_field(obj, "before_help")?;
    spec.after_help = opt_str_field(obj, "after_help")?;
    spec.before_help_long = opt_str_field(obj, "before_help_long")?;
    spec.after_help_long = opt_str_field(obj, "after_help_long")?;
    spec.help_template = opt_str_field(obj, "help_template")?;
    spec.disable_help = opt_bool_field(obj, "disable_help")?;
    spec.min_usage_version = opt_str_field(obj, "min_usage_version")?;
    spec.select = opt_str_field(obj, "select")?;
    spec.outputs = usage_outputs(obj.get("outputs"))?;
    spec.exit_codes = exit_codes_from_json(obj.get("exit_codes"))?;
    spec.complete
        .extend(complete_entries_from_json(obj.get("complete"))?);
    spec.default_subcommand = opt_str_field(obj, "default_subcommand")?;
    spec.default_subcommand_flags =
        opt_bool_field(obj, "default_subcommand_flags")?.unwrap_or(false);
    spec.default_subcommand_on_empty =
        opt_bool_field(obj, "default_subcommand_on_empty")?.unwrap_or(false);
    spec.default_subcommand_help = opt_bool_field(obj, "default_subcommand_help")?.unwrap_or(false);
    spec.multicall = opt_bool_field(obj, "multicall")?.unwrap_or(false);
    spec.unknown_flags = parse_unknown_flags(obj.get("unknown_flags"))?;
    spec.unknown_env = parse_unknown_env(obj.get("unknown_env"))?;
    if let Some(cmd_val) = obj.get("cmd").filter(|v| !v.is_null()) {
        spec.cmd = command_from_usage_json(cmd_val, &spec.name)?;
    } else {
        spec.cmd.name = spec.name.clone();
    }
    spec.restamp();
    Ok(spec)
}

// Usage serializes its declarations but does not implement Deserialize for SpecOutput.
// Only usage_spec owns these outputs. The task's outer outputs belong to Mise freshness.
fn usage_outputs(value: Option<&JVal>) -> Result<Vec<SpecOutput>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(vec![]);
    };
    value
        .as_array()
        .ok_or("expected an array of Usage outputs")?
        .iter()
        .map(|value| {
            let obj = value.as_object().ok_or("expected a Usage output object")?;
            let mut output =
                SpecOutput::new(opt_str_field(obj, "name")?.ok_or("missing Usage output name")?);
            output.media_type = opt_str_field(obj, "media_type")?;
            output.schema = opt_str_field(obj, "schema")?;
            output.help = opt_str_field(obj, "help")?;
            output.default = opt_bool_field(obj, "default")?.unwrap_or(false);
            output.hide = opt_bool_field(obj, "hide")?.unwrap_or(false);
            output.select = opt_str_field(obj, "select")?;
            if let Some(framing) = opt_str_field(obj, "framing")? {
                output.framing = framing
                    .parse()
                    .map_err(|_| format!("unknown output framing {framing:?}"))?;
            }
            Ok(output)
        })
        .collect()
}

#[test]
fn resolved_task_outputs_follow_the_selected_usage_command() {
    let spec: Spec = r#"
        name "report"
        flag "-f --format <format>" global=#true default="text"
        output "text" default=#true
        output "yaml" media_type="application/yaml"
        output "json" framing="json"
        select "--format"
        cmd "list" {
            alias "ls"
            output "json" hide=#true
        }
        cmd "stream" {
            flag "--records"
            output "rows" framing="jsonl" select="--records" {
                schema "{}"
            }
        }
    "#
    .parse()
    .unwrap();
    let spec = spec_from_usage_json(&serde_json::to_value(spec).unwrap(), "report").unwrap();
    let select = |words: &[&str]| {
        let parsed = usage::parse::Parser::new(&spec)
            .without_running_commands()
            .parse(&words.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap();
        nusage_model::invocation_output(&spec, &parsed).unwrap()
    };
    assert_eq!(select(&["report"]).unwrap().args, ["--format", "json"]);
    assert_eq!(
        select(&["report", "ls"]).unwrap().args,
        ["--format", "yaml"]
    );
    assert!(select(&["report", "-f", "text"]).is_none());
    let yaml = select(&["report", "--format=yaml"]).unwrap();
    assert!(yaml.args.is_empty());
    assert_eq!(yaml.name, "yaml");
    let records = select(&["report", "stream", "--records"]).unwrap();
    assert_eq!(records.schema.as_deref(), Some("{}"));
    assert_eq!(records.framing, nusage_model::Framing::Jsonl);
    assert!(records.args.is_empty());

    let mut spec = spec;
    spec.cmd.flags[0].require_equals = true;
    spec.cmd.flags[0].env = Some("REPORT_FORMAT".into());
    let argv = ["report".to_owned()];
    let parse = |env| {
        let parsed = usage::parse::Parser::new(&spec)
            .without_running_commands()
            .with_env(env)
            .parse(&argv)
            .unwrap();
        nusage_model::invocation_output(&spec, &parsed).unwrap()
    };
    assert_eq!(parse(Default::default()).unwrap().args, ["--format=json"]);
    assert!(parse([("REPORT_FORMAT".into(), "text".into())].into()).is_none());
    let yaml = parse([("REPORT_FORMAT".into(), "yaml".into())].into()).unwrap();
    assert_eq!(yaml.name, "yaml");
    assert!(yaml.args.is_empty());
}

fn command_from_usage_json(val: &JVal, fallback_name: &str) -> Result<SpecCommand, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec `cmd` must be a JSON object".to_string())?;
    let mut cmd = SpecCommand::default();
    cmd.name = opt_str_field(obj, "name")?.unwrap_or_else(|| fallback_name.to_string());
    cmd.select = opt_str_field(obj, "select")?;
    cmd.outputs = usage_outputs(obj.get("outputs"))?;
    cmd.exit_codes = exit_codes_from_json(obj.get("exit_codes"))?;
    cmd.envs = envs_from_json(obj.get("envs"))?;
    cmd.complete
        .extend(complete_entries_from_json(obj.get("complete"))?);
    cmd.full_cmd = string_vec(obj.get("full_cmd"), "full_cmd")?;
    cmd.usage = opt_str_field(obj, "usage")?.unwrap_or_default();
    cmd.aliases = string_vec(obj.get("aliases"), "aliases")?;
    cmd.hidden_aliases = string_vec(obj.get("hidden_aliases"), "hidden_aliases")?;
    cmd.help = opt_str_field(obj, "help")?;
    cmd.help_long = opt_str_field(obj, "help_long")?;
    cmd.help_md = opt_str_field(obj, "help_md")?;
    cmd.before_help = opt_str_field(obj, "before_help")?;
    cmd.after_help = opt_str_field(obj, "after_help")?;
    cmd.help_heading = opt_str_field(obj, "help_heading")?;
    cmd.surface = opt_str_field(obj, "surface")?;
    cmd.available_if = string_vec(obj.get("available_if"), "available_if")?;
    cmd.display_order = opt_usize_field(obj, "display_order")?;
    cmd.deprecated = opt_str_field(obj, "deprecated")?;
    cmd.deprecated_warn_at = opt_str_field(obj, "deprecated_warn_at")?;
    cmd.deprecated_remove_at = opt_str_field(obj, "deprecated_remove_at")?;
    cmd.effect = parse_effect(obj.get("effect"))?;
    cmd.hide = opt_bool_field(obj, "hide")?.unwrap_or(false);
    cmd.unknown_flags = parse_unknown_flags(obj.get("unknown_flags"))?;
    cmd.subcommand_required = opt_bool_field(obj, "subcommand_required")?.unwrap_or(false);
    cmd.external_subcommand = opt_bool_field(obj, "external_subcommand")?.unwrap_or(false);
    cmd.arg_required_else_help = opt_bool_field(obj, "arg_required_else_help")?.unwrap_or(false);
    cmd.disable_help_flag = opt_bool_field(obj, "disable_help_flag")?.unwrap_or(false);
    cmd.disable_help_subcommand = opt_bool_field(obj, "disable_help_subcommand")?.unwrap_or(false);
    cmd.disable_version_flag = opt_bool_field(obj, "disable_version_flag")?.unwrap_or(false);
    cmd.dont_delimit_trailing_values =
        opt_bool_field(obj, "dont_delimit_trailing_values")?.unwrap_or(false);
    cmd.args_override_self = opt_bool_field(obj, "args_override_self")?.unwrap_or(true);
    cmd.subcommand_negates_reqs = opt_bool_field(obj, "subcommand_negates_reqs")?.unwrap_or(false);
    cmd.args_conflicts_with_subcommands =
        opt_bool_field(obj, "args_conflicts_with_subcommands")?.unwrap_or(false);
    cmd.subcommand_precedence_over_arg =
        opt_bool_field(obj, "subcommand_precedence_over_arg")?.unwrap_or(false);
    cmd.allow_missing_positional =
        opt_bool_field(obj, "allow_missing_positional")?.unwrap_or(false);
    cmd.restart_token = opt_str_field(obj, "restart_token")?;
    if let Some(mounts) = obj.get("mounts").filter(|v| !v.is_null()) {
        for value in mounts
            .as_array()
            .ok_or("expected an array of Usage mounts")?
        {
            let fields = value.as_object().ok_or("expected a Usage mount object")?;
            let run = opt_str_field(fields, "run")?
                .filter(|s| !s.is_empty())
                .ok_or("missing Usage mount run")?;
            let mut mount = usage::SpecMount::new(run);
            mount.synopsis = opt_str_field(fields, "synopsis")?;
            mount.overrides_default = opt_bool_field(fields, "overrides_default")?.unwrap_or(false);
            cmd.mounts.push(mount);
        }
    }
    if let Some(val) = obj.get("args").filter(|v| !v.is_null()) {
        let arr = val
            .as_array()
            .ok_or_else(|| "usage_spec `args` must be a JSON array".to_string())?;
        let mut seen = std::collections::BTreeSet::new();
        for a in arr {
            let arg = arg_from_usage_json(a)?;
            if !seen.insert(arg.name.clone()) {
                return Err(format!(
                    "duplicate positional argument name `{}` in usage_spec command `{}`",
                    arg.name, cmd.name
                ));
            }
            cmd.args.push(arg);
        }
    }
    if let Some(val) = obj.get("flags").filter(|v| !v.is_null()) {
        let arr = val
            .as_array()
            .ok_or_else(|| "usage_spec `flags` must be a JSON array".to_string())?;
        let mut seen = std::collections::BTreeSet::new();
        for f in arr {
            let flag = flag_from_usage_json(f)?;
            if !seen.insert(flag.name.clone()) {
                return Err(format!(
                    "duplicate flag name `{}` in usage_spec command `{}`",
                    flag.name, cmd.name
                ));
            }
            cmd.flags.push(flag);
        }
    }
    if let Some(val) = obj.get("groups").filter(|v| !v.is_null()) {
        let arr = val
            .as_array()
            .ok_or_else(|| "usage_spec `groups` must be a JSON array".to_string())?;
        for g in arr {
            let gobj = g
                .as_object()
                .ok_or_else(|| "usage_spec group must be a JSON object".to_string())?;
            let name = opt_str_field(gobj, "name")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage_spec group requires a non-empty `name`".to_string())?;
            let mut group = SpecGroup::new(name, string_vec(gobj.get("members"), "group.members")?);
            group.required = opt_bool_field(gobj, "required")?.unwrap_or(false);
            group.multiple = opt_bool_field(gobj, "multiple")?.unwrap_or(false);
            cmd.groups.push(group);
        }
    }
    if let Some(clause_val) = obj.get("clause").filter(|v| !v.is_null()) {
        let cobj = clause_val
            .as_object()
            .ok_or_else(|| "usage_spec `clause` must be a JSON object".to_string())?;
        let mut clause = SpecClause::default();
        clause.name = opt_str_field(cobj, "name")?.unwrap_or_default();
        clause.separator = opt_str_field(cobj, "separator")?;
        clause.usage = opt_str_field(cobj, "usage")?.unwrap_or_default();
        if let Some(val) = cobj.get("args").filter(|v| !v.is_null()) {
            let arr = val
                .as_array()
                .ok_or_else(|| "usage_spec clause `args` must be a JSON array".to_string())?;
            let mut seen = std::collections::BTreeSet::new();
            for a in arr {
                let arg = arg_from_usage_json(a)?;
                if !seen.insert(arg.name.clone()) {
                    return Err(format!(
                        "duplicate positional argument name `{}` in usage_spec clause `{}`",
                        arg.name, clause.name
                    ));
                }
                clause.args.push(arg);
            }
        }
        if let Some(val) = cobj.get("flags").filter(|v| !v.is_null()) {
            let arr = val
                .as_array()
                .ok_or_else(|| "usage_spec clause `flags` must be a JSON array".to_string())?;
            let mut seen = std::collections::BTreeSet::new();
            for f in arr {
                let flag = flag_from_usage_json(f)?;
                if !seen.insert(flag.name.clone()) {
                    return Err(format!(
                        "duplicate flag name `{}` in usage_spec clause `{}`",
                        flag.name, clause.name
                    ));
                }
                clause.flags.push(flag);
            }
        }
        cmd.clause = Some(clause);
    }
    if let Some(val) = obj.get("subcommands").filter(|v| !v.is_null()) {
        let subs = val
            .as_object()
            .ok_or_else(|| "usage_spec `subcommands` must be a JSON object".to_string())?;
        for (name, sub_val) in subs {
            cmd.subcommands
                .insert(name.clone(), command_from_usage_json(sub_val, name)?);
        }
    }
    Ok(cmd)
}

fn arg_from_usage_json(val: &JVal) -> Result<SpecArg, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec arg must be a JSON object".to_string())?;
    let mut arg = SpecArg::default();
    arg.name = opt_str_field(obj, "name")?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "usage_spec arg requires a non-empty `name`".to_string())?;
    arg.sigil = opt_str_field(obj, "sigil")?;
    arg.value_names = string_vec(obj.get("value_names"), "value_names")?;
    arg.required = opt_bool_field(obj, "required")?.unwrap_or(false);
    arg.usage = opt_str_field(obj, "usage")?.unwrap_or_else(|| {
        if arg.required {
            format!("<{}>", arg.name)
        } else {
            format!("[{}]", arg.name)
        }
    });
    arg.help = opt_str_field(obj, "help")?;
    arg.help_long = opt_str_field(obj, "help_long")?;
    arg.help_md = opt_str_field(obj, "help_md")?;
    arg.help_heading = opt_str_field(obj, "help_heading")?;
    arg.surface = opt_str_field(obj, "surface")?;
    arg.available_if = string_vec(obj.get("available_if"), "available_if")?;
    arg.display_order = opt_usize_field(obj, "display_order")?;
    arg.double_dash = match obj.get("double_dash").filter(|v| !v.is_null()) {
        None => SpecDoubleDashChoices::Optional,
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("optional") => {
            SpecDoubleDashChoices::Optional
        }
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("automatic") => {
            SpecDoubleDashChoices::Automatic
        }
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("required") => {
            SpecDoubleDashChoices::Required
        }
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("preserve") => {
            SpecDoubleDashChoices::Preserve
        }
        Some(other) => {
            return Err(format!(
                "invalid `double_dash` in usage_spec arg `{}`: {other}",
                arg.name
            ));
        }
    };
    arg.var = opt_bool_field(obj, "var")?.unwrap_or(false);
    arg.var_min = opt_usize_field(obj, "var_min")?;
    arg.var_max = opt_usize_field(obj, "var_max")?;
    arg.delimiter = match opt_str_field(obj, "delimiter")? {
        None => None,
        Some(s) => {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Some(ch),
                _ => {
                    return Err(format!(
                        "invalid `delimiter` in usage_spec arg `{}`: expected a single character",
                        arg.name
                    ));
                }
            }
        }
    };
    arg.allow_negative_numbers = opt_bool_field(obj, "allow_negative_numbers")?.unwrap_or(false);
    arg.value_terminator = opt_str_field(obj, "value_terminator")?;
    arg.hide = opt_bool_field(obj, "hide")?.unwrap_or(false);
    arg.hide_default_value = opt_bool_field(obj, "hide_default_value")?.unwrap_or(false);
    arg.hide_env = opt_bool_field(obj, "hide_env")?.unwrap_or(false);
    arg.hide_env_values = opt_bool_field(obj, "hide_env_values")?.unwrap_or(false);
    arg.hide_possible_values = opt_bool_field(obj, "hide_possible_values")?.unwrap_or(false);
    arg.hide_short_help = opt_bool_field(obj, "hide_short_help")?.unwrap_or(false);
    arg.hide_long_help = opt_bool_field(obj, "hide_long_help")?.unwrap_or(false);
    arg.conflicts = string_vec(obj.get("conflicts"), "conflicts")?;
    arg.requires = string_vec(obj.get("requires"), "requires")?;
    arg.required_if = string_vec(obj.get("required_if"), "required_if")?;
    arg.required_if_eq = required_if_eq_vec(obj.get("required_if_eq"), "required_if_eq")?;
    arg.required_if_eq_all =
        required_if_eq_vec(obj.get("required_if_eq_all"), "required_if_eq_all")?;
    arg.required_unless = string_vec(obj.get("required_unless"), "required_unless")?;
    arg.required_unless_all = string_vec(obj.get("required_unless_all"), "required_unless_all")?;
    arg.default = string_vec(obj.get("default"), "default")?;
    if let Some(choices_val) = obj.get("choices").filter(|v| !v.is_null()) {
        arg.choices = Some(
            serde_json::from_value::<SpecChoices>(choices_val.clone()).map_err(|err| {
                format!("invalid choices in usage_spec arg `{}`: {err}", arg.name)
            })?,
        );
    }
    arg.validate = opt_str_field(obj, "validate")?;
    arg.validate_error = opt_str_field(obj, "validate_error")?;
    arg.effect = parse_effect(obj.get("effect"))?;
    arg.env = opt_str_field(obj, "env")?;
    arg.env_fallback = string_vec(obj.get("env_fallback"), "env_fallback")?;
    arg.deprecated_env = string_vec(obj.get("deprecated_env"), "deprecated_env")?;
    if let Some(complete_val) = obj.get("complete").filter(|v| !v.is_null()) {
        arg.complete = Some(complete_from_json(
            complete_val,
            Some(&arg.name.to_lowercase()),
        )?);
    }
    Ok(arg)
}

fn flag_from_usage_json(val: &JVal) -> Result<SpecFlag, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec flag must be a JSON object".to_string())?;
    let mut flag = SpecFlag::default();
    flag.name = opt_str_field(obj, "name")?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "usage_spec flag requires a non-empty `name`".to_string())?;
    flag.usage = opt_str_field(obj, "usage")?.unwrap_or_default();
    flag.help = opt_str_field(obj, "help")?;
    flag.help_long = opt_str_field(obj, "help_long")?;
    flag.help_md = opt_str_field(obj, "help_md")?;
    flag.help_heading = opt_str_field(obj, "help_heading")?;
    flag.surface = opt_str_field(obj, "surface")?;
    flag.available_if = string_vec(obj.get("available_if"), "available_if")?;
    flag.display_order = opt_usize_field(obj, "display_order")?;
    flag.deprecated = opt_str_field(obj, "deprecated")?;
    flag.deprecated_warn_at = opt_str_field(obj, "deprecated_warn_at")?;
    flag.deprecated_remove_at = opt_str_field(obj, "deprecated_remove_at")?;
    flag.short = char_vec(obj.get("short"), "short")?;
    flag.hidden_short_aliases = char_vec(obj.get("hidden_short_aliases"), "hidden_short_aliases")?;
    flag.long = string_vec(obj.get("long"), "long")?;
    flag.hidden_aliases = string_vec(obj.get("hidden_aliases"), "hidden_aliases")?;
    flag.required = opt_bool_field(obj, "required")?.unwrap_or(false);
    flag.required_if = string_vec(obj.get("required_if"), "required_if")?;
    flag.required_if_eq = required_if_eq_vec(obj.get("required_if_eq"), "required_if_eq")?;
    flag.required_if_eq_all =
        required_if_eq_vec(obj.get("required_if_eq_all"), "required_if_eq_all")?;
    flag.required_unless = string_vec(obj.get("required_unless"), "required_unless")?;
    flag.required_unless_all = string_vec(obj.get("required_unless_all"), "required_unless_all")?;
    flag.var = opt_bool_field(obj, "var")?.unwrap_or(false);
    flag.var_min = opt_usize_field(obj, "var_min")?;
    flag.var_max = opt_usize_field(obj, "var_max")?;
    flag.hide = opt_bool_field(obj, "hide")?.unwrap_or(false);
    flag.hide_default_value = opt_bool_field(obj, "hide_default_value")?.unwrap_or(false);
    flag.hide_env = opt_bool_field(obj, "hide_env")?.unwrap_or(false);
    flag.hide_env_values = opt_bool_field(obj, "hide_env_values")?.unwrap_or(false);
    flag.hide_possible_values = opt_bool_field(obj, "hide_possible_values")?.unwrap_or(false);
    flag.hide_short_help = opt_bool_field(obj, "hide_short_help")?.unwrap_or(false);
    flag.hide_long_help = opt_bool_field(obj, "hide_long_help")?.unwrap_or(false);
    flag.global = opt_bool_field(obj, "global")?.unwrap_or(false);
    flag.count = opt_bool_field(obj, "count")?.unwrap_or(false);
    if let Some(arg_val) = obj.get("arg").filter(|v| !v.is_null()) {
        flag.arg = Some(arg_from_usage_json(arg_val)?);
    }
    flag.default = string_vec(obj.get("default"), "default")?;
    flag.negate = opt_str_field(obj, "negate")?;
    flag.overrides = string_vec(obj.get("overrides"), "overrides")?;
    flag.conflicts = string_vec(obj.get("conflicts"), "conflicts")?;
    flag.requires = string_vec(obj.get("requires"), "requires")?;
    flag.requires_if = requires_if_vec(obj.get("requires_if"), "requires_if")?;
    flag.default_if = default_if_vec(obj.get("default_if"), "default_if")?;
    flag.exclusive = opt_bool_field(obj, "exclusive")?.unwrap_or(false);
    flag.require_equals = opt_bool_field(obj, "require_equals")?.unwrap_or(false);
    flag.value_optional = opt_bool_field(obj, "value_optional")?.unwrap_or(false);
    flag.bool_value = opt_bool_field(obj, "bool_value")?.unwrap_or(false);
    flag.default_missing = opt_str_field(obj, "default_missing")?;
    flag.effect = parse_effect(obj.get("effect"))?;
    flag.env = opt_str_field(obj, "env")?;
    flag.env_fallback = string_vec(obj.get("env_fallback"), "env_fallback")?;
    flag.deprecated_env = string_vec(obj.get("deprecated_env"), "deprecated_env")?;
    flag.action = parse_flag_action(obj.get("action"))?;
    flag.builtin = opt_bool_field(obj, "builtin")?.unwrap_or(false);
    Ok(flag)
}

fn parse_unknown_flags(val: Option<&JVal>) -> Result<Option<UnknownFlags>, String> {
    match val {
        None | Some(JVal::Null) => Ok(None),
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("value") => Ok(Some(UnknownFlags::Value)),
        Some(JVal::String(s)) if s.eq_ignore_ascii_case("error") => Ok(Some(UnknownFlags::Error)),
        Some(other) => Err(format!("invalid `unknown_flags` in usage_spec: {other}")),
    }
}

fn parse_unknown_env(val: Option<&JVal>) -> Result<Option<SpecUnknownEnv>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec `unknown_env` must be a JSON object".to_string())?;
    let prefix = opt_str_field(obj, "prefix")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "usage_spec `unknown_env.prefix` must be a non-empty string".to_string())?;
    let mut env = SpecUnknownEnv::new(prefix);
    for allowed in string_vec(obj.get("allow"), "unknown_env.allow")? {
        env = env.allow(allowed);
    }
    Ok(Some(env))
}

fn parse_effect(val: Option<&JVal>) -> Result<Option<SpecCommandEffect>, String> {
    match val {
        None | Some(JVal::Null) => Ok(None),
        Some(JVal::String(s)) => s
            .parse::<SpecCommandEffect>()
            .map(Some)
            .map_err(|_| format!("invalid `effect` in usage_spec: {s:?}")),
        Some(other) => Err(format!("invalid `effect` in usage_spec: {other}")),
    }
}

fn parse_flag_action(val: Option<&JVal>) -> Result<SpecFlagAction, String> {
    match val {
        None | Some(JVal::Null) => Ok(SpecFlagAction::Set),
        Some(JVal::String(s)) => match s.as_str() {
            "set" => Ok(SpecFlagAction::Set),
            "help" => Ok(SpecFlagAction::Help),
            "help_short" => Ok(SpecFlagAction::HelpShort),
            "help_long" => Ok(SpecFlagAction::HelpLong),
            "help_all" => Ok(SpecFlagAction::HelpAll),
            "version" => Ok(SpecFlagAction::Version),
            _ => Err(format!("invalid `action` in usage_spec flag: {s:?}")),
        },
        Some(other) => Err(format!("invalid `action` in usage_spec flag: {other}")),
    }
}

fn exit_codes_from_json(val: Option<&JVal>) -> Result<Vec<SpecExitCode>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| "usage_spec `exit_codes` must be a JSON array".to_string())?;
    arr.iter()
        .map(|item| {
            let obj = item
                .as_object()
                .ok_or_else(|| "usage_spec exit code must be a JSON object".to_string())?;
            let code = obj
                .get("code")
                .and_then(JVal::as_i64)
                .filter(|c| (0..=255).contains(c))
                .ok_or_else(|| {
                    "usage_spec exit code `code` must be an integer in 0..=255".to_string()
                })?;
            let help = opt_str_field(obj, "help")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "usage_spec exit code `help` must be a non-empty string".to_string()
                })?;
            Ok(SpecExitCode::new(code, help))
        })
        .collect()
}

fn envs_from_json(val: Option<&JVal>) -> Result<Vec<SpecEnv>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| "usage_spec `envs` must be a JSON array".to_string())?;
    arr.iter()
        .map(|item| {
            let obj = item
                .as_object()
                .ok_or_else(|| "usage_spec env entry must be a JSON object".to_string())?;
            let name = opt_str_field(obj, "name")?
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "usage_spec env `name` must be a non-empty string".to_string())?;
            let mut env = SpecEnv::new(name);
            if let Some(help) = opt_str_field(obj, "help")? {
                env = env.help(help);
            }
            if let Some(help_long) = opt_str_field(obj, "help_long")? {
                env = env.help_long(help_long);
            }
            if let Some(default_note) = opt_str_field(obj, "default_note")? {
                env = env.default_note(default_note);
            }
            if let Some(deprecated) = opt_str_field(obj, "deprecated")? {
                env = env.deprecated(deprecated);
            }
            if let Some(hide) = opt_bool_field(obj, "hide")? {
                env = env.hide(hide);
            }
            Ok(env)
        })
        .collect()
}

fn complete_from_json(val: &JVal, fallback_name: Option<&str>) -> Result<SpecComplete, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec `complete` entry must be a JSON object".to_string())?;
    let name = opt_str_field(obj, "name")?
        .or_else(|| fallback_name.map(str::to_string))
        .unwrap_or_default();
    let mut complete = SpecComplete::new(name);
    if let Some(run) = opt_str_field(obj, "run")? {
        complete = complete.run(run);
    }
    if let Some(delegate) = opt_str_field(obj, "delegate")? {
        complete = complete.delegate(delegate);
    }
    if let Some(descriptions) = opt_bool_field(obj, "descriptions")? {
        complete = complete.descriptions(descriptions);
    }
    complete.type_ = match opt_str_field(obj, "type_")? {
        Some(ty) => Some(ty),
        None => opt_str_field(obj, "type")?,
    };
    Ok(complete)
}

fn complete_entries_from_json(val: Option<&JVal>) -> Result<Vec<(String, SpecComplete)>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec `complete` must be a JSON object".to_string())?;
    let mut out = Vec::with_capacity(obj.len());
    for (key, item) in obj {
        out.push((key.clone(), complete_from_json(item, Some(key))?));
    }
    Ok(out)
}

fn opt_str_field(obj: &serde_json::Map<String, JVal>, key: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(JVal::Null) => Ok(None),
        Some(JVal::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("usage_spec `{key}` must be a string, got {other}")),
    }
}

fn opt_bool_field(obj: &serde_json::Map<String, JVal>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(JVal::Null) => Ok(None),
        Some(JVal::Bool(b)) => Ok(Some(*b)),
        Some(other) => Err(format!("usage_spec `{key}` must be a boolean, got {other}")),
    }
}

fn opt_usize_field(
    obj: &serde_json::Map<String, JVal>,
    key: &str,
) -> Result<Option<usize>, String> {
    match obj.get(key) {
        None | Some(JVal::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("usage_spec `{key}` must be a non-negative integer, got {v}")),
    }
}

fn string_vec(val: Option<&JVal>, field: &str) -> Result<Vec<String>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("usage_spec `{field}` must be a JSON array"))?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("usage_spec `{field}` elements must be strings, got {v}"))
        })
        .collect()
}

fn char_vec(val: Option<&JVal>, field: &str) -> Result<Vec<char>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("usage_spec `{field}` must be a JSON array"))?;
    arr.iter()
        .map(|v| {
            let s = v.as_str().ok_or_else(|| {
                format!("usage_spec `{field}` elements must be single-character strings, got {v}")
            })?;
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Ok(ch),
                _ => Err(format!(
                    "usage_spec `{field}` elements must be single characters, got {s:?}"
                )),
            }
        })
        .collect()
}

fn required_if_eq_vec(val: Option<&JVal>, field: &str) -> Result<Vec<SpecRequiredIfEq>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("usage_spec `{field}` must be a JSON array"))?;
    arr.iter()
        .map(|item| {
            let o = item
                .as_object()
                .ok_or_else(|| format!("usage_spec `{field}` elements must be JSON objects"))?;
            let selector = opt_str_field(o, "selector")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `selector`"))?;
            let value = opt_str_field(o, "value")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `value`"))?;
            Ok(SpecRequiredIfEq { selector, value })
        })
        .collect()
}

fn requires_if_vec(val: Option<&JVal>, field: &str) -> Result<Vec<SpecRequiresIf>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("usage_spec `{field}` must be a JSON array"))?;
    arr.iter()
        .map(|item| {
            let o = item
                .as_object()
                .ok_or_else(|| format!("usage_spec `{field}` elements must be JSON objects"))?;
            let value = opt_str_field(o, "value")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `value`"))?;
            let requires = opt_str_field(o, "requires")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `requires`"))?;
            Ok(SpecRequiresIf { value, requires })
        })
        .collect()
}

fn default_if_vec(val: Option<&JVal>, field: &str) -> Result<Vec<SpecDefaultIf>, String> {
    let Some(val) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| format!("usage_spec `{field}` must be a JSON array"))?;
    arr.iter()
        .map(|item| {
            let o = item
                .as_object()
                .ok_or_else(|| format!("usage_spec `{field}` elements must be JSON objects"))?;
            let selector = opt_str_field(o, "selector")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `selector`"))?;
            let when = opt_str_field(o, "when")?;
            let value = opt_str_field(o, "value")?
                .ok_or_else(|| format!("usage_spec `{field}` element missing `value`"))?;
            Ok(SpecDefaultIf {
                selector,
                when,
                value,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dependency_has_the_project_of_the_task_that_names_it() {
        for (name, parent, full) in [
            ("build", "//web:all", "//web:build"),
            (":build", "//web:ci:all", "//web:build"),
            ("./:build", "//web:all", "//web:build"),
            ("./ui:build", "//web:all", "//web/ui:build"),
            ("./ui:build", "//:all", "//ui:build"),
            ("//ui:build", "//web:all", "//ui:build"),
            ("build", "npm:web#all", "npm:web#build"),
            (":build", "npm:web#all", "npm:web#build"),
            ("npm:ui#build", "//web:all", "npm:ui#build"),
            (":build", "web:all", "web:build"),
            ("build", "web:all", "build"),
            (":build", "all", ":build"),
        ] {
            assert_eq!(dependency_name(name, parent), full, "{name} in {parent}");
        }
    }

    #[test]
    fn an_error_of_mise_is_one_line_without_its_version() {
        for (said, line) in [
            (
                "mise WARN  a glob matched nothing\nmise ERROR error parsing config file: /p/mise.toml\nmise ERROR Config files in /p/mise.toml are not trusted.\nTrust them with `mise trust`.\nmise ERROR Version: 2026.12.16 linux-x64 (2026-12-23)\nmise ERROR Run with --verbose or MISE_VERBOSE=1 for more information",
                "error parsing config file: /p/mise.toml: Config files in /p/mise.toml are not trusted. Trust them with `mise trust`.",
            ),
            (
                "mise WARN  Error loading settings file /p/mise.toml: TOML parse error\n  |\n2 | run = 1 2\n\nmise::config::parse_error\n\n  × Invalid TOML in config file\n   ╭─[/p/mise.toml:2:7]\n 2 │ run = 1 2\n   ·       ─┬─\n   ·        ╰── expected a string\n   ╰────\n",
                "mise::config::parse_error × Invalid TOML in config file [/p/mise.toml:2:7] 2 run = 1 2 expected a string",
            ),
            (
                "\u{1b}[31mmise\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m Task not found: a",
                "Task not found: a",
            ),
            ("mise WARN  only this", "mise WARN only this"),
        ] {
            assert_eq!(Failed::Refused(said.into()).in_one_line(), line);
        }
    }

    #[test]
    fn a_task_can_have_tools_with_options_and_parallel_scripts() {
        let task: MiseTaskContext = serde_json::from_value(serde_json::json!({
            "name": "build",
            "tools": {"jq": "latest", "node": {"version": "26", "postinstall": "corepack enable"}},
            "run": ["echo first", {"parallel": ["echo one", "echo two"]}],
            "depends": [{"task": "lint", "optional": true}, "test"],
        }))
        .unwrap();
        assert_eq!(task.tools["jq"], "latest");
        assert_eq!(task.tools["node"], "26");
        assert_eq!(task.run.len(), 2);
        assert!(task.depends[0].is_optional());
        assert!(!task.depends[1].is_optional());
    }

    #[test]
    fn a_task_replaces_the_callers_environments_only_when_it_names_one() {
        for (mise_env, expected) in [
            (None, &["dev"][..]),
            (Some(""), &["dev"]),
            (Some("ci,test"), &["ci", "test"]),
        ] {
            let mut context = MiseContext {
                active_profiles: vec!["dev".into()],
                ..MiseContext::default()
            };
            let task = MiseTaskContext {
                mise_env: mise_env.map(str::to_string),
                ..MiseTaskContext::default()
            };
            activate(&mut context, task);
            assert_eq!(context.active_profiles, expected, "{mise_env:?}");
        }
    }
}
