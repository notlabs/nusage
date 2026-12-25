//! Static effect/requirement audit + invocation-time partial evaluation (`nus plan`).
//!
//! Combines host-supplied [`MiseContext`] (or live `mise tasks info --json` when resolving an active Mise task by name), authoritative Usage argument binding (`usage::parse::Parser` and `interpret::parse`), `nusage-spec` (`nusage-effect`, `nusage-require`, `nusage-input`, `nusage-error`, `.http.kdl`), and `nusage-nu::plan::plan_script` (native `nu_protocol::ast` Phase A audit + Phase B tri-state `Analysis` & residual emitter).
//!
//! Mise owns task activation, discovery, and `run` template expansion; `nusage` never scans `.config/mise` TOML files privately or scrapes shell/Tera `run` lines for helpers or vars.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::binding::usage_json;
use nu_protocol::Value;
use nusage_model::Framing as ModelFraming;
use nusage_nu::plan::{
    EffectCatalog, EffectStatus, InputTypeCheck, MiseContext, MiseContextKind, MiseTaskContext,
    MiseTool, PipelineInput, PlanDiagnostic, PlanInput, PlanReport, RequirementEntry,
    check_decoded_input_type, plan_script,
};
use nusage_spec::{CommandPath, Diagnostic, EffectKind, EffectSpec, Texts};
use serde_json::Value as JVal;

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
    /// Whether the target is a public Mise task name, whatever file shares it.
    pub mise: bool,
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
    "retry",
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
    "usage_env",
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

    // An explicit null must never silently resume reading the host environment.
    if obj.get("usage_env").is_some_and(JVal::is_null) {
        return Err("usage_env must be an object mapping environment names to strings".into());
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
    plan_with_draft(target, options, None)
}

pub(crate) fn plan_with_draft(
    target: &Path,
    options: &PlanOptions,
    draft: Option<&crate::explain::Draft>,
) -> Result<PlanReport, Diagnostic> {
    plan_with_draft_in(target, options, draft, None, None)
}

pub(crate) fn plan_with_draft_in(
    target: &Path,
    options: &PlanOptions,
    draft: Option<&crate::explain::Draft>,
    caller_cwd: Option<&Path>,
    caller_env: Option<&BTreeMap<String, String>>,
) -> Result<PlanReport, Diagnostic> {
    let cwd = match caller_cwd {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|err| Diagnostic::new(target, format!("cannot read cwd: {err}")))?,
    };
    let env_var = |name: &str| -> Option<String> {
        match caller_env {
            Some(env) => env.get(name).cloned(),
            None => std::env::var(name).ok(),
        }
    };

    let explicit_context = options.context.clone();
    let has_explicit_context = explicit_context.is_some();

    let mut context = explicit_context.unwrap_or_default();
    if has_explicit_context && context.kind.is_none() {
        context.kind = Some(MiseContextKind::Explicit);
    }
    if context.active_profiles.is_empty()
        && !has_explicit_context
        && let Some(env_str) = env_var("MISE_ENV")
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

    let target_is_file = !options.mise && target.is_file();

    // 1. Validate identity when an explicit `MiseTaskContext` was supplied, OR resolve an active
    //    Mise task directly via Mise (`mise tasks info --json <task>`). Never fall back to private
    //    Mise TOML rediscovery.
    let mut surface = None;
    if target_is_file {
        let target_abs = absolute_in(target, &cwd);
        if let Some(ref task) = context.task {
            let Some(task_abs) = crate::task::backing(task, &cwd) else {
                return Err(Diagnostic::new(
                    target,
                    format!(
                        "context task mismatch: requested script `{}`, but supplied Mise context describes run-backed task `{}` which has no backing `file`",
                        target_abs.display(),
                        task.name
                    ),
                ));
            };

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
        crate::task::single_task(&options.cli_args).map_err(|why| Diagnostic::new(target, why))?;
        let root = initial_ws_root.as_deref().unwrap_or(&cwd);
        let task = crate::task::resolve_in_env(target, options.context.as_ref(), root, caller_env)?;
        // Share the resolved task without promoting live discovery to an
        // authoritative context, which would disable ambient plan inputs.
        if draft.is_some() {
            surface = Some(crate::task_surface::Surface::from_task_in_env(
                target,
                task.clone(),
                options.context.as_ref(),
                root,
                caller_env,
            )?);
        }
        if !has_explicit_context {
            crate::task::activate(&mut context, task);
        }
    }

    let words;
    let cli_args = if let Some(draft) = draft {
        words = draft
            .words_in_env(target, options.context.as_ref(), surface, caller_env)
            .map_err(|why| Diagnostic::new(target, why))?;
        &words
    } else {
        &options.cli_args
    };

    // Never use the caller's task context for another dispatch or when an explicit
    // context was supplied. Describing a task alone does not bind its execution fields.
    if !has_explicit_context
        && let Some(binding) =
            crate::mise_host::task_binding_from(|name| env_var(name).map(std::ffi::OsString::from))
                .map_err(|why| Diagnostic::new(target, why))?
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
                absolute_in(target, &cwd)
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| cwd.clone())
            })
        });

    let mut external_requirements: Vec<RequirementEntry> = Vec::new();
    let mut external_unsupported: Vec<String> = Vec::new();

    // 2. Resolve backing script (only when target is a file or Mise explicitly gave `task.file`)
    //    and bind public CLI arguments through authoritative Usage before analyzing.
    let (mut script_opt, task_bound_args) = if let Some(ref task) = context.task {
        let bound_from_usage = if options.args_json.is_some() {
            None
        } else if task.usage_spec.is_some() {
            let invocation = crate::task::TaskUsage::new(task, cli_args)?;
            let mut facts = context.spec_context();
            if facts.usage_env.is_none()
                && let Some(env) = caller_env
            {
                facts.usage_env = Some(env.clone());
            }
            let parsed = invocation
                .parser(&facts)
                .parse(&invocation.argv)
                .map_err(|why| Diagnostic::new(target, format!("invalid arguments: {why}")))?;
            // A script can contribute types, but cannot discharge task-only validation.
            external_unsupported.extend(
                crate::route::pending_argv(&parsed)
                    .iter()
                    .map(crate::route::Pending::message),
            );
            Some(invocation.bound(&parsed, &facts)?)
        } else if task.file.is_none() {
            if !cli_args.is_empty() {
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

        if let Some(abs) = crate::task::backing(task, workspace_root.as_deref().unwrap_or(&cwd)) {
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
        (Some(absolute_in(target, &cwd)), None)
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
        catalog.load_spec_file(spec_path)?;
    }
    for dir in &context.nu_lib_dirs {
        if !nu_lib_dirs.contains(dir) {
            nu_lib_dirs.push(dir.clone());
        }
    }
    if !has_explicit_context
        && let Some(raw_dirs) = env_var("NU_LIB_DIRS").map(std::ffi::OsString::from)
    {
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
        && let Some(raw_tools) = env_var(crate::modules::TOOLS)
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
        catalog.load_spec_file(spec_path)?;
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
        if let (Some(script), Some(task)) = (&script_opt, &context.task) {
            crate::task::supply_template(&mut spec_ctx, task, script, &source);
        }
        Some(spec_ctx)
    } else {
        None
    };

    let route_spec_ctx = match (&explicit_spec_ctx, caller_env) {
        (Some(ctx), Some(env)) if ctx.usage_env.is_none() => {
            let mut cloned = ctx.clone();
            cloned.usage_env = Some(env.clone());
            Some(cloned)
        }
        (Some(ctx), _) => Some(ctx.clone()),
        (None, Some(env)) => Some(nusage_spec::SpecContext {
            usage_env: Some(env.clone()),
            ..Default::default()
        }),
        (None, None) => None,
    };

    // A file task runs the actual nusage script with the original argv. Its
    // Usage annotations supply types absent from Mise's public task JSON.
    // A run-backed task instead owns its binding and may call a different CLI.
    let is_script = script_opt.as_deref().is_some_and(|script| {
        crate::calls::names_nusage(&source) || crate::calls::has_script_parent(script)
    });
    let mut selected = None;
    let mut usage = None;
    let mut args = if let Some(ref explicit) = options.args_json
        && script_opt.is_none()
        && let Some(task) = &context.task
        && task.usage_spec.is_some()
    {
        let path = explicit
            .get("cmd")
            .map(|cmd| serde_json::from_value(cmd.clone()))
            .transpose()
            .map_err(|_| Diagnostic::new(target, "expected a list of command names in $usage.cmd"))?
            .unwrap_or_default();
        let command = crate::task::TaskUsage::new(task, &[])?
            .command(&context.spec_context(), &nusage_model::CommandPath(path))?;
        let value = crate::binding::from_json(&command, explicit.clone())
            .map_err(|why| Diagnostic::new(target, format!("invalid arguments: {why}")))?;
        let fields = usage_json(target, &value)?;
        external_unsupported.extend(
            crate::route::pending(&command, &fields, None)
                .iter()
                .map(crate::route::Pending::message),
        );
        fields
    } else if let Some(ref explicit) = options.args_json {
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
            crate::interpret::route_offline(script, cli_args, route_spec_ctx.as_ref())?;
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
            crate::route::bound(&root, &target, &Texts::new(), route_spec_ctx.as_ref())?;
        let command = tree
            .commands
            .into_iter()
            .find(|c| c.path == target)
            .ok_or_else(|| Diagnostic::new(script, format!("unknown bound command '{target}'")))?;
        selected = Some(crate::interpret::Selected {
            name: crate::interpret::called(&tree.bin, &command),
            command,
            input: assembled.input(&target),
            output: None,
            argv_checks: None,
        });
    }

    // Analyze the body that owns the selected input contract for both binding paths.
    if let Some(selection) = &mut selected {
        let run = selection
            .command
            .execution
            .script()
            .ok_or_else(|| {
                Diagnostic::new(
                    script_opt.as_deref().unwrap_or(Path::new("<inline>")),
                    "bound $usage.cmd must select an invocable command; a subcommand is required",
                )
            })?
            .to_path_buf();
        if options.args_json.is_some() {
            let record = crate::binding::from_json(&selection.command, args)
                .map_err(|why| Diagnostic::new(&run, format!("invalid arguments: {why}")))?;
            args = usage_json(&run, &record)?;
            usage = Some(record);
        }
        if selection.output.is_none() {
            selection.output =
                crate::script_contract::select_contract_from_args(&selection.command, &args)
                    .map_err(|why| Diagnostic::new(&run, why))?;
        }
        external_unsupported.extend(
            crate::route::pending(&selection.command, &args, selection.argv_checks.as_deref())
                .iter()
                .map(crate::route::Pending::message),
        );
        if script_opt.as_deref() != Some(run.as_path()) {
            source = read_source(&run)?;
            script_opt = Some(run);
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

    let mut callee_sources = BTreeMap::new();
    let parse_source = if let Some(ref script) = script_opt
        && crate::calls::names_nusage(&source)
    {
        let mod_ctx = if has_explicit_context {
            crate::modules::Context::default()
        } else {
            crate::modules::Context::from_env().unwrap_or_default()
        };
        let mut visited = std::collections::HashSet::new();
        let root_key = std::path::absolute(script).unwrap_or_else(|_| script.clone());
        visited.insert(root_key);
        collect_script_preludes(
            script,
            &source,
            &mod_ctx,
            explicit_spec_ctx.as_ref(),
            &nu_lib_dirs,
            &mut catalog,
            &mut callee_sources,
            &mut visited,
        )
    } else {
        source.clone()
    };

    let input_validated = pipeline.is_some();
    let contract_check = selected
        .as_ref()
        .map(|s| (s.command.clone(), s.output.clone()));
    let script_for_check = script_opt.clone();
    let source_for_check = source.clone();
    let parse_source_for_check = parse_source.clone();
    let nu_lib_dirs_for_check = nu_lib_dirs.clone();
    let mut report = plan_script(&PlanInput {
        file: script_opt,
        source: parse_source,
        header_source: Some(source),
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
        callee_sources,
    });
    let declared_effect = contract_check
        .as_ref()
        .and_then(|(cmd, _)| cmd.effect.clone())
        .or_else(|| extract_script_declared_effect(&source_for_check, script_for_check.as_deref()));
    if let Some((cmd, output_contract)) = contract_check {
        let output_diags = if let Some(ref folded) = report.known_output {
            crate::script_contract::check_known_output(&cmd, output_contract.as_ref(), folded, 0)
        } else {
            let exits = nusage_nu::plan::collect_exit_returns(
                &parse_source_for_check,
                &source_for_check,
                script_for_check.as_deref(),
                cmd.execution.handler(),
                &nu_lib_dirs_for_check,
            );
            crate::script_contract::check_static_outputs(&cmd, output_contract.as_ref(), &exits)
        };
        for diag in output_diags {
            let duplicate = report
                .diagnostics
                .iter()
                .any(|d| d.code == diag.code && d.message == diag.message);
            if !duplicate {
                report.diagnostics.push(diag);
            }
        }
    }
    if let Some(ref declared) = declared_effect {
        for diag in verify_declared_effect(declared, &report) {
            let duplicate = report
                .diagnostics
                .iter()
                .any(|d| d.code == diag.code && d.message == diag.message && d.line == diag.line);
            if !duplicate {
                report.diagnostics.push(diag);
            }
        }
    }
    report.refresh_content_digest();
    Ok(report)
}

fn extract_script_declared_effect(source: &str, script: Option<&Path>) -> Option<EffectSpec> {
    let path = script.unwrap_or_else(|| Path::new("<script>"));
    let mut texts = Texts::new();
    texts.insert(path.to_path_buf(), source.to_string());
    if let Ok(sh) = nusage_spec::read_header_in(path, &texts) {
        return sh.effects.get(&CommandPath::root()).cloned();
    }
    None
}

fn effect_violates_declared(
    inferred_kind: EffectKind,
    inferred_authority: &str,
    declared: &EffectSpec,
) -> Option<String> {
    if declared.kind == EffectKind::Unknown || inferred_kind == EffectKind::Pure {
        return None;
    }
    let declared_rank = declared.rank();
    let inferred_rank = inferred_kind.rank(inferred_authority);
    if inferred_rank > declared_rank {
        return Some(format!(
            "inferred `{}` (authority `{}`, rank {inferred_rank}) exceeds declared `#NUSAGE nusage-effect \"{}\"` (authority `{}`, rank {declared_rank})",
            inferred_kind.as_str(),
            inferred_authority,
            declared.kind.as_str(),
            declared.authority,
        ));
    }
    if inferred_rank >= 3 && inferred_authority != declared.authority {
        return Some(format!(
            "inferred `{}` on external authority `{}` does not match declared `#NUSAGE nusage-effect \"{}\"` authority `{}`",
            inferred_kind.as_str(),
            inferred_authority,
            declared.kind.as_str(),
            declared.authority,
        ));
    }
    None
}

fn floor_unspecialized_static_effect(
    command: &str,
    kind: EffectKind,
    authority: &str,
    args_summary: Option<&str>,
) -> (EffectKind, String) {
    if authority == "external-fs" && args_summary.is_some_and(|s| s.contains("<unknown>")) {
        if matches!(
            command,
            "open"
                | "glob"
                | "ls"
                | "path exists"
                | "path type"
                | "path expand"
                | "du"
                | "polars open"
        ) {
            return (EffectKind::Read, "workspace".into());
        }
        if matches!(
            command,
            "save" | "mkdir" | "rm" | "mv" | "cp" | "touch" | "polars save"
        ) {
            return (EffectKind::Write, "workspace".into());
        }
    }
    (kind, authority.to_string())
}

fn verify_declared_effect(declared: &EffectSpec, report: &PlanReport) -> Vec<PlanDiagnostic> {
    if declared.kind == EffectKind::Unknown {
        return Vec::new();
    }
    let mut diags = Vec::new();
    let mut specialized_sites = std::collections::HashSet::new();

    for call in &report.partial_eval.concrete_calls {
        specialized_sites.insert((call.command.clone(), call.line));
        if let Some(reason) = effect_violates_declared(call.kind, &call.authority, declared) {
            diags.push(PlanDiagnostic {
                level: "error".into(),
                code: "declared_effect_violation".into(),
                message: format!(
                    "`{}` violates script effect contract: {reason}",
                    call.command
                ),
                line: call.line,
            });
        }
    }

    if report.analysis.effect_status == EffectStatus::Unknown && diags.is_empty() {
        diags.push(PlanDiagnostic {
            level: "error".into(),
            code: "declared_effect_violation".into(),
            message: format!(
                "cannot prove declared `#NUSAGE nusage-effect \"{}\"` (authority `{}`): analysis has unknown or unsupported effects",
                declared.kind.as_str(),
                declared.authority,
            ),
            line: 0,
        });
    }

    for eff in report
        .static_audit
        .must_effects
        .iter()
        .chain(&report.static_audit.may_effects)
    {
        if specialized_sites.contains(&(eff.command.clone(), eff.line)) {
            continue;
        }
        let (eff_kind, eff_auth) = floor_unspecialized_static_effect(
            &eff.command,
            eff.kind,
            &eff.authority,
            eff.args_summary.as_deref(),
        );
        if let Some(reason) = effect_violates_declared(eff_kind, &eff_auth, declared) {
            diags.push(PlanDiagnostic {
                level: "error".into(),
                code: "declared_effect_violation".into(),
                message: format!(
                    "`{}` violates script effect contract: {reason}",
                    eff.command
                ),
                line: eff.line,
            });
        }
    }

    diags
}

/// The report retains the original JSON. The handler sees the converted value.
fn decode_input(input: &nusage_model::StructuredInput, value: &JVal) -> Result<Value, String> {
    let span = nu_protocol::Span::unknown();
    let Some(shape) = input
        .shape
        .as_ref()
        .filter(|s| !s.conversions.is_empty() || !s.fills.is_empty())
    else {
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

#[allow(clippy::too_many_arguments)]
fn collect_script_preludes(
    script: &Path,
    source: &str,
    mod_ctx: &crate::modules::Context,
    explicit_spec_ctx: Option<&nusage_spec::SpecContext>,
    nu_lib_dirs: &[PathBuf],
    catalog: &mut EffectCatalog,
    callee_sources: &mut BTreeMap<PathBuf, nusage_nu::plan::CalleeSource>,
    visited: &mut std::collections::HashSet<PathBuf>,
) -> String {
    let parsed_calls = nusage_nu::script_calls_with_lib_dirs(source, script, nu_lib_dirs);
    let implicit_mods = mod_ctx
        .implicit_from_calls(&parsed_calls)
        .unwrap_or_default();
    let mut host = crate::mise_host::Resolver::default();
    let mut scanned = crate::calls::scan_from_calls(
        script,
        source,
        &parsed_calls,
        &Texts::new(),
        explicit_spec_ctx,
        &mut host,
        None,
        false,
    );
    let mut shadow_targets: Vec<PathBuf> = Vec::new();
    for shadow in &scanned.shadows {
        let words: Vec<&str> = shadow.words.iter().map(String::as_str).collect();
        let tags: Vec<&str> = shadow
            .command
            .errors
            .iter()
            .map(|e| e.tag.as_str())
            .collect();
        if !words.is_empty() {
            catalog.set_errors(&words, &tags);
            catalog.insert_requirements(&words, shadow.command.requirements.clone());
        }
        shadow_targets.push(shadow.target.clone());
    }
    let mut needs_mise_output = false;
    let shadow_defs = crate::calls::definitions_with_host(
        script,
        &mut scanned,
        crate::calls::Paths::Absolute,
        &Texts::new(),
        mod_ctx,
        explicit_spec_ctx,
        &mut host,
        &mut needs_mise_output,
        Some(nu_lib_dirs),
        None,
        crate::calls::Purpose::Plan,
    )
    .unwrap_or_default();
    let steps = crate::trace::step_outline(source);
    let parse_source = if !implicit_mods.is_empty() || !shadow_defs.is_empty() || steps.is_some() {
        let mut parts: Vec<String> = crate::modules::uses(&implicit_mods);
        parts.extend(steps);
        let printed_defs: Vec<String> = shadow_defs.iter().map(nusage_nu::print_line).collect();
        if printed_defs.iter().any(|d| d.contains("__nus_mise")) {
            parts.push("let __nus_mise = $mise".into());
        }
        parts.extend(printed_defs);
        let prelude_line = parts.join("; ");
        match source.split_once('\n') {
            Some((_, rest)) => format!("{prelude_line}\n{rest}"),
            None => prelude_line,
        }
    } else {
        source.to_string()
    };

    for target in shadow_targets {
        let key = std::path::absolute(&target).unwrap_or_else(|_| target.clone());
        if !visited.insert(key.clone()) {
            continue;
        }
        let Ok(child_raw) = std::fs::read_to_string(&key) else {
            continue;
        };
        let child_parse = if crate::calls::names_nusage(&child_raw) {
            collect_script_preludes(
                &key,
                &child_raw,
                mod_ctx,
                explicit_spec_ctx,
                nu_lib_dirs,
                catalog,
                callee_sources,
                visited,
            )
        } else {
            child_raw.clone()
        };
        callee_sources.insert(
            key,
            nusage_nu::plan::CalleeSource {
                source: child_parse,
                header_source: child_raw,
            },
        );
    }

    parse_source
}

fn empty_usage_bindings() -> serde_json::Map<String, JVal> {
    let mut m = serde_json::Map::new();
    m.insert("cmd".into(), JVal::Array(Vec::new()));
    m.insert("args".into(), JVal::Object(serde_json::Map::new()));
    m.insert("flags".into(), JVal::Object(serde_json::Map::new()));
    m
}

fn absolute_in(path: &Path, cwd: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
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

/// Parse a `KEY=VALUE` CLI override, decoding JSON primitives (`true`, `false`, `null`, numbers, arrays, objects) when valid and falling back to a plain string.
pub fn parse_kv(raw: &str) -> Result<(String, JVal), String> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(format!("expected KEY=VALUE, got `{raw}`"));
    };
    let val = serde_json::from_str::<JVal>(v).unwrap_or_else(|_| JVal::String(v.to_string()));
    Ok((k.to_string(), val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_respects_explicit_nu_lib_dirs_and_spaced_shadow_errors() {
        let dir = std::env::temp_dir().join(format!("nusage-plan-libdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        // Module in `lib` defines a local command named `./shadowed.nu` so when `lib` is in `nu_lib_dirs`,
        // `./shadowed.nu` is NOT treated as an external script call.
        std::fs::write(
            lib.join("override.nu"),
            "export def \"./shadowed.nu\" [] { 1 }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shadowed.nu"),
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"RealScriptFail\"\n{_tag: \"Ok\", value: 1}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("my helper.nu"),
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"SpacedHelperFail\"\n{_tag: \"Ok\", value: 2}\n",
        )
        .unwrap();
        let caller = dir.join("caller.nu");
        std::fs::write(
            &caller,
            "#!/usr/bin/env nus\nuse override.nu *\n./shadowed.nu\nmatch (nu \"./my helper.nu\") {\n    { _tag: \"Ok\", value: $v } => $v\n}\n",
        )
        .unwrap();

        let ctx = MiseContext {
            nu_lib_dirs: vec![lib],
            ..MiseContext::default()
        };
        let report = plan(
            &caller,
            &PlanOptions {
                context: Some(ctx),
                ..PlanOptions::default()
            },
        )
        .unwrap();
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"
                    && d.message.contains("SpacedHelperFail")),
            "expected SpacedHelperFail via shadow.words: {:?}",
            report.diagnostics
        );
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| !d.message.contains("RealScriptFail")),
            "explicit nu_lib_dirs must resolve `use override.nu *` and prevent shadowing `./shadowed.nu`: {:?}",
            report.diagnostics
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
