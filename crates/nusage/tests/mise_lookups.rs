//! Calls of `mise run` in a script that Mise can't look up, or only after it trusts the project.
//! Here the script has no plugin and asks the `nus` program.
#![cfg(unix)]

#[path = "mise_lookup/mod.rs"]
mod mise_lookup;

use std::fs;
use std::process::Command;

use mise_lookup::Project;

fn script(project: &Project, code: &str) -> Command {
    let file = project.dir().join("caller.nu");
    fs::write(&file, format!("#!/usr/bin/env nus\n{code}\n")).unwrap();
    let mut command = project.command(env!("CARGO_BIN_EXE_nus"));
    command.arg(file);
    command
}

#[test]
fn the_first_call_in_an_untrusted_project_returns_the_declared_value() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::first_call_in_an_untrusted_project(temp.path(), script);
}

#[test]
fn a_project_that_mise_refuses_to_trust_stays_untrusted() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::refused_trust(temp.path(), script);
}

#[test]
fn a_failed_lookup_leaves_the_error_to_mise() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::failed_lookups(temp.path(), script);
}

#[test]
fn a_call_that_only_mise_understands_works_as_text() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::calls_that_only_mise_understands(temp.path(), script);
}

#[test]
fn a_dependency_gets_the_arguments_that_mise_gives_it() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::dependencies_with_arguments(temp.path(), script);
}

#[test]
fn a_call_without_a_single_task_returns_text() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::calls_without_a_lookup(temp.path(), script);
}

#[test]
fn a_task_without_its_dependencies_returns_text() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::skipped_dependencies(temp.path(), script);
}

#[test]
fn a_task_is_looked_up_with_the_profile_that_mise_uses() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::profiles(temp.path(), script);
}

#[test]
fn a_dependency_is_looked_up_in_the_project_of_its_task() {
    let temp = tempfile::tempdir().unwrap();
    mise_lookup::dependencies_in_a_monorepo(temp.path(), script);
}

/// Only a lookup that `mise run` follows trusts the project.
#[test]
fn a_command_that_runs_no_task_leaves_the_project_untrusted() {
    let temp = tempfile::tempdir().unwrap();
    let project = Project::new(
        temp.path(),
        "[env]\nNEEDS_TRUST = \"yes\"\n[tasks.rows]\nusage = 'output \"json\" framing=\"json\" default=#true'\nrun = 'echo 1'\n",
    );
    script(&project, "mise run rows");
    let nus = |args: &[&str]| {
        let out = project
            .command(env!("CARGO_BIN_EXE_nus"))
            .args(args)
            .output()
            .unwrap();
        assert!(!project.is_trusted(), "{args:?}: {out:?}");
        out
    };
    let checked = nus(&["check", "caller.nu"]);
    assert!(checked.status.success(), "{checked:?}");
    nus(&["plan", "caller.nu"]);
    for args in [
        &["plan", "rows"][..],
        &["model", "rows"],
        &["explain", "rows"],
        &["mise-output", "--", "rows"],
    ] {
        let out = nus(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("are not trusted")
                || String::from_utf8_lossy(&out.stdout).contains("are not trusted"),
            "{args:?}: {out:?}"
        );
    }
}
