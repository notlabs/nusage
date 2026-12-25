//! An explicit task snapshot suffices to inspect and bind a public task.
//! Neither operation dispatches its graph or invokes its providers.
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};

fn invoke(snapshot: &Value, op: &str, name: &str, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command
        .env("PATH", "")
        .arg(op)
        .arg("--context-json")
        .arg(snapshot.to_string())
        .arg(name);
    if !args.is_empty() {
        command.arg("--").args(args);
    }
    command.output().unwrap()
}

fn document(output: Output, model: bool) -> Value {
    assert!(output.status.success(), "{output:?}");
    if model {
        let v = nuon::from_nuon(&String::from_utf8_lossy(&output.stdout), None).unwrap();
        nusage_plugin::value::to_json(&v).unwrap()
    } else {
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

#[test]
fn task_signature_and_binding_do_not_require_a_body() {
    let snapshot = json!({
        "name":"//localgen/series:catalog","aliases":["//series:catalog"],"file":null,
        "depends":[{"task":"records","args":["--format={{ usage.format }}"]}],
        "outputs":{"auto":true},"run":[],
        "usage_spec": {
            "name":"//localgen/series:catalog","select":"--format",
            "outputs":[{"name":"nu","default":true},{"name":"yaml","media_type":"application/yaml"}],
            "cmd":{"name":"//localgen/series:catalog","flags":[
                {"name":"format","long":["format"],"default":["nu"],
                 "arg":{"name":"format","required":true,"choices":{"choices":["nu","yaml"]}}}
            ]}
        }
    });
    let name = "//series:catalog";
    let tree = document(invoke(&snapshot, "model", name, &[]), true);
    assert_eq!(tree["task"]["name"], snapshot["name"]);
    assert_eq!(tree["task"]["requested"], name);
    let command = &tree["commands"][0];
    assert_eq!(command["flags"][0]["usage"]["long"][0], "format");
    assert_eq!(command["usage"]["select"], "--format");
    assert_eq!(
        command["usage"]["outputs"][1]["media_type"],
        "application/yaml"
    );
    assert_eq!(command["structured"]["name"], "yaml");

    let explain = |words: &[&str]| document(invoke(&snapshot, "explain", name, words), false);
    let report = explain(&["--format=yaml"]);
    assert_eq!(report["task"], tree["task"]);
    assert_eq!(report["valid"], true);
    assert_eq!(report["usage"]["flags"]["format"], "yaml");
    assert_eq!(
        report["origins"]["flags"]["format"][0]["tokens"],
        json!([1])
    );
    assert_eq!(explain(&[])["usage"]["flags"]["format"], "nu");
    assert_eq!(explain(&["--format=invalid"])["valid"], false);
    for op in ["model", "explain"] {
        let err = invoke(&snapshot, op, "unrelated", &[]);
        assert!(!err.status.success());
        assert!(String::from_utf8_lossy(&err.stderr).contains("context task mismatch"));
    }
}

#[test]
fn task_mounts_use_supplied_outputs_without_discovery() {
    let marker = std::env::temp_dir().join(format!("nusage-task-discovery-{}", std::process::id()));
    let run = format!("echo called > '{}'", marker.display());
    let spec: usage::Spec = format!(
        r#"name "inspector"
bin "inspector"
default_subcommand "fallback"
cmd "fallback" {{ arg "<words>..." }}
mount run={} synopsis="[NAME]" overrides_default=#true
"#,
        json!(run)
    )
    .parse()
    .unwrap();
    let mut snapshot = json!({"task":{"name":"tool:inspect", "usage_spec":spec}});
    let name = "tool:inspect";
    let args = ["leaf", "abc"];
    let model = document(invoke(&snapshot, "model", name, &[]), true);
    assert_eq!(model["unresolved"][0]["kind"], "mount");
    assert_eq!(model["unresolved"][0]["name"], run);
    let missing = invoke(&snapshot, "explain", name, &args);
    let pending = document(missing, false);
    assert!(
        pending["valid"].is_null() && pending["usage"].is_null(),
        "{pending}"
    );
    assert_eq!(pending["diagnostics"][0]["code"], "mount");
    assert_eq!(pending["fallbacks_applied"], false);

    snapshot["mount_outputs"] = json!({(run): r#"cmd "leaf" { arg "<id>" }"#});
    let model = document(invoke(&snapshot, "model", name, &[]), true);
    assert!(model["unresolved"].is_null());
    assert!(
        model["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cmd| cmd["path"] == json!(["leaf"]))
    );
    let explain = document(invoke(&snapshot, "explain", name, &args), false);
    assert_eq!(explain["valid"], true, "{explain}");
    assert_eq!(explain["usage"]["cmd"], json!(["leaf"]));
    assert_eq!(explain["usage"]["args"]["id"], "abc");
    let plan = document(invoke(&snapshot, "plan", name, &args), false);
    assert_eq!(plan["call"]["bound_arguments"], explain["usage"]);
    // Reopening the supplied mount needs no discovery. With Mise absent,
    // the first attempt to run anything is the requested live dispatch.
    let live = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .args([
            "observe",
            "--mise",
            "--context-json",
            &snapshot.to_string(),
            "--draft-json",
            &explain["draft"].to_string(),
            name,
        ])
        .output()
        .unwrap();
    assert!(!live.status.success());
    let event: Value =
        serde_json::from_slice(&live.stdout).expect("expected the live spawn failure");
    assert_eq!(event["failure"]["kind"], "spawn");
    assert!(!marker.exists());
}

#[test]
fn script_types_and_task_constraints_survive_the_handoff() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/minimal");
    let snapshot = json!({"task":{
        "name":"tool:greet","source":fixture.join("mise.toml"),"dir":fixture.join("elsewhere"),
        "file":"script.nu",
        "usage_spec":{"name":"tool:greet","cmd":{"name":"tool:greet",
            "args":[{"name":"name","required":true,"usage":"<name>",
                     "choices":{"choices":["local"],"strict":true,"run":"echo live"}}],
            "flags":[{"name":"times","usage":"--times <n>","long":["times"],"default":["1"],
                     "arg":{"name":"n","required":true}}]
        }}
    }});
    let tree = document(invoke(&snapshot, "model", "tool:greet", &[]), true);
    assert_eq!(tree["commands"][0]["flags"][0]["ty"], "int");
    assert_eq!(
        tree["commands"][0]["positionals"][0]["usage"]["choices"]["strict"],
        true
    );
    let explain =
        |words: &[&str]| document(invoke(&snapshot, "explain", "tool:greet", words), false);
    let pending = explain(&["outside"]);
    assert_eq!(pending["valid"], Value::Null);
    assert_eq!(pending["usage"], Value::Null);
    assert_eq!(pending["pending"].as_array().unwrap().len(), 1);
    let known = explain(&["local", "--times", "2"]);
    assert_eq!(known["valid"], true);
    assert_eq!(known["usage"]["flags"]["times"], 2);
    let invalid = explain(&["local", "--times", "bad"]);
    assert_eq!(invalid["valid"], false);
    assert!(invalid["usage"].is_null());
}

#[test]
fn nested_file_tasks_reopen_with_their_implicit_command_prefix() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/subcommands/mycli");
    let name = "tool:seed";
    let mut snapshot = json!({"task":{"name":name, "file":root.join("db/seed.nu")}});
    let reopen = |snapshot: &Value, op: &str, draft: &Value| {
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .env("PATH", "")
            .args([
                op,
                "--context-json",
                &snapshot.to_string(),
                "--draft-json",
                &draft.to_string(),
                name,
            ])
            .output()
            .unwrap();
        document(output, false)
    };

    let model = document(invoke(&snapshot, "model", name, &[]), true);
    let commands = model["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["path"], json!(["db", "seed"]));
    let raw = document(
        invoke(&snapshot, "explain", name, &["--verbose", "demo"]),
        false,
    );
    assert_eq!(raw["task"], model["task"]);
    assert_eq!(raw["prefix_len"], 3);
    assert_eq!(
        raw["argv"],
        json!(["mycli", "db", "seed", "--verbose", "demo"])
    );
    let draft = &raw["draft"];
    assert_eq!(draft["command"], commands[0]["path"]);
    let resumed = reopen(&snapshot, "explain", draft);
    assert_eq!(resumed["valid"], true, "{resumed}");
    for key in ["argv", "prefix_len", "usage", "draft", "task"] {
        assert_eq!(resumed[key], raw[key], "{key}");
    }
    let plan = reopen(&snapshot, "plan", draft);
    assert_eq!(plan["call"]["bound_arguments"], raw["usage"]);
    let implicit = json!({"fields": draft["fields"]});
    assert_eq!(
        reopen(&snapshot, "explain", &implicit)["usage"],
        raw["usage"]
    );
    let sibling = json!({"command":["db","migrate"],"fields":[]});
    assert_eq!(
        reopen(&snapshot, "explain", &sibling)["diagnostics"][0]["code"],
        "unknown_command"
    );

    // A public task signature still owns the command path and argument prefix.
    let spec: usage::Spec = r#"arg "[fixture]""#.parse().unwrap();
    snapshot["task"]["usage_spec"] = json!(spec);
    let raw = document(invoke(&snapshot, "explain", name, &["demo"]), false);
    assert_eq!(raw["draft"]["command"], json!([]));
    assert_eq!(raw["prefix_len"], 1);
    assert_eq!(raw["usage"]["cmd"], json!(["db", "seed"]));
    let resumed = reopen(&snapshot, "explain", &raw["draft"]);
    assert_eq!(resumed["valid"], true, "{resumed}");
    assert_eq!(resumed["argv"], raw["argv"]);
    assert_eq!(resumed["usage"], raw["usage"]);
}

#[test]
fn live_alias_and_saved_snapshot_agree_without_running_mise_tasks() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    std::fs::write(
        dir.join("mise.toml"),
        r#"
[tasks.report]
alias = "items"
usage = 'flag "--force"'
depends = ["child"]
[tasks.child]
run = "echo executed > marker"
"#,
    )
    .unwrap();
    let isolated = |exe: &str| {
        let mut command = Command::new(exe);
        command
            .current_dir(dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", dir)
            .env("MISE_CONFIG_DIR", dir.join("config"))
            .env("MISE_GLOBAL_CONFIG_FILE", dir.join("config/mise.toml"))
            .env("MISE_CEILING_PATHS", dir.parent().unwrap())
            .env_remove("MISE_ENV")
            .env_remove("MISE_TASK_NAME");
        command
    };
    let snapshot = isolated("mise")
        .args(["tasks", "info", "-J", "items"])
        .output()
        .unwrap();
    assert!(snapshot.status.success(), "{snapshot:?}");
    std::fs::write(dir.join("task.json"), snapshot.stdout).unwrap();
    // The name is the task with `--mise`, though without it a directory has the name first.
    let shared = dir.join("shared/items");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("mod.nu"), "#!/usr/bin/env nus\n").unwrap();
    std::fs::copy(dir.join("task.json"), dir.join("shared/task.json")).unwrap();
    for op in ["model", "explain", "plan"] {
        let mut command = isolated(env!("CARGO_BIN_EXE_nus"));
        command
            .current_dir(dir.join("shared"))
            .args([op, "--mise", "--context", "task.json"])
            .args((op == "model").then_some("--json"))
            .arg("items");
        let report = document(command.output().unwrap(), false);
        if op != "plan" {
            assert_eq!(report["task"]["name"], "report", "{op}");
        }
    }
    for op in ["model", "explain"] {
        let call = |saved: bool| {
            let mut command = isolated(env!("CARGO_BIN_EXE_nus"));
            command.arg(op);
            if saved {
                command.env("PATH", "").args(["--context", "task.json"]);
            }
            command.arg("items");
            if op == "explain" {
                command.args(["--", "--force=false"]);
            }
            document(command.output().unwrap(), op == "model")
        };
        let live = call(false);
        assert_eq!(live["task"]["name"], "report");
        assert_eq!(live, call(true));
        if op == "explain" {
            assert_eq!(live["usage"]["flags"]["force"], true);
            assert!(live["draft"].is_null()); // Presence-only --force=false is not editable.
            let draft = json!({"fields":[{"path":["flags","force"],"value":"true"}]});
            for saved in [false, true] {
                let plan = |resume: bool| {
                    let mut command = isolated(env!("CARGO_BIN_EXE_nus"));
                    command.arg("plan").env("MISE_ENV", "prod");
                    if saved {
                        command.env("PATH", "").args(["--context", "task.json"]);
                    }
                    if resume {
                        command
                            .arg("--draft-json")
                            .arg(draft.to_string())
                            .arg("items");
                    } else {
                        command.args(["items", "--", "--force"]);
                    }
                    document(command.output().unwrap(), false)
                };
                let raw = plan(false);
                let resumed = plan(true);
                assert_eq!(resumed["context"], raw["context"]);
                assert_eq!(resumed["call"]["bound_arguments"], live["usage"]);
                let profiles = &resumed["context"]["active_profiles"];
                if saved {
                    assert!(profiles.is_null());
                } else {
                    assert_eq!(profiles, &json!(["prod"]));
                }
            }
        }
    }
    assert!(!dir.join("marker").exists());
}

#[test]
fn task_validate_expressions_evaluate_from_snapshot() {
    let snapshot = json!({
        "name": "//tasks:deploy",
        "aliases": ["deploy"],
        "file": null,
        "run": [],
        "usage_spec": {
            "name": "//tasks:deploy",
            "cmd": {
                "name": "//tasks:deploy",
                "args": [{
                    "name": "slug",
                    "required": true,
                    "validate": "value matches '^[a-z0-9][a-z0-9-]*$'",
                    "validate_error": "must be a kebab-case semantic identifier"
                }],
                "flags": [{
                    "name": "port",
                    "long": ["port"],
                    "default": ["8080"],
                    "arg": {
                        "name": "port",
                        "required": true,
                        "validate": "int(value) >= 1 && int(value) <= 65535"
                    }
                }]
            }
        }
    });

    let ok = document(
        invoke(
            &snapshot,
            "explain",
            "deploy",
            &["valid-slug-1", "--port=9229"],
        ),
        false,
    );
    assert_eq!(ok["valid"], true, "{ok}");
    assert_eq!(ok["usage"]["args"]["slug"], "valid-slug-1");
    assert_eq!(ok["usage"]["flags"]["port"], "9229");

    let bad_arg = document(invoke(&snapshot, "explain", "deploy", &["Bad_Slug"]), false);
    assert_eq!(bad_arg["valid"], false, "{bad_arg}");
    assert_eq!(
        bad_arg["diagnostics"][0]["code"], "invalid_value",
        "{bad_arg}"
    );
    assert_eq!(
        bad_arg["diagnostics"][0]["path"],
        json!(["args", "slug"]),
        "{bad_arg}"
    );
    assert!(
        bad_arg["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("must be a kebab-case semantic identifier"),
        "{bad_arg}"
    );

    let bad_flag = document(
        invoke(
            &snapshot,
            "explain",
            "deploy",
            &["valid-slug-1", "--port=0"],
        ),
        false,
    );
    assert_eq!(bad_flag["valid"], false, "{bad_flag}");
    assert_eq!(
        bad_flag["diagnostics"][0]["code"], "invalid_value",
        "{bad_flag}"
    );
    assert_eq!(
        bad_flag["diagnostics"][0]["path"],
        json!(["flags", "port"]),
        "{bad_flag}"
    );
}

#[test]
fn task_pointing_at_child_script_inherits_errors_and_input() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    std::fs::write(
        dir.join("mod.nu"),
        r#"#!/usr/bin/env nus
#NUSAGE nusage-error ("record<reason: string>")"Forbidden"
#NUSAGE nusage-error "RateLimited"
#NUSAGE nusage-input ("record<id: int>")"payload" framing="json"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("show.nu"),
        r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#NUSAGE nusage-error ("record<owner: string>")"Forbidden"
#NUSAGE nusage-error ("record<id: string>")"NotFound"
{_tag: "Ok", value: $usage.args.id}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("quiet.nu"),
        r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#NUSAGE nusage-error "RateLimited" hide=#true
#NUSAGE nusage-input "payload" hide=#true
{_tag: "Ok", value: $usage.args.id}
"#,
    )
    .unwrap();

    let script_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .args(["model", "--json"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(script_out.status.success(), "{script_out:?}");
    let script_model: Value = serde_json::from_slice(&script_out.stdout).unwrap();
    let script_cmd = |name: &str| {
        script_model["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|cmd| cmd["path"] == json!([name]))
            .unwrap_or_else(|| panic!("{name} not in {script_model}"))
    };

    let spec: usage::Spec = r#"arg "<id>""#.parse().unwrap();
    for (child, expected_tags, expects_input) in [
        ("show", vec!["Forbidden", "RateLimited", "NotFound"], true),
        ("quiet", vec!["Forbidden"], false),
    ] {
        let task_name = format!("items:{child}");
        let snapshot = json!({
            "task": {
                "name": task_name,
                "file": dir.join(format!("{child}.nu")),
                "usage_spec": spec,
            }
        });
        let task_out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .env("PATH", "")
            .args([
                "model",
                "--mise",
                "--json",
                "--context-json",
                &snapshot.to_string(),
                &task_name,
            ])
            .output()
            .unwrap();
        assert!(task_out.status.success(), "{child}: {task_out:?}");
        let task_model: Value = serde_json::from_slice(&task_out.stdout).unwrap();
        let task_cmd = &task_model["commands"][0];
        let expected_cmd = script_cmd(child);

        assert_eq!(task_cmd["errors"], expected_cmd["errors"], "{child}");
        let tags: Vec<_> = task_cmd["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["tag"].as_str().unwrap())
            .collect();
        assert_eq!(tags, expected_tags, "{child}");

        assert_eq!(task_cmd["input"], expected_cmd["input"], "{child}");
        assert_eq!(!task_cmd["input"].is_null(), expects_input, "{child}");
    }
}
