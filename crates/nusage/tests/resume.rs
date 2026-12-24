//! Partial inputs are portable. Execution always names a target and checks it again.
use serde_json::{Value, json};
use std::process::Command;

fn run(words: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("NUS_REPORT_THEME", "secret-env")
        .args(words)
        .output()
        .unwrap()
}

fn read(words: &[&str]) -> Value {
    let output = run(words);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn branch_resume_plan_and_submit_only_after_rechecking() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let script = dir.join("report.nu");
    let source = script.to_str().unwrap();
    let saved = dir.join("draft.json");
    let file = saved.to_str().unwrap();
    let body = format!(
        r#"#!/usr/bin/env nus
#USAGE arg "<name>"
#USAGE flag (int)"--times <n>" default="1"
#USAGE flag "--theme <theme>" env="NUS_REPORT_THEME"
$usage.args.name | save --raw --append '{}'
"#,
        dir.join("effect").display()
    );
    std::fs::write(&script, &body).unwrap();
    let incomplete = read(&["explain", source, "--", "--times", "oops"]);
    assert_eq!(incomplete["valid"], false, "{incomplete}");
    let mut draft = incomplete["draft"].clone();
    assert_eq!(draft["version"], 1);
    assert!(!draft.to_string().contains("secret-env"));
    let root = draft["id"].clone();
    assert!(root.is_string());
    draft["fields"][0]["value"] = json!("2");
    draft["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":["args","name"],"value":"Jane"}));
    let branch = read(&["explain", "--draft-json", &draft.to_string(), source]);
    assert_eq!(branch["valid"], true, "{branch}");
    assert_eq!(branch["draft"]["parent"], root);
    assert_ne!(branch["draft"]["id"], root);
    assert_eq!(branch["usage"]["flags"]["theme"], "secret-env");
    assert!(!branch["draft"].to_string().contains("secret-env"));
    std::fs::write(file, branch["draft"].to_string()).unwrap();
    let opened = read(&["explain", "--draft", file, source]);
    assert_eq!(opened["draft"], branch["draft"]);
    let planned = read(&["plan", "--draft", file, source]);
    assert_eq!(planned["call"]["bound_arguments"], opened["usage"]);
    assert!(!dir.join("effect").exists());
    let mut bad = branch["draft"].clone();
    bad["fields"][0]["value"] = json!("oops");
    std::fs::write(file, bad.to_string()).unwrap();
    for op in ["plan", "observe"] {
        assert!(!run(&[op, "--draft", file, source]).status.success());
    }
    assert!(!dir.join("effect").exists());
    std::fs::write(file, branch["draft"].to_string()).unwrap();
    if Command::new("nu").arg("--version").output().is_ok() {
        let live = run(&["observe", "--draft", file, source]);
        assert!(live.status.success(), "{live:?}");
        assert_eq!(std::fs::read_to_string(dir.join("effect")).unwrap(), "Jane");
    } else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
    }
    std::fs::write(&script, body.replace("default=\"1\"", "default=\"3\"")).unwrap();
    let stale = read(&["explain", "--draft", file, source]);
    assert_eq!(stale["diagnostics"][0]["code"], "stale_contract");
    assert!(!run(&["observe", "--draft", file, source]).status.success());
}

#[test]
fn snapshots_and_direct_files_resume_at_the_same_command() {
    let spec: usage::Spec = r#"arg "<pet-id>""#.parse().unwrap();
    let ctx =
        json!({"task":{"name":"demo:list","aliases":["items"],"usage_spec":spec},"usage_env":{}})
            .to_string();
    for (target, words) in [
        ("items", vec!["17"]),
        ("fixtures/subcommands/mycli/db/seed.nu", vec!["file"]),
        (
            "fixtures/subcommands/mycli/mod.nu",
            vec!["db", "migrate", "outside"],
        ),
    ] {
        let options = if target == "items" {
            vec!["--context-json", ctx.as_str()]
        } else {
            vec![]
        };
        let raw = read(&[&["explain"][..], &options, &[target, "--"], &words].concat());
        let serialized = raw["draft"].to_string();
        for op in ["explain", "plan"] {
            let report =
                read(&[&[op][..], &options, &["--draft-json", &serialized, target]].concat());
            if op == "explain" {
                assert_eq!(report["usage"], raw["usage"]);
                assert_eq!(report["draft"], raw["draft"]);
            } else {
                assert_eq!(report["call"]["bound_arguments"], raw["usage"]);
            }
        }
    }
}

#[test]
fn rejected_edits_remain_editable_and_repeated_flags_keep_both_values() {
    let target = "fixtures/variadic-choices/script.nu";
    let initial = read(&[
        "explain", target, "--", "a", "--format", "tar", "--format", "zip",
    ]);
    let preview = |draft: &Value| read(&["explain", "--draft-json", &draft.to_string(), target]);
    let replayed = preview(&initial["draft"]);
    for report in [&initial, &replayed] {
        assert_eq!(report["valid"], true, "{report}");
        assert_eq!(report["usage"]["flags"]["format"], "zip");
        let formats: Vec<_> = report["occurrences"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["path"] == json!(["flags", "format"]))
            .map(|f| &f["value"])
            .collect();
        assert_eq!(formats, ["tar", "zip"]);
        assert_eq!(report["draft"]["fields"], initial["draft"]["fields"]);
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "repeated_scalar"
                    && d["occurrence"] == 1
                    && d["severity"] == "warning")
        );
    }
    let mut bad = replayed["draft"].clone();
    bad["fields"][2]["value"] = json!("bad");
    let refused = preview(&bad);
    assert_eq!(refused["valid"], false);
    assert!(refused["usage"].is_null());
    assert_eq!(
        refused["diagnostics"][0]["path"],
        json!(["flags", "format"])
    );
    assert_eq!(refused["diagnostics"][0]["value"], "bad");
    assert_eq!(refused["diagnostics"][0]["occurrence"], 1);
    let mut fix = refused["draft"].clone();
    assert_eq!(fix["command"], json!([]));
    assert_eq!(fix["contract"], initial["draft"]["contract"]);
    assert_eq!(fix["parent"], bad["id"]);
    fix["fields"][2]["value"] = json!("zip");
    let corrected = preview(&fix);
    assert_eq!(corrected["usage"], initial["usage"]);
    assert_eq!(corrected["draft"]["parent"], fix["id"]);
}

#[test]
fn hidden_flags_round_trip_and_shadowed_flags_keep_their_declaring_scope() {
    let spec: usage::Spec = r#"
        flag "--hidden <id>" hide=#true
        flag "--item <item>"
        cmd "list" {
            flag "--item <item>"
        }
    "#
    .parse()
    .unwrap();
    let ctx = json!({"task":{"name":"catalog","usage_spec":spec},"usage_env":{}}).to_string();
    let inspect =
        |words: &[&str]| read(&[&["explain", "--context-json", &ctx][..], words].concat());
    let hidden = inspect(&["catalog", "--", "--hidden", "a"]);
    assert_eq!(hidden["valid"], true);
    let replayed = inspect(&["--draft-json", &hidden["draft"].to_string(), "catalog"]);
    assert_eq!(replayed["usage"], hidden["usage"], "{replayed}");
    let raw = inspect(&[
        "catalog", "--", "--item", "parent", "list", "--item", "child",
    ]);
    assert_eq!(raw["occurrences"][0]["owner"], json!([]));
    assert!(raw["occurrences"][1]["owner"].is_null());
    assert_eq!(raw["editable"], false);
    assert!(raw["draft"].is_null());
}

#[test]
fn single_task_previews_plans_and_observation_reject_mise_task_lists() {
    let spec: usage::Spec = r#"arg "<words>...""#.parse().unwrap();
    let ctx = json!({"task":{"name":"catalog","usage_spec":spec},"usage_env":{}}).to_string();
    let args = ["catalog", "--", "a", ":::", "b"];
    let report = read(&[&["explain", "--context-json", &ctx][..], &args].concat());
    assert_eq!(report["valid"], false);
    assert_eq!(report["diagnostics"][0]["code"], "multiple_tasks");
    assert_eq!(report["diagnostics"][0]["tokens"], json!([2]));
    let edited = read(&[
        "explain",
        "--context-json",
        &ctx,
        "--draft-json",
        &report["draft"].to_string(),
        "catalog",
    ]);
    assert_eq!(edited["valid"], false);
    let plan_output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .args(["plan", "--context-json", &ctx])
        .args(args)
        .output()
        .unwrap();
    assert!(!plan_output.status.success());
    assert!(plan_output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&plan_output.stderr).contains("starts another task"),
        "{plan_output:?}"
    );
    let obs_output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .args(["observe", "--mise"])
        .args(args)
        .output()
        .unwrap();
    assert!(!obs_output.status.success());
    let event: Value = serde_json::from_slice(&obs_output.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["failure"]["kind"], "validation");
    assert!(
        event["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("starts another task"),
        "{event}"
    );
}

#[test]
fn offline_subcommands_cannot_be_shadowed_by_local_scripts() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    std::fs::write(dir.join("test.nu"), "#!/usr/bin/env nus\n$usage\n").unwrap();
    for name in ["model", "explain", "plan", "parse"] {
        std::fs::write(
            dir.join(name),
            "#!/usr/bin/env nus\n#USAGE arg \"<s>\"\n'x' | save mark\n",
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .args([name, "test.nu"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!output.stdout.is_empty());
        assert!(!dir.join("mark").exists());
    }
    let explicit = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(["./parse", "test.nu"])
        .output()
        .unwrap();
    assert!(explicit.status.success(), "{explicit:?}");
    assert!(dir.join("mark").exists());
}

#[test]
fn cli_names_and_aliases_take_precedence_over_files() {
    let workspace = tempfile::tempdir().unwrap();
    let names = nusage::cli::Nusage::command()
        .subcommands
        .iter()
        .flat_map(|cmd| std::iter::once(cmd.name).chain(cmd.aliases.iter().copied()))
        .chain(["help", "--help", "--version"]);
    for name in names {
        std::fs::write(
            workspace.path().join(name),
            "#!/usr/bin/env nus\n#USAGE about \"shadow script\"\n",
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(workspace.path())
            .args([name, "--help"])
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("shadow script"),
            "{name}: {out:?}"
        );
    }
}
