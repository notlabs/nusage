//! Structured inspection uses the analyzer's facts and never executes the script.
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn inspected(script: &Path) -> Value {
    inspected_env(script, &[])
}

fn inspected_env(script: &Path, env: &[(&str, &str)]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("inspect")
        .arg(script)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let schema = serde_json::from_str(include_str!("../schemas/inspection.schema.json")).unwrap();
    assert!(
        nushell_schema::validate::Schema::new(&schema)
            .unwrap()
            .findings(&value)
            .is_empty()
    );
    value
}

#[test]
fn resolved_calls_and_findings_are_data_without_executing() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let caller = dir.join("caller.nu");
    std::fs::write(
        dir.join("callee.nu"),
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nerror make {msg: 'must not run'}\n",
    )
    .unwrap();
    let source = "#!/usr/bin/env nus\n./callee.nu world\nrun callee.nu\n./missing.nu\n";
    std::fs::write(&caller, source).unwrap();
    let report = inspected(&caller);
    assert_eq!(report["script"], caller.to_str().unwrap());
    assert!(report["header"].is_null());
    assert!(report["module_error"].is_null());
    assert_eq!(report["calls"].as_array().unwrap().len(), 1);
    let call = &report["calls"][0];
    assert_eq!(call["name"], "./callee.nu");
    assert_eq!(call["target"], dir.join("callee.nu").to_str().unwrap());
    assert!(
        call.get("through").is_none(),
        "calls are of one kind: {call}"
    );
    assert_eq!(call["command"]["positionals"][0]["usage_name"], "name");
    let findings = report["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2);
    for finding in findings {
        let start = finding["span"]["start"].as_u64().unwrap() as usize;
        let end = finding["span"]["end"].as_u64().unwrap() as usize;
        assert!(["callee.nu", "./missing.nu"].contains(&&source[start..end]));
    }
    std::fs::write(
        &caller,
        "#!/usr/bin/env nus\n#USAGE not-valid-kdl {\n./callee.nu world\n",
    )
    .unwrap();
    let report = inspected(&caller);
    assert!(report["header"]["message"].is_string());
    assert_eq!(report["calls"].as_array().unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// The lines and codes are those `nus check` prints.
#[test]
fn syntax_and_type_errors_are_data_and_match_check() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-syntax-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("broken.nu");
    let check = || {
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("check")
            .arg(&script)
            .env_remove("NUS_MODULES")
            .env_remove("NUS_TOOLS")
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    for (body, line) in [
        ("let list = [\n", 2),
        ("let ok = 1\nlet count: int = 'text'\n", 3),
        ("print $unknown\n", 2),
    ] {
        std::fs::write(&script, format!("#!/usr/bin/env nus\n{body}")).unwrap();
        let report = inspected(&script);
        let errors = report["syntax_errors"].as_array().unwrap();
        assert!(
            errors.iter().any(|err| err["line"] == line),
            "{body}: {errors:?}"
        );
        let (passed, stderr) = check();
        assert!(!passed);
        for err in errors {
            let found = format!("line {} [{}]: ", err["line"], err["code"].as_str().unwrap());
            assert!(stderr.contains(&found), "{found} is not in {stderr}");
        }
        assert_eq!(stderr.matches("[nu_parse_error]").count(), errors.len());
    }

    std::fs::write(&script, "#!/usr/bin/env nus\nprint ok\n").unwrap();
    assert_eq!(inspected(&script)["syntax_errors"], serde_json::json!([]));

    // A broken header hides no other error, such as one in a file the script imports.
    std::fs::write(
        dir.join("library.nu"),
        "export def a [] {\n  let count: int = 'text'\n}\n",
    )
    .unwrap();
    std::fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE not-valid-kdl {\nuse ./library.nu\nlet count: int = 'text'\n",
    )
    .unwrap();
    let report = inspected(&script);
    assert!(report["header"]["message"].is_string());
    let errors = report["syntax_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0]["line"], 1);
    let message = errors[0]["message"].as_str().unwrap();
    assert!(message.contains("library.nu:2: "), "{message}");
    assert_eq!(errors[1]["line"], 4);
    let (_, stderr) = check();
    assert!(stderr.contains(message), "{message} is not in {stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn package_errors_are_data_for_direct_and_nested_calls() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-package-{}", std::process::id()));
    let module = dir.join("greet");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(
        module.join("mod.nu"),
        "export def greet [] { error make {msg: 'must not run'} }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("package.nuon"),
        r#"{name: greet, version: "0.1.0", module: greet, tool: {name: greeter, version: "1.2.0"}}"#,
    )
    .unwrap();
    let direct = dir.join("direct.nu");
    let caller = dir.join("caller.nu");
    std::fs::write(&direct, "#!/usr/bin/env nus\ngreet\n").unwrap();
    std::fs::write(&caller, "#!/usr/bin/env nus\n./direct.nu\n").unwrap();
    let modules = serde_json::json!({"greet": module}).to_string();
    let wrong = [
        ("NUS_MODULES", modules.as_str()),
        ("NUS_TOOLS", "{greeter: '1.3.0'}"),
    ];
    for script in [&direct, &caller] {
        let report = inspected_env(script, &wrong);
        let message = report["module_error"].as_str().unwrap();
        assert!(message.contains("greeter 1.2.0"), "{message}");
        assert!(message.contains("greeter 1.3.0"), "{message}");
        let runtime = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["prelude", "--run"])
            .arg(script)
            .envs(wrong)
            .output()
            .unwrap();
        assert!(!runtime.status.success());
        assert_eq!(
            String::from_utf8_lossy(&runtime.stderr)
                .trim()
                .strip_prefix("nus: "),
            Some(message),
        );
        let correct = [
            ("NUS_MODULES", modules.as_str()),
            ("NUS_TOOLS", "{greeter: '1.2.0'}"),
        ];
        assert!(inspected_env(script, &correct)["module_error"].is_null());
    }
    let invalid = inspected_env(&direct, &[("NUS_MODULES", "[]")]);
    assert!(
        invalid["module_error"]
            .as_str()
            .unwrap()
            .contains("NUS_MODULES is not a record")
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inspect_surfaces_error_diagnostics_handlers_and_spec_flag() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let spec = dir.join("gate.usage.kdl");
    std::fs::write(
        &spec,
        "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Missing\" code=2 channel=\"none\"\n}\n",
    )
    .unwrap();

    let script = dir.join("app.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" { arg (int)"<id>" }
export def show [request] {
    match (gate check) {
        { _tag: "Ok", value: $v } => $v
    }
}
"#,
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["inspect", "--spec"])
        .arg(&spec)
        .arg(&script)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    let schema = serde_json::from_str(include_str!("../schemas/inspection.schema.json")).unwrap();
    let schema_findings = nushell_schema::validate::Schema::new(&schema)
        .unwrap()
        .findings(&value);
    assert!(schema_findings.is_empty(), "{schema_findings:?}");

    let handlers = value["handlers"].as_array().unwrap();
    assert_eq!(handlers.len(), 1, "{value}");
    assert_eq!(handlers[0]["command"], serde_json::json!(["show"]));
    assert_eq!(handlers[0]["definition"], "show");
    assert_eq!(handlers[0]["file"], script.to_str().unwrap());
    assert!(
        handlers[0]["usage_type"]
            .as_str()
            .is_some_and(|t| t.contains("args: record<id: int>")),
        "{handlers:?}"
    );
    assert!(handlers[0]["declaration"].is_object());

    let err_diags = value["error_diagnostics"].as_array().unwrap();
    assert!(
        err_diags
            .iter()
            .any(|d| d["code"] == "non_exhaustive_result_match"
                && d["message"].as_str().is_some_and(|m| m.contains("Missing"))),
        "expected non_exhaustive_result_match from --spec in nus inspect: {err_diags:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Another process hands over a context that can hold secrets in a file, as the other reports take it.
#[test]
fn inspect_reads_its_context_from_a_file() {
    let dir = std::env::temp_dir().join(format!("nusage-inspect-context-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("item.nu");
    std::fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n$usage.args.id\n",
    )
    .unwrap();
    let context = dir.join("context.json");
    let inspect = |json: &str| {
        std::fs::write(&context, json).unwrap();
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["inspect", "--context"])
            .args([&context, &script])
            .output()
            .unwrap()
    };
    let output = inspect(r#"{"usage_env": {}}"#);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["script"], script.to_str().unwrap());

    let refused = inspect(r#"{"usage_env": 1}"#);
    assert!(!refused.status.success(), "the file was not read");
    std::fs::remove_dir_all(&dir).unwrap();
}
