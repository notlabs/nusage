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
