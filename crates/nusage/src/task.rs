//! A public task is identified by Mise or a supplied snapshot. Project-relative files
//! belong to the declaring config, even when the task runs in a different directory.
use nusage_nu::plan::{MiseContext, MiseContextKind, MiseTaskContext, MiseTool};
use nusage_spec::Diagnostic;
use std::path::{Path, PathBuf};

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
