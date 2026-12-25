//! Scripts that load a plugin with `plugin use`, checked and run through the built `nus` program.
//! Nushell reads plugin signatures from the registry while it parses, and so does `nus check`.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Resolve `nu` on `PATH` to its real executable (including through Mise shims and symlinks)
/// and locate the `nu_plugin_query` binary shipped beside it.
fn nu_and_query_plugin() -> (PathBuf, PathBuf) {
    let out = Command::new("nu")
        .args(["--no-config-file", "--commands", "$nu.current-exe"])
        .output()
        .expect("run `nu` from PATH to locate its real executable");
    assert!(out.status.success(), "failed to locate `nu`: {out:?}");
    let raw = String::from_utf8(out.stdout).expect("nu path must be valid UTF-8");
    let nu = fs::canonicalize(raw.trim())
        .unwrap_or_else(|why| panic!("cannot resolve `nu` at `{}`: {why}", raw.trim()));
    let dir = nu
        .parent()
        .unwrap_or_else(|| panic!("`nu` at `{}` has no parent directory", nu.display()));
    let plugin = dir.join("nu_plugin_query");
    assert!(
        plugin.is_file(),
        "expected `nu_plugin_query` beside `nu` at {}, but it was not found",
        plugin.display()
    );
    (nu, plugin)
}

/// Create a temporary directory with `plugins.msgpackz` registering `nu_plugin_query`.
fn registered_fixture() -> (tempfile::TempDir, PathBuf) {
    let (nu, plugin) = nu_and_query_plugin();
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("plugins.msgpackz");
    let register = format!(
        "plugin add --plugin-config {} {}",
        nusage_nu::word(&registry.to_string_lossy()),
        nusage_nu::word(&plugin.to_string_lossy()),
    );
    let out = Command::new(&nu)
        .args(["--no-config-file", "--commands", &register])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "failed to register `nu_plugin_query`: {out:?}"
    );
    assert!(
        registry.is_file(),
        "registry file was not created at {}",
        registry.display()
    );
    (dir, nu)
}

fn run_nus(dir: &Path, nu: &Path, args: &[&str]) -> Output {
    let nu_dir = nu.parent().unwrap();
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", nu_dir)
        .args(args)
        .output()
        .unwrap()
}

const HANDLERS: &str = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "title" { arg "<html>" }
#USAGE cmd "ping"
const registry = path self plugins.msgpackz
export def title [usage] {
  plugin use --plugin-config $registry query
  $usage.args.html | query web --query title | flatten | first
}
export def ping [usage] {
  "pong"
}
"#;

#[test]
fn nus_checks_and_runs_handlers_with_plugin_use() {
    let (dir, nu) = registered_fixture();
    let root = dir.path();
    let script = root.join("page.nu");
    let script_arg = script.to_str().unwrap();

    // 1. `nus check` accepts the valid script.
    fs::write(&script, HANDLERS).unwrap();
    let ok = run_nus(root, &nu, &["check", script_arg]);
    assert!(ok.status.success(), "{ok:?}");

    // 2. `nus check` catches a misspelled flag of `query web`.
    let bad_flag = root.join("bad_flag.nu");
    fs::write(&bad_flag, HANDLERS.replace("--query", "--qurey")).unwrap();
    let err = run_nus(root, &nu, &["check", bad_flag.to_str().unwrap()]);
    assert!(
        !err.status.success(),
        "expected misspelled flag to fail: {err:?}"
    );
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(stderr.contains("qurey"), "{stderr}");

    // 3. `nus check` reports a missing registry file.
    let missing = root.join("missing_registry.nu");
    fs::write(
        &missing,
        HANDLERS.replace("plugins.msgpackz", "missing.msgpackz"),
    )
    .unwrap();
    let err = run_nus(root, &nu, &["check", missing.to_str().unwrap()]);
    assert!(
        !err.status.success(),
        "expected missing registry to fail: {err:?}"
    );
    let stderr = String::from_utf8_lossy(&err.stderr);
    assert!(stderr.contains("File not found"), "{stderr}");

    // 4. Running the plugin-using handler through `nus` extracts the HTML title.
    let html = "<html><head><title>Hello from query</title></head><body></body></html>";
    let ran = run_nus(root, &nu, &[script_arg, "title", html]);
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout).trim(),
        "Hello from query"
    );

    // 5. Running the other handler, which loads no plugin, works too.
    let ping = run_nus(root, &nu, &[script_arg, "ping"]);
    assert!(ping.status.success(), "{ping:?}");
    assert_eq!(String::from_utf8_lossy(&ping.stdout).trim(), "pong");
}
