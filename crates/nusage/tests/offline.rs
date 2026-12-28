//! A provider has a visible effect even when the command it would contribute is unused.
use std::{fs, process::Command};

#[test]
fn offline_routes_require_evidence_only_for_the_selected_command() {
    let dir = std::env::temp_dir().join(format!("nusage-route-plan-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let provider = "touch called";
    fs::write(
        dir.join("tool.nu"),
        format!(
            r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd local {{ arg (int)"<id>" }}
#USAGE cmd tasks {{ mount run="{provider}" }}
export def local [usage] {{ $usage.args.id + 1 }}
export def tasks [usage] {{ $usage.cmd }}
"#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("dynamic.nu"),
        format!(
            r#"#!/usr/bin/env nus
#USAGE arg "<id>" {{ choices run="{provider}" }}
$usage.args.id
"#
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(!dir.join("called").exists(), "{args:?} invoked a provider");
        out
    };
    let irrelevant = serde_json::json!({"mount_outputs":{(provider):"bad {"}}).to_string();
    for args in [
        &["parse", "tool.nu", "--", "local", "41"][..],
        &["explain", "tool.nu", "--", "local", "41"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{out:?}");
        let out = run(&[&[args[0], "--context-json", &irrelevant], &args[1..]].concat());
        assert!(out.status.success(), "{out:?}");
    }
    let facts = serde_json::json!({"mount_outputs":{(provider):"cmd list"}}).to_string();
    let args = ["tool.nu", "--", "tasks", "list"];
    let missing = run(&[&["parse"][..], &args].concat());
    assert!(
        !missing.status.success()
            && String::from_utf8_lossy(&missing.stderr).contains("unresolved mount"),
        "{missing:?}"
    );
    let supplied = run(&[&["parse", "--context-json", &facts][..], &args].concat());
    assert!(supplied.status.success(), "{supplied:?}");
    let invalid = run(&["parse", "tool.nu", "--", "typo"]);
    assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
    let dynamic = run(&["explain", "dynamic.nu", "--", "a"]);
    assert!(
        String::from_utf8_lossy(&dynamic.stdout).contains("dynamic_choices"),
        "{dynamic:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inspection_is_offline_including_transitive_calls() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let provider = format!("touch '{}'", marker.display());
    let header = format!("#!/usr/bin/env nus\n#USAGE cmd tasks {{ mount run={provider:?} }}\n");
    fs::write(dir.join("tool.nu"), format!("{header}$usage\n")).unwrap();
    fs::write(
        dir.join("middle.nu"),
        "#!/usr/bin/env nus\n./tool.nu tasks list\n",
    )
    .unwrap();
    fs::write(dir.join("outer.nu"), "#!/usr/bin/env nus\n./middle.nu\n").unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(!marker.exists(), "{args:?} invoked a provider");
        out
    };
    for args in [
        &["check", "tool.nu"][..],
        &["check", "outer.nu"],
        &["prelude", "tool.nu"],
        &["prelude", "--run", "outer.nu"],
        &["inspect", "tool.nu"],
        &["inspect", "outer.nu"],
        &["model", "tool.nu"],
    ] {
        let out = run(args);
        assert_eq!(
            out.status.success(),
            matches!(args[0], "model" | "inspect"),
            "{args:?} {out:?}"
        );
        assert!(
            format!("{out:?}").contains("unresolved"),
            "{args:?} {out:?}"
        );
        assert!(format!("{out:?}").contains("tasks"), "{args:?} {out:?}");
    }
    let facts = serde_json::json!({"mount_outputs":{(provider):"cmd list"}}).to_string();
    for cmd in ["model", "check", "inspect", "prelude"] {
        let out = run(&[cmd, "--context-json", &facts, "tool.nu"]);
        assert!(out.status.success(), "{out:?}");
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("unresolved mount"),
            "{out:?}"
        );
        if cmd == "model" {
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("list"),
                "{out:?}"
            );
        }
    }
    fs::write(dir.join("tool.nu"),format!("{header}#USAGE subcommand_required #true\n#USAGE cmd local\n#MISE extends=\"project\"\nexport def tasks [usage] {{ $usage }}\n")).unwrap();
    let out = run(&["check", "tool.nu"]);
    assert!(!out.status.success());
    for expected in ["project", "unresolved mount", "local"] {
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(expected),
            "{out:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
