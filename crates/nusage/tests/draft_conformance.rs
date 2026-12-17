//! A consumer can edit explicit occurrences without inferring which defaults were supplied.
//! Feed the public report back verbatim. Compare bindings even when the argument spelling changes.

use nusage::{PlanOptions, parse_context_json, plan};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

fn round_trip(source: &str, words: &[&str], context: &Value, options: &[&str]) -> (Value, Value) {
    let inspect = |draft: Option<Value>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("PATH", "")
            .env("NUS_DRAFT_FORMAT", "ambient")
            .args(["explain", "--context-json", &context.to_string()])
            .args(options);
        if let Some(fields) = draft {
            cmd.args(["--draft-json", &fields.to_string(), source]);
        } else {
            cmd.args([source, "--"]).args(words);
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{source}: {output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["valid"], true, "{source}: {report}");
        report
    };
    let original = inspect(None);
    let edited = inspect(Some(json!({
        "command": original["command"],
        "fields": original["occurrences"],
    })));
    assert_eq!(edited["command"], original["command"]);
    assert_eq!(edited["prefix_len"], original["prefix_len"]);
    assert_eq!(edited["usage"], original["usage"]);
    if source.ends_with(".kdl") {
        assert_eq!(edited["mode"], "wrapper");
        assert!(edited["usage"].is_null());
    } else {
        assert!(original["usage"].is_object());
        let plan = plan(
            Path::new(source),
            &PlanOptions {
                cli_args: words.iter().map(|word| word.to_string()).collect(),
                context: Some(parse_context_json(&context.to_string()).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(json!(plan.call.bound_arguments), edited["usage"]);
    }
    (original, edited)
}

#[test]
fn counted_and_repeated_values_match_the_native_fixture() {
    let case = include_str!("../fixtures/variadic-choices/cases/repeated-and-counted.nuon");
    let case = nusage_plugin::value::to_json(&nuon::from_nuon(case, None).unwrap()).unwrap();
    let words: Vec<_> = case["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    let (original, edited) = round_trip(
        "fixtures/variadic-choices/script.nu",
        &words,
        &json!({"usage_env":{}}),
        &[],
    );
    assert_eq!(edited["usage"], case["usage"]);
    assert_ne!(original["argv"], edited["argv"]);
}

#[test]
fn direct_files_keep_their_injected_prefix_and_distinguish_omission_from_empty() {
    let context = json!({"usage_env":{}});
    let file = "fixtures/subcommands/mycli/db/seed.nu";
    let (_, root) = round_trip(
        "fixtures/subcommands/mycli/mod.nu",
        &["db", "seed", ""],
        &context,
        &[],
    );
    let (_, direct) = round_trip(file, &[""], &context, &[]);
    let (_, omitted) = round_trip(file, &[], &context, &[]);
    assert_eq!(root["prefix_len"], 1);
    assert_eq!(direct["prefix_len"], 3);
    assert_eq!(direct["argv"], root["argv"]);
    assert_eq!(direct["usage"], root["usage"]);
    assert_eq!(direct["usage"]["args"]["fixture"], "");
    assert_eq!(omitted["occurrences"], json!([]));
    assert!(omitted["usage"]["args"]["fixture"].is_null());
}

#[test]
fn saved_task_aliases_keep_scope_without_freezing_defaults_as_inputs() {
    let spec: usage::Spec = r#"
name "catalog"
flag "--project <project>"
cmd "list" {
    alias "ls"
    flag "--format <format>" env="NUS_DRAFT_FORMAT" default="text"
}
"#
    .parse()
    .unwrap();
    let snapshot = json!({
        "usage_env": {},
        "task": {"name": "//series:catalog", "aliases": ["catalog"], "usage_spec": spec}
    });
    let (original, edited) = round_trip("catalog", &["--project", "a", "ls"], &snapshot, &[]);
    assert_eq!(original["command"], json!(["list"]));
    assert_eq!(edited["task"]["name"], "//series:catalog");
    assert_eq!(edited["usage"]["flags"]["format"], "text");
    assert_eq!(edited["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(edited["occurrences"][0]["owner"], json!([]));
    assert_eq!(edited["occurrences"][0]["value"], "a");
}

#[test]
fn a_wrapper_reinjects_its_selector_and_keeps_a_literal_lookalike() {
    let (_, edited) = round_trip(
        "fixtures/binary-overlay/tool.usage.kdl",
        &["ls", "--", "--json"],
        &json!({"usage_env":{}}),
        &["--overlay", "fixtures/binary-overlay/tool.overlay.kdl"],
    );
    assert_eq!(edited["injected"], json!([2]));
    assert_eq!(
        edited["argv"],
        json!(["tool", "ls", "--json", "--", "--json"])
    );
    assert_eq!(edited["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(edited["occurrences"][0]["tokens"], json!([4]));
}
