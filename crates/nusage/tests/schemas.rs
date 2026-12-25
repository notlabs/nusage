//! End-to-end schema conformance for every published JSON Schema under `crates/nusage/schemas/`.
//! Validates both metaschema + `nushell_schema::shape` compatibility and live `nus` CLI outputs.

use std::path::{Path, PathBuf};
use std::process::Command;

use nushell_schema::validate::Schema;
use serde_json::{Value, json};

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(path)
}

fn validate_against(schema_text: &str, label: &str, value: &Value) {
    let schema_doc: Value =
        serde_json::from_str(schema_text).unwrap_or_else(|e| panic!("{label}: invalid JSON: {e}"));
    let schema =
        Schema::new(&schema_doc).unwrap_or_else(|e| panic!("{label}: invalid metaschema: {e}"));
    let findings = schema.findings(value);
    assert!(
        findings.is_empty(),
        "{label} findings:\n{findings:#?}\ndocument:\n{}",
        serde_json::to_string_pretty(value).unwrap()
    );
}

#[test]
fn every_published_schema_is_valid_metaschema_and_cli_contracts_build() {
    let schemas: &[(&str, &str)] = &[
        (
            "explain-report.schema.json",
            include_str!("../schemas/explain-report.schema.json"),
        ),
        (
            "draft.schema.json",
            include_str!("../schemas/draft.schema.json"),
        ),
        (
            "context.schema.json",
            include_str!("../schemas/context.schema.json"),
        ),
        (
            "observe-event.schema.json",
            include_str!("../schemas/observe-event.schema.json"),
        ),
        (
            "model.schema.json",
            include_str!("../schemas/model.schema.json"),
        ),
        (
            "mise-output.schema.json",
            include_str!("../schemas/mise-output.schema.json"),
        ),
        (
            "inspection.schema.json",
            include_str!("../schemas/inspection.schema.json"),
        ),
        (
            "plan-report.schema.json",
            include_str!("../schemas/plan-report.schema.json"),
        ),
    ];

    for (name, text) in schemas {
        let doc: Value =
            serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: invalid JSON: {e}"));
        Schema::new(&doc).unwrap_or_else(|e| panic!("{name}: metaschema rejected: {e}"));
        nushell_schema::shape(text)
            .unwrap_or_else(|e| panic!("{name}: nushell_schema::shape rejected: {e}"));
    }

    // Verify Nusage's CLI usage spec declares output contracts and builds into a CommandTree.
    let kdl = nusage::cli::Nusage::to_kdl();
    let tree = nusage::commands::tree().expect("Nusage CLI spec must model cleanly");
    for sub in [
        "explain",
        "inspect",
        "plan",
        "observe",
        "model",
        "mise-output",
        "mise-context",
        "parse",
        "search",
        "generate",
        "spec",
        "overlay",
        "merge-kdl",
        "prelude",
        "activate",
        "modules",
    ] {
        let cmd = tree
            .commands
            .iter()
            .find(|c| c.path.words() == [sub])
            .unwrap_or_else(|| panic!("missing CLI subcommand `{sub}` in {kdl}"));
        assert!(
            !cmd.usage.outputs.is_empty(),
            "CLI subcommand `{sub}` should declare an output contract"
        );
    }
    let model_cmd = tree
        .commands
        .iter()
        .find(|c| c.path.words() == ["model"])
        .unwrap();
    assert!(
        model_cmd
            .usage
            .outputs
            .iter()
            .any(|o| o.name == "nuon" && o.default),
        "nus model should declare default nuon output"
    );
    assert!(
        model_cmd.usage.outputs.iter().any(|o| o.name == "json"
            && o.select.as_deref() == Some("--json")
            && o.schema.is_some()),
        "nus model should declare schema-backed --json output"
    );
}

#[test]
fn live_explain_reports_and_drafts_conform_to_schemas() {
    let report_schema = include_str!("../schemas/explain-report.schema.json");
    let draft_schema = include_str!("../schemas/draft.schema.json");

    let run_explain = |args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("explain")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "explain {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            value["schema_version"],
            nusage::EXPLAIN_REPORT_SCHEMA_VERSION
        );
        validate_against(report_schema, "explain-report.schema.json", &value);
        if !value["draft"].is_null() {
            validate_against(draft_schema, "draft.schema.json", &value["draft"]);
        }
        value
    };

    // 1. Valid and invalid script explanations
    let minimal = fixture("minimal/script.nu");
    let minimal_str = minimal.to_str().unwrap();
    let valid_script = run_explain(&[minimal_str, "--", "world", "--times", "2"]);
    assert_eq!(valid_script["valid"], true);
    let invalid_script = run_explain(&[minimal_str, "--", "world", "--times", "nope"]);
    assert_eq!(invalid_script["valid"], false);

    // 2. Binary wrapper with overlay selector injection
    let bin_dir = fixture("binary-overlay");
    let bin_spec = bin_dir.join("tool.usage.kdl");
    let bin_overlay = bin_dir.join("tool.overlay.kdl");
    let wrapper = run_explain(&[
        "--overlay",
        bin_overlay.to_str().unwrap(),
        bin_spec.to_str().unwrap(),
        "--",
        "ls",
    ]);
    assert_eq!(wrapper["mode"], "wrapper");
    assert_eq!(wrapper["valid"], true);

    // 3. HTTP protocol wrapper with wire preview + effect + requirements
    let http_dir = fixture("http-petstore");
    let http_report = run_explain(&[
        "--http",
        http_dir.join("petstore.http.kdl").to_str().unwrap(),
        http_dir.join("petstore.usage.kdl").to_str().unwrap(),
        "--",
        "show-pet-by-id",
        "42",
    ]);
    assert_eq!(http_report["wire"]["protocol"], "http");
    assert_eq!(http_report["wire"]["resolved_path"], "/pets/42");
    assert_eq!(http_report["effect"]["kind"], "observe");

    // 4. Task snapshot with backing script
    let snapshot = json!({
        "name": "demo:greet",
        "aliases": ["greet"],
        "source": fixture("minimal").join("mise.toml"),
        "file": "script.nu",
        "usage_spec": {
            "name": "demo:greet",
            "cmd": {
                "name": "demo:greet",
                "args": [{"name": "name", "required": true, "usage": "<name>"}],
                "flags": [{"name": "times", "long": ["times"], "default": ["1"], "arg": {"name": "n", "required": true}}]
            }
        }
    });
    let task_report = run_explain(&[
        "--context-json",
        &snapshot.to_string(),
        "greet",
        "--",
        "alice",
    ]);
    assert_eq!(task_report["valid"], true);
    assert_eq!(task_report["task"]["name"], "demo:greet");

    // 5. Stale contract draft
    let stale_draft = json!({
        "version": 1,
        "command": [],
        "contract": "0000000000000000000000000000000000000000000000000000000000000000",
        "fields": [
            {"path": ["args", "name"], "value": "alice"},
            {"path": ["flags", "removed_flag"], "value": "x"}
        ]
    });
    validate_against(draft_schema, "draft.schema.json", &stale_draft);
    let stale = run_explain(&["--draft-json", &stale_draft.to_string(), minimal_str]);
    assert_eq!(stale["diagnostics"][0]["code"], "stale_contract");
    assert_eq!(stale["diagnostics"][0]["fields"][0]["status"], "resolved");
    assert_eq!(
        stale["diagnostics"][0]["fields"][1]["status"],
        "unknown_field"
    );

    // 6. Malformed draft with `path: []` is rejected instead of emitting a schema-violating report.
    let empty_path_draft = json!({
        "version": 1,
        "command": [],
        "fields": [{"path": [], "value": "x"}]
    });
    let draft_schema_doc: Value = serde_json::from_str(draft_schema).unwrap();
    assert!(
        !Schema::new(&draft_schema_doc)
            .unwrap()
            .findings(&empty_path_draft)
            .is_empty(),
        "draft.schema.json should reject empty path"
    );
    let bad_draft_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "explain",
            "--draft-json",
            &empty_path_draft.to_string(),
            minimal_str,
        ])
        .output()
        .unwrap();
    assert!(
        !bad_draft_out.status.success(),
        "explain should reject draft with empty field path: {}",
        String::from_utf8_lossy(&bad_draft_out.stdout)
    );
}

#[test]
fn context_shapes_conform_to_context_schema_and_match_parser() {
    let context_schema = include_str!("../schemas/context.schema.json");
    let schema_doc: Value = serde_json::from_str(context_schema).unwrap();
    let validator = Schema::new(&schema_doc).unwrap();

    let valid_cases = [
        // 1. Native mise tasks info --json
        json!({
            "name": "demo:build",
            "aliases": ["b"],
            "tags": ["ci"],
            "description": "Build demo",
            "source": "/repo/mise.toml",
            "config_sources": ["/repo/mise.toml"],
            "depends": ["lint", {"task": "gen", "args": ["--fast"], "optional": true}],
            "outputs": {"auto": true},
            "tools": {"rust": "1.85.0"},
            "run": ["cargo build", {"task": "check", "args": ["--all"]}, {"parallel": ["one", "two"]}],
            "mise_env": "ci,test",
            "usage_spec": {"name": "demo:build", "cmd": {"name": "demo:build"}}
        }),
        json!({"name": "demo:build", "mise_env": null}),
        // 2. Native Mise Tera template context with execution env
        json!({
            "mise_env": ["dev"],
            "config_root": "/repo",
            "cwd": "/repo/sub",
            "tools": {"nu": {"version": "0.117.0", "path": "/usr/bin/nu"}},
            "vars": {"region": "eu-west-1"},
            "env": {
                "MISE_TASK_NAME": "demo:build",
                "MISE_PROJECT_ROOT": "/repo",
                "MISE_TASK_MATRIX": "x86_64",
                "MISE_TASK_LOCKS": "build"
            }
        }),
        // 3. Explicit nusage MiseContext
        json!({
            "kind": "explicit",
            "active_profiles": ["ci"],
            "selected_tools": {"nu": "0.117.0", "rg": {"version": "14.1.0"}},
            "capabilities": ["network"],
            "workspace_root": "/repo",
            "templates": {"base": {"usage": "flag \"--verbose\""}},
            "task_types": {"demo:item": {"module": "/repo/item.nu", "kind_arg": "demo:item"}},
            "usage_env": {"MODE": "fast"},
            "mount_outputs": {"echo sub": "cmd \"sub\""}
        }),
    ];

    for case in valid_cases {
        let findings = validator.findings(&case);
        assert!(
            findings.is_empty(),
            "expected valid context {case}: {findings:#?}"
        );
        nusage::parse_context_json(&case.to_string())
            .unwrap_or_else(|e| panic!("parser rejected valid context {case}: {e}"));
    }

    let invalid_cases = [
        json!({}),
        json!({"name": "t", "config_root": "/repo"}),
        json!({"config_root": "/repo", "capabilities": ["network"]}),
        json!({"config_root": "/repo", "env": {"PATH": "/usr/bin"}}),
        json!({"name": "t", "tools": {"nu": {"version": "0.117.0"}}}),
        json!({"kind": "task_info"}),
        json!({"kind": "template_context"}),
        json!({"usage_env": null}),
        json!({"unknown_key": 123}),
    ];

    for case in invalid_cases {
        assert!(
            !validator.findings(&case).is_empty(),
            "schema should reject invalid context {case}"
        );
        assert!(
            nusage::parse_context_json(&case.to_string()).is_err(),
            "parser should reject invalid context {case}"
        );
    }
}

#[test]
fn live_model_json_outputs_conform_to_model_schema() {
    let model_schema = include_str!("../schemas/model.schema.json");

    let check_model = |args: &[&str]| -> Value {
        let json_out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("model")
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            json_out.status.success(),
            "model --json {args:?} failed: {}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        let value: Value = serde_json::from_slice(&json_out.stdout).unwrap();
        validate_against(model_schema, "model.schema.json", &value);

        // Verify parity with default NUON output.
        let nuon_out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("model")
            .args(args)
            .output()
            .unwrap();
        assert!(nuon_out.status.success());
        let parsed_nuon =
            nuon::from_nuon(&String::from_utf8_lossy(&nuon_out.stdout), None).unwrap();
        let nuon_as_json = nusage_plugin::value::to_json(&parsed_nuon).unwrap();
        assert_eq!(
            value, nuon_as_json,
            "JSON and NUON models should match for {args:?}"
        );
        value
    };

    check_model(&[fixture("minimal/script.nu").to_str().unwrap()]);
    check_model(&[fixture("subcommands/mycli").to_str().unwrap()]);
    check_model(&[
        "--overlay",
        fixture("binary-overlay/tool.overlay.kdl").to_str().unwrap(),
        fixture("binary-overlay/tool.usage.kdl").to_str().unwrap(),
    ]);
    check_model(&[
        "--http",
        fixture("http-petstore/petstore.http.kdl").to_str().unwrap(),
        fixture("http-petstore/petstore.usage.kdl")
            .to_str()
            .unwrap(),
    ]);

    let task_ctx = json!({
        "name": "demo:task",
        "usage_spec": {
            "name": "demo:task",
            "cmd": {"name": "demo:task", "flags": [{"name": "flag", "long": ["flag"]}]}
        }
    });
    let task_model = check_model(&["--context-json", &task_ctx.to_string(), "demo:task"]);
    assert_eq!(task_model["task"]["name"], "demo:task");
}

#[test]
fn live_observe_events_conform_to_observe_event_schema() {
    if Command::new("nu").arg("--version").output().is_err() {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    }
    let event_schema = include_str!("../schemas/observe-event.schema.json");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    let ok_script = dir.join("ok.nu");
    std::fs::write(
        &ok_script,
        "#!/usr/bin/env nus\nprint hello\nprint --stderr warn\n",
    )
    .unwrap();

    let fail_script = dir.join("fail.nu");
    std::fs::write(&fail_script, "#!/usr/bin/env nus\nexit 19\n").unwrap();

    let typed_err_script = dir.join("typed_err.nu");
    std::fs::write(
        &typed_err_script,
        "#!/usr/bin/env nus\n#USAGE output \"json\" framing=\"json\" default=#true\n#NUSAGE nusage-error (\"record<id: int>\")\"NotFound\"\n{_tag: \"Err\", error: {_tag: \"NotFound\", data: {id: 7}}}\n",
    )
    .unwrap();

    let check_stream = |args: &[&str], expected_code: i32, expected_reason: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("observe")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(expected_code), "{out:?}");
        let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(!lines.is_empty(), "expected at least one observe event");
        for line in &lines {
            validate_against(event_schema, "observe-event.schema.json", line);
        }
        assert_eq!(lines.last().unwrap()["reason"], expected_reason);
    };

    check_stream(&["--stdin-null", ok_script.to_str().unwrap()], 0, "exited");
    check_stream(
        &["--stdin-null", fail_script.to_str().unwrap()],
        19,
        "exited",
    );
    check_stream(
        &["--stdin-null", typed_err_script.to_str().unwrap()],
        3,
        "typed_error",
    );
    check_stream(
        &["--stdin-null", dir.join("missing.nu").to_str().unwrap()],
        1,
        "validation",
    );
}

#[test]
fn live_mise_output_plans_conform_to_mise_output_schema() {
    if Command::new("mise").arg("--version").output().is_err() {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    }
    let output_schema = include_str!("../schemas/mise-output.schema.json");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    std::fs::write(
        dir.join("mise.toml"),
        r#"
[tasks.json_task]
usage = 'output "json" framing="json" default=#true'
run = 'echo "{}"'

[tasks.pipe_task]
file = "pipe.nu"

[tasks.err_task]
file = "err.nu"

[tasks.cached_task]
usage = 'output "json" framing="json" default=#true'
run = 'echo "{}"'
sources = ["mise.toml"]
cache = { enabled = true }

[tasks.facade]
depends = ["cached_task"]

[tasks.plain_task]
usage = 'output "text" default=#true'
run = 'echo plain'
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("pipe.nu"),
        "#!/usr/bin/env nus\n#USAGE output \"pairs\" default=#true { nusage-decode \"lines | parse '{k}={v}'\" }\n\"a=1\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("err.nu"),
        "#!/usr/bin/env nus\n#USAGE output \"json\" framing=\"json\" default=#true\n#NUSAGE nusage-error (\"record<id: int>\")\"NotFound\"\n{_tag: \"Ok\", value: {ok: true}}\n",
    )
    .unwrap();

    let run_mise_output = |args: &[&str]| -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", dir)
            .env("MISE_CONFIG_DIR", dir.join("cfg"))
            .env("MISE_GLOBAL_CONFIG_FILE", dir.join("cfg/global.toml"))
            .env("MISE_CEILING_PATHS", dir.parent().unwrap())
            .env_remove("MISE_ENV")
            .env_remove("MISE_TASK_NAME")
            .arg("mise-output")
            .arg("--")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        validate_against(output_schema, "mise-output.schema.json", &value);
        value
    };

    let json_plan = run_mise_output(&["json_task"]);
    assert_eq!(json_plan["format"], "json");
    assert_eq!(json_plan["typed_errors"], false);

    let pipe_plan = run_mise_output(&["pipe_task"]);
    assert!(pipe_plan["format"].is_null());
    assert_eq!(pipe_plan["pipeline"], "lines | parse '{k}={v}'");

    let err_plan = run_mise_output(&["err_task"]);
    assert_eq!(err_plan["format"], "json");
    assert_eq!(err_plan["typed_errors"], true);

    // The plan names the task that prints, which for a facade is not the one asked for.
    assert_eq!(json_plan["task"], "json_task");
    assert_eq!(json_plan["cached"], false);
    assert!(json_plan["report"].is_null());
    let facade = run_mise_output(&["facade"]);
    assert_eq!(facade["task"], "cached_task");
    assert_eq!(facade["cached"], true);
    let uncached = run_mise_output(&["--task-cache=off", "--report-file", "r.json", "facade"]);
    assert_eq!(uncached["cached"], false);
    assert!(uncached["report"].as_str().unwrap().ends_with("r.json"));

    let unread = run_mise_output(&["nowhere"]);
    assert!(unread["warning"].as_str().unwrap().contains("`nowhere`"));

    assert!(run_mise_output(&["plain_task"]).is_null());
    assert!(run_mise_output(&["--dry-run", "json_task"]).is_null());
    assert!(run_mise_output(&["--silent", "json_task"]).is_null());
    assert!(run_mise_output(&["-o", "prefix", "json_task"]).is_null());
}

#[test]
fn inspect_conforms_to_tightened_inspection_schema() {
    let inspect_schema = include_str!("../schemas/inspection.schema.json");
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    std::fs::write(
        dir.join("callee.nu"),
        r#"#!/usr/bin/env nus
#USAGE arg "<name>"
#USAGE flag (int)"--count <n>" default="1"
#USAGE output "json" framing="json" default=#true
#NUSAGE nusage-effect "observe" authority="workspace"
#NUSAGE nusage-require "workspace"
#NUSAGE nusage-input "json" framing="json"
#NUSAGE nusage-error ("record<code: int>")"Failed"
{_tag: "Ok", value: {name: $usage.args.name, count: $usage.flags.count}}
"#,
    )
    .unwrap();
    let caller = dir.join("caller.nu");
    std::fs::write(&caller, "#!/usr/bin/env nus\n./callee.nu world\n").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("inspect")
        .arg(&caller)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    validate_against(inspect_schema, "inspection.schema.json", &value);
    assert_eq!(value["calls"][0]["command"]["effect"]["kind"], "observe");
    assert_eq!(value["calls"][0]["command"]["input"]["name"], "json");
    assert_eq!(value["calls"][0]["command"]["errors"][0]["tag"], "Failed");
}
