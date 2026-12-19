//! A successful explanation can describe a rejected invocation.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(path)
}

fn explain(script: &Path, args: &[&str], format: Option<&str>) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command
        .current_dir(script.parent().unwrap())
        .arg("explain")
        .arg(script)
        .arg("--")
        .args(args)
        .env_remove("NUSAGE_EXPLAIN_TEST");
    if let Some(format) = format {
        command.env("NUSAGE_EXPLAIN_TEST", format);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn supplied_default_and_omission_bind_identically_but_have_different_origins() {
    let script = fixture("variadic-choices/script.nu");
    let omitted = explain(&script, &["a"], None);
    let explicit = explain(&script, &["a", "--format", "tar"], None);
    assert_eq!(omitted["valid"], true);
    assert_eq!(explicit["usage"], omitted["usage"]);
    assert_eq!(omitted["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(
        explicit["occurrences"][1],
        json!({
            "path":["flags","format"],"value":"tar","occurrence":0,"tokens":[3]
        })
    );
    assert_eq!(explicit["usage"]["flags"]["format"], "tar");
    assert_eq!(
        omitted["origins"]["flags"]["format"],
        json!([{"kind": "default"}])
    );
    assert_eq!(
        explicit["origins"]["flags"]["format"],
        json!([{"kind":"argv","tokens":[3]}])
    );
}

#[test]
fn repeated_values_bundled_flags_and_separators_retain_the_original_words() {
    let script = fixture("variadic-choices/script.nu");
    let args = [
        "a",
        "--tag",
        "one",
        "--tag",
        "two three",
        "-vv",
        "--",
        "--format",
    ];
    let report = explain(&script, &args, None);
    assert_eq!(report["prefix_len"], 1);
    assert_eq!(report["argv"].as_array().unwrap()[1..], args);
    assert_eq!(report["usage"]["args"]["file"], json!(["a", "--format"]));
    assert_eq!(report["usage"]["flags"]["tag"], json!(["one", "two three"]));
    assert_eq!(report["usage"]["flags"]["verbose"], 2);
    assert_eq!(
        report["origins"]["flags"]["tag"][0]["tokens"],
        json!([3, 5])
    );
    assert_eq!(report["tokens"][6]["roles"].as_array().unwrap().len(), 2);
    assert_eq!(
        report["occurrences"][4],
        json!({
            "path":["flags","verbose"],"value":"1","occurrence":1,"tokens":[6]
        })
    );
    assert_eq!(report["tokens"][7]["roles"][0]["kind"], "separator");
}

#[test]
fn direct_file_reports_what_part_of_argv_was_injected() {
    let path = "subcommands/mycli";
    let root = explain(&fixture(path).join("mod.nu"), &["db", "seed", ""], None);
    let direct = explain(&fixture(path).join("db/seed.nu"), &[""], None);
    assert_eq!(direct["command"], json!(["db", "seed"]));
    assert_eq!(direct["prefix_len"], 3);
    assert_eq!(root["prefix_len"], 1);
    assert_eq!(root["argv"], direct["argv"]);
    assert_eq!(root["usage"], direct["usage"]);
    assert_eq!(direct["usage"]["args"]["fixture"], "");
}

#[test]
fn refused_partial_and_ill_typed_calls_do_not_publish_a_binding() {
    let script = fixture("variadic-choices/script.nu");
    for args in [&["a", "--format", "bad"][..], &["a", "--format"]] {
        let report = explain(&script, args, None);
        assert_eq!(report["valid"], false);
        assert!(report["refused"].is_string());
        let issue = &report["diagnostics"][0];
        assert_eq!(issue["path"], json!(["flags", "format"]));
        if args.len() == 3 {
            assert_eq!(issue["value"], "bad");
            assert_eq!(issue["tokens"], json!([3]));
        }
        assert_eq!(report["fallbacks_applied"], false);
        assert!(report["usage"].is_null());
        assert_eq!(report["origins"]["args"]["file"][0]["tokens"], json!([1]));
    }
    let typed = explain(
        &fixture("minimal/script.nu"),
        &["a", "--times", "true"],
        None,
    );
    assert_eq!(typed["valid"], false);
    assert!(typed["errors"][0].as_str().unwrap().contains("int"));
    assert!(typed["usage"].is_null());
}

#[test]
fn diagnose_missing_and_invalid_fields_without_losing_duplicate_rows() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let script = dir.join("mix.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag "--pet-id <id>" required=#true
#USAGE clause "loras" {
#USAGE   arg "<lora>"
#USAGE   flag (float)"--strength <strength>"
#USAGE }
'ran' | save mark.txt
"#,
    )
    .unwrap();
    let report = explain(
        &script,
        &["--strength", "0.6", "a", "--strength", "oops", "a"],
        None,
    );
    assert_eq!(report["valid"], false);
    assert!(report["usage"].is_null());
    let issues = report["diagnostics"].as_array().unwrap();
    let missing = issues.iter().find(|i| i["code"] == "missing_flag").unwrap();
    assert_eq!(missing["path"], json!(["flags", "pet_id"]));
    assert_eq!(missing["tokens"], json!([]));
    let bad = issues.iter().find(|i| i["code"] == "invalid_type").unwrap();
    assert_eq!(
        bad["path"],
        json!(["clauses", "loras", 1, "flags", "strength"])
    );
    assert_eq!(bad["value"], "oops");
    assert_eq!(bad["expected"], "float");
    assert_eq!(bad["tokens"], json!([5]));
    assert_eq!(report["occurrences"][3]["value"], "a");
    assert!(!dir.join("mark.txt").exists());
}

#[test]
fn scalar_override_requires_the_same_declaring_command() {
    let report = |owner: &[&str]| {
        let draft = json!({"command":[], "fields":[
            {"path":["args","name"], "value":"Ada"},
            {"path":["flags","times"], "value":"bad"},
            {"path":["flags","times"], "value":"2", "owner":owner}
        ]});
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["explain", "--draft-json", &draft.to_string()])
            .arg(fixture("minimal/script.nu"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let overridden = report(&[]);
    assert_eq!(overridden["valid"], true);
    assert_eq!(overridden["usage"]["flags"]["times"], 2);
    let different = report(&["another"]);
    let issues = different["diagnostics"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|d| d["code"] == "unknown_field" && d["owner"] == json!(["another"]))
    );
    assert!(
        issues
            .iter()
            .any(|d| d["code"] == "invalid_type" && d["value"] == "bad" && d["owner"].is_null())
    );
}

#[test]
fn dependencies_include_hidden_and_ancestor_fields_and_positional_conditions() {
    let temp = tempfile::tempdir().unwrap();
    let spec = temp.path().join("tool.usage.kdl");
    std::fs::write(
        &spec,
        r#"name "tool"
bin "tool"
flag "--project-id <project>" deprecated_env="NUSAGE_OLD_PROJECT"
cmd "show" {
    flag "--secret <secret>" hide=#true env="NUSAGE_SECRET" deprecated_env="NUSAGE_OLD_SECRET"
    flag "--all"
    flag "--active"
    arg "[name]" deprecated_env="NUSAGE_OLD_NAME" {
        required_unless "--all"
        required_unless_all "--active" "--secret"
    }
}
"#,
    )
    .unwrap();
    let report = explain(&spec, &["show", "--all"], None);
    let edges = report["dependencies"].as_array().unwrap();
    assert!(
        edges.contains(&json!({"kind":"env", "path":["flags","project_id"],
        "owner":[], "source":"NUSAGE_OLD_PROJECT"})),
        "{edges:?}"
    );
    for source in ["NUSAGE_SECRET", "NUSAGE_OLD_SECRET"] {
        assert!(
            edges.contains(&json!({"kind":"env","path":["flags","secret"],"source":source})),
            "{edges:?}"
        );
    }
    for (kind, source) in [
        ("env", "NUSAGE_OLD_NAME"),
        ("required_unless", "--all"),
        ("required_unless_all", "--active"),
        ("required_unless_all", "--secret"),
    ] {
        assert!(
            edges.contains(&json!({"kind":kind,"path":["args","name"],"source":source})),
            "{edges:?}"
        );
    }
}

#[test]
fn groups_count_environment_and_explicit_values_but_not_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let script = dir.join("pack.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag "--format <format>" default="tar" env="NUSAGE_EXPLAIN_TEST"
#USAGE flag "--zip"
#USAGE group "source" "--format" "--zip" required=#true
#USAGE flag "--nice <when>" default_missing="always"
'ran' | save mark.txt
"#,
    )
    .unwrap();
    let default = explain(&script, &["--zip", "--nice"], None);
    assert_eq!(default["valid"], true);
    assert_eq!(
        default["origins"]["flags"]["nice"],
        json!([{"kind":"default_missing"}])
    );
    let env = explain(&script, &[], Some("tar"));
    assert_eq!(
        env["origins"]["flags"]["format"],
        json!([{"kind":"env","name":"NUSAGE_EXPLAIN_TEST"}])
    );
    for report in [
        explain(&script, &["--zip", "--format", "tar"], None),
        explain(&script, &["--zip"], Some("tar")),
    ] {
        assert_eq!(report["valid"], false);
        assert!(report["refused"].is_null());
        assert!(report["errors"][0].as_str().unwrap().contains("source"));
        assert_eq!(report["diagnostics"][0]["path"], json!(["flags", "zip"]));
        assert_eq!(report["diagnostics"][0]["tokens"], json!([1]));
        assert!(report["usage"].is_null());
    }
    assert!(!dir.join("mark.txt").exists());
}

#[test]
fn live_choices_stay_pending_and_mounts_need_facts() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let script = dir.join("tool.nu");
    std::fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\" { choices run=\"touch called\" }\n$usage\n",
    )
    .unwrap();
    let report = explain(&script, &["draft"], None);
    assert!(report["valid"].is_null() && report["usage"].is_null());
    assert!(
        report["dependencies"].as_array().unwrap().contains(
            &json!({"kind":"choices_run","path":["args","name"],"source":"touch called"})
        )
    );
    assert!(
        report["pending"][0]
            .as_str()
            .unwrap()
            .contains("dynamic choices")
    );
    std::fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE mount run=\"touch called\"\n$usage\n",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .arg("explain")
            .args(extra)
            .args(["tool.nu", "--", "list"])
            .output()
            .unwrap()
    };
    let missing = run(&[]);
    assert!(missing.status.success(), "{missing:?}");
    let pending: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert!(pending["valid"].is_null() && pending["usage"].is_null());
    assert_eq!(pending["diagnostics"][0]["code"], "mount");
    assert_eq!(pending["fallbacks_applied"], false);
    assert!(pending["draft"].is_null());
    let supplied = run(&[
        "--context-json",
        r#"{"mount_outputs":{"touch called":"cmd list"}}"#,
    ]);
    assert!(supplied.status.success(), "{supplied:?}");
    let report: Value = serde_json::from_slice(&supplied.stdout).unwrap();
    assert_eq!(report["usage"]["cmd"], json!(["list"]));
    assert!(!dir.join("called").exists());
}

// Attached text on an ordinary switch is ignored by Usage. Only bool_value
// gives the text a meaning, independently of the flag's negative spelling.
#[test]
fn switch_presence_and_counts_follow_usage_and_are_visible_to_clients() {
    let source = r#"flag "--force"
flag "--color" default=#true negate="--no-color"
flag "--cache" bool_value=#true negate="--no-cache"
flag "-v --verbose" count=#true
"#;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let script = dir.join("switches.nu");
    let header = source
        .lines()
        .map(|line| format!("#USAGE {line}\n"))
        .collect::<String>();
    std::fs::write(&script, format!("#!/usr/bin/env nus\n{header}$usage\n")).unwrap();
    let spec: usage::Spec = source.parse().unwrap();
    for (word, key, expected) in [
        ("--force=false", "force", json!(true)),
        ("--color=false", "color", json!(true)),
        ("--no-color", "color", json!(false)),
        ("--cache=false", "cache", json!(false)),
        ("--no-cache=false", "cache", json!(true)),
        ("--verbose=3", "verbose", json!(1)),
        ("-vvv", "verbose", json!(3)),
    ] {
        let parsed = usage::parse::Parser::new(&spec)
            .parse(&["switches".into(), word.into()])
            .unwrap();
        let value = parsed.flags.iter().find(|(f, _)| f.name == key).unwrap().1;
        use usage::parse::ParseValue;
        let native = match value {
            ParseValue::Bool(on) => json!(on),
            ParseValue::MultiBool(bits) => json!(bits.len()),
            _ => panic!("unexpected switch value {value:?}"),
        };
        let report = explain(&script, &[word], None);
        assert_eq!(native, expected, "{word}");
        assert_eq!(report["usage"]["flags"][key], native, "{word}");
        if matches!(word, "--force=false" | "--color=false" | "--verbose=3") {
            assert_eq!(report["editable"], false, "{report}");
            assert!(report["draft"].is_null());
            assert_eq!(report["argv"][1], word);
        }
    }
    assert_eq!(
        explain(&script, &[], None)["usage"]["flags"]["force"],
        false
    );
    assert_eq!(explain(&script, &["--cache=no"], None)["valid"], false);
    let model = nusage::model(&script, &[], None).unwrap();
    let data = nuon::from_nuon(&model, None).unwrap();
    let model = nusage_plugin::value::to_json(&data).unwrap();
    let flags = model["commands"][0]["flags"].as_array().unwrap();
    let flag = |name: &str| flags.iter().find(|f| f["key"] == name).unwrap();
    assert_eq!(flag("force")["kind"], "switch");
    assert_ne!(flag("force")["usage"]["bool_value"], true);
    assert_eq!(flag("color")["usage"]["negate"], "--no-color");
    assert_eq!(flag("cache")["usage"]["bool_value"], true);
    assert_eq!(flag("verbose")["kind"], "count");
}

#[test]
fn validate_expressions_report_located_invalid_value_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("slug.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE arg "<slug>" validate="value matches '^[a-z0-9][a-z0-9-]*$'" validate_error="must be a kebab-case semantic identifier"
#USAGE flag "--port" default="8080" { arg (int)"<port>" validate="int(value) >= 1 && int(value) <= 65535" }
$usage
"#,
    )
    .unwrap();

    let ok = explain(&script, &["valid-slug-1", "--port", "9229"], None);
    assert_eq!(ok["valid"], true, "{ok}");
    assert_eq!(ok["usage"]["args"]["slug"], "valid-slug-1");
    assert_eq!(ok["usage"]["flags"]["port"], 9229);

    let bad_arg = explain(&script, &["Bad_Slug"], None);
    assert_eq!(bad_arg["valid"], false, "{bad_arg}");
    let diag = &bad_arg["diagnostics"][0];
    assert_eq!(diag["code"], "invalid_value", "{bad_arg}");
    assert_eq!(diag["path"], json!(["args", "slug"]), "{bad_arg}");
    assert_eq!(diag["tokens"], json!([1]), "{bad_arg}");
    assert_eq!(diag["value"], "Bad_Slug", "{bad_arg}");
    assert!(
        diag["message"]
            .as_str()
            .unwrap()
            .contains("must be a kebab-case semantic identifier"),
        "{bad_arg}"
    );

    let bad_flag = explain(&script, &["valid-slug-1", "--port", "0"], None);
    assert_eq!(bad_flag["valid"], false, "{bad_flag}");
    let diag = &bad_flag["diagnostics"][0];
    assert_eq!(diag["code"], "invalid_value", "{bad_flag}");
    assert_eq!(diag["path"], json!(["flags", "port"]), "{bad_flag}");
    assert_eq!(diag["tokens"], json!([3]), "{bad_flag}");
    assert_eq!(diag["value"], "0", "{bad_flag}");
    assert!(
        diag["message"]
            .as_str()
            .unwrap()
            .contains("does not satisfy the validation expression"),
        "{bad_flag}"
    );
}
