//! `nus check` for a secret that a Mise task gets in `mise.toml`, where the script can't show it.
//!
//! The script's own header is held to its `#MISE secrets` whenever it is read, see `nusage_spec`'s `secret` module.
//! Mise ignores that line in a script that `mise.toml` names with `file=`, and the task's grants are in `mise.toml` instead.
//! Only Mise knows those, and listing its tasks can take seconds in a large repository.
//! So this asks once per check, and only if a parameter reads a variable.
//!
//! A script can be the `file` of several tasks with different grants.
//! Each one can start it, so a parameter may take a secret of none of them.

use std::path::{Path, PathBuf};

use nusage_spec::{Diagnostic, Texts};

use crate::calls::place_in_tree;
use crate::mise_host::{Resolver, discovery_dir};

/// What is wrong with the parameters of the script or the tree of scripts at `target`.
///
/// A check doesn't need Mise: without it there are no tasks, and if it can't list them, as with a config that is not trusted, a warning says so.
pub(crate) fn check_with_host(target: &Path, host: &mut Resolver) -> Vec<Diagnostic> {
    let script = if target.is_dir() {
        target.join("mod.nu")
    } else {
        target.to_path_buf()
    };
    // Whatever keeps the headers from being read is a finding of the check of the scripts themselves.
    let Ok((root, path)) = place_in_tree(&script) else {
        return Vec::new();
    };
    let Ok((assembled, _, _)) = crate::declare_with_mise(&root, &path, &Texts::new(), None, host)
    else {
        return Vec::new();
    };
    let mut parameters = assembled.env_parameters();
    parameters.retain(|parameter| parameter.reaches(&path));
    if parameters.is_empty() {
        return Vec::new();
    }
    let tasks = match host.granted_tasks(&discovery_dir(target)) {
        Ok(tasks) => tasks,
        Err(why) => {
            eprintln!(
                "warning: {}: Mise could not list its tasks, so no parameter was checked for a secret they are granted: {why}",
                target.display()
            );
            return Vec::new();
        }
    };
    let root = canonical(&root);
    let tasks: Vec<_> = tasks
        .into_iter()
        .filter_map(|task| {
            let (tree, command) = place_in_tree(&task.script).ok()?;
            (canonical(&tree) == root).then_some((task, command))
        })
        .collect();
    parameters
        .iter()
        .filter_map(|parameter| {
            parameter.variables.iter().find_map(|variable| {
                let names: Vec<&str> = tasks
                    .iter()
                    .filter(|(task, command)| {
                        parameter.reaches(command) && task.secrets.may_hold(variable)
                    })
                    .map(|(task, _)| task.name.as_str())
                    .collect();
                (!names.is_empty()).then(|| assembled.refuse_granted(parameter, variable, &names))
            })
        })
        .collect()
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
