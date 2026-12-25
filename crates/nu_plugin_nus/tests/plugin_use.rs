//! Scripts that load a plugin with `plugin use`, here the workspace's own, from a registry that `plugin add` wrote.
//! Nushell reads the signatures from the registry while it parses, and so does `nus check`.

use std::fs;
use std::path::Path;
use std::process::Command;

/// A folder with the registry `plugins.msgpackz`.
fn registered() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    nusage::plugin_cmd::PluginRegister {
        path: Some(env!("CARGO_BIN_EXE_nu_plugin_nus").into()),
        plugin_config: Some(dir.path().join("plugins.msgpackz")),
        print: false,
    }
    .execute()
    .unwrap();
    dir
}

/// What `nus check` says about a script with this text.
fn check(dir: &Path, text: &str) -> Result<(), String> {
    let script = dir.join("script.nu");
    fs::write(&script, text).unwrap();
    nusage::check_script_with_context(&script, &[], Some(&[]), Some(&Default::default()))
        .map_err(|why| why.to_string())
}

const SCRIPT: &str = r#"#!/usr/bin/env nus
const registry = path self plugins.msgpackz
plugin use --plugin-config $registry nus
'{"ok": 1}' | nus validate --schema-json '{"type": "object"}'
"#;

/// Without the registry, `nus validate` is a call of the script'"'"'s `nus`, as `query web` is one of Nushell'"'"'s own `query`.
const HANDLERS: &str = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "check" { arg "<json>" }
#USAGE cmd "list"
const registry = path self plugins.msgpackz
def nus [] {}
export def check [usage] {
  plugin use --plugin-config $registry nus
  let findings = $usage.args.json | nus validate --schema-json '{"type": "object"}'
  print $"findings: ($findings | length)"
}
export def list [usage] { [1 2 3] }
"#;

#[test]
fn a_script_is_checked_with_the_signatures_of_its_plugin() {
    let dir = registered();
    let dir = dir.path();
    check(dir, SCRIPT).unwrap();
    check(dir, HANDLERS).unwrap();

    for script in [SCRIPT, HANDLERS] {
        let why = check(dir, &script.replace("--schema-json", "--schema-jsn")).unwrap_err();
        assert!(why.contains("schema-jsn"), "{why}");
        let why = check(dir, &script.replace("plugins.msgpackz", "missing.msgpackz")).unwrap_err();
        assert!(why.contains("File not found"), "{why}");
    }
}

/// These tests have no `nus` to run a script with, as another crate builds it.
/// So nusage chooses the handler here, for which it parses the script, and Nushell runs that handler.
#[test]
fn a_handler_runs_with_the_plugin_it_loads() {
    let dir = registered();
    let script = dir.path().join("script.nu");
    fs::write(&script, HANDLERS).unwrap();
    let (parsed, run) = nusage::route(&script, &["check".into(), "[]".into()]).unwrap();
    let nusage::Parsed::Record(usage) = parsed else {
        panic!("the arguments select a command");
    };
    let ran = Command::new("nu")
        .current_dir(dir.path())
        .args(["-n", "-c"])
        .arg(format!(
            "use {} check; check ({:?} | from nuon)",
            run.file_name().unwrap().to_string_lossy(),
            nusage_plugin::value::to_json(&usage).unwrap().to_string()
        ))
        .output()
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    // An array is not an object, which is one finding.
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "findings: 1");
}
