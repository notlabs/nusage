//! Static effect/requirement audit + invocation-time partial evaluation (`nus plan`).
//!
//! Combines host-supplied [`MiseContext`] (or live `mise tasks info --json` when resolving an active Mise task by name), authoritative Usage argument binding (`usage::parse::Parser` and `interpret::parse`), `nusage-spec` (`nusage-effect`, `nusage-require`, `nusage-input`, `nusage-error`, `.http.kdl`), and `nusage-nu::plan::plan_script` (native `nu_protocol::ast` Phase A audit + Phase B tri-state `Analysis` & residual emitter).
//!
//! Mise owns task activation, discovery, and `run` template expansion; `nusage` never scans `.config/mise` TOML files privately or scrapes shell/Tera `run` lines for helpers or vars.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use nu_protocol::Value;
use nusage_model::Framing as ModelFraming;
use nusage_nu::plan::{
    EffectCatalog, InputTypeCheck, MiseContext, MiseContextKind, MiseTaskContext, MiseTool,
    PipelineInput, PlanInput, PlanReport, RequirementEntry, check_decoded_input_type, plan_script,
};
use nusage_spec::{Diagnostic, Texts};
use serde_json::Value as JVal;
use usage::parse::{ParseOutput, ParseValue};
use usage::{
    Spec, SpecArg, SpecChoices, SpecClause, SpecCommand, SpecDefaultIf, SpecDoubleDashChoices,
    SpecFlag, SpecGroup, SpecOutput, SpecRequiredIfEq, SpecRequiresIf, UnknownFlags,
};

/// Options controlling [`plan`].
#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    /// Additional `.usage.kdl` effect/requirement/error catalog files to load.
    pub specs: Vec<PathBuf>,
    /// Additional declared tool names on top of host/workspace mise `[tools]`.
    pub tools: Vec<String>,
    /// Concrete `$env` overrides (`key=value`, parsed as JSON when valid, else string).
    pub vars: BTreeMap<String, JVal>,
    /// Explicit capabilities supplied by the host (discharges `nusage-require`, never erases `nusage-effect`).
    pub capabilities: Vec<String>,
    /// Optional explicit JSON object for `$usage` / `main` bindings.
    pub args_json: Option<serde_json::Map<String, JVal>>,
    /// Explicit pipeline input (`Absent` vs `Present { value }`, where `value` may be `null`).
    pub pipeline_input: PipelineInput,
    /// Concrete CLI arguments to bind via authoritative Usage (`task.usage_spec` or `interpret::parse`).
    pub cli_args: Vec<String>,
    /// Explicit workspace root override.
    pub workspace_root: Option<PathBuf>,
    /// Authoritative host-supplied Mise activation context (`--context` / `--context-json`).
    /// When provided, `nusage` validates target identity against it and never re-discovers Mise state.
    pub context: Option<MiseContext>,
}

const TASK_INFO_KEYS: &[&str] = &[
    "name",
    "aliases",
    "tags",
    "description",
    "source",
    "config_sources",
    "depends",
    "depends_post",
    "daemons",
    "secrets",
    "wait_for",
    "env",
    "dir",
    "hide",
    "global",
    "raw",
    "interactive",
    "sources",
    "outputs",
    "cache",
    "shell",
    "skip_if",
    "lock",
    "quiet",
    "silent",
    "tools",
    "usage",
    "timeout",
    "run",
    "args",
    "file",
    "usage_spec",
    "history",
    "template",
];

const TEMPLATE_ONLY_KEYS: &[&str] = &["mise_env", "tools", "config_root"];
const TEMPLATE_ALLOWED_KEYS: &[&str] = &[
    "mise_env",
    "tools",
    "config_root",
    "cwd",
    "vars",
    "env",
    "mise_bin",
    "mise_pid",
    "mise_config_dir",
    "xdg_cache_home",
    "xdg_config_home",
    "xdg_state_home",
    "xdg_data_home",
    "system_brew_prefix",
];
const EXPLICIT_ONLY_KEYS: &[&str] = &[
    "kind",
    "task",
    "active_profiles",
    "active_fragments",
    "selected_tools",
    "capabilities",
    "workspace_root",
    "nu_lib_dirs",
    "usage_specs",
    "templates",
    "task_types",
    "mount_outputs",
];

fn validate_task_info_object(obj: &serde_json::Map<String, JVal>) -> Result<(), String> {
    match obj.get("name").and_then(|v| v.as_str()) {
        Some(name) if !name.trim().is_empty() => {}
        _ => return Err("Mise task info `name` must be a non-empty string".into()),
    }
    let mixed: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| {
            EXPLICIT_ONLY_KEYS.contains(k)
                || matches!(*k, "mise_env" | "config_root" | "cwd" | "vars")
        })
        .collect();
    if !mixed.is_empty() {
        return Err(format!(
            "ambiguous context JSON: combines native Mise task info (`name`) with template/explicit context field(s) ({}); supply one context shape",
            mixed.join(", ")
        ));
    }
    for key in obj.keys() {
        if !TASK_INFO_KEYS.contains(&key.as_str()) {
            return Err(format!("unsupported field `{key}` in Mise task info JSON"));
        }
    }
    if let Some(env_val) = obj.get("env")
        && !env_val.is_array()
        && !env_val.is_null()
    {
        return Err(
            "Mise task info `env` must be an array (native `mise tasks info --json` shape), not a full environment map"
                .into(),
        );
    }
    if let Some(tools_val) = obj.get("tools")
        && !tools_val.is_null()
    {
        let Some(tools_obj) = tools_val.as_object() else {
            return Err("Mise task info `tools` must be a JSON object mapping tool names to version strings".into());
        };
        for (tool_name, ver_val) in tools_obj {
            if tool_name.trim().is_empty() {
                return Err("Mise task info `tools` keys must be non-empty strings".into());
            }
            match ver_val {
                JVal::String(s) if !s.trim().is_empty() => {}
                JVal::Object(_) => {
                    return Err(format!(
                        "ambiguous context JSON: Mise task info `tools.{tool_name}` must be a version string (`tools.<name>` objects with `version`/`path` belong to native Mise template context, not task info)"
                    ));
                }
                _ => {
                    return Err(format!(
                        "Mise task info `tools.{tool_name}` must be a non-empty version string"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn parse_template_context_object(
    obj: &serde_json::Map<String, JVal>,
) -> Result<MiseContext, String> {
    let explicit_overlap: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| EXPLICIT_ONLY_KEYS.contains(k))
        .collect();
    if !explicit_overlap.is_empty() {
        let tpl_keys: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|k| TEMPLATE_ONLY_KEYS.contains(k))
            .collect();
        return Err(format!(
            "ambiguous context JSON: combines native Mise template context field(s) ({}) with explicit nusage context field(s) ({}); supply one context shape",
            tpl_keys.join(", "),
            explicit_overlap.join(", ")
        ));
    }
    for key in obj.keys() {
        if !TEMPLATE_ALLOWED_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "unsupported field `{key}` in native Mise template context"
            ));
        }
    }

    let binding = crate::mise_host::project(obj.clone())?;
    if binding.is_empty() {
        return Err("Mise template context supplies no execution fields".into());
    }

    let mut active_profiles = Vec::new();
    if let Some(mise_env) = obj.get("mise_env") {
        match mise_env {
            JVal::Null => {}
            JVal::Array(items) => {
                for item in items {
                    let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) else {
                        return Err(
                            "invalid `mise_env` in native Mise template context: every profile must be a non-empty string"
                                .into(),
                        );
                    };
                    active_profiles.push(s.to_string());
                }
            }
            _ => {
                return Err(
                    "invalid `mise_env` in native Mise template context: expected `null` or an array of profile strings"
                        .into(),
                );
            }
        }
    }

    let mut selected_tools = BTreeMap::new();
    if let Some(tools_val) = obj.get("tools") {
        let Some(tools_obj) = tools_val.as_object() else {
            return Err(
                "invalid `tools` in native Mise template context: expected an object mapping tool names to `{version, path?}`"
                    .into(),
            );
        };
        for (name, entry) in tools_obj {
            if name.trim().is_empty() {
                return Err(
                    "invalid `tools` in native Mise template context: tool names must be non-empty"
                        .into(),
                );
            }
            if !entry.is_object() {
                return Err(format!(
                    "invalid `tools.{name}` in native Mise template context: expected an object with `version` (and optional `path`)"
                ));
            }
            let tool: MiseTool = serde_json::from_value(entry.clone()).map_err(|err| {
                format!("invalid `tools.{name}` in native Mise template context: {err}")
            })?;
            if tool.version.trim().is_empty() {
                return Err(format!(
                    "invalid `tools.{name}.version` in native Mise template context: must be a non-empty string"
                ));
            }
            if let Some(ref path) = tool.path
                && path.as_os_str().is_empty()
            {
                return Err(format!(
                    "invalid `tools.{name}.path` in native Mise template context: must be a non-empty path"
                ));
            }
            selected_tools.insert(name.clone(), tool);
        }
    }

    let workspace_root = match binding.get("config_root") {
        None => None,
        Some(JVal::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s)),
        Some(_) => {
            return Err(
                "invalid `config_root` in native Mise template context: expected a non-empty path string"
                    .into(),
            );
        }
    };

    let cwd = match obj.get("cwd") {
        None => None,
        Some(JVal::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s)),
        Some(_) => {
            return Err(
                "invalid `cwd` in native Mise template context: expected a non-empty path string"
                    .into(),
            );
        }
    };

    let mut vars = BTreeMap::new();
    if let Some(vars_val) = obj.get("vars") {
        let Some(vars_obj) = vars_val.as_object() else {
            return Err(
                "invalid `vars` in native Mise template context: expected a JSON object".into(),
            );
        };
        for (k, v) in vars_obj {
            vars.insert(k.clone(), v.clone());
        }
    }

    Ok(MiseContext {
        kind: Some(MiseContextKind::TemplateContext),
        binding: Some(binding),
        active_profiles,
        selected_tools,
        workspace_root,
        cwd,
        vars,
        ..MiseContext::default()
    })
}

/// Parse one of three host context formats.
///
/// 1. Native `mise tasks info --json <task>` task info (`kind = "task_info"`),
/// 2. Selected native Mise template fields and optional task execution fields in `env` (`kind = "template_context"`), and
/// 3. Explicit nusage `MiseContext` (`kind = "explicit"`).
///
/// Rejects empty objects, full `env` dumps, unknown fields, malformed tool/profile entries, and ambiguous mixes across shapes instead of silently treating them as empty.
pub fn parse_context_json(raw: &str) -> Result<MiseContext, String> {
    let val: JVal =
        serde_json::from_str(raw).map_err(|err| format!("invalid context JSON: {err}"))?;
    let Some(obj) = val.as_object() else {
        return Err("context JSON must be an object".into());
    };
    if obj.is_empty() {
        return Err(
            "context JSON object is empty; supply a native Mise task info (`name`), selected native Mise template context (`mise_env`, `tools`, `config_root`, `cwd`, `vars`), or explicit nusage context fields"
                .into(),
        );
    }

    if obj.contains_key("name") {
        validate_task_info_object(obj)?;
        let task: MiseTaskContext = serde_json::from_value(val)
            .map_err(|err| format!("invalid Mise task info JSON: {err}"))?;
        let active_fragments = task.config_sources.clone();
        let cwd = task.dir.clone();
        let selected_tools = task
            .tools
            .iter()
            .map(|(k, v)| (k.clone(), MiseTool::version(v.clone())))
            .collect();
        return Ok(MiseContext {
            kind: Some(MiseContextKind::TaskInfo),
            task: Some(task),
            active_fragments,
            selected_tools,
            cwd,
            ..MiseContext::default()
        });
    }

    // A selected subset can be as small as `vars` or `cwd`, both of which also occur
    // in the explicit host representation.
    if obj
        .keys()
        .all(|k| TEMPLATE_ALLOWED_KEYS.contains(&k.as_str()))
        || obj.keys().any(|k| TEMPLATE_ONLY_KEYS.contains(&k.as_str()))
        || obj.contains_key("env")
    {
        return parse_template_context_object(obj);
    }

    if let Some(task_val) = obj.get("task").filter(|v| !v.is_null()) {
        let Some(task_obj) = task_val.as_object() else {
            return Err("explicit `MiseContext.task` must be a JSON object".into());
        };
        validate_task_info_object(task_obj)?;
    }

    let mut ctx: MiseContext = serde_json::from_value(val)
        .map_err(|err| format!("invalid explicit MiseContext JSON: {err}"))?;
    if let Some(kind) = ctx.kind
        && kind != MiseContextKind::Explicit
    {
        return Err(format!(
            "explicit MiseContext JSON cannot declare `kind`: `{}`",
            kind.as_str()
        ));
    }
    ctx.kind = Some(MiseContextKind::Explicit);
    Ok(ctx)
}

/// Analyze and partially evaluate a Nushell script path (or an active colon-scoped Mise task name).
pub fn plan(target: &Path, options: &PlanOptions) -> Result<PlanReport, Diagnostic> {
    let cwd = std::env::current_dir()
        .map_err(|err| Diagnostic::new(target, format!("cannot read cwd: {err}")))?;

    let explicit_context = options.context.clone();
    let has_explicit_context = explicit_context.is_some();

    let mut context = explicit_context.unwrap_or_default();
    if has_explicit_context && context.kind.is_none() {
        context.kind = Some(MiseContextKind::Explicit);
    }
    if context.active_profiles.is_empty()
        && !has_explicit_context
        && let Ok(env_str) = std::env::var("MISE_ENV")
    {
        context.active_profiles = env_str
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }

    let initial_ws_root = options
        .workspace_root
        .clone()
        .or_else(|| context.workspace_root.clone())
        .or_else(|| context.task.as_ref().and_then(|t| t.dir.clone()));

    let target_is_file = target.is_file();

    // 1. Validate identity when an explicit `MiseTaskContext` was supplied, OR resolve an active
    //    Mise task directly via Mise (`mise tasks info --json <task>`). Never fall back to private
    //    Mise TOML rediscovery.
    if target_is_file {
        let target_abs =
            std::path::absolute(target).map_err(|err| Diagnostic::new(target, err.to_string()))?;
        if let Some(ref task) = context.task {
            let task_base = task
                .dir
                .as_deref()
                .or(initial_ws_root.as_deref())
                .unwrap_or(&cwd);
            let Some(ref task_file) = task.file else {
                return Err(Diagnostic::new(
                    target,
                    format!(
                        "context task mismatch: requested script `{}`, but supplied Mise context describes run-backed task `{}` which has no backing `file`",
                        target_abs.display(),
                        task.name
                    ),
                ));
            };
            let task_abs = resolve_against(task_file, task_base);
            if !same_path(&target_abs, &task_abs) {
                return Err(Diagnostic::new(
                    target,
                    format!(
                        "context task mismatch: requested script `{}`, but supplied Mise context task `{}` backs `{}`",
                        target_abs.display(),
                        task.name,
                        task_abs.display()
                    ),
                ));
            }
        }
    } else {
        let task_name = target
            .to_str()
            .ok_or_else(|| Diagnostic::new(target, "target name is not valid UTF-8"))?;
        if let Some(ref task) = context.task {
            let matches_name =
                task.name == task_name || task.aliases.iter().any(|alias| alias == task_name);
            if !matches_name {
                return Err(Diagnostic::new(
                    target,
                    format!(
                        "context task mismatch: requested task `{task_name}`, but supplied Mise context describes `{}`",
                        task.name
                    ),
                ));
            }
        } else if has_explicit_context {
            let kind_label = context
                .kind
                .map(MiseContextKind::as_str)
                .unwrap_or("explicit");
            return Err(Diagnostic::new(
                target,
                format!(
                    "context task missing: requested task `{task_name}`, but supplied `{kind_label}` context contains no task definition (supply a native `mise tasks info --json` object or an explicit context with `task`)"
                ),
            ));
        } else {
            let probe_dir = initial_ws_root.as_deref().unwrap_or(&cwd);
            match query_mise_task_info(task_name, probe_dir) {
                MiseQuery::Found(task) => {
                    context.kind = Some(MiseContextKind::TaskInfo);
                    for (k, v) in &task.tools {
                        context
                            .selected_tools
                            .entry(k.clone())
                            .or_insert_with(|| MiseTool::version(v.clone()));
                    }
                    context.task = Some(*task);
                }
                MiseQuery::NotFound(detail) => {
                    return Err(Diagnostic::new(
                        target,
                        format!("not an existing script file or active mise task ({detail})"),
                    ));
                }
                MiseQuery::Unavailable => {
                    return Err(Diagnostic::new(
                        target,
                        format!(
                            "cannot resolve Mise task `{task_name}`: `mise` is not available on PATH and no `--context`/`--context-json` was supplied"
                        ),
                    ));
                }
            }
        }
    }

    // Never use the caller's task context for another dispatch or when an explicit
    // context was supplied. Describing a task alone does not bind its execution fields.
    if !has_explicit_context
        && let Some(binding) =
            crate::mise_host::task_binding().map_err(|why| Diagnostic::new(target, why))?
        && context.task.as_ref().is_none_or(|task| {
            binding
                .get("task")
                .and_then(|t| t.get("name"))
                .and_then(JVal::as_str)
                == Some(task.name.as_str())
        })
    {
        context.binding = Some(binding);
    }

    let workspace_root = initial_ws_root
        .or_else(|| context.task.as_ref().and_then(|t| t.dir.clone()))
        .or_else(|| {
            target_is_file.then(|| {
                std::path::absolute(target)
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| cwd.clone())
            })
        });

    let mut external_requirements: Vec<RequirementEntry> = Vec::new();
    let mut external_unsupported: Vec<String> = Vec::new();

    // 2. Resolve backing script (only when target is a file or Mise explicitly gave `task.file`)
    //    and bind public CLI arguments through authoritative Usage before analyzing.
    let (mut script_opt, task_bound_args) = if let Some(ref task) = context.task {
        let task_base = task
            .dir
            .as_deref()
            .or(workspace_root.as_deref())
            .unwrap_or(&cwd);
        let bound_from_usage = if options.args_json.is_some() {
            None
        } else if task.usage_spec.is_some() {
            Some(bind_mise_task_args(
                task,
                &options.cli_args,
                &context.mount_outputs,
            )?)
        } else if task.file.is_none() {
            if !options.cli_args.is_empty() {
                return Err(Diagnostic::new(
                    Path::new(&task.name),
                    format!(
                        "Mise task `{}` has no `usage_spec` in supplied context to bind arguments",
                        task.name
                    ),
                ));
            }
            Some(empty_usage_bindings())
        } else {
            None
        };

        if let Some(ref f) = task.file {
            let abs = resolve_against(f, task_base);
            if !abs.is_file() {
                return Err(Diagnostic::new(
                    &abs,
                    format!("mise task `{}` references missing file", task.name),
                ));
            }
            (Some(abs), bound_from_usage)
        } else {
            // Declarative / run-backed Mise task (`file: null`). Mise owns shell/Tera expansion
            // and task-graph execution; expose missing expansion explicitly without scraping `run`.
            if !task.run.is_empty() {
                external_requirements.push(RequirementEntry {
                    capability: "mise:run-expansion".into(),
                    env: None,
                    source: Some(format!("mise:task:{}", task.name)),
                    detail: Some(format!(
                        "Mise task `{}` is defined via `run` command(s) without an expanded backing script; Mise owns template expansion and command dispatch",
                        task.name
                    )),
                    line: 1,
                });
                external_unsupported.push(format!(
                    "Mise task `{}` executes `run` command(s) whose shell/Tera expansion is owned by Mise (no backing `file` script was supplied in context)",
                    task.name
                ));
            } else {
                external_requirements.push(RequirementEntry {
                    capability: "mise:task-body".into(),
                    env: None,
                    source: Some(format!("mise:task:{}", task.name)),
                    detail: Some(format!(
                        "Mise task `{}` has neither `file` nor `run` in supplied context (task-graph execution is owned by Mise)",
                        task.name
                    )),
                    line: 1,
                });
                external_unsupported.push(format!(
                    "Mise task `{}` has neither `file` nor `run` in supplied context (task-graph execution is owned by Mise)",
                    task.name
                ));
            }
            (None, bound_from_usage)
        }
    } else if target_is_file {
        let abs =
            std::path::absolute(target).map_err(|err| Diagnostic::new(target, err.to_string()))?;
        (Some(abs), None)
    } else {
        return Err(Diagnostic::new(
            target,
            "not an existing script file or active mise task",
        ));
    };

    // 3. Build catalog, declared tools, nu_lib_dirs, and env/vars strictly from authoritative
    //    host context, active process environment (when no isolated context was supplied), and
    //    explicit CLI overrides — zero private Mise TOML discovery.
    let mut catalog = EffectCatalog::with_defaults();
    let mut declared_tools: Vec<String> = vec!["mise".into(), "nu".into()];
    let mut tool_specs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut nu_lib_dirs: Vec<PathBuf> = Vec::new();

    for spec_path in &context.usage_specs {
        catalog.load_spec_file(spec_path);
    }
    for dir in &context.nu_lib_dirs {
        if !nu_lib_dirs.contains(dir) {
            nu_lib_dirs.push(dir.clone());
        }
    }
    if !has_explicit_context && let Some(raw_dirs) = std::env::var_os("NU_LIB_DIRS") {
        for dir in std::env::split_paths(&raw_dirs) {
            if !dir.as_os_str().is_empty() && !nu_lib_dirs.contains(&dir) {
                nu_lib_dirs.push(dir);
            }
        }
    }
    for (k, tool) in &context.selected_tools {
        for bin in nusage_spec::mise::normalize_mise_tool(k) {
            if !declared_tools.contains(&bin) {
                declared_tools.push(bin.clone());
            }
            tool_specs.insert(bin, (k.clone(), tool.version.clone()));
        }
    }
    if let Some(ref task) = context.task {
        for (k, ver) in &task.tools {
            for bin in nusage_spec::mise::normalize_mise_tool(k) {
                if !declared_tools.contains(&bin) {
                    declared_tools.push(bin.clone());
                }
                tool_specs.insert(bin, (k.clone(), ver.clone()));
            }
        }
    }

    // Overlay exact installed versions from `NUS_TOOLS` (NUON record `{tool: "ver"}`) when no
    // isolated explicit context was passed.
    if !has_explicit_context
        && let Ok(raw_tools) = std::env::var(crate::modules::TOOLS)
        && let Ok(val) = nuon::from_nuon(&raw_tools, None)
        && let Ok(rec) = val.as_record()
    {
        for (k, v) in rec.iter() {
            if let Ok(ver) = v.as_str() {
                for bin in nusage_spec::mise::normalize_mise_tool(k) {
                    let spec_key = tool_specs
                        .get(&bin)
                        .map(|(sk, _)| sk.clone())
                        .unwrap_or_else(|| k.clone());
                    tool_specs.insert(bin, (spec_key, ver.to_string()));
                }
            }
        }
    }

    for spec_path in &options.specs {
        catalog.load_spec_file(spec_path);
    }
    for tool in &options.tools {
        if let Some((key, ver)) = tool.split_once('=') {
            for bin in nusage_spec::mise::normalize_mise_tool(key) {
                if !declared_tools.contains(&bin) {
                    declared_tools.push(bin.clone());
                }
                tool_specs.insert(bin, (key.to_string(), ver.to_string()));
            }
        } else if !declared_tools.contains(tool) {
            declared_tools.push(tool.clone());
        }
    }

    let read_source = |path: &Path| {
        std::fs::read_to_string(path)
            .map_err(|err| Diagnostic::new(path, format!("cannot read: {err}")))
    };
    let mut source = script_opt
        .as_deref()
        .map(read_source)
        .transpose()?
        .unwrap_or_default();

    let explicit_spec_ctx = if has_explicit_context {
        let mut spec_ctx = context.spec_context();
        if let Some(ref script) = script_opt
            && let Some((tpl_name, _)) = nusage_spec::script_mise_extends(&source)
            && !spec_ctx.templates.contains_key(&tpl_name)
            && let Some(ref task) = context.task
            && let Some(ref usage_spec_json) = task.usage_spec
            && let Ok(tpl) = crate::mise_host::template_from_usage_spec_json(
                script,
                &source,
                usage_spec_json,
                &task.name,
                None,
            )
        {
            spec_ctx.templates.insert(tpl_name, tpl);
        }
        Some(spec_ctx)
    } else {
        None
    };

    // A file task runs the actual nusage script with the original argv. Its
    // Usage annotations supply types absent from Mise's public task JSON.
    // A run-backed task instead owns its binding and may call a different CLI.
    let is_script = script_opt.as_deref().is_some_and(|script| {
        crate::calls::names_nusage(&source) || crate::calls::has_script_parent(script)
    });
    let mut selected = None;
    let mut usage = None;
    let mut args = if let Some(ref explicit) = options.args_json {
        explicit.clone()
    } else if let Some(task_args) = task_bound_args
        && !(is_script
            && context
                .task
                .as_ref()
                .is_some_and(|task| task.file.is_some()))
    {
        task_args
    } else if let Some(ref script) = script_opt
        && is_script
    {
        let (parsed, command) =
            crate::interpret::route_offline(script, &options.cli_args, explicit_spec_ctx.as_ref())?;
        match parsed {
            crate::Parsed::Record(val) => {
                selected = command;
                let fields = usage_json(script, &val)?;
                usage = Some(val);
                fields
            }
            crate::Parsed::Rejected(why) => {
                return Err(Diagnostic::new(script, format!("invalid arguments: {why}")));
            }
            crate::Parsed::Help(page) => {
                return Err(Diagnostic::new(
                    script,
                    format!("help requested instead of a runnable invocation:\n{page}"),
                ));
            }
        }
    } else {
        empty_usage_bindings()
    };

    // A reified invocation already has a canonical command path. Look up that
    // exact body in the script tree, without reconstructing argv or treating
    // the outer Mise task's command as a script subcommand.
    let bound_path = options
        .args_json
        .as_ref()
        .and_then(|record| record.get("cmd"));
    if selected.is_none()
        && (options.args_json.is_some()
            || matches!(options.pipeline_input, PipelineInput::Present { .. }))
        && let Some(ref script) = script_opt
        && is_script
    {
        let (root, path) = crate::calls::place_in_tree(script)?;
        let target = if let Some(cmd) = bound_path {
            let words = serde_json::from_value::<Vec<String>>(cmd.clone()).map_err(|_| {
                Diagnostic::new(script, "expected a list of command names in $usage.cmd")
            })?;
            if !words.starts_with(path.words()) {
                return Err(Diagnostic::new(
                    script,
                    "bound $usage.cmd is outside the requested command",
                ));
            }
            nusage_model::CommandPath(words)
        } else {
            path
        };
        let (assembled, tree) =
            crate::route::bound(&root, &target, &Texts::new(), explicit_spec_ctx.as_ref())?;
        let command = tree
            .commands
            .into_iter()
            .find(|c| c.path == target)
            .ok_or_else(|| Diagnostic::new(script, format!("unknown bound command '{target}'")))?;
        selected = Some(crate::interpret::Selected {
            command,
            input: assembled.input(&target),
            argv_checks: None,
        });
    }

    // Analyze the body that owns the selected input contract for both binding paths.
    if let Some(selection) = &selected {
        let run = selection.command.execution.script().ok_or_else(|| {
            Diagnostic::new(
                script_opt.as_deref().unwrap_or(Path::new("<inline>")),
                "bound $usage.cmd must select an invocable command; a subcommand is required",
            )
        })?;
        if options.args_json.is_some() {
            let record = crate::binding::from_json(&selection.command, args)
                .map_err(|why| Diagnostic::new(run, format!("invalid arguments: {why}")))?;
            args = usage_json(run, &record)?;
            usage = Some(record);
        }
        external_unsupported.extend(crate::route::pending(
            &selection.command,
            &args,
            selection.argv_checks.as_deref(),
        ));
        if script_opt.as_deref() != Some(run) {
            source = read_source(run)?;
            script_opt = Some(run.to_path_buf());
        }
    }

    // 5. Validate any supplied `PipelineInput::Present` against the script's declared
    //    `nusage-input` contract using native JSON Schema + native Nushell type semantics
    //    (`Value::is_assignable_to`) BEFORE binding it as `Known` in partial evaluation.
    let mut pipeline = None;
    if let PipelineInput::Present { value } = &options.pipeline_input
        && let Some(ref script) = script_opt
        && let Some(crate::interpret::Selected { command: cmd, .. }) = &selected
    {
        if let Some(ref input) = cmd.input {
            if let Some(schema_text) = input.schema.as_deref() {
                validate_pipeline_input_schema(
                    script,
                    &input.name,
                    input.framing,
                    schema_text,
                    value,
                )?;
            }
            let decoded = decode_input(input, value).map_err(|e| {
                Diagnostic::new(
                    script,
                    format!("invalid pipeline input `{}`: {e}", input.name),
                )
            })?;
            let expected_ty = cmd.input_type();
            match check_decoded_input_type(&decoded, expected_ty.as_str()) {
                InputTypeCheck::Valid => {
                    pipeline = Some(decoded);
                }
                InputTypeCheck::Mismatch { expected, actual } => {
                    return Err(Diagnostic::new(
                        script,
                        format!(
                            "invalid pipeline input `{}`: expected `{expected}`, got `{actual}`",
                            input.name
                        ),
                    ));
                }
                InputTypeCheck::Unprovable(reason) => {
                    external_unsupported.push(reason);
                }
            }
        } else {
            return Err(Diagnostic::new(
                script,
                "invalid pipeline input: script declares no `nusage-input`",
            ));
        }
    }

    let has_context = has_explicit_context
        || context.binding.is_some()
        || context.task.is_some()
        || !context.active_profiles.is_empty()
        || !context.active_fragments.is_empty()
        || !context.capabilities.is_empty()
        || !context.selected_tools.is_empty()
        || context.workspace_root.is_some()
        || context.cwd.is_some();

    let input_validated = pipeline.is_some();
    Ok(plan_script(&PlanInput {
        file: script_opt,
        source,
        invocation: selected.map(|s| nusage_nu::plan::Invocation {
            usage,
            pipeline,
            handler: s.command.execution.handler().map(str::to_owned),
            input: s.input,
            requirements: s.command.requirements,
        }),
        args,
        pipeline_input: options.pipeline_input.clone(),
        input_validated,
        vars: options.vars.clone(),
        capabilities: options.capabilities.clone(),
        context: has_context.then_some(context),
        declared_tools,
        tool_specs,
        nu_lib_dirs,
        workspace_root,
        catalog,
        external_requirements,
        external_unsupported,
    }))
}

/// The report retains the original JSON. The handler sees the converted value.
fn decode_input(input: &nusage_model::StructuredInput, value: &JVal) -> Result<Value, String> {
    let span = nu_protocol::Span::unknown();
    let Some(shape) = input.shape.as_ref().filter(|s| !s.conversions.is_empty()) else {
        return Ok(nusage_plugin::value::from_json(value.clone(), span));
    };
    let decode = |doc: &JVal| nusage_plugin::value::decode_document(doc.clone(), shape);
    if input.framing == ModelFraming::Jsonl {
        let rows = value
            .as_array()
            .ok_or("expected an array of JSON documents")?;
        let values = rows
            .iter()
            .enumerate()
            .map(|(i, row)| decode(row).map_err(|e| format!("item {i}: {e}")))
            .collect::<Result<_, _>>()?;
        Ok(Value::list(values, span))
    } else {
        decode(value)
    }
}

fn validate_pipeline_input_schema(
    script: &Path,
    input_name: &str,
    framing: ModelFraming,
    schema_text: &str,
    value: &JVal,
) -> Result<(), Diagnostic> {
    let schema_val: JVal = serde_json::from_str(schema_text).map_err(|err| {
        Diagnostic::new(
            script,
            format!("invalid JSON Schema on `nusage-input` `{input_name}`: {err}"),
        )
    })?;
    let validator = nushell_schema::validate::Schema::new(&schema_val).map_err(|err| {
        Diagnostic::new(
            script,
            format!("cannot compile JSON Schema on `nusage-input` `{input_name}`: {err}"),
        )
    })?;
    if framing == ModelFraming::Jsonl {
        let Some(items) = value.as_array() else {
            return Err(Diagnostic::new(
                script,
                format!(
                    "invalid pipeline input `{input_name}`: expected JSON array for jsonl framing"
                ),
            ));
        };
        for (idx, item) in items.iter().enumerate() {
            let findings = validator.findings(item);
            if !findings.is_empty() {
                let summary = findings
                    .iter()
                    .map(|f| {
                        if f.path.is_empty() {
                            f.what.clone()
                        } else {
                            format!("{}: {}", f.path, f.what)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(Diagnostic::new(
                    script,
                    format!(
                        "invalid pipeline input `{input_name}` item {idx}: does not match declared schema ({summary})"
                    ),
                ));
            }
        }
    } else {
        let findings = validator.findings(value);
        if !findings.is_empty() {
            let summary = findings
                .iter()
                .map(|f| {
                    if f.path.is_empty() {
                        f.what.clone()
                    } else {
                        format!("{}: {}", f.path, f.what)
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(Diagnostic::new(
                script,
                format!(
                    "invalid pipeline input `{input_name}`: does not match declared schema ({summary})"
                ),
            ));
        }
    }
    Ok(())
}

fn empty_usage_bindings() -> serde_json::Map<String, JVal> {
    let mut m = serde_json::Map::new();
    m.insert("cmd".into(), JVal::Array(Vec::new()));
    m.insert("args".into(), JVal::Object(serde_json::Map::new()));
    m.insert("flags".into(), JVal::Object(serde_json::Map::new()));
    m
}

fn resolve_against(path: &Path, base: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    std::path::absolute(&joined).unwrap_or(joined)
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

enum MiseQuery {
    Found(Box<MiseTaskContext>),
    NotFound(String),
    Unavailable,
}

/// Ask Mise directly for an active task's resolved definition (`mise tasks info --json <name>`), preserving active `MISE_ENV` profiles without guessing from files on disk.
fn query_mise_task_info(task_name: &str, dir: &Path) -> MiseQuery {
    let output = match Process::new("mise")
        .args(["tasks", "info", "--json", task_name])
        .current_dir(dir)
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return MiseQuery::Unavailable,
        Err(err) => return MiseQuery::NotFound(err.to_string()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return MiseQuery::NotFound(if stderr.is_empty() {
            format!("mise exited with {}", output.status)
        } else {
            stderr
        });
    }
    match serde_json::from_slice::<MiseTaskContext>(&output.stdout) {
        Ok(task) => MiseQuery::Found(Box::new(task)),
        Err(err) => MiseQuery::NotFound(format!("invalid `mise tasks info --json` output: {err}")),
    }
}

/// Bind CLI arguments for a Mise task using Usage's own parser (`usage::parse::Parser`) built directly from Mise's resolved `usage_spec` JSON.
/// Rejects missing required arguments, invalid choices, unknown flags, and malformed invocations with Usage's exact diagnostics.
fn bind_mise_task_args(
    task: &MiseTaskContext,
    cli_args: &[String],
    mounts: &std::collections::BTreeMap<String, String>,
) -> Result<serde_json::Map<String, JVal>, Diagnostic> {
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
    argv.push(bin.clone());
    argv.extend(cli_args.iter().cloned());

    let parsed = usage::parse::Parser::new(&spec)
        .without_running_commands()
        .with_mount_outputs(mounts.clone().into_iter().collect())
        .parse(&argv)
        .map_err(|err| {
            Diagnostic::new(Path::new(&task.name), format!("invalid arguments: {err}"))
        })?;

    Ok(parse_output_to_usage_map(&spec, &parsed, &bin))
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
    assert_eq!(records.framing, ModelFraming::Jsonl);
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

/// Parse a `KEY=VALUE` CLI override, decoding JSON primitives (`true`, `false`, `null`, numbers, arrays, objects) when valid and falling back to a plain string.
pub fn parse_kv(raw: &str) -> Result<(String, JVal), String> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(format!("expected KEY=VALUE, got `{raw}`"));
    };
    let val = serde_json::from_str::<JVal>(v).unwrap_or_else(|_| JVal::String(v.to_string()));
    Ok((k.to_string(), val))
}

fn usage_json(script: &Path, record: &Value) -> Result<serde_json::Map<String, JVal>, Diagnostic> {
    let json = nusage_plugin::value::to_json(record)
        .map_err(|err| Diagnostic::new(script, err.to_string()))?;
    let JVal::Object(fields) = json else {
        unreachable!("script bindings are records")
    };
    Ok(fields)
}
