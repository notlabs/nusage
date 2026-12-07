//! Static effect audit + invocation-time partial evaluation (`nus plan`).
//!
//! Combines `nusage-spec` (`MiseWorkspace`, `nusage-effect` KDL lifting, `.http.kdl` effects),
//! `interpret::parse` (side-effect-free `$usage` binding), and `nusage-nu::plan::plan_script`
//! (native `nu_protocol::ast` Phase A audit + Phase B residual emitter).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nu_protocol::Value;
use nusage_nu::plan::{EffectCatalog, PlanInput, PlanReport, plan_script};
use nusage_spec::Diagnostic;
use nusage_spec::mise::{MiseWorkspace, ResolvedTask};
use serde_json::Value as JVal;

/// Options controlling [`plan`].
#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    /// Additional `.usage.kdl` effect catalog files to load on top of workspace discovery.
    pub specs: Vec<PathBuf>,
    /// Additional declared tool names on top of workspace mise `[tools]`.
    pub tools: Vec<String>,
    /// Concrete `$env` / var overrides (`key=value`, parsed as JSON when valid, else string).
    pub vars: BTreeMap<String, JVal>,
    /// Optional explicit JSON object for `$usage` / `main` bindings.
    pub args_json: Option<serde_json::Map<String, JVal>>,
    /// Concrete CLI arguments to route through `interpret::parse` against the script's `#USAGE` header.
    pub cli_args: Vec<String>,
    /// Explicit workspace root override (auto-discovered from `target` when absent).
    pub workspace_root: Option<PathBuf>,
}

/// Analyze and partially evaluate a Nushell script path (or a colon-scoped mise task name).
pub fn plan(target: &Path, options: &PlanOptions) -> Result<PlanReport, Diagnostic> {
    let cwd = std::env::current_dir()
        .map_err(|err| Diagnostic::new(target, format!("cannot read cwd: {err}")))?;
    let ws_hint = options
        .workspace_root
        .as_deref()
        .unwrap_or_else(|| if target.exists() { target } else { &cwd });
    let workspace = MiseWorkspace::discover(ws_hint);

    // Resolve either a file path on disk or a colon-scoped mise task name (e.g. `knowledge:export`).
    let script = if target.is_file() {
        std::path::absolute(target).map_err(|err| Diagnostic::new(target, err.to_string()))?
    } else if let Some(ref ws) = workspace
        && let Some(name) = target.to_str()
        && let Some(resolved) = ws.resolve_task(name)
    {
        match resolved {
            ResolvedTask::File { path } => path,
            ResolvedTask::Template { module, .. } => module,
        }
    } else {
        return Err(Diagnostic::new(
            target,
            "not an existing script file or resolvable mise task",
        ));
    };

    let source = std::fs::read_to_string(&script)
        .map_err(|err| Diagnostic::new(&script, format!("cannot read: {err}")))?;

    // Build effect catalog: built-in defaults -> workspace `.usage.kdl` specs -> explicit `--spec`.
    let mut catalog = EffectCatalog::with_defaults();
    let mut declared_tools: Vec<String> = Vec::new();
    let mut tool_specs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut nu_lib_dirs: Vec<PathBuf> = Vec::new();
    let mut vars: BTreeMap<String, JVal> = BTreeMap::new();
    let mut workspace_root = options.workspace_root.clone();

    if let Some(ref ws) = workspace {
        if workspace_root.is_none() {
            workspace_root = Some(ws.root.clone());
        }
        for spec_path in &ws.usage_specs {
            catalog.load_spec_file(spec_path);
        }
        declared_tools.extend(ws.tools.iter().cloned());
        tool_specs.extend(ws.tool_specs.clone());
        nu_lib_dirs.extend(ws.nu_lib_dirs.iter().cloned());
        for (k, v) in &ws.env {
            vars.insert(k.clone(), JVal::String(v.clone()));
        }
        for (k, v) in &ws.vars {
            vars.insert(k.clone(), JVal::String(v.clone()));
        }
    }
    // Overlay exact installed versions from `NUS_TOOLS` (NUON record `{tool: "ver"}`) when present.
    if let Ok(raw_tools) = std::env::var(crate::modules::TOOLS)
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
    for (k, v) in &options.vars {
        vars.insert(k.clone(), v.clone());
    }

    // Bind concrete arguments: explicit `--args-json`, else side-effect-free `interpret::parse`
    // for `#!/usr/bin/env nus` scripts.
    let args = if let Some(ref explicit) = options.args_json {
        explicit.clone()
    } else if crate::calls::is_nusage_script(&script) {
        match crate::interpret::parse(&script, &options.cli_args) {
            Ok(crate::Parsed::Record(val)) => match nu_value_to_jval(&val) {
                JVal::Object(map) => map,
                _ => serde_json::Map::new(),
            },
            Ok(crate::Parsed::Rejected(why)) if !options.cli_args.is_empty() => {
                return Err(Diagnostic::new(&script, format!("invalid arguments: {why}")));
            }
            _ => serde_json::Map::new(),
        }
    } else {
        serde_json::Map::new()
    };

    Ok(plan_script(&PlanInput {
        file: Some(script),
        source,
        args,
        vars,
        declared_tools,
        tool_specs,
        nu_lib_dirs,
        workspace_root,
        catalog,
    }))
}

/// Parse a `KEY=VALUE` CLI override, decoding JSON primitives (`true`, `false`, `null`, numbers,
/// arrays, objects) when valid and falling back to a plain string.
pub fn parse_kv(raw: &str) -> Result<(String, JVal), String> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(format!("expected KEY=VALUE, got `{raw}`"));
    };
    let val = serde_json::from_str::<JVal>(v).unwrap_or_else(|_| JVal::String(v.to_string()));
    Ok((k.to_string(), val))
}

fn nu_value_to_jval(val: &Value) -> JVal {
    match val {
        Value::Nothing { .. } => JVal::Null,
        Value::Bool { val, .. } => JVal::Bool(*val),
        Value::Int { val, .. } => JVal::from(*val),
        Value::Float { val, .. } => serde_json::Number::from_f64(*val)
            .map(JVal::Number)
            .unwrap_or(JVal::Null),
        Value::String { val, .. } => JVal::String(val.clone()),
        Value::List { vals, .. } => JVal::Array(vals.iter().map(nu_value_to_jval).collect()),
        Value::Record { val, .. } => {
            let mut m = serde_json::Map::new();
            for (k, v) in val.iter() {
                m.insert(k.clone(), nu_value_to_jval(v));
            }
            JVal::Object(m)
        }
        other => JVal::String(other.to_expanded_string(", ", &nu_protocol::Config::default())),
    }
}
