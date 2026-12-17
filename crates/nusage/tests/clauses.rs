//! Differential tests preserve row boundaries, including repeated identical IDs.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const SPEC: &str = r#"clause "loras" {
    arg "<lora>" { choices "a" "b" }
    flag (float)"--strength <strength>" default="1.0"
}"#;
const WORDS: &[&str] = &["a", "--strength", "0.6", "a", "--strength", "0.8", "b"];

fn project(label: &str, spec: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nus-rows-{label}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let header = spec
        .lines()
        .map(|line| format!("#USAGE {line}\n"))
        .collect::<String>();
    fs::write(
        dir.join("pack.nu"),
        format!("#!/usr/bin/env nus\n{header}\"x\" | save -a effects\n$usage | to json -r\n"),
    )
    .unwrap();
    dir
}

fn nus(dir: &Path, words: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(words)
        .output()
        .unwrap()
}
fn json(out: Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn rows() -> Value {
    let spec: usage::Spec = SPEC.parse().unwrap();
    let argv = ["pack"]
        .iter()
        .chain(WORDS)
        .map(|w| w.to_string())
        .collect::<Vec<_>>();
    let parsed = usage::parse::Parser::new(&spec).parse(&argv).unwrap();
    let rows: Vec<_> = parsed.clauses["loras"]
        .iter()
        .enumerate()
        .map(|(i, args)| {
            let usage::parse::ParseValue::String(id) = &args[0] else {
                panic!()
            };
            let usage::parse::ParseValue::String(weight) = &parsed.clause_flags["loras"][i][0]
            else {
                panic!()
            };
            json!({"args":{"lora": id}, "flags":{"strength":weight.parse::<f64>().unwrap()}})
        })
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (
            rows[0]["flags"]["strength"].as_f64(),
            rows[1]["flags"]["strength"].as_f64(),
            rows[2]["flags"]["strength"].as_f64()
        ),
        (Some(1.0), Some(0.6), Some(0.8))
    );
    json!({"cmd":[],"args":{},"flags":{},"clauses":{"loras":rows}})
}

#[test]
fn duplicates_and_scoped_defaults_have_one_binding() {
    let dir = project("records", SPEC);
    let expected = rows();
    let run = |prefix: &[&str]| nus(&dir, &[prefix, WORDS].concat());
    let explanation = json(run(&["explain", "pack.nu", "--"]));
    assert_eq!(explanation["usage"], expected);
    let origins = &explanation["origins"]["clauses"]["loras"];
    assert_eq!(origins[0]["flags"]["strength"][0]["kind"], "unknown");
    assert_eq!(origins[1]["flags"]["strength"][0]["tokens"], json!([3]));
    assert_eq!(origins[2]["args"]["lora"][0]["tokens"], json!([7]));
    let raw = run(&["parse", "pack.nu", "--"]);
    let parsed = nuon::from_nuon(&String::from_utf8(raw.stdout).unwrap(), None).unwrap();
    assert_eq!(nusage_plugin::value::to_json(&parsed).unwrap(), expected);
    assert_eq!(
        json(run(&["plan", "pack.nu", "--"]))["call"]["bound_arguments"],
        expected
    );
    let replay = |binding: &Value| {
        nus(
            &dir,
            &["plan", "--args-json", &binding.to_string(), "pack.nu"],
        )
    };
    assert_eq!(json(replay(&expected))["call"]["bound_arguments"], expected);
    let mut invalid = expected.clone();
    invalid["clauses"]["loras"][1]["args"]["lora"] = json!("bad");
    assert!(!replay(&invalid).status.success());
    invalid = expected.clone();
    invalid["clauses"]["loras"][1]["flags"]["strength"] = json!("wrong");
    assert!(!replay(&invalid).status.success());
    assert!(!replay(&json!({"args":{"lora":["a","b"]}})).status.success());
    assert_eq!(
        json(nus(&dir, &["explain", "pack.nu"]))["usage"]["clauses"]["loras"],
        json!([])
    );
    assert!(!dir.join("effects").exists());
    if Command::new("nu").arg("--version").output().is_ok() {
        assert_eq!(json(run(&["pack.nu"])), expected);
        assert_eq!(fs::read_to_string(dir.join("effects")).unwrap(), "x");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn scoped_dynamic_defaults_remain_pending() {
    let dir = project(
        "pending",
        r#"clause "items" {
        arg "<name>"
        flag "--site <site>" default="here" { choices run="echo here" }
    }"#,
    );
    let result = json(nus(&dir, &["explain", "pack.nu", "a", "b"]));
    assert_eq!(result["valid"], Value::Null);
    assert!(result["usage"].is_null());
    assert!(
        result["pending"]
            .to_string()
            .contains("clauses.items.1.flags.site"),
        "{result}"
    );
    assert_eq!(json(nus(&dir, &["explain", "pack.nu"]))["valid"], true);
    fs::remove_dir_all(dir).unwrap();
}
