//! Differential tests preserve row boundaries, including repeated identical IDs.
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const SPEC: &str = r#"clause "loras" {
    arg "<lora>" { choices "a" "b" }
    flag (float)"--strength <strength>" default="1.0"
}"#;
const WORDS: &[&str] = &["a", "--strength", "0.6", "a", "--strength", "0.8", "b"];

fn project(spec: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let header = spec
        .lines()
        .map(|line| format!("#USAGE {line}\n"))
        .collect::<String>();
    fs::write(
        dir.path().join("pack.nu"),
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
    let temp = project(SPEC);
    let dir = temp.path();
    let expected = rows();
    let run = |prefix: &[&str]| nus(dir, &[prefix, WORDS].concat());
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
            dir,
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
        json(nus(dir, &["explain", "pack.nu"]))["usage"]["clauses"]["loras"],
        json!([])
    );
    assert!(!dir.join("effects").exists());
    if Command::new("nu").arg("--version").output().is_ok() {
        assert_eq!(json(run(&["pack.nu"])), expected);
        assert_eq!(fs::read_to_string(dir.join("effects")).unwrap(), "x");
    }
}

#[test]
fn generated_and_nested_calls_validate_the_whole_list_before_effects() {
    if Command::new("nu").arg("--version").output().is_err() {
        return;
    }
    let temp = project(SPEC);
    let dir = temp.path();
    let generated = nus(dir, &["generate", "pack.nu", "--out", "example.nu"]);
    assert!(generated.status.success(), "{generated:?}");
    let path = std::env::join_paths(
        std::iter::once(
            Path::new(env!("CARGO_BIN_EXE_nus"))
                .parent()
                .unwrap()
                .to_owned(),
        )
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let calls = |input: &str| {
        fs::write(
            dir.join("caller.nu"),
            format!("#!/usr/bin/env nus\n./pack.nu {input}\n"),
        )
        .unwrap();
        [
            nus(dir, &["caller.nu"]),
            Command::new("nu")
                .current_dir(dir)
                .env("PATH", &path)
                .args(["-n", "-c", &format!("use example.nu; example {input}")])
                .output()
                .unwrap(),
        ]
    };
    for output in calls(
        "[{args: {lora: a}} {args: {lora: a}, flags: {strength: 0.6}} {args: {lora: b}, flags: {strength: 0.8}}]",
    ) {
        assert_eq!(json(output), rows());
    }
    let effects = dir.join("effects");
    assert_eq!(fs::read_to_string(&effects).unwrap(), "xx");
    fs::remove_file(&effects).unwrap();
    for bad in [
        "null",
        "{args: {lora: c}}",
        "{args: {lora: b}, flags: {strength: bad}}",
        "{args: {lora: b}, flags: {strength: null}}",
        "{args: {lora: b}, flags: {typo: 0.2}}",
        "{args: {lora: b}, extra: true}",
        "{args: {}}",
        "{args: {lora: 1}}",
    ] {
        for output in calls(&format!("[{{args: {{lora: a}}}} {bad}]")) {
            assert!(!output.status.success(), "{bad}: {output:?}");
            assert!(!effects.exists(), "{bad}: {output:?}");
        }
    }
}

#[test]
fn fileless_mise_snapshot_uses_the_same_rows_for_explain_plan_and_replay() {
    // A native task snapshot has no Nu type annotations. Usage supplies strings.
    let spec: usage::Spec = SPEC.replace("(float)", "").parse().unwrap();
    let context = json!({"name":"mix:items", "usage_spec":spec, "file":null}).to_string();
    let call = |op: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .env("PATH", "")
            .args([op, "--context-json", &context])
            .args(args)
            .output()
            .unwrap()
    };
    let args = [&["mix:items", "--"][..], WORDS].concat();
    let explain = json(call("explain", &args));
    let mut expected = rows();
    for (row, strength) in expected["clauses"]["loras"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(["1.0", "0.6", "0.8"])
    {
        row["flags"]["strength"] = json!(strength);
    }
    assert_eq!(explain["usage"], expected, "{explain}");
    assert_eq!(
        json(call("plan", &args))["call"]["bound_arguments"],
        expected
    );
    let replay = |v: &Value| call("plan", &["--args-json", &v.to_string(), "mix:items"]);
    assert_eq!(json(replay(&expected))["call"]["bound_arguments"], expected);
    expected["clauses"]["loras"][2]["args"]["lora"] = json!("invalid");
    let refused = replay(&expected);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("clauses.loras.2.args.lora"),
        "{refused:?}"
    );
}

#[test]
fn task_snapshot_keeps_annotated_clause_providers_pending_by_row() {
    let spec = SPEC.replace(
        r#"arg "<lora>" { choices "a" "b" }"#,
        r#"arg ("//assets/models:item")"<lora>""#,
    );
    let temp = project(&spec);
    let dir = temp.path();
    fs::write(
        dir.join("model.nu"),
        r#"
export def lookup [id: string]: nothing -> record<id: string> {
    "ran" | save lookup-marker
    {id: $id}
}"#,
    )
    .unwrap();
    let task_spec: usage::Spec = spec
        .replace("(float)", "")
        .replace(r#"("//assets/models:item")"#, "")
        .parse()
        .unwrap();
    let context = json!({
        "task": {"name": "//assets:pack", "source":dir.join("mise.toml"), "file":"pack.nu", "usage_spec":task_spec},
        "task_types": {"//assets/models:item": {"module": dir.join("model.nu")}}
    }).to_string();
    let call = |op: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", "")
            .args([op, "--context-json", &context])
            .args(args)
            .output()
            .unwrap()
    };
    let model = call("model", &["//assets:pack"]);
    assert!(model.status.success(), "{model:?}");
    let text = String::from_utf8_lossy(&model.stdout);
    assert!(text.contains("lookup") && text.contains("float"), "{text}");
    let argv = [&["//assets:pack", "--"][..], WORDS].concat();
    let explanation = json(call("explain", &argv));
    assert!(
        explanation["valid"].is_null() && explanation["usage"].is_null(),
        "{explanation}"
    );
    let strict = call("plan", &[&["--strict"][..], &argv].concat());
    assert_eq!(strict.status.code(), Some(1), "{strict:?}");
    for i in 0..3 {
        let path = format!("clauses.loras.{i}.args.lora");
        let key = json!(["clauses", "loras", i, "args", "lora"]);
        let diagnostic = explanation["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["path"] == key)
            .unwrap();
        assert_eq!(diagnostic["code"], "lookup");
        assert_eq!(diagnostic["providers"][0]["task"], "//assets/models:item");
        assert_eq!(diagnostic["tokens"], json!([1 + 3 * i]));
        assert!(
            explanation["dependencies"]
                .as_array()
                .unwrap()
                .contains(&json!({"kind":"task","path":key,"source":"//assets/models:item"}))
        );
        assert!(
            explanation["pending"].to_string().contains(&path),
            "{explanation}"
        );
        assert!(
            String::from_utf8_lossy(&strict.stdout).contains(&path),
            "{strict:?}"
        );
    }
    let partial = json(call(
        "explain",
        &[
            "//assets:pack",
            "--",
            "--strength",
            "0.6",
            "a",
            "--strength",
            "bad",
            "a",
        ],
    ));
    assert_eq!(partial["valid"], false, "{partial}");
    assert!(partial["usage"].is_null());
    let issues = partial["diagnostics"].as_array().unwrap();
    assert!(issues.iter().any(|d| d["code"] == "invalid_type"
        && d["path"] == json!(["clauses", "loras", 1, "flags", "strength"])));
    assert_eq!(issues.iter().filter(|d| d["code"] == "lookup").count(), 2);
    let omitted = json(call("explain", &["//assets:pack"]));
    assert_eq!(omitted["usage"]["clauses"]["loras"], json!([]), "{omitted}");
    assert!(!dir.join("effects").exists() && !dir.join("lookup-marker").exists());
}

#[test]
fn scoped_dynamic_defaults_remain_pending() {
    let temp = project(
        r#"clause "items" {
        arg "<name>"
        flag "--site <site>" default="here" { choices run="echo here" }
    }"#,
    );
    let dir = temp.path();
    let result = json(nus(dir, &["explain", "pack.nu", "a", "b"]));
    assert_eq!(result["valid"], Value::Null);
    assert!(result["usage"].is_null());
    assert!(
        result["pending"]
            .to_string()
            .contains("clauses.items.1.flags.site"),
        "{result}"
    );
    assert_eq!(json(nus(dir, &["explain", "pack.nu"]))["valid"], true);
}

#[test]
fn native_errors_retain_the_declaring_row_and_typed_occurrence() {
    let temp = project(
        r#"clause "items" separator=":::" {
        arg "<name>"
        flag (float)"--item-weight <weight>" required=#true
        flag "--short" conflicts="--long"
        flag "--long"
        flag "--tag <tag>" var=#true var_min=2
    }"#,
    );
    let explain = |tail: &[&str]| {
        json(nus(
            temp.path(),
            &[
                &[
                    "explain",
                    "pack.nu",
                    "--",
                    "a",
                    "--item-weight",
                    "1.0",
                    ":::",
                    "a",
                ][..],
                tail,
            ]
            .concat(),
        ))
    };
    let issue = |report: &Value, code: &str| {
        assert_eq!(report["valid"], false, "{report}");
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == code)
            .unwrap_or_else(|| panic!("missing {code} in {report}"))
            .clone()
    };
    let weight = json!(["clauses", "items", 1, "flags", "item_weight"]);
    assert_eq!(issue(&explain(&[]), "missing_flag")["path"], weight);
    let repeated = explain(&["--item-weight", "bad", "--item-weight", "0.2"]);
    let duplicate = issue(&repeated, "duplicate_flag");
    assert_eq!(duplicate["path"], weight);
    assert_eq!(duplicate["tokens"], json!([9]));
    assert_eq!(duplicate["occurrence"], 1);
    let bad = issue(&repeated, "invalid_type");
    assert_eq!(bad["path"], weight);
    assert_eq!(bad["tokens"], json!([7]));
    let contradictory = explain(&["--item-weight", "0.2", "--short", "--long"]);
    assert_eq!(
        issue(&contradictory, "invalid_flag")["path"],
        json!(["clauses", "items", 1, "flags", "short"])
    );
    let few = explain(&["--item-weight", "0.2", "--tag", "x"]);
    assert_eq!(
        issue(&few, "too_few")["path"],
        json!(["clauses", "items", 1, "flags", "tag"])
    );
    assert_eq!(
        issue(&explain(&["--item-weight"]), "refused")["path"],
        weight
    );
    assert_eq!(explain(&["--item-weight", "0.2"])["valid"], true);
    assert!(!temp.path().join("effects").exists());
}

#[test]
fn missing_conditional_flags_do_not_guess_a_row() {
    let temp = project(
        r#"clause "items" separator=":::" {
        arg "<name>"
        flag "--all"
        flag "--site <site>" required_if="--all"
    }"#,
    );
    let report = json(nus(
        temp.path(),
        &["explain", "pack.nu", "--", "a", ":::", "a", "--all"],
    ));
    // Both rows omit --site. Usage 7.6 gives no instance for a missing flag,
    // and only the parser should evaluate required_if.
    let diagnostic = &report["diagnostics"][0];
    assert_eq!(diagnostic["code"], "missing_flag", "{report}");
    assert_eq!(diagnostic["path"], json!(["clauses", "items"]));
    assert_eq!(diagnostic["tokens"], json!([]));
}

#[test]
fn missing_fields_on_multiple_identical_rows_keep_distinct_paths() {
    let temp = project(
        r#"clause "items" separator=":::" {
        arg "<id>..." var_min=2
        flag "--site <site>" required=#true
    }"#,
    );
    let result = json(nus(
        temp.path(),
        &["explain", "pack.nu", "--", "a", "b", ":::", "a"],
    ));
    let issues = result["diagnostics"].as_array().unwrap();
    for i in [0, 1] {
        assert!(
            issues.iter().any(|d| d["code"] == "missing_flag"
                && d["path"] == json!(["clauses", "items", i, "flags", "site"])),
            "{result}"
        );
    }
    assert!(
        issues
            .iter()
            .any(|d| d["code"] == "too_few"
                && d["path"] == json!(["clauses", "items", 1, "args", "id"])),
        "{result}"
    );
}
