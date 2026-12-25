//! Host-boundary delegation to native `mise` for Mise-owned constructs.
//!
//! `nusage-spec` and `nusage-model` are standalone and never discover `MiseWorkspace` or parse `mise.toml` / `conf.d/*.toml` files.
//! When a script does not reference `#MISE extends` or colon-scoped task-backed KDL types `(scope:task)`, this module performs zero `mise` invocations.
//! When an explicit [`SpecContext`] is supplied, it is authoritative and `mise` is never queried.
//! Only when no explicit context was given AND a script actually references `#MISE extends` or `(scope:task)` does `nusage` ask native `mise` (`mise tasks ls --all --hidden --json`), preserving active `MISE_ENV` config-fragment selection, trust, and diagnostics.
//! `nus check` asks for the same list when a parameter reads a variable, see [`crate::granted`].
//!
//! File tasks receive `$mise` without queries through the exports in `tests/mise/mise.toml`.
//! The project supplies resolved Tera fields, the task supplies its effective variables, and the task process supplies the execution fields below.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use nusage_model::{CommandPath, CommandTree};
use nusage_spec::{
    Assembled, Diagnostic, SpecContext, SuppliedTaskType, SuppliedTemplate, TaskSecrets, Texts,
    assemble_in_with_context, script_mise_extends, task_type_refs,
};
use serde_json::{Map, Value};
use usage::kdl::KdlDocument;

// Mise v2026.12.14 src/task/task_executor.rs, plus the profile selector.
// MISE_* also names settings and credentials. Only the execution fields belong in $mise.
const TASK_ENV: &[&str] = &[
    "MISE_ORIGINAL_CWD",
    "MISE_PROJECT_ROOT",
    "MISE_MONOREPO_ROOT",
    "MISE_CONFIG_ROOT",
    "MISE_TASK_NAME",
    "MISE_TASK_FILE",
    "MISE_TASK_DIR",
    "MISE_TASK_COLOR",
    "MISE_TASK_TIMINGS",
    "MISE_TASK_MATRIX",
    "MISE_TASK_LOCKS",
    "MISE_AFFECTED",
    "MISE_AFFECTED_BASE",
    "MISE_AFFECTED_HEAD",
    "MISE_ENV",
    "MISE_ENV_FILE",
];

// Native env vars that Mise sets only during task execution, separating task context from
// ambient shell vars such as MISE_ENV, MISE_PROJECT_ROOT, or MISE_TASK_TIMINGS.
const TASK_CONTEXT_MARKERS: &[&str] = &[
    "MISE_TASK_NAME",
    "MISE_TASK_FILE",
    "MISE_TASK_DIR",
    "MISE_TASK_MATRIX",
    "MISE_TASK_LOCKS",
];

/// Keep Tera's fields and group related execution fields under a common prefix.
/// A scalar such as `$mise.affected.value` can coexist with `$mise.affected.base` and `$mise.affected.head`.
pub(crate) fn project(mut fields: Map<String, Value>) -> Result<Map<String, Value>, String> {
    let Some(env) = fields.remove("env") else {
        return Ok(fields);
    };
    let Value::Object(env) = env else {
        return Err("expected Mise task env fields".into());
    };
    for (name, value) in env {
        if !TASK_ENV.contains(&name.as_str()) || !value.is_string() {
            return Err(
                "Mise context env accepts only native task execution fields as strings".into(),
            );
        }
        // The project template renders before dispatch. Mise supplies the selected project's root here.
        if name == "MISE_CONFIG_ROOT" {
            fields.insert("config_root".into(), value.clone());
        }
        let path = name["MISE_".len()..].to_ascii_lowercase();
        let (group, field) = path.split_once('_').unwrap_or((&path, "value"));
        let group = fields
            .entry(group)
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(record) = group.as_object_mut() else {
            return Err(format!("conflicting Mise context field for {name}"));
        };
        if record.insert(field.into(), value).is_some() {
            return Err(format!("duplicate Mise context field for {name}"));
        }
    }
    Ok(fields)
}

/// Whether this process runs in a Mise task, where [`task_binding`] has a `$mise` to give.
pub(crate) fn has_task_context() -> bool {
    in_task(&mut |name| std::env::var_os(name))
}

fn in_task(get: &mut impl FnMut(&str) -> Option<OsString>) -> bool {
    get("NUS_MISE_VARS").is_some()
        || TASK_CONTEXT_MARKERS
            .iter()
            .any(|name| get(name).is_some_and(|value| !value.is_empty()))
}

/// Build the task's `$mise` record from native `MISE_*` task variables and optional `NUS_MISE` / `NUS_MISE_VARS` exports.
///
/// The project export `NUS_MISE` can exist outside a task, so `$mise` is only bound when a native Mise task marker (`MISE_TASK_NAME`, `MISE_TASK_FILE`, `MISE_TASK_DIR`, `MISE_TASK_MATRIX`, or `MISE_TASK_LOCKS`) or `NUS_MISE_VARS` is present.
pub(crate) fn task_binding() -> Result<Option<Map<String, Value>>, String> {
    task_binding_from(|name| std::env::var_os(name))
}

/// [`task_binding`], reading environment variables from `get` (for plugin callers whose environment differs from the plugin process's).
pub(crate) fn task_binding_from(
    mut get: impl FnMut(&str) -> Option<OsString>,
) -> Result<Option<Map<String, Value>>, String> {
    if !in_task(&mut get) {
        return Ok(None);
    }
    let raw_vars = get("NUS_MISE_VARS");
    let raw_mise = get("NUS_MISE");
    let mut fields = match raw_mise {
        Some(raw) => {
            let raw = raw.to_str().ok_or("NUS_MISE must be a JSON object")?;
            let mut fields: Map<String, Value> =
                serde_json::from_str(raw).map_err(|_| "NUS_MISE must be a JSON object")?;
            if fields
                .get("env")
                .is_some_and(|v| !v.as_object().is_some_and(Map::is_empty))
            {
                return Err("NUS_MISE must omit or empty the process environment".into());
            }
            // These are specific to template rendering. The interpreter already binds $usage.
            fields.remove("config_source");
            fields.remove("usage");
            fields
        }
        None if raw_vars.is_some() => return Err("NUS_MISE_VARS requires NUS_MISE".into()),
        None => Map::new(),
    };
    if let Some(vars) = raw_vars {
        let pairs: Vec<(String, Value)> =
            serde_json::from_str(vars.to_str().ok_or("invalid NUS_MISE_VARS")?)
                .map_err(|_| "NUS_MISE_VARS must contain JSON [name, value] pairs")?;
        let mut vars_map = Map::new();
        for (key, value) in pairs {
            if vars_map.insert(key, value).is_some() {
                return Err("duplicate variable in NUS_MISE_VARS".into());
            }
        }
        fields.insert("vars".into(), Value::Object(vars_map));
    }
    let mut env = Map::new();
    for &name in TASK_ENV {
        if let Some(value) = get(name).and_then(|v| v.into_string().ok()) {
            env.insert(name.into(), Value::String(value));
        }
    }
    fields.insert("env".into(), Value::Object(env));
    project(fields).map(Some)
}

#[derive(Debug, Clone)]
struct MiseListedTask {
    name: String,
    aliases: Vec<String>,
    dir: Option<PathBuf>,
    file: Option<PathBuf>,
    source: Option<PathBuf>,
    config_sources: Vec<PathBuf>,
    args: Vec<String>,
    secrets: TaskSecrets,
    usage: Option<String>,
    usage_spec: Option<Value>,
}

impl MiseListedTask {
    fn from_json(val: &serde_json::Value) -> Option<Self> {
        let obj = val.as_object()?;
        let name = obj.get("name")?.as_str()?.to_string();
        let strings = |key: &str| -> Vec<String> {
            let items = obj.get(key).and_then(Value::as_array);
            items
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        };
        let path_field = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        let config_sources = obj
            .get("config_sources")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        let args = match obj.get("args") {
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            Some(Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
            _ => Vec::new(),
        };
        let usage = obj
            .get("usage")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let usage_spec = obj.get("usage_spec").filter(|v| v.is_object()).cloned();
        Some(Self {
            name,
            aliases: strings("aliases"),
            dir: path_field("dir"),
            file: path_field("file"),
            source: path_field("source"),
            config_sources,
            args,
            secrets: TaskSecrets::new(&strings("secrets"), &strings("env")),
            usage,
            usage_spec,
        })
    }
}

enum MiseTasksQuery {
    Ok(Vec<MiseListedTask>),
    Failed(String),
    Unavailable,
}

enum MiseTaskInfoQuery {
    Ok(Box<MiseListedTask>),
    NotFound,
    Failed(String),
    Unavailable,
}

fn query_mise_task_info(
    dir: &Path,
    name: &str,
    env: Option<&BTreeMap<String, String>>,
) -> MiseTaskInfoQuery {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let mut cmd = Process::new("mise");
    cmd.args(["tasks", "info", "--json", "--", name])
        .current_dir(dir);
    if let Some(vars) = env {
        cmd.env_clear().envs(vars);
    }
    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return MiseTaskInfoQuery::Unavailable;
        }
        Err(err) => return MiseTaskInfoQuery::Failed(err.to_string()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("not found")
            || lower.contains("no task")
            || lower.contains("unknown task")
            || lower.contains("does not exist")
        {
            return MiseTaskInfoQuery::NotFound;
        }
        return MiseTaskInfoQuery::Failed(if stderr.is_empty() {
            format!("mise exited with {}", output.status)
        } else {
            stderr
        });
    }
    match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
        Ok(val) => match MiseListedTask::from_json(&val) {
            Some(task) => MiseTaskInfoQuery::Ok(Box::new(task)),
            None => MiseTaskInfoQuery::Failed(
                "`mise tasks info --json` returned an unexpected JSON shape".into(),
            ),
        },
        Err(err) => {
            MiseTaskInfoQuery::Failed(format!("invalid `mise tasks info --json` output: {err}"))
        }
    }
}

fn query_mise_tasks(dir: &Path, env: Option<&BTreeMap<String, String>>) -> MiseTasksQuery {
    // A filename such as `select.nu` has the empty path as its parent.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let mut cmd = Process::new("mise");
    cmd.args(["tasks", "ls", "--all", "--hidden", "--json"])
        .current_dir(dir);
    if let Some(vars) = env {
        cmd.env_clear().envs(vars);
    }
    let output = match cmd.output() {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return MiseTasksQuery::Unavailable;
        }
        Err(err) => return MiseTasksQuery::Failed(err.to_string()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return MiseTasksQuery::Failed(if stderr.is_empty() {
            format!("mise exited with {}", output.status)
        } else {
            stderr
        });
    }
    match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
        Ok(serde_json::Value::Array(items)) => {
            let tasks = items.iter().filter_map(MiseListedTask::from_json).collect();
            MiseTasksQuery::Ok(tasks)
        }
        Ok(_) => {
            MiseTasksQuery::Failed("`mise tasks ls --json` did not return a JSON array".into())
        }
        Err(err) => MiseTasksQuery::Failed(format!("invalid `mise tasks ls --json` output: {err}")),
    }
}

/// A task that Mise gives secrets, and the script it runs.
pub(crate) struct GrantedTask {
    pub name: String,
    pub secrets: TaskSecrets,
    pub script: PathBuf,
}

/// Filter a Mise task listing down to active file tasks that are granted secrets.
fn granted_tasks_from(dir: &Path, tasks: &[MiseListedTask]) -> Vec<GrantedTask> {
    tasks
        .iter()
        .filter(|task| !task.secrets.is_empty())
        .filter_map(|task| {
            let script = resolve_task_file(task, Some(dir))?;
            Some(GrantedTask {
                name: task.name.clone(),
                secrets: task.secrets.clone(),
                script,
            })
        })
        .collect()
}

fn resolve_task_file(task: &MiseListedTask, fallback_dir: Option<&Path>) -> Option<PathBuf> {
    let file = crate::task::in_config_root(task.file.as_ref()?);
    if file.is_absolute() {
        return Some(file.to_path_buf());
    }
    if let Some(source) = task.source.as_deref() {
        if source.extension().and_then(|e| e.to_str()) != Some("toml")
            && source.ends_with(file)
            && source.exists()
        {
            return Some(std::path::absolute(source).unwrap_or_else(|_| source.to_path_buf()));
        }
        if let Some(root) = crate::task::config_root(source) {
            let candidate = resolve_against(file, root);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    for source in &task.config_sources {
        if let Some(root) = crate::task::config_root(source) {
            let candidate = resolve_against(file, root);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    if let Some(dir) = task.dir.as_deref() {
        let candidate = resolve_against(file, dir);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    task.source
        .as_deref()
        .and_then(crate::task::config_root)
        .or(task.dir.as_deref())
        .or(fallback_dir)
        .map(|base| resolve_against(file, base))
}

/// Infer a candidate Mise file-task name from standard file-task directory layouts.
fn infer_file_task_name(script: &Path) -> Option<String> {
    let parts: Vec<&str> = script
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let tail = (0..parts.len()).rev().find_map(|i| {
        if parts[i] == "tasks"
            && ((i >= 2 && parts[i - 2] == ".config" && parts[i - 1] == "mise")
                || (i >= 1 && matches!(parts[i - 1], ".mise" | "mise")))
        {
            return Some(&parts[i + 1..]);
        }
        if matches!(parts[i], ".mise-tasks" | "mise-tasks") {
            return Some(&parts[i + 1..]);
        }
        None
    })?;
    if tail.is_empty() {
        return None;
    }
    let mut segments: Vec<&str> = tail[..tail.len() - 1].to_vec();
    let last = Path::new(tail[tail.len() - 1])
        .file_stem()
        .and_then(|s| s.to_str())?;
    if !last.is_empty() {
        segments.push(last);
    }
    (!segments.is_empty()).then(|| segments.join(":"))
}

fn has_include_directive(raw_usage: &str) -> bool {
    raw_usage.lines().any(|line| {
        let trimmed = line.trim();
        trimmed == "include" || trimmed.starts_with("include ") || trimmed.starts_with("include\t")
    })
}

fn has_kdl_type_annotation(raw_usage: &str) -> bool {
    let bytes = raw_usage.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_string => i += 2,
            b'"' => {
                in_string = !in_string;
                i += 1;
            }
            b'/' if !in_string && bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' if !in_string => {
                let start = i + 1;
                if let Some(rel_end) = raw_usage[start..].find(')') {
                    let after = start + rel_end + 1;
                    let inner = raw_usage[start..start + rel_end].trim();
                    if !inner.is_empty() && !inner.contains('\n') && bytes.get(after) == Some(&b'"')
                    {
                        return true;
                    }
                    i = after;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    false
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

fn read_source(path: &Path, texts: &Texts) -> Option<String> {
    texts
        .get(path)
        .cloned()
        .or_else(|| std::fs::read_to_string(path).ok())
}

/// Collect `(script_path, template_name, line)` for scripts under `root` that declare `#MISE extends="<template>"`.
fn collect_extends_refs(root: &Path, texts: &Texts) -> Vec<(PathBuf, String, usize)> {
    let mut out = Vec::new();
    collect_extends_in(root, texts, &mut out);
    out
}

fn collect_extends_in(path: &Path, texts: &Texts, out: &mut Vec<(PathBuf, String, usize)>) {
    if path.is_file() {
        if path.extension().and_then(|e| e.to_str()) == Some("kdl") {
            return;
        }
        if let Some(source) = read_source(path, texts)
            && let Some((tpl, line)) = script_mise_extends(&source)
        {
            out.push((path.to_path_buf(), tpl, line));
        }
        return;
    }
    if !path.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();
    for entry in paths {
        if entry.is_file() {
            if entry.extension().and_then(|e| e.to_str()) == Some("nu")
                && let Some(source) = read_source(&entry, texts)
                && let Some((tpl, line)) = script_mise_extends(&source)
            {
                out.push((entry, tpl, line));
            }
        } else if entry.is_dir() && crate::calls::is_command_tree_in(&entry, texts) {
            collect_extends_in(&entry, texts, out);
        }
    }
}

fn kdl_output_type(kdl: &str) -> Option<String> {
    let doc: KdlDocument = kdl.parse().ok()?;
    let mut fallback = None;
    for node in doc.nodes() {
        if node.name().value() == "output"
            && let Some(ty) = node
                .entries()
                .iter()
                .find(|e| e.name().is_none())
                .and_then(|e| e.ty())
        {
            let is_default = node
                .get("default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_default {
                return Some(ty.value().to_string());
            }
            if node.get("select").is_none() && fallback.is_none() {
                fallback = Some(ty.value().to_string());
            }
        }
    }
    fallback
}

fn require_resolved_template_usage(
    raw_usage: &str,
    script: &Path,
    template_name: &str,
    line: usize,
) -> Result<String, Diagnostic> {
    if raw_usage.contains("{{") || raw_usage.contains("{%") {
        return Err(Diagnostic::new(
            script,
            format!(
                "`#MISE extends=\"{template_name}\"` inherited a `usage` block containing unexpanded Tera template syntax; native `mise tasks ls --json` does not expand template `usage` and `mise tasks info --json` strips KDL type annotations into `usage_spec` — supply explicit resolved `templates` facts instead"
            ),
        )
        .at_line(line));
    }
    Ok(raw_usage.to_string())
}

fn ensure_task_listing<'a>(
    probe_dir: &Path,
    env: Option<&BTreeMap<String, String>>,
    cached: &'a mut Option<Vec<MiseListedTask>>,
    on_unavailable: impl FnOnce() -> Diagnostic,
    on_failed: impl FnOnce(String) -> Diagnostic,
) -> Result<&'a [MiseListedTask], Diagnostic> {
    if cached.is_none() {
        match query_mise_tasks(probe_dir, env) {
            MiseTasksQuery::Ok(tasks) => *cached = Some(tasks),
            MiseTasksQuery::Unavailable => return Err(on_unavailable()),
            MiseTasksQuery::Failed(detail) => return Err(on_failed(detail)),
        }
    }
    Ok(cached.as_deref().unwrap_or(&[]))
}

pub(crate) fn discovery_dir(root: &Path) -> PathBuf {
    let probe = if root.is_dir() {
        root
    } else {
        root.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    std::fs::canonicalize(probe)
        .or_else(|_| std::path::absolute(probe))
        .unwrap_or_else(|_| probe.to_path_buf())
}

fn resolve_live_templates(
    root: &Path,
    refs: Vec<(PathBuf, String, usize)>,
    env: Option<&BTreeMap<String, String>>,
    cached: &mut Option<Vec<MiseListedTask>>,
) -> Result<BTreeMap<String, SuppliedTemplate>, Diagnostic> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let probe_dir = if root.is_dir() {
        root
    } else {
        root.parent().unwrap_or(Path::new("."))
    };
    let mut templates = BTreeMap::new();
    for (script, tpl, line) in refs {
        if templates.contains_key(&tpl) {
            continue;
        }
        let script_abs = std::path::absolute(&script).unwrap_or_else(|_| script.clone());
        let matches_script = |task: &MiseListedTask| {
            resolve_task_file(task, Some(probe_dir))
                .is_some_and(|resolved| same_path(&script_abs, &resolved))
        };

        // Try targeted `mise tasks info --json` first. Only skip `mise tasks ls` when `info`
        // actually returns raw template `usage`; file tasks extending `[task_templates.*]` omit
        // raw `usage` in `tasks info` and need `tasks ls` to preserve KDL type annotations.
        let mut targeted_spec: Option<Value> = None;
        let mut matched: Option<MiseListedTask> = cached
            .as_deref()
            .and_then(|tasks| tasks.iter().find(|t| matches_script(t)).cloned());

        if matched.is_none() && cached.is_none() {
            let mut candidates: Vec<String> = Vec::new();
            let env_task_name = match env {
                Some(vars) => vars.get("MISE_TASK_NAME").cloned(),
                None => std::env::var("MISE_TASK_NAME").ok(),
            };
            if let Some(env_name) = env_task_name
                && !env_name.trim().is_empty()
            {
                candidates.push(env_name);
            }
            if let Some(inferred) = infer_file_task_name(&script_abs)
                && !candidates.contains(&inferred)
            {
                candidates.push(inferred);
            }
            for candidate in candidates {
                match query_mise_task_info(probe_dir, &candidate, env) {
                    MiseTaskInfoQuery::Ok(task) => {
                        if matches_script(&task) {
                            if task.usage.as_deref().is_some_and(|u| !u.trim().is_empty()) {
                                matched = Some(*task);
                            } else {
                                targeted_spec = task.usage_spec;
                            }
                            break;
                        }
                    }
                    MiseTaskInfoQuery::NotFound => {}
                    MiseTaskInfoQuery::Unavailable => {
                        return Err(Diagnostic::new(
                            &script,
                            format!(
                                "`#MISE extends=\"{tpl}\"` requires native `mise` on PATH or explicit `templates` context"
                            ),
                        )
                        .at_line(line));
                    }
                    MiseTaskInfoQuery::Failed(detail) => {
                        return Err(Diagnostic::new(
                            &script,
                            format!(
                                "`#MISE extends=\"{tpl}\"` failed native Mise resolution: {detail}"
                            ),
                        )
                        .at_line(line));
                    }
                }
            }
        }

        if matched.is_none() {
            let tasks = ensure_task_listing(
                probe_dir,
                env,
                cached,
                || {
                    Diagnostic::new(
                        &script,
                        format!(
                            "`#MISE extends=\"{tpl}\"` requires native `mise` on PATH or explicit `templates` context"
                        ),
                    )
                    .at_line(line)
                },
                |detail| {
                    Diagnostic::new(
                        &script,
                        format!(
                            "`#MISE extends=\"{tpl}\"` failed native Mise resolution: {detail}"
                        ),
                    )
                    .at_line(line)
                },
            )?;
            matched = tasks.iter().find(|task| matches_script(task)).cloned();
        }

        let Some(task) = matched else {
            return Err(Diagnostic::new(
                &script,
                format!(
                    "`#MISE extends=\"{tpl}\"` could not be resolved by native Mise: `{}` is not an active Mise task",
                    script.display()
                ),
            )
            .at_line(line));
        };
        let raw_usage = task.usage.as_deref().unwrap_or("");
        let supplied = if !raw_usage.contains("{{") && !raw_usage.contains("{%") {
            // Leave `source_dir: None` so `header.rs` resolves any relative `include` against the
            // script's own directory (`spec_dir`), matching native Mise even when `task.dir` differs
            // from `config_root`.
            SuppliedTemplate {
                usage: raw_usage.to_string(),
                source_dir: None,
            }
        } else if !has_include_directive(raw_usage) && !has_kdl_type_annotation(raw_usage) {
            // Plain Tera (without `include` or KDL type annotations) can safely hydrate from
            // `mise tasks info --json`'s resolved `usage_spec`.
            let usage_spec = match task.usage_spec.or(targeted_spec) {
                Some(spec) => Some(spec),
                None => match query_mise_task_info(probe_dir, &task.name, env) {
                    MiseTaskInfoQuery::Ok(info) => info.usage_spec,
                    _ => None,
                },
            };
            let own_source = std::fs::read_to_string(&script).unwrap_or_default();
            match usage_spec.as_ref().and_then(|spec| {
                template_from_usage_spec_json(&script, &own_source, spec, &task.name, None).ok()
            }) {
                Some(hydrated) => hydrated,
                None => {
                    let usage = require_resolved_template_usage(raw_usage, &script, &tpl, line)?;
                    SuppliedTemplate {
                        usage,
                        source_dir: None,
                    }
                }
            }
        } else {
            let usage = require_resolved_template_usage(raw_usage, &script, &tpl, line)?;
            SuppliedTemplate {
                usage,
                source_dir: None,
            }
        };
        templates.insert(tpl, supplied);
    }
    Ok(templates)
}

pub(crate) fn search_provider(name: &str) -> Result<BTreeMap<String, SuppliedTaskType>, String> {
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    search_provider_in_env(name, &dir, None)
}

pub(crate) fn search_provider_in_env(
    name: &str,
    dir: &Path,
    env: Option<&BTreeMap<String, String>>,
) -> Result<BTreeMap<String, SuppliedTaskType>, String> {
    resolve_live_task_types(
        dir,
        vec![(name.to_owned(), dir.to_path_buf(), 1)],
        env,
        &mut None,
    )
    .map_err(|why| why.to_string())
}

fn resolve_live_task_types(
    root: &Path,
    refs: Vec<(String, PathBuf, usize)>,
    env: Option<&BTreeMap<String, String>>,
    cached: &mut Option<Vec<MiseListedTask>>,
) -> Result<BTreeMap<String, SuppliedTaskType>, Diagnostic> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let probe_dir = if root.is_dir() {
        root
    } else {
        root.parent().unwrap_or(Path::new("."))
    };
    let mut task_types = BTreeMap::new();
    for (task_name, file, line) in refs {
        if task_types.contains_key(&task_name) {
            continue;
        }
        let mut matched: Option<MiseListedTask> = cached.as_deref().and_then(|tasks| {
            tasks
                .iter()
                .find(|t| t.name == task_name || t.aliases.iter().any(|a| a == &task_name))
                .cloned()
        });
        if matched.is_none() && cached.is_none() {
            match query_mise_task_info(probe_dir, &task_name, env) {
                MiseTaskInfoQuery::Ok(task) => matched = Some(*task),
                MiseTaskInfoQuery::NotFound => {}
                MiseTaskInfoQuery::Unavailable => {
                    return Err(Diagnostic::new(
                        &file,
                        format!(
                            "task type `{task_name}` requires native `mise` on PATH or explicit `task_types` context"
                        ),
                    )
                    .at_line(line));
                }
                MiseTaskInfoQuery::Failed(detail) => {
                    return Err(Diagnostic::new(
                        &file,
                        format!("task type `{task_name}` failed native Mise resolution: {detail}"),
                    )
                    .at_line(line));
                }
            }
        }
        if matched.is_none() {
            let tasks = ensure_task_listing(
                probe_dir,
                env,
                cached,
                || {
                    Diagnostic::new(
                        &file,
                        format!(
                            "task type `{task_name}` requires native `mise` on PATH or explicit `task_types` context"
                        ),
                    )
                    .at_line(line)
                },
                |detail| {
                    Diagnostic::new(
                        &file,
                        format!("task type `{task_name}` failed native Mise resolution: {detail}"),
                    )
                    .at_line(line)
                },
            )?;
            matched = tasks
                .iter()
                .find(|t| t.name == task_name || t.aliases.iter().any(|a| a == &task_name))
                .cloned();
        }
        let Some(task) = matched else {
            return Err(Diagnostic::new(
                &file,
                format!("task type `{task_name}` is not an active Mise task"),
            )
            .at_line(line));
        };
        if task.file.is_none() {
            return Err(Diagnostic::new(
                &file,
                format!(
                    "task type `{task_name}` is an active Mise task without a backing `.nu` `file` module"
                ),
            )
            .at_line(line));
        }
        let Some(module) = resolve_task_file(&task, None) else {
            return Err(Diagnostic::new(
                &file,
                format!(
                    "task type `{task_name}` returned relative file without config_root; supply explicit task_types context"
                ),
            )
            .at_line(line));
        };
        let return_type = task
            .usage
            .as_deref()
            .filter(|u| !u.contains("{{") && !u.contains("{%"))
            .and_then(kdl_output_type);
        let kind_arg = std::fs::read_to_string(&module)
            .ok()
            .and_then(|src| nusage_nu::task_exports(&module, &src).ok())
            .filter(|exports| exports.shared)
            .map(|_| {
                task.args
                    .iter()
                    .find(|a| !a.starts_with('-') && !a.contains("{{") && !a.contains("{%"))
                    .cloned()
                    .unwrap_or_else(|| task.name.clone())
            });
        task_types.insert(
            task_name,
            SuppliedTaskType {
                module,
                return_type,
                kind_arg,
            },
        );
    }
    Ok(task_types)
}

/// `mise tasks ls --all` covers the whole monorepo, even when queried from a subproject.
/// Keep directory-local discovery outside the monorepo identified by the calling task.
fn task_listing_key(root: &Path, env: Option<&BTreeMap<String, String>>) -> PathBuf {
    let dir = discovery_dir(root);
    let monorepo = match env {
        Some(vars) => vars.get("MISE_MONOREPO_ROOT").map(PathBuf::from),
        None => std::env::var_os("MISE_MONOREPO_ROOT").map(PathBuf::from),
    };
    monorepo
        .filter(|path| path.is_absolute())
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| dir.starts_with(path))
        .unwrap_or(dir)
}

/// One native task listing per discovery scope per invocation, even when a template introduces a task type.
#[derive(Default)]
pub(crate) struct Resolver {
    cached: BTreeMap<PathBuf, Vec<MiseListedTask>>,
}

impl Resolver {
    /// The active tasks that run a file with secrets, reusing this resolver's cached `mise tasks ls`.
    /// Without Mise there are none; an error says why Mise could not list them.
    pub(crate) fn granted_tasks(&mut self, dir: &Path) -> Result<Vec<GrantedTask>, String> {
        let key = task_listing_key(dir, None);
        if let Some(tasks) = self.cached.get(&key) {
            return Ok(granted_tasks_from(dir, tasks));
        }
        let tasks = match query_mise_tasks(dir, None) {
            MiseTasksQuery::Ok(tasks) => tasks,
            MiseTasksQuery::Unavailable => return Ok(Vec::new()),
            MiseTasksQuery::Failed(why) => return Err(why),
        };
        let granted = granted_tasks_from(dir, &tasks);
        self.cached.insert(key, tasks);
        Ok(granted)
    }

    pub(crate) fn supply(
        &mut self,
        root: &Path,
        facts: &mut SpecContext,
        needs: &[&nusage_spec::Dependency],
    ) -> Result<(), Diagnostic> {
        self.supply_in_env(root, facts, needs, None)
    }

    pub(crate) fn supply_in_env(
        &mut self,
        root: &Path,
        facts: &mut SpecContext,
        needs: &[&nusage_spec::Dependency],
        env: Option<&BTreeMap<String, String>>,
    ) -> Result<(), Diagnostic> {
        let mut templates = Vec::new();
        let mut types = Vec::new();
        for need in needs {
            let line = need.line.unwrap_or(1);
            match need.kind {
                nusage_spec::DependencyKind::Template => {
                    templates.push((need.file.clone(), need.name.clone(), line))
                }
                nusage_spec::DependencyKind::TaskType => {
                    types.push((need.name.clone(), need.file.clone(), line))
                }
                nusage_spec::DependencyKind::Mount => continue,
            }
        }
        let key = task_listing_key(root, env);
        let mut slot = self.cached.remove(&key);
        let res = (|| {
            facts
                .templates
                .extend(resolve_live_templates(root, templates, env, &mut slot)?);
            facts
                .task_types
                .extend(resolve_live_task_types(root, types, env, &mut slot)?);
            Ok(())
        })();
        if let Some(tasks) = slot {
            self.cached.insert(key, tasks);
        }
        res
    }
}

/// Assemble a script or script tree, delegating `#MISE extends` to native `mise` only when no explicit [`SpecContext`] was supplied and a script declares `#MISE extends`.
pub fn assemble_script(
    root: &Path,
    texts: &Texts,
    explicit: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    if let Some(ctx) = explicit {
        return assemble_in_with_context(root, texts, Some(ctx));
    }
    let mut cached = None;
    let templates =
        resolve_live_templates(root, collect_extends_refs(root, texts), None, &mut cached)?;
    let ctx = SpecContext {
        templates,
        ..Default::default()
    };
    assemble_in_with_context(root, texts, (!ctx.is_empty()).then_some(&ctx))
}

/// Assemble and model a script or script tree, keeping explicit [`SpecContext`] authoritative and invoking native `mise` at most once (and zero times for standalone Usage/nusage scripts).
pub fn assemble_and_model(
    root: &Path,
    texts: &Texts,
    explicit: Option<&SpecContext>,
) -> Result<(Assembled, CommandTree), Diagnostic> {
    assemble_for_command(root, &CommandPath::root(), texts, explicit)
}

/// A direct file invocation fixes the command prefix before Usage parses argv.
/// Only its ancestors and descendants can supply inherited templates.
/// Keep ordinary siblings available, notably `choices run` providers.
pub(crate) fn assemble_for_command(
    root: &Path,
    requested: &CommandPath,
    texts: &Texts,
    explicit: Option<&SpecContext>,
) -> Result<(Assembled, CommandTree), Diagnostic> {
    let mut refs = collect_extends_refs(root, texts);
    let mut deferred = BTreeSet::new();
    if !requested.is_root() {
        for (file, _, _) in &refs {
            let (_, path) = crate::calls::place_in_tree_in(file, texts)?;
            if !requested.words().starts_with(path.words())
                && !path.words().starts_with(requested.words())
            {
                deferred.insert(file.clone());
            }
        }
        refs.retain(|(file, _, _)| !deferred.contains(file));
    }
    let assemble = |context| {
        if deferred.is_empty() {
            assemble_in_with_context(root, texts, context)
        } else {
            nusage_spec::assemble_directory(root, texts, context, &deferred)
        }
    };
    if let Some(ctx) = explicit {
        let assembled = assemble(Some(ctx))?;
        let tree = nusage_model::model_with_context(&assembled, Some(ctx))?;
        return Ok((assembled, tree));
    }
    let mut cached = None;
    let templates = resolve_live_templates(root, refs, None, &mut cached)?;
    let mut ctx = SpecContext {
        templates,
        ..Default::default()
    };
    let assembled = assemble((!ctx.is_empty()).then_some(&ctx))?;
    let task_types = resolve_live_task_types(root, task_type_refs(&assembled), None, &mut cached)?;
    ctx.task_types = task_types;
    let tree = nusage_model::model_with_context(&assembled, (!ctx.is_empty()).then_some(&ctx))?;
    Ok((assembled, tree))
}

/// Derive a [`SuppliedTemplate`] for a script's `#MISE extends` strictly from an explicit `mise tasks info --json` `usage_spec` object (without invoking ambient `mise`), excluding args/flags already declared in the script's own `#USAGE` header.
pub fn template_from_usage_spec_json(
    script: &Path,
    own_source: &str,
    usage_spec_json: &serde_json::Value,
    task_name: &str,
    source_dir: Option<PathBuf>,
) -> Result<SuppliedTemplate, String> {
    let mut mise_spec = crate::task::spec_from_usage_json(usage_spec_json, task_name)?;

    // Parse the script's own `#USAGE` lines (ignoring `#MISE extends`) to determine which args/flags
    // it already declares with its own KDL type annotations, so we only contribute inherited items.
    let mut own_kdl = String::new();
    for line in own_source.lines().skip(1) {
        if let Some(rest) = line
            .strip_prefix("#USAGE")
            .or_else(|| line.strip_prefix("#[USAGE]"))
            .or_else(|| line.strip_prefix("# [USAGE]"))
        {
            own_kdl.push_str(rest.trim());
            own_kdl.push('\n');
        } else if line.trim().is_empty() || line.trim().starts_with('#') {
            continue;
        } else {
            break;
        }
    }
    let (own_args, own_flags): (BTreeSet<String>, BTreeSet<String>) =
        if let Ok(own_spec) = usage::Spec::parse_str_with_path(&own_kdl, script) {
            let args = own_spec.cmd.args.iter().map(|a| a.name.clone()).collect();
            let flags = own_spec
                .cmd
                .flags
                .iter()
                .flat_map(|f| std::iter::once(f.name.clone()).chain(f.long.iter().cloned()))
                .collect();
            (args, flags)
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };

    mise_spec.cmd.args.retain(|a| !own_args.contains(&a.name));
    mise_spec
        .cmd
        .flags
        .retain(|f| !own_flags.contains(&f.name) && !f.long.iter().any(|l| own_flags.contains(l)));

    let rendered = mise_spec.to_string();
    let doc: KdlDocument = rendered
        .parse()
        .map_err(|err| format!("hydrated usage_spec did not render valid KDL: {err}"))?;
    let mut kept = String::new();
    for node in doc.nodes() {
        if matches!(
            node.name().value(),
            "min_usage_version" | "name" | "bin" | "about" | "long_about"
        ) {
            continue;
        }
        kept.push_str(node.to_string().trim());
        kept.push('\n');
    }
    Ok(SuppliedTemplate {
        usage: kept,
        source_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn binding(entries: &[(&str, &str)]) -> Result<Option<Value>, String> {
        let map: BTreeMap<&str, &str> = entries.iter().copied().collect();
        task_binding_from(|name| map.get(name).map(OsString::from))
            .map(|opt| opt.map(Value::Object))
    }

    #[test]
    fn native_task_env_binds_without_nus_mise_exports() {
        let got = binding(&[
            ("MISE_ORIGINAL_CWD", "/orig"),
            ("MISE_PROJECT_ROOT", "/proj"),
            ("MISE_MONOREPO_ROOT", "/mono"),
            ("MISE_CONFIG_ROOT", "/cfg"),
            ("MISE_TASK_NAME", "//app:build"),
            ("MISE_TASK_FILE", "/cfg/mise.toml"),
            ("MISE_TASK_DIR", "/cfg"),
            ("MISE_TASK_COLOR", ""),
            ("MISE_TASK_TIMINGS", "0"),
            ("MISE_TASK_MATRIX", "node@20 pnpm@9"),
            ("MISE_TASK_LOCKS", "cargo,db"),
            ("MISE_AFFECTED", "1"),
            ("MISE_AFFECTED_BASE", "main"),
            ("MISE_AFFECTED_HEAD", "HEAD"),
            ("MISE_ENV", "dev,local"),
            ("MISE_ENV_FILE", ".env.dev"),
            ("MISE_GITHUB_TOKEN", "secret-must-not-leak"),
        ])
        .unwrap()
        .expect("task context should bind $mise");

        assert_eq!(got["original"]["cwd"], "/orig");
        assert_eq!(got["project"]["root"], "/proj");
        assert_eq!(got["monorepo"]["root"], "/mono");
        assert_eq!(got["config_root"], "/cfg");
        assert_eq!(got["config"]["root"], "/cfg");
        assert_eq!(got["task"]["name"], "//app:build");
        assert_eq!(got["task"]["file"], "/cfg/mise.toml");
        assert_eq!(got["task"]["dir"], "/cfg");
        assert_eq!(got["task"]["color"], "");
        assert_eq!(got["task"]["timings"], "0");
        assert_eq!(got["task"]["matrix"], "node@20 pnpm@9");
        assert_eq!(got["task"]["locks"], "cargo,db");
        assert_eq!(got["affected"]["value"], "1");
        assert_eq!(got["affected"]["base"], "main");
        assert_eq!(got["affected"]["head"], "HEAD");
        assert_eq!(got["env"]["value"], "dev,local");
        assert_eq!(got["env"]["file"], ".env.dev");
        assert!(!got.to_string().contains("secret-must-not-leak"));
    }

    #[test]
    fn each_task_context_marker_activates_native_binding() {
        for (marker, field, sample) in [
            ("MISE_TASK_NAME", "name", "lint"),
            ("MISE_TASK_FILE", "file", "/repo/mise.toml"),
            ("MISE_TASK_DIR", "dir", "/repo"),
            ("MISE_TASK_MATRIX", "matrix", "rust@1.85"),
            ("MISE_TASK_LOCKS", "locks", "build"),
        ] {
            let got = binding(&[(marker, sample)])
                .unwrap()
                .unwrap_or_else(|| panic!("{marker} should activate $mise"));
            assert_eq!(got["task"][field], sample, "{marker}");
        }
    }

    #[test]
    fn non_task_shell_env_does_not_spuriously_bind_mise() {
        assert_eq!(binding(&[]).unwrap(), None);
        assert_eq!(
            binding(&[
                ("MISE_ENV", "dev"),
                ("MISE_ENV_FILE", ".env"),
                ("MISE_PROJECT_ROOT", "/proj"),
                ("MISE_CONFIG_ROOT", "/proj"),
                ("MISE_MONOREPO_ROOT", "/mono"),
                ("MISE_ORIGINAL_CWD", "/orig"),
                ("MISE_TASK_TIMINGS", "1"),
                ("MISE_TASK_COLOR", ""),
                ("MISE_TASK_NAME", ""),
            ])
            .unwrap(),
            None
        );
        // Project `[env] NUS_MISE` exists outside tasks when `mise activate`/`mise exec` is active.
        assert_eq!(
            binding(&[("NUS_MISE", r#"{"env":{},"mise_env":["dev"]}"#)]).unwrap(),
            None
        );
    }

    #[test]
    fn task_marker_merges_nus_mise_without_requiring_nus_mise_vars() {
        let got = binding(&[
            (
                "NUS_MISE",
                r#"{"env":{},"config_source":"drop","usage":{"k":"v"},"mise_env":["work"]}"#,
            ),
            ("MISE_TASK_NAME", "status"),
            ("MISE_TASK_LOCKS", "deploy"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(got["mise_env"], json!(["work"]));
        assert_eq!(got["task"]["name"], "status");
        assert_eq!(got["task"]["locks"], "deploy");
        assert!(got.get("config_source").is_none());
        assert!(got.get("usage").is_none());
    }

    #[test]
    fn merges_nus_mise_and_nus_mise_vars_with_native_task_env() {
        let got = binding(&[
            ("NUS_MISE", r#"{"env":{},"mise_env":["ci"]}"#),
            ("NUS_MISE_VARS", r#"[["channel","beta"],["n",3]]"#),
            ("MISE_TASK_NAME", "release"),
            ("MISE_TASK_MATRIX", "os@linux"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(got["mise_env"], json!(["ci"]));
        assert_eq!(got["vars"], json!({"channel": "beta", "n": 3}));
        assert_eq!(got["task"]["name"], "release");
        assert_eq!(got["task"]["matrix"], "os@linux");
    }

    #[test]
    fn preserves_validation_errors_for_invalid_combinations_and_payloads() {
        assert_eq!(
            binding(&[("NUS_MISE_VARS", "[]")]).unwrap_err(),
            "NUS_MISE_VARS requires NUS_MISE"
        );
        assert_eq!(
            binding(&[("MISE_TASK_NAME", "t"), ("NUS_MISE_VARS", "[]")]).unwrap_err(),
            "NUS_MISE_VARS requires NUS_MISE"
        );
        assert_eq!(
            binding(&[("MISE_TASK_NAME", "t"), ("NUS_MISE", "not-json")]).unwrap_err(),
            "NUS_MISE must be a JSON object"
        );
        assert_eq!(
            binding(&[
                ("MISE_TASK_NAME", "t"),
                ("NUS_MISE", r#"{"env":{"SECRET":"x"}}"#),
            ])
            .unwrap_err(),
            "NUS_MISE must omit or empty the process environment"
        );
        assert_eq!(
            binding(&[
                ("NUS_MISE", r#"{"env":{}}"#),
                ("NUS_MISE_VARS", r#"{"bad":1}"#),
            ])
            .unwrap_err(),
            "NUS_MISE_VARS must contain JSON [name, value] pairs"
        );
        assert_eq!(
            binding(&[
                ("NUS_MISE", r#"{"env":{}}"#),
                ("NUS_MISE_VARS", r#"[["a",1],["a",2]]"#),
            ])
            .unwrap_err(),
            "duplicate variable in NUS_MISE_VARS"
        );
        assert_eq!(
            binding(&[
                ("NUS_MISE", r#"{"env":{},"task":"conflict"}"#),
                ("MISE_TASK_NAME", "t"),
            ])
            .unwrap_err(),
            "conflicting Mise context field for MISE_TASK_NAME"
        );
    }

    #[test]
    fn project_accepts_matrix_and_locks_and_rejects_unknown_env() {
        let projected = project(
            json!({
                "env": {
                    "MISE_TASK_MATRIX": "py@3.12",
                    "MISE_TASK_LOCKS": "gpu"
                }
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
        assert_eq!(projected["task"]["matrix"], "py@3.12");
        assert_eq!(projected["task"]["locks"], "gpu");

        let rejected = project(
            json!({ "env": { "MISE_UNKNOWN_SECRET": "x" } })
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap_err();
        assert!(
            rejected.contains("native task execution fields"),
            "{rejected}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolver_shares_a_monorepo_listing_but_keeps_other_projects_separate() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("nusage-resolver-per-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let proj_a = dir.join("proj_a");
        let proj_b = dir.join("proj_b");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let script_a = proj_a.join("a.nu");
        let script_b = proj_b.join("b.nu");
        std::fs::write(&script_a, "#!/usr/bin/env nus\n#MISE extends=\"base\"\n").unwrap();
        std::fs::write(&script_b, "#!/usr/bin/env nus\n#MISE extends=\"base\"\n").unwrap();

        let log = dir.join("ls.log");
        let fake_mise = bin.join("mise");
        std::fs::write(
            &fake_mise,
            format!(
                r#"#!/bin/sh
if [ "$1" = "tasks" ] && [ "$2" = "ls" ]; then
  echo "$PWD" >> "{log}"
  case "$PWD" in
    */proj_a) printf '[{{"name":"ta","file":"{a}","usage":"flag \\"--from-a\\""}}]\n' ;;
    */proj_b) printf '[{{"name":"tb","file":"{b}","usage":"flag \\"--from-b\\""}}]\n' ;;
  esac
  exit 0
fi
exit 1
"#,
                log = log.display(),
                a = script_a.display(),
                b = script_b.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_mise, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut env = BTreeMap::new();
        env.insert("PATH".into(), format!("{}:/bin:/usr/bin", bin.display()));
        env.insert("MISE_MONOREPO_ROOT".into(), proj_a.display().to_string());

        let dep_a = nusage_spec::Dependency {
            kind: nusage_spec::DependencyKind::Template,
            command: CommandPath::root(),
            file: script_a.clone(),
            line: Some(2),
            name: "base".into(),
        };
        let dep_b = nusage_spec::Dependency {
            kind: nusage_spec::DependencyKind::Template,
            command: CommandPath::root(),
            file: script_b.clone(),
            line: Some(2),
            name: "base".into(),
        };

        let mut resolver = Resolver::default();
        let mut facts_a = SpecContext::default();
        resolver
            .supply_in_env(&script_a, &mut facts_a, &[&dep_a], Some(&env))
            .unwrap();
        assert!(facts_a.templates["base"].usage.contains("--from-a"));

        // Different project directory must NOT reuse proj_a's cached task listing.
        let mut facts_b = SpecContext::default();
        resolver
            .supply_in_env(&script_b, &mut facts_b, &[&dep_b], Some(&env))
            .unwrap();
        assert!(facts_b.templates["base"].usage.contains("--from-b"));

        // A lookup below proj_a can reuse its --all listing.
        let nested = proj_a.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let mut facts_a2 = SpecContext::default();
        resolver
            .supply_in_env(&nested, &mut facts_a2, &[&dep_a], Some(&env))
            .unwrap();
        assert!(facts_a2.templates["base"].usage.contains("--from-a"));

        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().count(),
            2,
            "expected 1 call per project dir:\n{calls}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
