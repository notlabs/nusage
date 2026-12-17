//! Host-boundary delegation to native `mise` for Mise-owned constructs.
//!
//! `nusage-spec` and `nusage-model` are standalone and never discover `MiseWorkspace` or parse `mise.toml` / `conf.d/*.toml` files.
//! When a script does not reference `#MISE extends` or colon-scoped task-backed KDL types `(scope:task)`, this module performs zero `mise` invocations.
//! When an explicit [`SpecContext`] is supplied, it is authoritative and `mise` is never queried.
//! Only when no explicit context was given AND a script actually references `#MISE extends` or `(scope:task)` does `nusage` ask native `mise` (`mise tasks ls --all --hidden --json`), preserving active `MISE_ENV` config-fragment selection, trust, and diagnostics.
//!
//! File tasks receive `$mise` without queries through the exports in `tests/mise/mise.toml`.
//! The project supplies resolved Tera fields, the task supplies its effective variables, and the task process supplies the execution fields below.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command as Process;

use nusage_model::{CommandPath, CommandTree};
use nusage_spec::{
    Assembled, Diagnostic, SpecContext, SuppliedTaskType, SuppliedTemplate, Texts,
    assemble_in_with_context, script_mise_extends, task_type_refs,
};
use serde_json::{Map, Value};
use usage::kdl::KdlDocument;

// Mise v2026.12.6 src/task/task_executor.rs, plus the profile selector.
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
    "MISE_AFFECTED",
    "MISE_AFFECTED_BASE",
    "MISE_AFFECTED_HEAD",
    "MISE_ENV",
    "MISE_ENV_FILE",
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

/// The project export can exist outside a task.
/// The task template supplies the effective variables, including an empty list when there are none.
pub(crate) fn task_binding() -> Result<Option<Map<String, Value>>, String> {
    let Some(vars) = std::env::var_os("NUS_MISE_VARS") else {
        return Ok(None);
    };
    let raw = std::env::var("NUS_MISE").map_err(|_| "NUS_MISE_VARS requires NUS_MISE")?;
    let mut fields: Map<String, Value> =
        serde_json::from_str(&raw).map_err(|_| "NUS_MISE must be a JSON object")?;
    if fields
        .get("env")
        .is_some_and(|v| !v.as_object().is_some_and(Map::is_empty))
    {
        return Err("NUS_MISE must omit or empty the process environment".into());
    }
    // These are specific to template rendering. The interpreter already binds $usage.
    fields.remove("config_source");
    fields.remove("usage");
    let pairs: Vec<(String, Value)> =
        serde_json::from_str(vars.to_str().ok_or("invalid NUS_MISE_VARS")?)
            .map_err(|_| "NUS_MISE_VARS must contain JSON [name, value] pairs")?;
    let mut vars = Map::new();
    for (key, value) in pairs {
        if vars.insert(key, value).is_some() {
            return Err("duplicate variable in NUS_MISE_VARS".into());
        }
    }
    fields.insert("vars".into(), Value::Object(vars));
    let mut env = Map::new();
    for &name in TASK_ENV {
        if let Ok(value) = std::env::var(name) {
            env.insert(name.into(), Value::String(value));
        }
    }
    fields.insert("env".into(), Value::Object(env));
    project(fields).map(Some)
}

#[derive(Debug)]
struct MiseListedTask {
    name: String,
    aliases: Vec<String>,
    dir: Option<PathBuf>,
    file: Option<PathBuf>,
    source: Option<PathBuf>,
    usage: Option<String>,
}

impl MiseListedTask {
    fn from_json(val: &serde_json::Value) -> Option<Self> {
        let obj = val.as_object()?;
        let name = obj.get("name")?.as_str()?.to_string();
        let aliases = obj
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let path_field = |key: &str| {
            obj.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        let usage = obj
            .get("usage")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Some(Self {
            name,
            aliases,
            dir: path_field("dir"),
            file: path_field("file"),
            source: path_field("source"),
            usage,
        })
    }
}

enum MiseTasksQuery {
    Ok(Vec<MiseListedTask>),
    Failed(String),
    Unavailable,
}

fn query_mise_tasks(dir: &Path) -> MiseTasksQuery {
    let output = match Process::new("mise")
        .args(["tasks", "ls", "--all", "--hidden", "--json"])
        .current_dir(dir)
        .output()
    {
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
        } else if entry.is_dir() && entry.join("mod.nu").is_file() {
            collect_extends_in(&entry, texts, out);
        }
    }
}

fn kdl_output_type(kdl: &str) -> Option<String> {
    let doc: KdlDocument = kdl.parse().ok()?;
    for node in doc.nodes() {
        if node.name().value() == "output"
            && let Some(ty) = node
                .entries()
                .iter()
                .find(|e| e.name().is_none())
                .and_then(|e| e.ty())
        {
            return Some(ty.value().to_string());
        }
    }
    None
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

fn resolve_live_templates(
    root: &Path,
    refs: Vec<(PathBuf, String, usize)>,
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
    if cached.is_none() {
        match query_mise_tasks(probe_dir) {
            MiseTasksQuery::Ok(tasks) => *cached = Some(tasks),
            MiseTasksQuery::Unavailable => {
                let (script, tpl, line) = &refs[0];
                return Err(Diagnostic::new(
                    script,
                    format!(
                        "`#MISE extends=\"{tpl}\"` requires native `mise` on PATH or explicit `templates` context"
                    ),
                )
                .at_line(*line));
            }
            MiseTasksQuery::Failed(detail) => {
                let (script, tpl, line) = &refs[0];
                return Err(Diagnostic::new(
                    script,
                    format!("`#MISE extends=\"{tpl}\"` failed native Mise resolution: {detail}"),
                )
                .at_line(*line));
            }
        }
    }
    let tasks = cached.as_deref().unwrap_or(&[]);
    let mut templates = BTreeMap::new();
    for (script, tpl, line) in refs {
        if templates.contains_key(&tpl) {
            continue;
        }
        let script_abs = std::path::absolute(&script).unwrap_or_else(|_| script.clone());
        let matched = tasks.iter().find(|task| {
            let Some(ref file) = task.file else {
                return false;
            };
            if file.is_absolute() {
                same_path(&script_abs, file)
            } else {
                same_path(&script_abs, &resolve_against(file, probe_dir))
            }
        });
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
        let usage = require_resolved_template_usage(raw_usage, &script, &tpl, line)?;
        // Leave `source_dir: None` so `header.rs` resolves any relative `include` against the
        // script's own directory (`spec_dir`), matching native Mise even when `task.dir` differs
        // from `config_root`.
        templates.insert(
            tpl,
            SuppliedTemplate {
                usage,
                source_dir: None,
            },
        );
    }
    Ok(templates)
}

pub(crate) fn search_provider(name: &str) -> Result<BTreeMap<String, SuppliedTaskType>, String> {
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    resolve_live_task_types(&dir, vec![(name.to_owned(), dir.clone(), 1)], &mut None)
        .map_err(|why| why.to_string())
}

fn resolve_live_task_types(
    root: &Path,
    refs: Vec<(String, PathBuf, usize)>,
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
    if cached.is_none() {
        match query_mise_tasks(probe_dir) {
            MiseTasksQuery::Ok(tasks) => *cached = Some(tasks),
            MiseTasksQuery::Unavailable => {
                let (task_name, file, line) = &refs[0];
                return Err(Diagnostic::new(
                    file,
                    format!(
                        "task type `{task_name}` requires native `mise` on PATH or explicit `task_types` context"
                    ),
                )
                .at_line(*line));
            }
            MiseTasksQuery::Failed(detail) => {
                let (task_name, file, line) = &refs[0];
                return Err(Diagnostic::new(
                    file,
                    format!("task type `{task_name}` failed native Mise resolution: {detail}"),
                )
                .at_line(*line));
            }
        }
    }
    let tasks = cached.as_deref().unwrap_or(&[]);
    let mut task_types = BTreeMap::new();
    for (task_name, file, line) in refs {
        let matched = tasks
            .iter()
            .find(|t| t.name == task_name || t.aliases.iter().any(|a| a == &task_name));
        let Some(task) = matched else {
            return Err(Diagnostic::new(
                &file,
                format!("task type `{task_name}` is not an active Mise task"),
            )
            .at_line(line));
        };
        let Some(ref task_file) = task.file else {
            return Err(Diagnostic::new(
                &file,
                format!(
                    "task type `{task_name}` is an active Mise task without a backing `.nu` `file` module"
                ),
            )
            .at_line(line));
        };
        let module = if task_file.is_absolute() {
            task_file.clone()
        } else if let Some(dir) = task.dir.as_deref() {
            let dir_contains_source = task.source.as_deref().is_none_or(|src| {
                let src_abs = std::path::absolute(src).unwrap_or_else(|_| src.to_path_buf());
                let dir_abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
                src_abs.starts_with(&dir_abs)
            });
            let candidate = resolve_against(task_file, dir);
            if dir_contains_source && candidate.is_file() {
                candidate
            } else {
                return Err(Diagnostic::new(
                    &file,
                    format!(
                        "task type `{task_name}` returned relative `file` `{}` with working directory `{}` (not guaranteed to be `config_root`); native `mise tasks ls --json` exposes working `dir` rather than `config_root` — use an absolute `file` path or supply explicit `task_types` context",
                        task_file.display(),
                        dir.display()
                    ),
                )
                .at_line(line));
            }
        } else {
            return Err(Diagnostic::new(
                &file,
                format!(
                    "task type `{task_name}` returned relative `file` `{}` without a base directory; supply explicit `task_types` context",
                    task_file.display()
                ),
            )
            .at_line(line));
        };
        let return_type = task
            .usage
            .as_deref()
            .filter(|u| !u.contains("{{") && !u.contains("{%"))
            .and_then(kdl_output_type);
        task_types.insert(
            task_name,
            SuppliedTaskType {
                module,
                return_type,
                kind_arg: None,
            },
        );
    }
    Ok(task_types)
}

/// One native task listing per invocation, even when a template introduces a task type.
#[derive(Default)]
pub(crate) struct Resolver {
    cached: Option<Vec<MiseListedTask>>,
}

impl Resolver {
    pub(crate) fn supply(
        &mut self,
        root: &Path,
        facts: &mut SpecContext,
        needs: &[&nusage_spec::Dependency],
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
        facts
            .templates
            .extend(resolve_live_templates(root, templates, &mut self.cached)?);
        facts
            .task_types
            .extend(resolve_live_task_types(root, types, &mut self.cached)?);
        Ok(())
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
    let templates = resolve_live_templates(root, collect_extends_refs(root, texts), &mut cached)?;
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
            let (_, path) = crate::calls::place_in_tree(file)?;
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
    let templates = resolve_live_templates(root, refs, &mut cached)?;
    let mut ctx = SpecContext {
        templates,
        ..Default::default()
    };
    let assembled = assemble((!ctx.is_empty()).then_some(&ctx))?;
    let task_types = resolve_live_task_types(root, task_type_refs(&assembled), &mut cached)?;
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
    let mut mise_spec = crate::plan::spec_from_usage_json(usage_spec_json, task_name)?;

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
