//! A command's host requirements follow Usage selection, including aliases.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::process::Command;

use nusage::{Parsed, SpecContext, SuppliedTemplate, parse_with_context};

#[test]
fn supplied_mounts_cannot_add_flags_to_a_route_that_skips_them() {
    let dir = std::env::temp_dir().join(format!("nusage-route-local-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("tool.nu");
    fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd local
#USAGE mount run="discover"
export def local [usage] { $usage }
"#,
    )
    .unwrap();
    let mut facts = SpecContext::default();
    facts.mount_outputs.insert(
        "discover".into(),
        "flag \"--remote <v>\" global=#true".into(),
    );
    let args = ["local".into(), "--remote".into(), "x".into()];
    assert!(matches!(
        parse_with_context(&script, &args, Some(&facts)),
        Ok(Parsed::Rejected(_))
    ));
    facts
        .mount_outputs
        .insert("discover".into(), "not valid kdl {".into());
    assert!(matches!(
        parse_with_context(&script, &args[..1], Some(&facts)),
        Ok(Parsed::Record(_))
    ));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn root_argv_and_direct_file_resolve_only_the_selected_branch() {
    let Ok(nu) = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
    else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    };
    assert!(nu.status.success(), "{nu:?}");
    let dir = std::env::temp_dir().join(format!("nusage-route-{}", std::process::id()));
    let tools = dir.join("tools");
    fs::create_dir_all(&tools).unwrap();
    symlink(String::from_utf8(nu.stdout).unwrap().trim(), dir.join("nu")).unwrap();
    symlink("/bin/sh", dir.join("sh")).unwrap();
    const MOUNT: &str = "echo mount >> called; echo 'cmd build'";
    let discovery = format!("#USAGE mount run=\"{MOUNT}\"\n$usage.cmd | str join ' '");
    for (name, body) in [
        (
            "mod",
            "#USAGE subcommand_required #true\n#USAGE flag \"--channel <name>\" global=#true",
        ),
        (
            "local",
            "#USAGE alias \"go\"\n#USAGE arg (int)\"<id>\"\n$usage.args.id + 1",
        ),
        ("hosted", "#MISE extends=\"project\"\n$usage"),
        ("typed", "#USAGE arg (demo:item)\"<id>\"\n$usage"),
        ("discover", &discovery),
    ] {
        fs::write(
            tools.join(format!("{name}.nu")),
            format!("#!/usr/bin/env nus\n{body}\n"),
        )
        .unwrap();
    }
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", &dir)
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["tools/local.nu", "41"][..],
        &["tools/mod.nu", "local", "41"],
        // The global flag's value is itself a command name.
        &["tools/mod.nu", "--channel", "hosted", "go", "41"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");
    }
    for (command, missing) in [("hosted", "project"), ("typed", "demo:item")] {
        let out = run(&["tools/mod.nu", command]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(missing),
            "{out:?}"
        );
    }
    let mut context = SpecContext::default();
    context.templates.insert(
        "project".into(),
        SuppliedTemplate {
            usage: "flag \"--project <name>\"".into(),
            source_dir: None,
        },
    );
    let root = tools.join("mod.nu");
    let args = ["hosted".into(), "--project".into(), "demo".into()];
    let Parsed::Record(record) = parse_with_context(&root, &args, Some(&context)).unwrap() else {
        panic!("supplied template must allow its own flag")
    };
    assert_eq!(
        record
            .get_data_by_key("flags")
            .unwrap()
            .get_data_by_key("project")
            .unwrap()
            .as_str()
            .unwrap(),
        "demo"
    );
    let args = ["discover".into(), "build".into()];
    let Err(err) = parse_with_context(&root, &args, Some(&context)) else {
        panic!("missing mount must be reported")
    };
    assert!(err.to_string().contains("mount"), "{err}");
    context
        .mount_outputs
        .insert(MOUNT.into(), "cmd build".into());
    assert!(matches!(
        parse_with_context(&root, &args, Some(&context)),
        Ok(Parsed::Record(_))
    ));
    let marker = dir.join("called");
    assert!(!marker.exists());
    let out = run(&["tools/mod.nu", "discover", "build"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "discover build"
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "mount\n");
    use std::os::unix::fs::PermissionsExt;
    let provider = dir.join("discover");
    fs::write(
        &provider,
        r#"#!/usr/bin/env nu
def main [--cd: string] {
    $cd | save received
    'cmd ok; cmd other { mount run="echo wrong > sibling" }'
}
"#,
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join("dynamic.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag "--cd <path>" global=#true
#USAGE mount run="./discover"
$usage.cmd | str join ' '
"#,
    )
    .unwrap();
    let out = run(&["dynamic.nu", "--cd", "a folder", "ok"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    assert_eq!(
        fs::read_to_string(dir.join("received")).unwrap(),
        "a folder"
    );
    assert!(!dir.join("sibling").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mounted_kdl_annotations_survive_live_invocation_and_supplied_planning() {
    let Ok(nu) = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
    else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    };
    assert!(nu.status.success(), "{nu:?}");
    let dir = std::env::temp_dir().join(format!("nusage-route-ann-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    symlink(String::from_utf8(nu.stdout).unwrap().trim(), dir.join("nu")).unwrap();
    symlink("/bin/sh", dir.join("sh")).unwrap();

    let mount_kdl = r#"cmd "build" { flag (int)"--jobs <n>" }"#;
    let mount_run = format!("printf '%s\\n' '{mount_kdl}'");
    let script = dir.join("tool.nu");
    fs::write(
        &script,
        format!(
            "#!/usr/bin/env nus\n#USAGE mount run={mount_run:?}\n[($usage.flags.jobs | describe) $usage.flags.jobs] | to nuon\n"
        ),
    )
    .unwrap();

    // 1. Live `nus` invocation binds mounted `(int)` flag as native Nu `int`.
    let live = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", &dir)
        .args(["tool.nu", "build", "--jobs", "4"])
        .output()
        .unwrap();
    assert!(live.status.success(), "{live:?}");
    assert_eq!(String::from_utf8_lossy(&live.stdout).trim(), "[int, 4]");

    // Live invocation rejects non-int value on mounted `(int)` flag.
    let bad_live = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", &dir)
        .args(["tool.nu", "build", "--jobs", "abc"])
        .output()
        .unwrap();
    assert!(!bad_live.status.success(), "{bad_live:?}");

    // 2. Supplied-context `parse_with_context` and `nus plan` bind mounted `(int)` flag as `int`.
    let mut facts = SpecContext::default();
    facts
        .mount_outputs
        .insert(mount_run.clone(), mount_kdl.to_string());
    let Parsed::Record(rec) = parse_with_context(
        &script,
        &["build".into(), "--jobs".into(), "4".into()],
        Some(&facts),
    )
    .unwrap() else {
        panic!("expected Parsed::Record");
    };
    assert_eq!(
        rec.get_data_by_key("flags")
            .unwrap()
            .get_data_by_key("jobs")
            .unwrap()
            .as_int()
            .unwrap(),
        4
    );
    assert!(
        parse_with_context(
            &script,
            &["build".into(), "--jobs".into(), "abc".into()],
            Some(&facts),
        )
        .is_err(),
        "supplied-context parse should reject non-int mounted flag"
    );

    let facts_json = serde_json::to_string(&facts).unwrap();
    let planned = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args([
            "plan",
            "--strict",
            "--context-json",
            &facts_json,
            "tool.nu",
            "--",
            "build",
            "--jobs",
            "4",
        ])
        .output()
        .unwrap();
    assert!(planned.status.success(), "{planned:?}");
    let report: serde_json::Value = serde_json::from_slice(&planned.stdout).unwrap();
    assert_eq!(
        report["call"]["bound_arguments"]["flags"]["jobs"], 4,
        "{report}"
    );
    assert_eq!(
        report["partial_eval"]["residual_script"], "[(4 | describe) 4] | to nuon",
        "{report}"
    );

    fs::remove_dir_all(dir).unwrap();
}
