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

fn kdl(spec: &str, command: &[&str], fields: Value) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("demo.usage.kdl");
    std::fs::write(&source, format!("name \"demo\"\nbin \"demo\"\n{spec}\n")).unwrap();
    draft(source, command, fields)
}

fn issue<'a>(report: &'a Value, code: &str) -> &'a Value {
    assert_eq!(report["valid"], false, "{report}");
    assert!(report["argv"].is_null(), "{report}");
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == code)
        .unwrap_or_else(|| panic!("missing {code} in {report}"))
}

#[test]
fn owner_spelling_does_not_change_the_occurrence_or_diagnostic() {
    let fields = json!([
        {"path":["args","file"],"value":"a"},
        {"path":["flags","tag"],"value":"first"},
        {"owner":[],"path":["flags","tag"],"value":"second"}
    ]);
    let report = draft("fixtures/variadic-choices/script.nu", &[], fields.clone());
    assert_eq!(words(&report), ["--tag=first", "--tag=second", "a"]);
    assert_eq!(report["occurrences"][1]["occurrence"], 1);
    assert_eq!(report["draft"]["fields"], fields);

    let bad = kdl(
        r#"flag "--label <label>"
cmd "show" {
    flag "--trace"
}"#,
        &["show"],
        json!([
            {"path":["flags","label"],"value":"a"},
            {"owner":[],"path":["flags","label"],"value":"x\u{0}"},
            {"owner":["show"],"path":["flags","trace"],"value":"false"}
        ]),
    );
    let parent = issue(&bad, "invalid_word");
    assert_eq!(parent["owner"], json!([]));
    assert_eq!(parent["occurrence"], 1);
    assert_eq!(parent["value"], "x\u{0}");
    assert!(issue(&bad, "invalid_flag")["owner"].is_null());

    // Both levels declare an item. Omitted owner and explicit local owner
    // must count the same field even when an ancestor also matches its name.
    let report = kdl(
        r#"arg "[item]"
cmd "show" {
    arg "<item>..."
}"#,
        &["show"],
        json!([
            {"path":["args","item"],"value":"first"},
            {"owner":["show"],"path":["args","item"],"value":"second"}
        ]),
    );
    assert_eq!(words(&report), ["show", "first", "second"]);
    assert_eq!(report["occurrences"][1]["occurrence"], 1);
}

#[test]
fn only_the_last_explicit_clause_row_can_use_a_double_dash() {
    let mut fields = json!([
        {"path":["clauses","groups",0,"args","item"],"value":"-x"},
        {"path":["clauses","groups",1,"flags","label"],"value":"ok"},
        {"path":["clauses","groups",1,"args","item"],"value":"-x"}
    ]);
    let report = draft(DEMO, &["label"], fields.clone());
    assert_eq!(
        words(&report),
        ["label", "-x", ":::", "--label=ok", "--", "-x"]
    );
    for literal in ["--", ":::"] {
        fields[0]["value"] = json!(literal);
        let report = draft(DEMO, &["label"], fields.clone());
        let error = issue(&report, "unrepresentable");
        assert_eq!(error["path"], fields[0]["path"]);
        assert_eq!(error["value"], literal);
    }
    for collision in ["--label", "--no-color", "--help"] {
        fields[0]["value"] = json!(collision);
        let report = draft(DEMO, &["label"], fields.clone());
        assert_eq!(report["valid"], false, "{report}");
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "unrepresentable"
                    && d["path"] == fields[0]["path"]
                    && d["value"] == collision
                    && d["tokens"] == json!([2])),
            "{report}"
        );
    }
}

#[test]
fn parent_positionals_need_a_sigil_to_keep_subcommand_selection_open() {
    let spec = r#"arg "[root]"
cmd "show" {
    arg "<item>"
}"#;
    let fields = json!([
        {"owner":[],"path":["args","root"],"value":"-x"},
        {"path":["args","item"],"value":"y"}
    ]);
    let report = kdl(spec, &["show"], fields.clone());
    let bad = issue(&report, "unrepresentable");
    assert_eq!(bad["path"], fields[0]["path"]);
    assert_eq!(bad["owner"], json!([]));
    let gap = kdl(
        &format!("arg \"[earlier]\"\n{spec}"),
        &["show"],
        fields.clone(),
    );
    let missing = issue(&gap, "positional_gap");
    assert_eq!(missing["owner"], json!([]));
    assert_eq!(missing["path"], json!(["args", "earlier"]));
    let sigil = spec.replace("\"[root]\"", "\"[root]\" sigil=\"@\"");
    assert_eq!(words(&kdl(&sigil, &["show"], fields)), ["@-x", "show", "y"]);
}

#[test]
fn variadic_parent_flags_stop_after_the_subcommand_when_usage_can_select_it() {
    let spec = r#"flag "--ids <id>..."
cmd "show" {
    arg "<item>"
}"#;
    let fields = json!([
        {"owner":[],"path":["flags","ids"],"value":"a"},
        {"path":["args","item"],"value":"x"}
    ]);
    let report = kdl(spec, &["show"], fields.clone());
    let bad = issue(&report, "unrepresentable");
    assert_eq!(bad["path"], fields[0]["path"]);
    assert_eq!(bad["owner"], json!([]));
    let precedence = format!("subcommand_precedence_over_arg #true\n{spec}");
    let report = kdl(&precedence, &["show"], fields);
    assert_eq!(words(&report), ["--ids=a", "show", "--", "x"]);
    assert_eq!(report["occurrences"][0]["owner"], json!([]));
}

#[test]
fn one_field_cannot_silently_split_into_several_values() {
    let spec = r#"arg "<id>..." delimiter=","
flag "--tags" { arg "<tag>..." delimiter="," }"#;
    let report = kdl(
        spec,
        &[],
        json!([
            {"path":["flags","tags"],"value":"a,b"},
            {"path":["args","id"],"value":"x,y"}
        ]),
    );
    let bad = issue(&report, "delimiter");
    assert_eq!(bad["path"], json!(["flags", "tags"]));
    assert_eq!(bad["value"], "a,b");
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "delimiter"
                && d["path"] == json!(["args", "id"])
                && d["value"] == "x,y")
    );
    let escape = format!("dont_delimit_trailing_values #true\n{spec}");
    let report = kdl(&escape, &[], json!([{"path":["args","id"],"value":"x,y"}]));
    assert_eq!(words(&report), ["--", "x,y"]);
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
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("incomplete.nu");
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
}

#[test]
fn explicit_switches_defaults_and_unrepresentable_edits_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("switches.nu");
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
}
