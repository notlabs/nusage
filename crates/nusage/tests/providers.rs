//! A choice provider belongs to one declaration in the command tree.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use nusage_model::{CommandPath, Completer};
use serde_json::{Value, json};

fn scripts(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-providers-{name}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    dir
}

fn nus(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn has_nu() -> bool {
    let available = Command::new("nu").arg("--version").output().is_ok();
    assert!(available || std::env::var("CI").as_deref() != Ok("true"));
    available
}

fn declaration(dir: &Path, path: &[&str]) -> nusage_model::Command {
    let assembled = nusage_spec::declare_in(dir, &Default::default(), &Default::default()).unwrap();
    nusage_model::model(&assembled)
        .unwrap()
        .commands
        .into_iter()
        .find(|cmd| cmd.path.words() == path)
        .unwrap()
}

fn preview_argv(dir: &Path, script: &str, args: &[&str], pending: bool) -> Value {
    let explain = nus(dir, &[&["explain", script, "--"][..], args].concat());
    let report: Value = serde_json::from_str(&success(explain)).unwrap();
    let plan = nus(
        dir,
        &[&["plan", "--strict", script, "--"][..], args].concat(),
    );
    assert_eq!(plan.status.success(), !pending, "{plan:?}");
    let plan: nusage_nu::plan::PlanReport = serde_json::from_slice(&plan.stdout).unwrap();
    let bound = Value::Object(plan.call.bound_arguments);
    if pending {
        assert_eq!(report["valid"], Value::Null, "{report}");
        assert_eq!(report["usage"], Value::Null, "{report}");
        assert!(
            report["pending"][0]
                .as_str()
                .unwrap()
                .contains("flags.target")
        );
        assert!(
            plan.analysis
                .unsupported_reasons
                .iter()
                .any(|r| r.contains("dynamic choices") && r.contains("flags.target"))
        );
    } else {
        assert_eq!(report["valid"], true, "{report}");
        assert_eq!(report["pending"], json!([]));
        assert_eq!(report["usage"]["cmd"], bound["cmd"]);
        assert_eq!(report["usage"]["args"], bound["args"]);
        assert_eq!(report["usage"]["flags"]["target"], bound["flags"]["target"]);
    }
    bound
}

fn replay(dir: &Path, script: &str, bound: &Value, pending: bool) {
    let replay = nus(
        dir,
        &[
            "plan",
            "--strict",
            "--args-json",
            &bound.to_string(),
            script,
        ],
    );
    assert_eq!(replay.status.success(), !pending, "{replay:?}");
    if pending {
        assert!(
            String::from_utf8_lossy(&replay.stdout).contains("dynamic choices"),
            "{replay:?}"
        );
    }
}

fn preview(dir: &Path, script: &str, args: &[&str], pending: bool) -> Value {
    let bound = preview_argv(dir, script, args, pending);
    replay(dir, script, &bound, pending);
    bound
}

const FLAG: &str = r#"#USAGE flag "--target <target>" { choices run="echo dev | tee checked" }"#;
const BODY: &str = "'ran' | save --force handled\n$usage | to nuon\n";

fn check_flag(dir: &Path, script: &str, before: &[&str], after: &[&str]) {
    let path = [before, after].concat();
    let invalid = [before, &["--target", "outside"], after].concat();
    let valid = [before, &["--target", "dev"], after].concat();
    let omitted = preview(dir, script, &path, false);
    assert_eq!(omitted["cmd"], json!(path));
    assert!(omitted["flags"]["target"].is_null());
    let expected = json!({"cmd":path,"args":{},"flags":{"target":"outside"}});
    assert_eq!(preview(dir, script, &invalid, true), expected);
    let checked = dir.join("checked");
    let handled = dir.join("handled");
    assert!(!checked.exists() && !handled.exists());
    if has_nu() {
        let bad = nus(dir, &[&[script][..], &invalid].concat());
        assert_eq!(bad.status.code(), Some(2), "{bad:?}");
        assert!(checked.exists() && !handled.exists(), "{bad:?}");
        fs::remove_file(&checked).unwrap();
        let out = success(nus(dir, &[&[script][..], &valid].concat()));
        assert!(checked.exists() && handled.exists(), "{out}");
        let value = nuon::from_nuon(out.trim(), None).unwrap();
        assert_eq!(
            nusage_plugin::value::to_json(&value).unwrap(),
            json!({"cmd":path,"args":{},"flags":{"target":"dev"}})
        );
    }
}

#[test]
fn hidden_choices_are_pending_only_when_bound() {
    let dir = scripts("hidden");
    let flag = FLAG.replace(" {", " hide=#true {");
    fs::write(
        dir.join("tool.nu"),
        format!("#!/usr/bin/env nus\n{flag}\n{BODY}"),
    )
    .unwrap();
    check_flag(&dir, "tool.nu", &[], &[]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parent_only_choices_follow_the_flag_before_the_subcommand() {
    let dir = scripts("parent");
    fs::write(
        dir.join("mod.nu"),
        format!("#!/usr/bin/env nus\n{FLAG}\n$usage\n"),
    )
    .unwrap();
    fs::write(dir.join("leaf.nu"), format!("#!/usr/bin/env nus\n{BODY}")).unwrap();
    check_flag(&dir, "mod.nu", &[], &["leaf"]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_migration_target_completer_accepts_unlisted_values() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/subcommands/mycli");
    let args = ["db", "migrate", "outside"];
    let migrate = declaration(&dir, &args[..2]);
    assert_eq!(
        migrate.positionals[0].completer,
        Some(Completer::Command(CommandPath(vec![
            "db".into(),
            "targets".into()
        ])))
    );
    let bound = preview_argv(&dir, "mod.nu", &args, false);
    assert_eq!(bound["cmd"], json!(["db", "migrate"]));
    assert_eq!(bound["args"]["target"], "outside");
    // Let the fixture's typed defaults come from its declaration.
    replay(
        &dir,
        "mod.nu",
        &json!({"cmd":bound["cmd"], "args":bound["args"]}),
        false,
    );
    if has_nu() {
        success(nus(&dir, &[&["mod.nu"][..], &args].concat()));
    }
}

#[test]
fn earlier_values_can_require_a_validator_even_if_the_final_value_is_static() {
    let dir = scripts("repeated");
    let flag = FLAG.replace("choices run", "choices \"local\" run");
    fs::write(
        dir.join("tool.nu"),
        format!("#!/usr/bin/env nus\n{flag}\n{BODY}"),
    )
    .unwrap();
    let local = preview(&dir, "tool.nu", &["--target", "local"], false);
    let args = ["--target", "outside", "--target=local"];
    let bound = preview_argv(&dir, "tool.nu", &args, true);
    assert_eq!(bound, local);
    replay(&dir, "tool.nu", &bound, false);
    assert!(!dir.join("checked").exists());
    if has_nu() {
        let out = nus(&dir, &[&["tool.nu"][..], &args].concat());
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(dir.join("checked").exists() && !dir.join("handled").exists());
    }
    fs::remove_dir_all(dir).unwrap();
}

fn with_suggestions(name: &str) -> PathBuf {
    let dir = scripts(name);
    fs::write(dir.join("mod.nu"), "#!/usr/bin/env nus\n$usage\n").unwrap();
    let suggest = dir.join("suggest.nu");
    fs::write(
        &suggest,
        format!(
            r#"#!{}
#USAGE output ("list<string>")"nuon" default=#true
'called' | save --force suggested
[dev]
"#,
            env!("CARGO_BIN_EXE_nus")
        ),
    )
    .unwrap();
    fs::set_permissions(&suggest, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

const ARG: &str = r#"#USAGE arg "<target>" { choices run="./suggest.nu" }"#;

#[test]
fn a_sibling_completer_leaves_other_commands_validation_intact() {
    let dir = with_suggestions("mixed");
    fs::write(
        dir.join("leaf.nu"),
        format!("#!/usr/bin/env nus\n{FLAG}\n{BODY}"),
    )
    .unwrap();
    fs::write(
        dir.join("other.nu"),
        format!("#!/usr/bin/env nus\n{ARG}\n$usage | to nuon\n"),
    )
    .unwrap();
    let expected = json!({"cmd":["other"],"args":{"target":"outside"},"flags":{}});
    assert_eq!(
        preview(&dir, "mod.nu", &["other", "outside"], false),
        expected
    );
    if has_nu() {
        success(nus(&dir, &["mod.nu", "other", "--help"]));
        let out = success(nus(&dir, &["mod.nu", "other", "outside"]));
        let value = nuon::from_nuon(out.trim(), None).unwrap();
        assert_eq!(nusage_plugin::value::to_json(&value).unwrap(), expected);
    }
    check_flag(&dir, "mod.nu", &["leaf"], &[]);
    assert!(!dir.join("suggested").exists());
    if has_nu() {
        // A direct invocation proves the marker would detect a provider call.
        success(
            Command::new(dir.join("suggest.nu"))
                .current_dir(&dir)
                .output()
                .unwrap(),
        );
        assert!(dir.join("suggested").exists());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_local_alias_keeps_the_inherited_flags_provider() {
    let dir = with_suggestions("inherited");
    fs::write(
        dir.join("mod.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag "--target <target>" global=#true { choices run="./suggest.nu" }
$usage
"#,
    )
    .unwrap();
    let local = FLAG.replace("--target", "-t --target");
    fs::write(
        dir.join("leaf.nu"),
        format!("#!/usr/bin/env nus\n{local}\n{BODY}"),
    )
    .unwrap();
    let leaf = declaration(&dir, &["leaf"]);
    assert!(matches!(
        leaf.flags[0].completer,
        Some(Completer::Command(_))
    ));
    let args = ["leaf", "-t", "outside"];
    let bound = preview(&dir, "mod.nu", &args, false);
    assert_eq!(bound["flags"]["target"], "outside");
    if has_nu() {
        success(nus(&dir, &[&["mod.nu"][..], &args].concat()));
        assert!(dir.join("handled").exists());
    }
    assert!(!dir.join("checked").exists() && !dir.join("suggested").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_positional_and_flag_can_share_a_name_without_sharing_a_provider() {
    let dir = with_suggestions("both");
    fs::write(
        dir.join("both.nu"),
        format!("#!/usr/bin/env nus\n{ARG}\n{FLAG}\n{BODY}"),
    )
    .unwrap();
    let both = declaration(&dir, &["both"]);
    assert!(matches!(
        both.positionals[0].completer,
        Some(Completer::Command(_))
    ));
    assert_eq!(both.flags[0].completer, Some(Completer::Spec));
    let args = ["both", "outside", "--target", "outside"];
    let bound = preview(&dir, "mod.nu", &args, true);
    assert_eq!(bound["args"]["target"], "outside");
    assert!(!dir.join("checked").exists());
    if has_nu() {
        let out = nus(&dir, &[&["mod.nu"][..], &args].concat());
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(dir.join("checked").exists() && !dir.join("handled").exists());
    }
    assert!(!dir.join("suggested").exists());
    fs::remove_dir_all(dir).unwrap();
}
