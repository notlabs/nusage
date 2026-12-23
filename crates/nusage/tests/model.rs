//! `nus model` prints what a target is handed, as NUON a script reads back: the stage between the assembled spec and the module.

use std::path::{Path, PathBuf};
use std::process::Command;

use nu_protocol::{Span, Value};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures")
}

fn model(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("model")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    nuon::from_nuon(
        &String::from_utf8_lossy(&output.stdout),
        Some(Span::unknown()),
    )
    .expect("nus model prints NUON")
}

fn at(value: &Value, path: &[&str]) -> Value {
    path.iter().fold(value.clone(), |value, key| {
        value
            .get_data_by_key(key)
            .unwrap_or_else(|| panic!("no `{key}` in {value:?}"))
    })
}

#[test]
fn a_script_model_carries_its_parameters_and_what_runs() {
    let script = fixtures().join("minimal/script.nu");
    let tree = model(&[script.to_str().unwrap()]);
    assert_eq!(at(&tree, &["bin"]).coerce_string().unwrap(), "greet");
    assert!(at(&tree, &["service"]).is_nothing());
    let root = at(&tree, &["commands"]).into_list().unwrap().remove(0);
    let flags = at(&root, &["flags"]).into_list().unwrap();
    let times = flags
        .iter()
        .find(|flag| at(flag, &["usage_name"]).coerce_string().unwrap() == "times")
        .unwrap();
    // A default as NUON text, a kind and a type as words.
    assert_eq!(at(times, &["default"]).coerce_string().unwrap(), "1");
    assert_eq!(at(times, &["kind"]).coerce_string().unwrap(), "valued");
    assert_eq!(at(times, &["ty"]).coerce_string().unwrap(), "int");
    // What runs: the script, by its path.
    let run = at(&root, &["execution", "script"]).coerce_string().unwrap();
    assert!(run.ends_with("script.nu"), "{run}");
}

#[test]
fn rest_and_repeated_parameters_keep_their_usage_declarations() {
    let script = fixtures().join("variadic-choices/script.nu");
    let tree = model(&[script.to_str().unwrap()]);
    let root = at(&tree, &["commands"]).into_list().unwrap().remove(0);
    let files = at(&root, &["positionals"]).into_list().unwrap().remove(0);
    assert_eq!(at(&files, &["kind"]), Value::test_string("rest"));
    assert_eq!(at(&files, &["usage", "required"]), Value::test_bool(true));
    assert_eq!(at(&files, &["usage", "var"]), Value::test_bool(true));
    let flags = at(&root, &["flags"]).into_list().unwrap();
    let tag = &flags[0];
    assert_eq!(at(tag, &["usage", "var"]), Value::test_bool(true));
    assert_eq!(at(tag, &["usage", "required"]), Value::test_bool(false));
    assert_eq!(
        at(tag, &["usage", "arg", "required"]),
        Value::test_bool(true)
    );
    let format = &flags[2];
    let choices = at(format, &["usage", "arg", "choices"]);
    assert_eq!(at(&choices, &["strict"]), Value::test_bool(true));
    assert_eq!(
        at(&choices, &["choices"]).into_list().unwrap(),
        [Value::test_string("tar"), Value::test_string("zip")]
    );
}

#[test]
fn binary_model_leaves_the_output_selector_to_the_generated_wrapper() {
    let dir = fixtures().join("binary-overlay");
    let source = dir.join("tool.usage.kdl");
    let overlay = dir.join("tool.overlay.kdl");
    let tree = model(&[
        "--overlay",
        overlay.to_str().unwrap(),
        source.to_str().unwrap(),
    ]);
    let commands = at(&tree, &["commands"]).into_list().unwrap();
    let ls = commands
        .iter()
        .find(|cmd| at(cmd, &["path"]).into_list().unwrap() == [Value::test_string("ls")])
        .unwrap();
    assert_eq!(
        at(ls, &["structured", "args"]).into_list().unwrap(),
        [Value::test_string("--json")]
    );

    let module = nusage::generate_with(&source, None, &[overlay], None).unwrap();
    let signatures = nusage_nu::signatures("tool", &module, None).unwrap();
    let generated = signatures.iter().find(|cmd| cmd.name == "tool ls").unwrap();
    assert!(generated.flags.is_empty());
    assert!(at(ls, &["flags"]).into_list().unwrap().is_empty());
}

#[test]
fn a_service_model_carries_the_requests() {
    let dir = fixtures().join("http-petstore");
    let tree = model(&[
        dir.join("petstore.usage.kdl").to_str().unwrap(),
        "--http",
        dir.join("petstore.http.kdl").to_str().unwrap(),
    ]);
    assert_eq!(
        at(&tree, &["service", "base"]).coerce_string().unwrap(),
        "https://petstore.example.com/v1"
    );
    assert_eq!(
        at(&tree, &["service", "auths"]).into_list().unwrap(),
        [Value::test_string("bearer")]
    );
    let commands = at(&tree, &["commands"]).into_list().unwrap();
    let delete = commands
        .iter()
        .find(|cmd| {
            at(cmd, &["path"]).into_list().unwrap() == [Value::test_string("delete-pets-pet-id")]
        })
        .unwrap();
    let force = at(delete, &["flags"]).into_list().unwrap().remove(0);
    assert_eq!(at(&force, &["usage_name"]), Value::test_string("force"));
    assert_eq!(at(&force, &["usage", "required"]), Value::test_bool(true));
    assert_eq!(
        at(&commands[0], &["execution"]).coerce_string().unwrap(),
        "service"
    );
    let show = commands
        .iter()
        .find(|command| {
            at(command, &["path"]).into_list().unwrap() == [Value::test_string("show-pet-by-id")]
        })
        .unwrap();
    let request = at(show, &["execution", "request"]);
    assert_eq!(at(&request, &["method"]).coerce_string().unwrap(), "get");
    assert_eq!(
        at(&request, &["path"]).coerce_string().unwrap(),
        "/pets/{petId}"
    );
    let wire = at(&request, &["params"]).into_list().unwrap().remove(0);
    assert_eq!(at(&wire, &["location"]).coerce_string().unwrap(), "path");
    assert_eq!(at(&wire, &["var"]).coerce_string().unwrap(), "pet_id");
    // The structured output, decoded `from json` with the schema's conversions.
    assert_eq!(
        at(show, &["structured", "decoder", "from", "format"])
            .coerce_string()
            .unwrap(),
        "json"
    );
    let conversions = at(show, &["structured", "conversions"])
        .into_list()
        .unwrap();
    assert_eq!(
        at(&conversions[0], &["ty"]).coerce_string().unwrap(),
        "datetime"
    );
}

#[test]
fn a_script_output_schema_derives_its_nu_type_and_structured_contract() {
    let dir =
        std::env::temp_dir().join(format!("nusage-model-script-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let schema = r#"{
      "$schema": "https://json-schema.org/draft/2020-12/schema",
      "type": "object",
      "required": ["verdict", "score"],
      "additionalProperties": false,
      "properties": {
        "verdict": {"enum": ["pass", "escalate", "fail"]},
        "score": {"type": "number", "minimum": 0, "maximum": 1}
      }
    }"#;
    std::fs::write(dir.join("report.schema.json"), schema).unwrap();
    let default_script = dir.join("audit.nu");
    std::fs::write(
        &default_script,
        r#"#!/usr/bin/env nus
#USAGE output "json" framing="json" default=#true {
#USAGE   schema file="report.schema.json"
#USAGE }
{verdict: "pass", score: 0.9} | to json --raw
"#,
    )
    .unwrap();

    let tree = model(&[default_script.to_str().unwrap()]);
    let root = at(&tree, &["commands"]).into_list().unwrap().remove(0);
    assert_eq!(
        at(&root, &["output"]).coerce_string().unwrap(),
        "record<verdict: string, score: number>"
    );
    assert!(
        at(&root, &["structured", "schema"])
            .coerce_string()
            .unwrap()
            .contains("\"escalate\"")
    );

    // Secondary selectable JSON output keeps --json flag and leaves default output untyped.
    let selectable_script = dir.join("dual.nu");
    std::fs::write(
        &selectable_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--json" help="Emit JSON report"
#USAGE output "human" default=#true
#USAGE output "json" framing="json" select="--json" {
#USAGE   schema file="report.schema.json"
#USAGE }
"ok"
"#,
    )
    .unwrap();

    let dual = model(&[selectable_script.to_str().unwrap()]);
    let dual_root = at(&dual, &["commands"]).into_list().unwrap().remove(0);
    assert!(at(&dual_root, &["output"]).is_nothing());
    let flags = at(&dual_root, &["flags"]).into_list().unwrap();
    assert!(
        flags
            .iter()
            .any(|f| at(f, &["usage_name"]).coerce_string().unwrap() == "json")
    );
    assert_eq!(
        at(&dual_root, &["structured", "args"]).into_list().unwrap(),
        vec![Value::test_string("--json")]
    );
    assert_eq!(
        at(&dual_root, &["structured", "ty"])
            .coerce_string()
            .unwrap(),
        "record<verdict: string, score: number>"
    );

    // Declaring both a type annotation and a schema on the same output is refused.
    let conflict_script = dir.join("conflict.nu");
    std::fs::write(
        &conflict_script,
        r#"#!/usr/bin/env nus
#USAGE output ("record<verdict: string>")"json" framing="json" default=#true {
#USAGE   schema file="report.schema.json"
#USAGE }
{}
"#,
    )
    .unwrap();
    let bad = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["model", conflict_script.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("both a schema and a type annotation"),
        "{stderr}"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn uppercase_short_only_and_mixed_case_flags_generate_and_conform() {
    let dir = std::env::temp_dir().join(format!("nusage-flag-case-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let spec = dir.join("casey.usage.kdl");
    let out = dir.join("casey.nu");
    std::fs::write(
        &spec,
        r#"name "casey"
bin "casey"
cmd "run" {
    flag "-b <branch>"
    flag "-B <branch>"
    flag "-Z <flag>" var=#true
    flag "--Foo-Bar <val>"
}
"#,
    )
    .unwrap();

    let generated = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "generate",
            spec.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "generate failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let chk = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["check", spec.to_str().unwrap(), out.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&chk.stderr)
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn binary_completer_expands_preceding_list_flags_for_usage() {
    let dir = std::env::temp_dir().join(format!("nusage-list-flag-ctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let spec = dir.join("scope.usage.kdl");
    let out = dir.join("scope.nu");
    std::fs::write(
        &spec,
        r##"name "scope"
bin "scope"
cmd "run" {
    flag "-p --pkg <pkg>" var=#true
    arg "<task>"
}
complete "task" run=#"""
{% for word in words %}{% if loop.index < words | length and (word == "-p" or word == "--pkg") %}echo "task-{{ words[loop.index] }}"
{% endif %}{% endfor %}
"""#
"##,
    )
    .unwrap();

    let generated = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "generate",
            spec.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "generate failed: {}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let nu = Command::new("nu")
        .args([
            "-n",
            "-c",
            &format!(
                "use '{}' *; 'scope run -p [alpha beta] ' | commandline complete --detailed | get value | to json -r",
                out.display()
            ),
        ])
        .output()
        .unwrap();
    assert!(
        nu.status.success(),
        "nu completion failed: {}",
        String::from_utf8_lossy(&nu.stderr)
    );
    let got = String::from_utf8_lossy(&nu.stdout);
    assert_eq!(got.trim(), r#"["task-alpha","task-beta"]"#);

    std::fs::remove_dir_all(dir).unwrap();
}

fn json(args: &[&str]) -> (Option<i32>, serde_json::Value, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    (
        output.status.code(),
        serde_json::from_str(&stdout).unwrap_or_default(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn holds(schema: &serde_json::Value, value: &serde_json::Value) {
    let findings = nushell_schema::validate::Schema::new(schema)
        .unwrap()
        .findings(value);
    assert!(findings.is_empty(), "{schema}\n{value}\n{findings:#?}");
}

/// The schemas say what crosses the process boundary, so what a script takes, prints and fails with is held to them.
#[test]
fn published_schemas_describe_what_a_script_takes_prints_and_fails_with() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("lookup.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#USAGE flag (int)"--times <n>" default="1"
#USAGE flag (duration)"--wait <d>" { choices "5sec" "1min" }
#USAGE flag (filesize)"--max <s>" required=#true
#USAGE flag "--tag <t>" var=#true var_max=3
#USAGE flag "-v --verbose" count=#true
#USAGE flag "--json"
#USAGE output "text" default=#true
#USAGE output ("record<id: string, took: duration, size: filesize, at: datetime, raw: binary, kind: oneof<record<a: int>, record<b: string>>>")"json" framing="json" select="--json"
#NUSAGE nusage-error ("record<id: string, after: duration>")"NotFound"
#NUSAGE nusage-error "Forbidden"
match $usage.args.id {
    "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: null}} }
    "nope" => { {_tag: "Err", error: {_tag: "NotFound", data: {id: "nope", after: 1sec}}} }
    $id => { {_tag: "Ok", value: {id: $id, took: 2sec, size: 1kb, at: 2026-12-22T00:00:00Z, raw: 0x[01 ff], kind: {b: "x"}}} }
}
"#,
    )
    .unwrap();
    let script = script.to_str().unwrap();
    let (_, model, _) = json(&["model", "--json", script]);
    assert_eq!(model["schema_version"], nusage::MODEL_REPORT_SCHEMA_VERSION);
    let command = &model["commands"][0];

    let output = &command["json_output"];
    assert_eq!(output["name"], "json");
    assert_eq!(
        output["fields"],
        serde_json::json!([{"path": ["flags", "json"], "value": "true"}])
    );
    let (code, value, _) = json(&[script, "a1", "--max", "1kb", "--json"]);
    assert_eq!(code, Some(0));
    holds(&output["json_schema"], &value);
    assert_eq!(
        output["json_schema"]["properties"]["kind"]["anyOf"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    for (id, tag, index) in [("nope", "NotFound", 0), ("secret", "Forbidden", 1)] {
        let (code, _, stderr) = json(&[script, id, "--max", "1kb", "--json"]);
        assert_eq!(code, Some(3), "{stderr}");
        let printed: serde_json::Value =
            serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        assert_eq!(printed["error"]["_tag"], tag);
        assert_eq!(command["errors"][index]["tag"], tag);
        holds(
            &command["errors"][index]["json_schema"],
            &printed["error"]["data"],
        );
    }

    let (_, report, _) = json(&[
        "explain", script, "--", "a1", "--wait", "5sec", "--max", "2kb", "--tag", "x", "-vv",
    ]);
    assert_eq!(report["valid"], true, "{report}");
    for (section, bound) in [("positionals", "args"), ("flags", "flags")] {
        for param in command[section].as_array().unwrap() {
            let value = &report["usage"][bound][param["key"].as_str().unwrap()];
            holds(&param["json_schema"], value);
            let needed = matches!(param["key"].as_str(), Some("id" | "max"));
            assert_eq!(param["must_supply"], needed, "{param}");
        }
    }
    assert_eq!(
        command["flags"][1]["json_schema"]["enum"],
        serde_json::json!([5_000_000_000_i64, 60_000_000_000_i64])
    );
    assert_eq!(
        command["flags"][1]["choice_words"],
        serde_json::json!(["5sec", "1min"])
    );
    assert!(command["flags"][3].get("choice_words").is_none());
    assert_eq!(
        command["flags"][0]["default_words"],
        serde_json::json!(["1"])
    );
    assert_eq!(command["flags"][1]["default_words"], serde_json::json!([]));
    assert_eq!(command["flags"][3]["json_schema"]["maxItems"], 3);
}

#[test]
fn json_lines_and_declared_schemas_are_published_as_one_line_and_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("rows.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE output ("table<a: int>")"rows" framing="jsonl" default=#true
#NUSAGE nusage-input ("record<at: datetime>")"item" framing="json"
[[a]; [1] [2]]
"#,
    )
    .unwrap();
    let (_, model, _) = json(&["model", "--json", script.to_str().unwrap()]);
    let command = &model["commands"][0];
    assert_eq!(command["json_output"]["framing"], "jsonl");
    holds(
        &command["json_output"]["json_schema"],
        &serde_json::json!({"a": 1}),
    );
    // JSON has no datetime, so no document satisfies this annotation.
    assert!(command["input"].get("json_schema").is_none(), "{command}");
}

#[test]
fn defaults_are_published_as_written_and_other_outputs_by_what_asks_for_them() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("serve.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE arg "[path]" default="a b"
#USAGE flag "--host <h>" default="localhost"
#USAGE flag "--tag <t>" var=#true default="x"
#USAGE flag "--text"
#USAGE output "json" framing="json" default=#true
#USAGE output "text" select="--text"
{a: 1}
"#,
    )
    .unwrap();
    let (_, model, _) = json(&["model", "--json", script.to_str().unwrap()]);
    let command = &model["commands"][0];
    let words = |section: &str, index: usize| command[section][index]["default_words"].clone();
    assert_eq!(words("positionals", 0), serde_json::json!(["a b"]));
    assert_eq!(words("flags", 0), serde_json::json!(["localhost"]));
    assert_eq!(words("flags", 1), serde_json::json!(["x"]));
    assert_eq!(command["json_output"]["fields"], serde_json::json!([]));
    assert_eq!(
        command["json_output"]["excludes"],
        serde_json::json!([["flags", "text"]])
    );
}

#[test]
fn the_model_names_a_clause_as_a_draft_does() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mix.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE clause "lo-ras" {
#USAGE   arg "<name>"
#USAGE }
$usage.clauses.lo_ras
"#,
    )
    .unwrap();
    let script = script.to_str().unwrap();
    let (_, model, _) = json(&["model", "--json", script]);
    let clause = model["commands"][0]["clause_key"].as_str().unwrap();
    let draft = serde_json::json!({
        "fields": [{"path": ["clauses", clause, 0, "args", "name"], "value": "a"}]
    });
    let (_, report, _) = json(&["explain", "--draft-json", &draft.to_string(), script]);
    assert_eq!(report["valid"], true, "{report}");
}

#[test]
fn a_task_that_is_a_script_publishes_what_the_script_prints_and_fails_with() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("greet.nu");
    std::fs::write(
        &script,
        r##"#!/usr/bin/env nus
#USAGE output ("record<greeting: string>")"json" framing="json" default=#true
#NUSAGE nusage-error ("record<name: string>")"Unknown"
{greeting: "hi"}
"##,
    )
    .unwrap();
    let plain = dir.path().join("plain.sh");
    std::fs::write(&plain, "#!/bin/sh\necho \"{}\"\n").unwrap();
    let spec: usage::Spec = r##"output "json" framing="json" default=#true"##
        .parse()
        .unwrap();
    let command = |file: &std::path::Path| {
        let context = serde_json::json!({
            "task": {"name": "say:hi", "usage_spec": spec, "file": file}
        });
        let (_, model, _) = json(&[
            "model",
            "--json",
            "--context-json",
            &context.to_string(),
            "say:hi",
        ]);
        model["commands"][0].clone()
    };
    let greet = command(&script);
    assert_eq!(
        greet["json_output"]["json_schema"]["required"],
        serde_json::json!(["greeting"])
    );
    assert_eq!(
        greet["errors"][0]["json_schema"]["required"],
        serde_json::json!(["name"])
    );
    assert!(command(&plain).get("json_output").is_none());
}
