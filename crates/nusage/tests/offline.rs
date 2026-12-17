//! A provider has a visible effect even when the command it would contribute is unused.
use std::{fs, process::Command};

#[test]
fn inspection_is_offline_including_transitive_calls() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let provider = format!("touch '{}'", marker.display());
    let header = format!("#!/usr/bin/env nus\n#USAGE cmd tasks {{ mount run={provider:?} }}\n");
    fs::write(dir.join("tool.nu"), format!("{header}$usage\n")).unwrap();
    fs::write(dir.join("middle.nu"), "#!/usr/bin/env nus\n./tool.nu\n").unwrap();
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
