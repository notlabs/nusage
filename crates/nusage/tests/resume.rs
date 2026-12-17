//! Partial inputs are portable. Execution always names a target and checks it again.
use serde_json::{Value, json};
use std::process::Command;

fn run(words: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("NUS_REPORT_THEME", "secret-env")
        .args(words)
        .output()
        .unwrap()
}

fn read(words: &[&str]) -> Value {
    let output = run(words);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn branch_resume_plan_and_submit_only_after_rechecking() {
    let dir = std::env::temp_dir().join(format!("nus-resume-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let script = dir.join("report.nu");
    let source = script.to_str().unwrap();
    let saved = dir.join("draft.json");
    let file = saved.to_str().unwrap();
    let body = format!(
        r#"#!/usr/bin/env nus
#USAGE arg "<name>"
#USAGE flag (int)"--times <n>" default="1"
#USAGE flag "--theme <theme>" env="NUS_REPORT_THEME"
$usage.args.name | save --raw --append "{}"
"#,
        dir.join("effect").display()
    );
    std::fs::write(&script, &body).unwrap();
    let incomplete = read(&["explain", source, "--", "--times", "oops"]);
    assert_eq!(incomplete["valid"], false, "{incomplete}");
    let mut draft = incomplete["draft"].clone();
    assert_eq!(draft["version"], 1);
    assert!(!draft.to_string().contains("secret-env"));
    let root = draft["id"].clone();
    assert!(root.is_string());
    draft["fields"][0]["value"] = json!("2");
    draft["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":["args","name"],"value":"Jane"}));
    let branch = read(&["explain", "--draft-json", &draft.to_string(), source]);
    assert_eq!(branch["valid"], true, "{branch}");
    assert_eq!(branch["draft"]["parent"], root);
    assert_ne!(branch["draft"]["id"], root);
    assert_eq!(branch["usage"]["flags"]["theme"], "secret-env");
    assert!(!branch["draft"].to_string().contains("secret-env"));
    std::fs::write(file, branch["draft"].to_string()).unwrap();
    let opened = read(&["explain", "--draft", file, source]);
    assert_eq!(opened["draft"], branch["draft"]);
    let planned = read(&["plan", "--draft", file, source]);
    assert_eq!(planned["call"]["bound_arguments"], opened["usage"]);
    assert!(!dir.join("effect").exists());
    let mut bad = branch["draft"].clone();
    bad["fields"][0]["value"] = json!("oops");
    std::fs::write(file, bad.to_string()).unwrap();
    for op in ["plan", "observe"] {
        assert!(!run(&[op, "--draft", file, source]).status.success());
    }
    assert!(!dir.join("effect").exists());
    std::fs::write(file, branch["draft"].to_string()).unwrap();
    if Command::new("nu").arg("--version").output().is_ok() {
        let live = run(&["observe", "--draft", file, source]);
        assert!(live.status.success(), "{live:?}");
        assert_eq!(std::fs::read_to_string(dir.join("effect")).unwrap(), "Jane");
    } else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
    }
    std::fs::write(&script, body.replace("default=\"1\"", "default=\"3\"")).unwrap();
    let stale = read(&["explain", "--draft", file, source]);
    assert_eq!(stale["diagnostics"][0]["code"], "stale_contract");
    assert!(!run(&["observe", "--draft", file, source]).status.success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn snapshots_and_direct_files_resume_at_the_same_command() {
    let spec: usage::Spec = r#"arg "<pet-id>""#.parse().unwrap();
    let ctx =
        json!({"task":{"name":"demo:list","aliases":["items"],"usage_spec":spec},"usage_env":{}})
            .to_string();
    for (target, words) in [
        ("items", vec!["17"]),
        ("fixtures/subcommands/mycli/db/seed.nu", vec!["file"]),
    ] {
        let options = if target == "items" {
            vec!["--context-json", ctx.as_str()]
        } else {
            vec![]
        };
        let raw = read(&[&["explain"][..], &options, &[target, "--"], &words].concat());
        let serialized = raw["draft"].to_string();
        for op in ["explain", "plan"] {
            let report =
                read(&[&[op][..], &options, &["--draft-json", &serialized, target]].concat());
            if op == "explain" {
                assert_eq!(report["usage"], raw["usage"]);
                assert_eq!(report["draft"], raw["draft"]);
            } else {
                assert_eq!(report["call"]["bound_arguments"], raw["usage"]);
            }
        }
    }
}
