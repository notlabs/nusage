//! From explicit occurrences back to the public parser, including partial drafts.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

const DEMO: &str = "fixtures/binary-demo/demo.usage.kdl";

fn draft(source: impl AsRef<Path>, command: &[&str], fields: Value) -> Value {
    let input = json!({"command": command, "fields": fields});
    let result = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["explain", "--draft-json", &input.to_string()])
        .arg(source.as_ref())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    serde_json::from_slice(&result.stdout).unwrap()
}

fn words(report: &Value) -> &[Value] {
    assert_eq!(report["valid"], true, "{report}");
    let prefix = report["prefix_len"].as_u64().unwrap() as usize;
    &report["argv"].as_array().unwrap()[prefix..]
}

#[test]
fn omitted_optional_positional_before_separator_does_not_merge_equal_items() {
    let report = draft(
        DEMO,
        &["label"],
        json!([
            {"path":["clauses","groups",0,"args","item"],"value":"a"},
            {"path":["clauses","groups",0,"flags","color"],"value":"false"},
            {"path":["clauses","groups",1,"args","item"],"value":"a"},
            {"path":["clauses","groups",1,"flags","allow"],"value":"false"},
            {"path":["clauses","groups",1,"flags","label"],"value":""},
            {"path":["clauses","groups",1,"args","note"],"value":"two words"}
        ]),
    );
    assert_eq!(
        words(&report),
        [
            "label",
            "--no-color",
            "a",
            ":::",
            "--allow=false",
            "--label=",
            "a",
            "two words"
        ]
    );
    let second = &report["occurrences"][4];
    assert_eq!(
        second["path"],
        json!(["clauses", "groups", 1, "args", "item"])
    );
    assert_eq!(second["value"], "a");
}

#[test]
fn omitted_session_and_a_literal_double_dash_survive_forwarding() {
    let report = draft(
        DEMO,
        &["reload"],
        json!([
            {"path":["args","command"],"value":"--"},
            {"path":["args","command"],"value":"--verbose"}
        ]),
    );
    assert_eq!(words(&report), ["reload", "--", "--", "--verbose"]);
}

#[test]
fn positional_gaps_and_incomplete_rows_are_not_rebound_as_other_fields() {
    let gap = draft(
        DEMO,
        &["install"],
        json!([{"path":["args","version"],"value":"latest"}]),
    );
    assert_eq!(gap["valid"], false, "{gap}");
    assert!(
        gap["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["code"] == "positional_gap" && e["path"] == json!(["args", "plugin"]))
    );
    let rows = draft(
        DEMO,
        &["tag"],
        json!([
            {"path":["clauses","items",0,"flags","label"],"value":"first"},
            {"path":["clauses","items",1,"args","item"],"value":"a"}
        ]),
    );
    assert_eq!(rows["valid"], false, "{rows}");
    assert!(
        rows["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["code"] == "missing_clause_arg"
                && e["path"] == json!(["clauses", "items", 0, "args", "item"])
                && e["tokens"] == json!([]))
    );
}

#[test]
fn repetitions_are_occurrences_and_omissions_do_not_inject_defaults() {
    let source = "fixtures/variadic-choices/script.nu";
    let report = draft(
        source,
        &[],
        json!([
            {"path":["flags","verbose"],"value":"1"},
            {"path":["flags","tag"],"value":"one"},
            {"path":["flags","verbose"],"value":"1"},
            {"path":["flags","tag"],"value":"--verbose"},
            {"path":["args","file"],"value":"a"},
            {"path":["args","file"],"value":"--format"}
        ]),
    );
    assert_eq!(
        words(&report),
        [
            "--verbose",
            "--tag=one",
            "--verbose",
            "--tag=--verbose",
            "a",
            "--",
            "--format"
        ]
    );
    assert_eq!(report["usage"]["flags"]["verbose"], 2);
    assert_eq!(report["usage"]["flags"]["format"], "tar");
    assert_eq!(report["usage"]["flags"]["tag"], json!(["one", "--verbose"]));
    let missing = draft(source, &[], json!([]));
    assert_eq!(missing["valid"], false, "{missing}");
    assert!(
        missing["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"] == json!(["args", "file"])),
        "{missing}"
    );
}

#[test]
fn incomplete_drafts_keep_independent_usage_and_type_diagnostics() {
    let dir = std::env::temp_dir().join(format!("nus-draft-incomplete-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let source = dir.join("incomplete.nu");
    std::fs::write(
        &source,
        r#"#!/usr/bin/env nus
#USAGE arg "<file>..."
#USAGE flag "--limit" { arg (int)"<limit>" }
$usage
"#,
    )
    .unwrap();
    let report = draft(
        &source,
        &[],
        json!([
            {"path":["flags","limit"],"value":"4.8"}
        ]),
    );
    assert_eq!(report["valid"], false, "{report}");
    let issues = report["diagnostics"].as_array().unwrap();
    assert!(
        issues.iter().any(|d| d["path"] == json!(["args", "file"])),
        "{report}"
    );
    assert!(
        issues
            .iter()
            .any(|d| d["code"] == "invalid_type" && d["expected"] == "int" && d["value"] == "4.8"),
        "{report}"
    );

    std::fs::write(
        &source,
        r#"#!/usr/bin/env nus
#USAGE flag "--id <id>" required=#true
#USAGE clause "loras" {
#USAGE     arg "<lora>"
#USAGE     flag (float)"--strength <strength>"
#USAGE }
$usage
"#,
    )
    .unwrap();
    let report = draft(
        &source,
        &[],
        json!([
            {"path":["clauses","loras",0,"flags","strength"],"value":"bad"}
        ]),
    );
    let issues = report["diagnostics"].as_array().unwrap();
    for path in [
        json!(["flags", "id"]),
        json!(["clauses", "loras", 0, "args", "lora"]),
        json!(["clauses", "loras", 0, "flags", "strength"]),
    ] {
        assert!(issues.iter().any(|d| d["path"] == path), "{report}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_switches_defaults_and_unrepresentable_edits_are_distinct() {
    let dir = std::env::temp_dir().join(format!("nus-draft-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let source = dir.join("switches.nu");
    std::fs::write(
        &source,
        r#"#!/usr/bin/env nus
#USAGE flag "--force"
#USAGE flag "--color" default=#true negate="--no-color"
#USAGE flag "--trace" default=#true bool_value=#true
#USAGE flag "--label <label>"
error make {msg: "never called"}
"#,
    )
    .unwrap();
    let absent = draft(&source, &[], json!([]));
    assert!(words(&absent).is_empty());
    assert_eq!(absent["usage"]["flags"]["force"], false);
    assert_eq!(absent["usage"]["flags"]["color"], true);
    assert!(absent["usage"]["flags"]["label"].is_null());
    let explicit = draft(
        &source,
        &[],
        json!([
            {"path":["flags","color"],"value":"true"},
            {"path":["flags","trace"],"value":"false"},
            {"path":["flags","label"],"value":""}
        ]),
    );
    assert_eq!(words(&explicit), ["--color", "--trace=false", "--label="]);
    assert_eq!(explicit["usage"]["flags"]["trace"], false);
    assert_eq!(explicit["usage"]["flags"]["label"], "");
    let negated = draft(
        &source,
        &[],
        json!([{"path":["flags","color"],"value":"false"}]),
    );
    assert_eq!(words(&negated), ["--no-color"]);
    assert_eq!(negated["usage"]["flags"]["color"], false);
    let invalid = draft(
        &source,
        &[],
        json!([
            {"path":["flags","force"],"value":"false"},
            {"path":["flags","label"],"value":"x"},
            {"path":["flags","label"],"value":"x"}
        ]),
    );
    assert_eq!(invalid["valid"], false);
    assert!(invalid["usage"].is_null());
    let errors = invalid["diagnostics"].as_array().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| e["code"] == "invalid_flag" && e["path"] == json!(["flags", "force"]))
    );
    assert!(
        errors
            .iter()
            .any(|e| e["code"] == "repeated_scalar" && e["occurrence"] == 1)
    );
    std::fs::remove_dir_all(dir).unwrap();
}
