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
fn live_alias_and_saved_snapshot_agree_without_running_mise_tasks() {
    if Command::new("mise").arg("--version").output().is_err() {
        assert!(std::env::var("CI").as_deref() != Ok("true"));
        return;
    }
    let dir = std::env::temp_dir().join(format!("nusage-task-surface-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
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
            .current_dir(&dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", &dir)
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
        }
    }
    assert!(!dir.join("marker").exists());
    std::fs::remove_dir_all(dir).unwrap();
}
