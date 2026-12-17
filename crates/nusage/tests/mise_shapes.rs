use std::path::Path;

use nusage::{AnalysisKind, EffectStatus, PlanOptions, parse_context_json, plan};
use nushell_schema::validate::Schema;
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
        std::process::Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--context-json",
                &task.to_string(),
                "report",
                "--",
                "outside",
            ])
            .output()
            .unwrap()
    };
    let provider = format!("echo touched > '{}' && echo dev", marker.display());
    let unresolved = run(json!({"choices":[],"run":provider,"strict":true}));
    assert_eq!(unresolved.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&unresolved.stdout).unwrap();
    assert!(
        report["analysis"]["unsupported_reasons"]
            .to_string()
            .contains("$usage.args.name")
    );
    assert!(
        run(json!({"choices":[],"run":provider,"strict":false}))
            .status
            .success()
    );
    assert!(!run(json!({"choices":["dev"]})).status.success());
    assert!(!marker.exists());
}

#[test]
fn native_run_entries_survive_planning_without_expansion() {
    let task = json!({
        "name": "demo:produce",
        "outputs": {"auto": true},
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
    assert_eq!(snapshot["outputs"], task["outputs"]);
    assert_eq!(snapshot["usage_spec"], task["usage_spec"]);

    let report = plan(
        Path::new("demo:produce"),
        &PlanOptions {
            context: Some(context),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report.analysis.kind, AnalysisKind::Unsupported);
    assert_eq!(report.analysis.effect_status, EffectStatus::Unknown);
    assert!(
        report
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "mise:run-expansion")
    );
    let document = serde_json::to_value(report).unwrap();
    assert_eq!(document["call"]["task_run"], task["run"]);
    let schema = serde_json::from_str(include_str!("../schemas/plan-report.schema.json")).unwrap();
    let findings = Schema::new(&schema).unwrap().findings(&document);
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn task_snapshots_keep_paths_and_reject_malformed_entries() {
    let raw = json!({"task": {"name": "build", "outputs": ["dist/*"], "run": ["build"]}});
    let context = parse_context_json(&raw.to_string()).unwrap();
    assert_eq!(serde_json::to_value(context.task).unwrap(), raw["task"]);
    for bad in [
        json!({"name":"build", "outputs":{"auto":"yes"}}),
        json!({"name":"build", "run":[{"task":"build","args":"--flag"}]}),
        json!({"name":"build", "run":[{"task":"a","tasks":["b"]}]}),
    ] {
        assert!(parse_context_json(&bad.to_string()).is_err(), "{bad}");
    }
}
