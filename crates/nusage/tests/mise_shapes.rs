use std::path::Path;

use nusage::parse_context_json;
use serde_json::json;

#[test]
fn task_only_choices_survive_the_script_handoff() {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/minimal");
    let marker = std::env::temp_dir().join(format!("nus-choice-{}", std::process::id()));
    let run = |choices: serde_json::Value| {
        let task = json!({
            "name":"project:report","aliases":["report"], "dir":project.parent(),
            "source":project.join(".config/mise/conf.d/report.toml"),"file":"script.nu",
            "usage_spec":{"name":"project:report","cmd":{"name":"project:report",
              "args":[{"name":"name","usage":"<name>","required":true,"choices":choices}]}}
        });
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "explain",
                "--context-json",
                &task.to_string(),
                "report",
                "--",
                "outside",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let provider = format!("echo touched > '{}' && echo dev", marker.display());
    let unresolved = run(json!({"choices":[],"run":provider,"strict":true}));
    assert!(unresolved["valid"].is_null(), "{unresolved}");
    assert_eq!(
        unresolved["diagnostics"][0]["path"],
        json!(["args", "name"])
    );
    let open = run(json!({"choices":[],"run":provider,"strict":false}));
    assert_eq!(open["valid"], true, "{open}");
    let refused = run(json!({"choices":["dev"]}));
    assert_eq!(refused["valid"], false, "{refused}");
    assert!(!marker.exists());
}

#[test]
fn native_run_entries_keep_their_templates() {
    let task = json!({
        "name": "demo:produce",
        "run": [
            "echo before",
            {"task": "declare", "args": ["two words", "--format={{ usage.format }}"]},
            {"task": "prepare", "env": {"MODE": "test"}},
            {"tasks": ["check:a", "check:b"]}
        ],
        "usage_spec": {
            "name": "demo:produce",
            "cmd": {"name": "demo:produce"},
            "outputs": [{"name": "yaml", "media_type": "application/yaml"}]
        }
    });
    let context = parse_context_json(&task.to_string()).unwrap();
    let snapshot = serde_json::to_value(&context.task).unwrap();
    assert_eq!(snapshot["run"], task["run"]);
    assert_eq!(snapshot["usage_spec"], task["usage_spec"]);
}

#[test]
fn task_snapshots_keep_paths_and_reject_malformed_entries() {
    let raw = json!({"task": {"name": "build", "run": ["build"]}});
    let context = parse_context_json(&raw.to_string()).unwrap();
    assert_eq!(serde_json::to_value(context.task).unwrap(), raw["task"]);
    for bad in [
        json!({"name":"build", "run":[{"task":"build","args":"--flag"}]}),
        json!({"name":"build", "run":[{"task":"a","tasks":["b"]}]}),
    ] {
        assert!(parse_context_json(&bad.to_string()).is_err(), "{bad}");
    }
}
