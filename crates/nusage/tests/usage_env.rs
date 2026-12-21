//! Usage environment facts belong to the invocation, even after a task hands off to a script.

use serde_json::{Value, json};
use std::process::Command;

fn inspect(op: &str, target: &str, context: &Value, words: &[&str]) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command.env("NUS_TEST_WEIGHT", "92").env("PATH", "").arg(op);
    if !context.is_null() {
        command.arg("--context-json").arg(context.to_string());
    }
    let output = command.arg(target).arg("--").args(words).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert!(!text.contains("unrequested-secret"), "{op}");
    if op == "parse" {
        nusage_plugin::value::to_json(&nuon::from_nuon(text, None).unwrap()).unwrap()
    } else {
        serde_json::from_str(text).unwrap()
    }
}

#[test]
fn omitted_empty_and_supplied_usage_environments_stay_distinct() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let script = dir.join("weight.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag (int)"--weight <weight>" default="11" env="NUS_TEST_WEIGHT"
$usage
"#,
    )
    .unwrap();
    let source = script.to_str().unwrap();
    let spec: usage::Spec = r#"flag "--weight <weight>" default="11" env="NUS_TEST_WEIGHT""#
        .parse()
        .unwrap();
    let task = json!({"name":"mix:weight","usage_spec":spec});
    for (environment, expected, origin) in [
        (None, 92, "env"),
        (Some(json!({})), 11, "default"),
        (
            Some(json!({"NUS_TEST_WEIGHT":"23","OTHER":"unrequested-secret"})),
            23,
            "env",
        ),
    ] {
        for (target, mut ctx, typed) in [
            (source, Value::Null, true),
            ("mix:weight", json!({"task": task}), false),
            (
                "mix:weight",
                json!({"task": {"name":"mix:weight","usage_spec":spec,"file":script}}),
                true,
            ),
        ] {
            if let Some(env) = &environment {
                ctx["usage_env"] = env.clone();
            }
            let report = inspect("explain", target, &ctx, &[]);
            assert_eq!(report["valid"], true, "{report}");
            assert_eq!(report["origins"]["flags"]["weight"][0]["kind"], origin);
            let weight = if typed {
                json!(expected)
            } else {
                json!(expected.to_string())
            };
            assert_eq!(report["usage"]["flags"]["weight"], weight, "{report}");
            let plan = inspect("plan", target, &ctx, &[]);
            assert_eq!(plan["call"]["bound_arguments"], report["usage"], "{plan}");
            if target == source {
                assert_eq!(inspect("parse", source, &ctx, &[]), report["usage"]);
            }
        }
    }
    let ctx = json!({"usage_env":{"NUS_TEST_WEIGHT":"bad"}});
    let bad = inspect("explain", source, &ctx, &[]);
    assert_eq!(bad["valid"], false);
    assert_eq!(bad["diagnostics"][0]["code"], "invalid_type");
    assert_eq!(bad["diagnostics"][0]["path"], json!(["flags", "weight"]));
    assert_eq!(bad["diagnostics"][0]["tokens"], json!([]));
    assert_eq!(bad["draft"]["fields"], json!([]));
    let refused = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "observe",
            "--draft-json",
            &bad["draft"].to_string(),
            "--context-json",
            &ctx.to_string(),
            source,
        ])
        .env_remove("NUS_TEST_WEIGHT")
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let event: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["failure"]["kind"], "validation");
    assert!(
        event["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("invalid_type"),
        "{event}"
    );
    let explicit = inspect("explain", source, &ctx, &["--weight=7"]);
    assert_eq!(explicit["usage"]["flags"]["weight"], 7);
}

#[test]
fn usage_checks_groups_before_environment_and_default_values_become_indistinguishable() {
    let spec: usage::Spec = r#"
flag "--weight <weight>" default="11" env="NUS_TEST_WEIGHT"
flag "--auto"
group "mode" "--weight" "--auto" required=#true
"#
    .parse()
    .unwrap();
    let mut ctx = json!({"task":{"name":"mix:weight","usage_spec":spec}, "usage_env":{}});
    let args = ["--auto"];
    let report = inspect("explain", "mix:weight", &ctx, &args);
    assert_eq!(report["valid"], true);
    assert_eq!(report["usage"]["flags"]["weight"], "11");
    ctx["usage_env"]["NUS_TEST_WEIGHT"] = json!("11");
    let report = inspect("explain", "mix:weight", &ctx, &args);
    assert_eq!(report["valid"], false, "{report}");
    assert!(report["usage"].is_null());
}

#[test]
fn a_malformed_environment_cannot_reenable_ambient_defaults() {
    for invalid in [Value::Null, json!([]), json!({"NUS_TEST_WEIGHT": 17})] {
        assert!(nusage::parse_context_json(&json!({"usage_env":invalid}).to_string()).is_err());
    }
    let isolated = nusage::parse_context_json(r#"{"usage_env":{}}"#).unwrap();
    assert!(!isolated.spec_context().is_empty());
}
