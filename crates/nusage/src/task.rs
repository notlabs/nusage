//! A public task is identified by Mise or a supplied snapshot. Project-relative files
//! belong to the declaring config, even when the task runs in a different directory.
use nusage_nu::plan::{MiseContext, MiseContextKind, MiseTaskContext, MiseTool};
use nusage_spec::Diagnostic;
use std::path::{Path, PathBuf};
use usage::parse::{ParseOutput, ParseValue};
use usage::{
    Spec, SpecArg, SpecChoices, SpecClause, SpecCommand, SpecDefaultIf, SpecDoubleDashChoices,
    SpecFlag, SpecGroup, SpecOutput, SpecRequiredIfEq, SpecRequiresIf, UnknownFlags,
};

pub(crate) fn resolve(
    target: &Path,
    supplied: Option<&MiseContext>,
    dir: &Path,
) -> Result<MiseTaskContext, Diagnostic> {
    let name = target
        .to_str()
        .ok_or_else(|| Diagnostic::new(target, "target name is not valid UTF-8"))?;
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
    let output = std::process::Command::new("mise")
        .args(["tasks","info","--json","--",name]).current_dir(dir).output()
        .map_err(|e| Diagnostic::new(target,format!("cannot resolve Mise task `{name}`: `mise` is not available on PATH or could not start ({e})")))?;
    if !output.status.success() {
        return Err(Diagnostic::new(
            target,
            format!(
                "not an existing script file or active mise task ({})",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| {
        Diagnostic::new(
            target,
            format!("invalid `mise tasks info --json` output: {e}"),
        )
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
    context.task = Some(task);
}

// Native tasks info supplies source and execution dir, but omits config_root.
// Match Mise's project config layouts without searching for or reading TOML.
pub(crate) fn config_root(source: &Path) -> Option<&Path> {
    let parent = source.parent()?;
    let file = source.file_name()?.to_str()?;
    if file.ends_with(".toml") {
        for suffix in [
            ".config/mise/conf.d",
            ".config/mise/tasks",
            ".mise/conf.d",
            ".mise/tasks",
            "mise/conf.d",
            "mise/tasks",
        ] {
            if parent.ends_with(suffix) {
                return parent
                    .ancestors()
                    .nth(Path::new(suffix).components().count());
            }
        }
        if file.starts_with("config.") {
            for suffix in [".config/mise", ".mise", "mise"] {
                if parent.ends_with(suffix) {
                    return parent
                        .ancestors()
                        .nth(Path::new(suffix).components().count());
                }
            }
        }
        if parent.ends_with(".config")
            || parent.ends_with(".mise-tasks")
            || parent.ends_with("mise-tasks")
        {
            return parent.parent();
        }
        return Some(parent);
    }
    None
}

pub(crate) fn backing(task: &MiseTaskContext, base: &Path) -> Option<PathBuf> {
    let file = task.file.as_ref()?;
    let root = task
        .source
        .as_deref()
        .and_then(|s| config_root(Path::new(s)))
        .or(task.dir.as_deref())
        .unwrap_or(base);
    let joined = root.join(file);
    Some(std::path::absolute(&joined).unwrap_or(joined))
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
    pub fn parser(
        &self,
        mounts: &std::collections::BTreeMap<String, String>,
    ) -> usage::parse::Parser<'_> {
        usage::parse::Parser::new(&self.spec)
            .without_running_commands()
            .with_mount_outputs(mounts.clone().into_iter().collect())
    }
    pub fn bound(&self, parsed: &ParseOutput) -> serde_json::Map<String, JVal> {
        parse_output_to_usage_map(&self.spec, parsed, &self.argv[0])
    }
}
fn parse_output_to_usage_map(
    spec: &Spec,
    parsed: &ParseOutput,
    bin: &str,
) -> serde_json::Map<String, JVal> {
    let mut cmd_words: &[String] = &parsed.cmd.full_cmd;
    if cmd_words.first().is_some_and(|w| w == bin) {
        cmd_words = &cmd_words[1..];
    }

    let mut args_map = serde_json::Map::new();
    for spec_arg in &parsed.cmd.args {
        let key = nusage_model::identifier(&spec_arg.name).key;
        let found = parsed
            .args
            .iter()
            .find(|(a, _)| a.name == spec_arg.name)
            .map(|(_, v)| v);
        let val = match (spec_arg.var, found) {
            (true, None) => JVal::Array(Vec::new()),
            (true, Some(ParseValue::MultiString(items))) => {
                JVal::Array(items.iter().cloned().map(JVal::String).collect())
            }
            (true, Some(ParseValue::String(s))) => JVal::Array(vec![JVal::String(s.clone())]),
            (false, None) => JVal::Null,
            (false, Some(ParseValue::String(s))) => JVal::String(s.clone()),
            (false, Some(ParseValue::MultiString(items))) => items
                .first()
                .cloned()
                .map(JVal::String)
                .unwrap_or(JVal::Null),
            (_, Some(other)) => parse_value_to_jval(other),
        };
        args_map.insert(key, val);
    }
    for (arg, val) in &parsed.args {
        let key = nusage_model::identifier(&arg.name).key;
        args_map
            .entry(key)
            .or_insert_with(|| parse_value_to_jval(val));
    }

    let mut flags_map = serde_json::Map::new();
    // Collect flags visible on the selected command (plus root globals if subcommand was selected).
    for spec_flag in spec
        .cmd
        .flags
        .iter()
        .filter(|f| f.global)
        .chain(&parsed.cmd.flags)
    {
        let key = nusage_model::identifier(&spec_flag.name).key;
        let found = parsed
            .flags
            .iter()
            .find(|(f, _)| f.name == spec_flag.name)
            .map(|(_, v)| v);
        let val = if spec_flag.count {
            match found {
                Some(ParseValue::MultiBool(each)) => JVal::from(each.len() as i64),
                Some(ParseValue::Bool(on)) => JVal::from(i64::from(*on)),
                _ => JVal::from(0),
            }
        } else if spec_flag.arg.is_none() {
            match found {
                Some(ParseValue::Bool(on)) => JVal::Bool(*on),
                Some(ParseValue::MultiBool(each)) => JVal::Bool(each.iter().any(|b| *b)),
                _ => JVal::Bool(false),
            }
        } else if spec_flag.var {
            match found {
                Some(ParseValue::MultiString(items)) => {
                    JVal::Array(items.iter().cloned().map(JVal::String).collect())
                }
                Some(ParseValue::String(s)) => JVal::Array(vec![JVal::String(s.clone())]),
                _ => JVal::Array(Vec::new()),
            }
        } else {
            match found {
                Some(ParseValue::String(s)) => JVal::String(s.clone()),
                Some(ParseValue::MultiString(items)) => items
                    .first()
                    .cloned()
                    .map(JVal::String)
                    .unwrap_or(JVal::Null),
                Some(other) => parse_value_to_jval(other),
                None => JVal::Null,
            }
        };
        flags_map.insert(key, val);
    }
    for (flag, val) in &parsed.flags {
        let key = nusage_model::identifier(&flag.name).key;
        flags_map
            .entry(key)
            .or_insert_with(|| parse_value_to_jval(val));
    }

    let mut bound = serde_json::Map::new();
    bound.insert(
        "cmd".into(),
        JVal::Array(cmd_words.iter().cloned().map(JVal::String).collect()),
    );
    bound.insert("args".into(), JVal::Object(args_map));
    bound.insert("flags".into(), JVal::Object(flags_map));
    if let Some(ext) = &parsed.external {
        bound.insert(
            "external".into(),
            JVal::Array(ext.iter().cloned().map(JVal::String).collect()),
        );
    }
    bound
}

fn parse_value_to_jval(v: &ParseValue) -> JVal {
    match v {
        ParseValue::String(s) => JVal::String(s.clone()),
        ParseValue::MultiString(items) => {
            JVal::Array(items.iter().cloned().map(JVal::String).collect())
        }
        ParseValue::Bool(b) => JVal::Bool(*b),
        ParseValue::MultiBool(bs) => JVal::from(bs.iter().filter(|b| **b).count() as i64),
    }
}

/// Hydrate a native [`usage::Spec`] from Mise's serialized `usage_spec` JSON so argument parsing uses `usage::parse::Parser` directly with zero hand-rolled parser logic.
pub(crate) fn spec_from_usage_json(val: &JVal, fallback_name: &str) -> Result<Spec, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "task `usage_spec` must be a JSON object".to_string())?;
    let mut spec = Spec::default();
    spec.name = str_field(obj, "name").unwrap_or_else(|| fallback_name.to_string());
    spec.bin = str_field(obj, "bin").unwrap_or_else(|| spec.name.clone());
    spec.about = str_field(obj, "about");
    spec.select = str_field(obj, "select");
    spec.outputs = usage_outputs(obj.get("outputs"))?;
    spec.default_subcommand = str_field(obj, "default_subcommand");
    spec.default_subcommand_flags = bool_field(obj, "default_subcommand_flags").unwrap_or(false);
    spec.default_subcommand_on_empty =
        bool_field(obj, "default_subcommand_on_empty").unwrap_or(false);
    spec.default_subcommand_help = bool_field(obj, "default_subcommand_help").unwrap_or(false);
    spec.unknown_flags = parse_unknown_flags(obj.get("unknown_flags"))?;
    if let Some(cmd_val) = obj.get("cmd") {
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
                SpecOutput::new(str_field(obj, "name").ok_or("missing Usage output name")?);
            output.media_type = str_field(obj, "media_type");
            output.schema = str_field(obj, "schema");
            output.help = str_field(obj, "help");
            output.default = bool_field(obj, "default").unwrap_or(false);
            output.hide = bool_field(obj, "hide").unwrap_or(false);
            output.select = str_field(obj, "select");
            if let Some(framing) = str_field(obj, "framing") {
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
    cmd.name = str_field(obj, "name").unwrap_or_else(|| fallback_name.to_string());
    cmd.select = str_field(obj, "select");
    cmd.outputs = usage_outputs(obj.get("outputs"))?;
    cmd.full_cmd = string_vec(obj.get("full_cmd"));
    cmd.usage = str_field(obj, "usage").unwrap_or_default();
    cmd.aliases = string_vec(obj.get("aliases"));
    cmd.hidden_aliases = string_vec(obj.get("hidden_aliases"));
    cmd.help = str_field(obj, "help");
    cmd.hide = bool_field(obj, "hide").unwrap_or(false);
    cmd.unknown_flags = parse_unknown_flags(obj.get("unknown_flags"))?;
    cmd.subcommand_required = bool_field(obj, "subcommand_required").unwrap_or(false);
    cmd.external_subcommand = bool_field(obj, "external_subcommand").unwrap_or(false);
    cmd.arg_required_else_help = bool_field(obj, "arg_required_else_help").unwrap_or(false);
    cmd.disable_help_flag = bool_field(obj, "disable_help_flag").unwrap_or(false);
    cmd.disable_help_subcommand = bool_field(obj, "disable_help_subcommand").unwrap_or(false);
    cmd.disable_version_flag = bool_field(obj, "disable_version_flag").unwrap_or(false);
    cmd.dont_delimit_trailing_values =
        bool_field(obj, "dont_delimit_trailing_values").unwrap_or(false);
    cmd.args_override_self = bool_field(obj, "args_override_self").unwrap_or(true);
    cmd.subcommand_negates_reqs = bool_field(obj, "subcommand_negates_reqs").unwrap_or(false);
    cmd.args_conflicts_with_subcommands =
        bool_field(obj, "args_conflicts_with_subcommands").unwrap_or(false);
    cmd.subcommand_precedence_over_arg =
        bool_field(obj, "subcommand_precedence_over_arg").unwrap_or(false);
    cmd.allow_missing_positional = bool_field(obj, "allow_missing_positional").unwrap_or(false);
    cmd.restart_token = str_field(obj, "restart_token");
    if let Some(arr) = obj.get("args").and_then(|v| v.as_array()) {
        for a in arr {
            cmd.args.push(arg_from_usage_json(a)?);
        }
    }
    if let Some(arr) = obj.get("flags").and_then(|v| v.as_array()) {
        for f in arr {
            cmd.flags.push(flag_from_usage_json(f)?);
        }
    }
    if let Some(arr) = obj.get("groups").and_then(|v| v.as_array()) {
        for g in arr {
            if let Some(gobj) = g.as_object() {
                let mut group = SpecGroup::new(
                    str_field(gobj, "name").unwrap_or_default(),
                    string_vec(gobj.get("members")),
                );
                group.required = bool_field(gobj, "required").unwrap_or(false);
                group.multiple = bool_field(gobj, "multiple").unwrap_or(false);
                cmd.groups.push(group);
            }
        }
    }
    if let Some(clause_val) = obj.get("clause").filter(|v| !v.is_null())
        && let Some(cobj) = clause_val.as_object()
    {
        let mut clause = SpecClause::default();
        clause.name = str_field(cobj, "name").unwrap_or_default();
        clause.separator = str_field(cobj, "separator");
        clause.usage = str_field(cobj, "usage").unwrap_or_default();
        if let Some(arr) = cobj.get("args").and_then(|v| v.as_array()) {
            for a in arr {
                clause.args.push(arg_from_usage_json(a)?);
            }
        }
        if let Some(arr) = cobj.get("flags").and_then(|v| v.as_array()) {
            for f in arr {
                clause.flags.push(flag_from_usage_json(f)?);
            }
        }
        cmd.clause = Some(clause);
    }
    if let Some(subs) = obj.get("subcommands").and_then(|v| v.as_object()) {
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
    arg.name = str_field(obj, "name").unwrap_or_default();
    arg.sigil = str_field(obj, "sigil");
    arg.value_names = string_vec(obj.get("value_names"));
    arg.usage = str_field(obj, "usage").unwrap_or_else(|| {
        if bool_field(obj, "required").unwrap_or(false) {
            format!("<{}>", arg.name)
        } else {
            format!("[{}]", arg.name)
        }
    });
    arg.help = str_field(obj, "help");
    arg.required = bool_field(obj, "required").unwrap_or(false);
    arg.double_dash = match obj.get("double_dash").and_then(|v| v.as_str()) {
        Some(s) if s.eq_ignore_ascii_case("automatic") => SpecDoubleDashChoices::Automatic,
        Some(s) if s.eq_ignore_ascii_case("required") => SpecDoubleDashChoices::Required,
        Some(s) if s.eq_ignore_ascii_case("preserve") => SpecDoubleDashChoices::Preserve,
        _ => SpecDoubleDashChoices::Optional,
    };
    arg.var = bool_field(obj, "var").unwrap_or(false);
    arg.var_min = usize_field(obj, "var_min");
    arg.var_max = usize_field(obj, "var_max");
    arg.delimiter = str_field(obj, "delimiter").and_then(|s| s.chars().next());
    arg.allow_negative_numbers = bool_field(obj, "allow_negative_numbers").unwrap_or(false);
    arg.value_terminator = str_field(obj, "value_terminator");
    arg.hide = bool_field(obj, "hide").unwrap_or(false);
    arg.conflicts = string_vec(obj.get("conflicts"));
    arg.requires = string_vec(obj.get("requires"));
    arg.required_if = string_vec(obj.get("required_if"));
    arg.required_if_eq = required_if_eq_vec(obj.get("required_if_eq"));
    arg.required_if_eq_all = required_if_eq_vec(obj.get("required_if_eq_all"));
    arg.required_unless = string_vec(obj.get("required_unless"));
    arg.required_unless_all = string_vec(obj.get("required_unless_all"));
    arg.default = string_vec(obj.get("default"));
    if let Some(choices_val) = obj.get("choices").filter(|v| !v.is_null()) {
        arg.choices = Some(
            serde_json::from_value::<SpecChoices>(choices_val.clone()).map_err(|err| {
                format!("invalid choices in usage_spec arg `{}`: {err}", arg.name)
            })?,
        );
    }
    arg.validate = str_field(obj, "validate");
    arg.validate_error = str_field(obj, "validate_error");
    arg.env = str_field(obj, "env");
    arg.env_fallback = string_vec(obj.get("env_fallback"));
    arg.deprecated_env = string_vec(obj.get("deprecated_env"));
    Ok(arg)
}

fn flag_from_usage_json(val: &JVal) -> Result<SpecFlag, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "usage_spec flag must be a JSON object".to_string())?;
    let mut flag = SpecFlag::default();
    flag.name = str_field(obj, "name").unwrap_or_default();
    flag.usage = str_field(obj, "usage").unwrap_or_default();
    flag.help = str_field(obj, "help");
    flag.short = char_vec(obj.get("short"));
    flag.hidden_short_aliases = char_vec(obj.get("hidden_short_aliases"));
    flag.long = string_vec(obj.get("long"));
    flag.hidden_aliases = string_vec(obj.get("hidden_aliases"));
    flag.required = bool_field(obj, "required").unwrap_or(false);
    flag.required_if = string_vec(obj.get("required_if"));
    flag.required_if_eq = required_if_eq_vec(obj.get("required_if_eq"));
    flag.required_if_eq_all = required_if_eq_vec(obj.get("required_if_eq_all"));
    flag.required_unless = string_vec(obj.get("required_unless"));
    flag.required_unless_all = string_vec(obj.get("required_unless_all"));
    flag.var = bool_field(obj, "var").unwrap_or(false);
    flag.var_min = usize_field(obj, "var_min");
    flag.var_max = usize_field(obj, "var_max");
    flag.hide = bool_field(obj, "hide").unwrap_or(false);
    flag.global = bool_field(obj, "global").unwrap_or(false);
    flag.count = bool_field(obj, "count").unwrap_or(false);
    if let Some(arg_val) = obj.get("arg").filter(|v| !v.is_null()) {
        flag.arg = Some(arg_from_usage_json(arg_val)?);
    }
    flag.default = string_vec(obj.get("default"));
    flag.negate = str_field(obj, "negate");
    flag.overrides = string_vec(obj.get("overrides"));
    flag.conflicts = string_vec(obj.get("conflicts"));
    flag.requires = string_vec(obj.get("requires"));
    flag.requires_if = requires_if_vec(obj.get("requires_if"));
    flag.default_if = default_if_vec(obj.get("default_if"));
    flag.exclusive = bool_field(obj, "exclusive").unwrap_or(false);
    flag.require_equals = bool_field(obj, "require_equals").unwrap_or(false);
    flag.value_optional = bool_field(obj, "value_optional").unwrap_or(false);
    flag.bool_value = bool_field(obj, "bool_value").unwrap_or(false);
    flag.default_missing = str_field(obj, "default_missing");
    flag.env = str_field(obj, "env");
    flag.env_fallback = string_vec(obj.get("env_fallback"));
    flag.deprecated_env = string_vec(obj.get("deprecated_env"));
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

fn str_field(obj: &serde_json::Map<String, JVal>, key: &str) -> Option<String> {
    obj.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn bool_field(obj: &serde_json::Map<String, JVal>, key: &str) -> Option<bool> {
    obj.get(key).and_then(|v| v.as_bool())
}

fn usize_field(obj: &serde_json::Map<String, JVal>, key: &str) -> Option<usize> {
    obj.get(key)
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok())
}

fn string_vec(val: Option<&JVal>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn char_vec(val: Option<&JVal>) -> Vec<char> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().and_then(|s| s.chars().next()))
                .collect()
        })
        .unwrap_or_default()
}

fn required_if_eq_vec(val: Option<&JVal>) -> Vec<SpecRequiredIfEq> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    Some(SpecRequiredIfEq {
                        selector: str_field(o, "selector")?,
                        value: str_field(o, "value")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn requires_if_vec(val: Option<&JVal>) -> Vec<SpecRequiresIf> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    Some(SpecRequiresIf {
                        value: str_field(o, "value")?,
                        requires: str_field(o, "requires")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn default_if_vec(val: Option<&JVal>) -> Vec<SpecDefaultIf> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let o = item.as_object()?;
                    Some(SpecDefaultIf {
                        selector: str_field(o, "selector")?,
                        when: str_field(o, "when"),
                        value: str_field(o, "value")?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}
