//! The calls of `mise run` that nusage's own `mise_lookups` test makes, here with the plugin.
#![cfg(unix)]

#[path = "../../nusage/tests/mise_lookup/mod.rs"]
mod mise_lookup;

use std::fs;
use std::process::Command;

use mise_lookup::Project;

fn shell(project: &Project, code: &str) -> Command {
    let plugin = env!("CARGO_BIN_EXE_nu_plugin_nus");
    let nu = |code: &str| {
        let mut command = project.command("nu");
        command.args(["-n", "--plugins", &format!("[{plugin:?}]"), "-c", code]);
        command
    };
    let module = nu("nus mise-output --module").output().unwrap();
    assert!(module.status.success(), "{module:?}");
    fs::write(project.dir().join("wrapper.nu"), module.stdout).unwrap();
    nu(&format!("use wrapper.nu *; {code}"))
}

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn the_first_call_in_an_untrusted_project_returns_the_declared_value() {
    mise_lookup::first_call_in_an_untrusted_project(scratch().path(), shell);
}

#[test]
fn a_project_that_mise_refuses_to_trust_stays_untrusted() {
    mise_lookup::refused_trust(scratch().path(), shell);
}

#[test]
fn a_failed_lookup_leaves_the_error_to_mise() {
    mise_lookup::failed_lookups(scratch().path(), shell);
}

#[test]
fn a_call_that_only_mise_understands_works_as_text() {
    mise_lookup::calls_that_only_mise_understands(scratch().path(), shell);
}

#[test]
fn a_dependency_gets_the_arguments_that_mise_gives_it() {
    mise_lookup::dependencies_with_arguments(scratch().path(), shell);
}

#[test]
fn a_call_without_a_single_task_returns_text() {
    mise_lookup::calls_without_a_lookup(scratch().path(), shell);
}

#[test]
fn a_task_without_its_dependencies_returns_text() {
    mise_lookup::skipped_dependencies(scratch().path(), shell);
}

#[test]
fn a_task_is_looked_up_with_the_profile_that_mise_uses() {
    mise_lookup::profiles(scratch().path(), shell);
}

#[test]
fn a_dependency_is_looked_up_in_the_project_of_its_task() {
    mise_lookup::dependencies_in_a_monorepo(scratch().path(), shell);
}
