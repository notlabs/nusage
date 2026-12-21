//! A wrapper preview may parse and convert arguments, but may not run the target.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name)
}

fn preview(dir: &Path, spec: &str, options: &[&str], words: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .arg("explain")
        .args(options)
        .arg(spec)
        .arg("--")
        .args(words)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mode"], "wrapper");
    assert_eq!(report["prefix_len"], 1);
    if !options.contains(&"--draft-json") {
        assert_eq!(report["original_argv"].as_array().unwrap()[1..], *words);
    }
    assert!(report["usage"].is_null());
    report
}

#[test]
fn http_parameters_use_kdl_types_and_canonical_keys() {
    let call = |words: &[&str]| {
        preview(
            &fixture("http-petstore"),
            "petstore.usage.kdl",
            &["--http", "petstore.http.kdl"],
            words,
        )
    };
    for (cmd, input, path) in [
        ("list-pets", "--limit=4.8", json!(["flags", "limit"])),
        ("show-pet-by-id", "4.8", json!(["args", "pet_id"])),
    ] {
        let report = call(&[cmd, input]);
        assert_eq!(report["valid"], false, "{report}");
        let issue = &report["diagnostics"][0];
        assert_eq!(issue["code"], "invalid_type");
        assert_eq!(issue["path"], path);
        assert_eq!(issue["tokens"], json!([2]));
        assert_eq!(issue["value"], "4.8");
    }
    let good = call(&["list-pets", "--limit=4"]);
    assert_eq!(good["valid"], true, "{good}");
    assert_eq!(good["injected"], json!([]));
}

#[test]
fn overlay_selector_is_injected_once_before_a_literal_tail() {
    let call = |words: &[&str]| {
        preview(
            &fixture("binary-overlay"),
            "tool.usage.kdl",
            &["--overlay", "tool.overlay.kdl"],
            words,
        )
    };
    let report = call(&["ls", "--", "--json"]);
    assert_eq!(report["valid"], true, "{report}");
    assert_eq!(
        report["argv"],
        json!(["tool", "ls", "--json", "--", "--json"])
    );
    assert_eq!(report["injected"], json!([2]));
    assert_eq!(report["tokens"][3]["roles"][0]["kind"], "separator");
    assert_eq!(report["occurrences"].as_array().unwrap().len(), 1);
    assert_eq!(report["occurrences"][0]["tokens"], json!([4]));
    assert_eq!(report["occurrences"][0]["path"], json!(["args", "name"]));
    for spelling in ["--json", "-J"] {
        let supplied = call(&["ls", spelling, "a"]);
        assert_eq!(supplied["valid"], true, "{supplied}");
        assert_eq!(supplied["injected"], json!([]));
        assert_eq!(supplied["argv"], supplied["original_argv"]);
        let reopened = preview(
            &fixture("binary-overlay"),
            "tool.usage.kdl",
            &[
                "--overlay",
                "tool.overlay.kdl",
                "--draft-json",
                &supplied["draft"].to_string(),
            ],
            &[],
        );
        assert_eq!(reopened["valid"], true, "{reopened}");
        assert_eq!(reopened["draft"]["fields"], supplied["draft"]["fields"]);
        assert_eq!(reopened["injected"], json!([]));
        assert_eq!(reopened["result"]["selected"], "json");
    }
}

#[test]
fn wrapper_selectors_respect_builtins_conflicts_and_environment_origins() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    std::fs::write(
        dir.join("tool.usage.kdl"),
        r#"
name "tool"
bin "tool"
version "1.2.3"
cmd "ls" {
    flag "--raw" conflicts="--json"
    flag "--json"
    output "text" default=#true
    output ("record<id: int>")"json" framing="json" select="--json"
}
cmd "view" {
    flag "--format <format>" env="WRAP_FMT" default="text" require_equals=#true
    output "text" default=#true
    output ("record<id: int>")"json" framing="json"
    select "--format"
}
"#,
    )
    .unwrap();
    let call = |env: Value, words: &[&str]| {
        preview(
            dir,
            "tool.usage.kdl",
            &["--context-json", &json!({"usage_env":env}).to_string()],
            words,
        )
    };
    let available = call(json!({}), &["ls"]);
    assert_eq!(
        available["argv"],
        json!(["tool", "ls", "--json"]),
        "{available}"
    );
    for words in [&["ls", "--raw"][..], &["ls", "--help"], &["--version"]] {
        let report = call(json!({}), words);
        assert_eq!(report["valid"], true, "{report}");
        assert_eq!(report["injected"], json!([]));
        assert_eq!(report["argv"], report["original_argv"]);
    }
    let default = call(json!({}), &["view"]);
    assert_eq!(
        default["argv"],
        json!(["tool", "view", "--format=json"]),
        "{default}"
    );
    for chosen in ["text", "json"] {
        let report = call(json!({"WRAP_FMT":chosen}), &["view"]);
        assert_eq!(report["result"]["selected"], chosen, "{report}");
        assert_eq!(report["injected"], json!([]));
    }
}

#[test]
fn overlay_words_follow_the_path_even_with_prefix_flags() {
    let call = |words: &[&str]| {
        preview(
            &fixture("binary-args"),
            "vcs.usage.kdl",
            &["--overlay", "vcs.overlay.kdl"],
            words,
        )
    };
    let report = call(&["-R", "log", "log", "--limit", "3"]);
    assert_eq!(report["valid"], true, "{report}");
    assert_eq!(report["injected"], json!([4, 5, 6]));
    assert_eq!(report["argv"][4], "--no-graph");
    assert_eq!(report["argv"][5], "--template");
    assert_eq!(report["argv"][7], "--limit");
    assert_eq!(report["occurrences"].as_array().unwrap().len(), 2);

    let template = report["argv"][6].as_str().unwrap();
    let supplied = call(&["log", "-G", &format!("--template={template}")]);
    assert_eq!(supplied["injected"], json!([]));
    assert_eq!(supplied["result"]["selected"], "json");
    let other = call(&["log", "-T", "other"]);
    assert_eq!(other["injected"], json!([]));
    assert_eq!(other["result"]["selected"], "text");
}

#[test]
fn omitted_optional_clause_tail_preserves_the_next_row() {
    let report = preview(
        &fixture("binary-demo"),
        "demo.usage.kdl",
        &[],
        &["label", "a", ":::", "--no-color", "a", "note"],
    );
    assert_eq!(report["valid"], true, "{report}");
    let fields = &report["occurrences"];
    assert_eq!(
        fields[0]["path"],
        json!(["clauses", "groups", 0, "args", "item"])
    );
    assert_eq!(
        fields[1]["path"],
        json!(["clauses", "groups", 1, "flags", "color"])
    );
    assert_eq!(fields[1]["value"], "false");
    assert_eq!(
        fields[2]["path"],
        json!(["clauses", "groups", 1, "args", "item"])
    );
    assert_eq!(
        fields[3]["path"],
        json!(["clauses", "groups", 1, "args", "note"])
    );
}

#[test]
fn protocol_sidecar_is_resolved_without_launching_its_command() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    std::fs::write(
        dir.join("service.usage.kdl"),
        r#"name "service"
bin "service"
cmd "read" { arg (int)"<id>" }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("service.rpc.kdl"),
        r#"transport "stdio"
command "touch"
arg "invoked"
cmd "read" method="read" { param "id" arg="id" }
"#,
    )
    .unwrap();
    let call = |id| {
        preview(
            dir,
            "service.usage.kdl",
            &["--protocol", "service.rpc.kdl"],
            &["read", id],
        )
    };
    assert_eq!(call("42")["valid"], true);
    assert_eq!(call("oops")["valid"], false);
    assert!(!dir.join("invoked").exists());
}

#[test]
fn offline_previews_keep_unresolved_mounts_and_choices_pending() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let spec = "tool.usage.kdl";
    std::fs::write(
        dir.join(spec),
        r#"name "tool"
bin "tool"
cmd "dynamic" { mount run="touch mounted" }
cmd "check" { arg "<item>" { choices run="touch looked-up" } }
cmd "render" {
    flag "--template <format>" { choices run="touch selected" }
    output "text" default=#true
    output "json" framing="json" { nusage-args "--template" "json" }
}
"#,
    )
    .unwrap();
    for words in [
        ["dynamic", "leaf"],
        ["check", "a"],
        ["render", "--template=json"],
    ] {
        let report = preview(dir, spec, &[], &words);
        assert!(report["valid"].is_null(), "{report}");
        assert!(!report["pending"].as_array().unwrap().is_empty());
        assert!(report["errors"].as_array().unwrap().is_empty());
    }
    let supplied = preview(
        dir,
        spec,
        &[
            "--context-json",
            r#"{"mount_outputs":{"touch mounted":"cmd leaf"}}"#,
        ],
        &["dynamic", "leaf"],
    );
    assert_eq!(supplied["valid"], true, "{supplied}");
    assert_eq!(supplied["command"], json!(["dynamic", "leaf"]));
    let model = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args([
            "model",
            "--context-json",
            r#"{"mount_outputs":{"touch mounted":"cmd leaf"}}"#,
            spec,
        ])
        .output()
        .unwrap();
    assert!(model.status.success(), "{model:?}");
    let model = nuon::from_nuon(&String::from_utf8(model.stdout).unwrap(), None).unwrap();
    let model = nusage_plugin::value::to_json(&model).unwrap();
    assert!(
        model["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cmd| cmd["path"] == supplied["command"])
    );
    assert!(!dir.join("mounted").exists());
    assert!(!dir.join("looked-up").exists());
    assert!(!dir.join("selected").exists());
}

#[test]
fn wrapper_preview_validates_hidden_and_ancestor_typed_flags() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let spec = "wraptool.usage.kdl";
    std::fs::write(
        dir.join(spec),
        r#"name "wraptool"
bin "wraptool"
flag (int)"--port <p>"
flag (int)"--hidden-root <h>" hide=#true
flag (int)"--global-hidden <g>" global=#true hide=#true
cmd "ls" {
    flag (int)"--secret <n>" hide=#true
    arg (int)"[limit]"
}
"#,
    )
    .unwrap();

    for (words, expected_path, expected_owner) in [
        (
            &["ls", "--secret", "nope"][..],
            json!(["flags", "secret"]),
            Value::Null,
        ),
        (
            &["--port", "nope", "ls"][..],
            json!(["flags", "port"]),
            json!([]),
        ),
        (
            &["--hidden-root", "nope", "ls"][..],
            json!(["flags", "hidden_root"]),
            json!([]),
        ),
        (
            &["ls", "--global-hidden", "nope"][..],
            json!(["flags", "global_hidden"]),
            Value::Null,
        ),
        (&["ls", "nope"][..], json!(["args", "limit"]), Value::Null),
    ] {
        let report = preview(dir, spec, &[], words);
        assert_eq!(report["valid"], false, "{words:?}: {report}");
        let issue = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "invalid_type")
            .unwrap_or_else(|| panic!("{words:?}: missing invalid_type in {report}"));
        assert_eq!(issue["path"], expected_path, "{words:?}: {issue}");
        assert_eq!(issue["owner"], expected_owner, "{words:?}: {issue}");
        assert_eq!(issue["expected"], "int", "{words:?}: {issue}");
        assert_eq!(issue["value"], "nope", "{words:?}: {issue}");
    }

    let ok = preview(
        dir,
        spec,
        &[],
        &[
            "--port",
            "80",
            "--hidden-root",
            "1",
            "ls",
            "--secret",
            "2",
            "--global-hidden",
            "3",
            "4",
        ],
    );
    assert_eq!(ok["valid"], true, "{ok}");
}

#[test]
fn wrapper_preview_validates_hidden_and_nested_hidden_binary_subcommands() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let spec = "hidden.usage.kdl";
    std::fs::write(
        dir.join(spec),
        r#"name "echo"
bin "echo"
cmd "ls" hide=#true {
    flag (int)"--secret <n>" hide=#true
    arg (int)"[limit]"
}
cmd "internal" hide=#true {
    flag (int)"--parent-n <n>" global=#true
    cmd "deep" {
        flag (int)"--depth <d>" hide=#true env="HIDDEN_DEEP_DEPTH"
        arg (int)"[count]"
    }
}
"#,
    )
    .unwrap();

    let both_bad = preview(dir, spec, &[], &["ls", "--secret", "nope", "nope"]);
    assert_eq!(both_bad["valid"], false, "{both_bad}");
    let invalid: Vec<&Value> = both_bad["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "invalid_type")
        .collect();
    assert_eq!(invalid.len(), 2, "{both_bad}");
    assert!(
        invalid
            .iter()
            .any(|d| d["path"] == json!(["flags", "secret"]) && d["expected"] == "int"),
        "{both_bad}"
    );
    assert!(
        invalid
            .iter()
            .any(|d| d["path"] == json!(["args", "limit"]) && d["expected"] == "int"),
        "{both_bad}"
    );

    let nested_bad = preview(
        dir,
        spec,
        &[
            "--context-json",
            &json!({"usage_env": {"HIDDEN_DEEP_DEPTH": "nope"}}).to_string(),
        ],
        &["internal", "deep", "--parent-n", "nope", "nope"],
    );
    assert_eq!(nested_bad["valid"], false, "{nested_bad}");
    let nested_invalid: Vec<&Value> = nested_bad["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "invalid_type")
        .collect();
    assert_eq!(nested_invalid.len(), 3, "{nested_bad}");

    let ok = preview(dir, spec, &[], &["ls", "--secret", "3", "5"]);
    assert_eq!(ok["valid"], true, "{ok}");
}

#[test]
fn wrapper_preview_resolves_reused_short_flags_by_exact_declaration() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let spec = "reused.usage.kdl";
    std::fs::write(
        dir.join(spec),
        r#"name "echo"
bin "echo"
flag (int)"-p --port <n>" hide=#true global=#true env="REVIEW_PORT"
cmd "ls" {
    flag (string)"-p --path <path>"
}
"#,
    )
    .unwrap();

    for (label, options, words) in [
        ("ls_port_nope", vec![], &["ls", "--port", "nope"][..]),
        ("root_port_nope_ls", vec![], &["--port", "nope", "ls"][..]),
        (
            "ls_short_p_hits_global_port",
            vec![],
            &["ls", "-p", "/tmp/x"][..],
        ),
        (
            "env_review_port_nope",
            vec!["--context-json", r#"{"usage_env":{"REVIEW_PORT":"nope"}}"#],
            &["ls"][..],
        ),
    ] {
        let report = preview(dir, spec, &options, words);
        assert_eq!(report["valid"], false, "{label}: {report}");
        let issue = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "invalid_type")
            .unwrap_or_else(|| panic!("{label}: missing invalid_type in {report}"));
        assert_eq!(issue["path"], json!(["flags", "port"]), "{label}: {issue}");
        assert_eq!(issue["expected"], "int", "{label}: {issue}");
    }

    // Invalid default on hidden global `-p --port <n>` must NOT be masked by child `-p --path`.
    let bad_default_spec = "reused-default.usage.kdl";
    std::fs::write(
        dir.join(bad_default_spec),
        r#"name "echo"
bin "echo"
flag (int)"-p --port <n>" hide=#true global=#true default="nope"
cmd "ls" {
    flag (string)"-p --path <path>"
}
"#,
    )
    .unwrap();
    let default_report = preview(dir, bad_default_spec, &[], &["ls"]);
    assert_eq!(default_report["valid"], false, "{default_report}");
    let default_issue = default_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_type")
        .unwrap_or_else(|| panic!("missing invalid_type for bad default: {default_report}"));
    assert_eq!(default_issue["path"], json!(["flags", "port"]));
    assert_eq!(default_issue["expected"], "int");

    // Valid invocation with both flags.
    let ok = preview(dir, spec, &[], &["ls", "--path", "/tmp/x", "--port", "42"]);
    assert_eq!(ok["valid"], true, "{ok}");

    // When child shadows `-p` as global, `ls -p /tmp/x --port 42` resolves `-p` to string `path`
    // and `--port` to int `port`.
    let shadow_spec = "reused-shadow.usage.kdl";
    std::fs::write(
        dir.join(shadow_spec),
        r#"name "echo"
bin "echo"
flag (int)"-p --port <n>" hide=#true global=#true
cmd "ls" {
    flag (string)"-p --path <path>" global=#true
}
"#,
    )
    .unwrap();
    let shadow_ok = preview(
        dir,
        shadow_spec,
        &[],
        &["ls", "-p", "/tmp/x", "--port", "42"],
    );
    assert_eq!(shadow_ok["valid"], true, "{shadow_ok}");
}

#[test]
fn wrapper_preview_validates_all_variadic_positional_spellings_on_hidden_and_visible_subcommands() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();

    for (index, spelling) in [
        "[limit]...",
        "[limit...]",
        "<limit...>",
        "[limit]…",
        "<limit>…",
    ]
    .iter()
    .enumerate()
    {
        for (visibility, hide_attr) in [("hidden", " hide=#true"), ("visible", "")] {
            let spec_name = format!("var-{visibility}-{index}.usage.kdl");
            std::fs::write(
                dir.join(&spec_name),
                format!(
                    "name \"echo\"\nbin \"echo\"\ncmd \"ls\"{hide_attr} {{\n    arg (int)\"{spelling}\"\n}}\n"
                ),
            )
            .unwrap();

            let bad = preview(dir, &spec_name, &[], &["ls", "1", "nope"]);
            assert_eq!(bad["valid"], false, "{visibility} {spelling}: {bad}");
            let issue = bad["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["code"] == "invalid_type")
                .unwrap_or_else(|| {
                    panic!("{visibility} {spelling}: missing invalid_type in {bad}")
                });
            assert_eq!(
                issue["path"],
                json!(["args", "limit"]),
                "{spelling}: {issue}"
            );
            assert_eq!(issue["expected"], "int", "{spelling}: {issue}");
            assert_eq!(issue["value"], "nope", "{spelling}: {issue}");

            let ok = preview(dir, &spec_name, &[], &["ls", "1", "2"]);
            assert_eq!(ok["valid"], true, "{visibility} {spelling}: {ok}");
        }
    }
}

#[test]
fn wrapper_preview_validates_value_names_and_sigil_typed_args_on_visible_and_hidden_subcommands() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();

    struct Case {
        label: &'static str,
        arg_decl: &'static str,
        expected_key: &'static str,
        bad_argv: &'static [&'static str],
        ok_argv: &'static [&'static str],
        bad_value: &'static str,
    }
    let cases = [
        Case {
            label: "single_value_name",
            arg_decl: r#"arg (int)"<limit>" { value_names "COUNT" }"#,
            expected_key: "count",
            bad_argv: &["sentinel", "nope"],
            ok_argv: &["sentinel", "7"],
            bad_value: "nope",
        },
        Case {
            label: "multiple_value_names",
            arg_decl: r#"arg (int)"<pair>" { value_names "FROM" "TO" }"#,
            expected_key: "from",
            bad_argv: &["sentinel", "1", "nope"],
            ok_argv: &["sentinel", "1", "2"],
            bad_value: "nope",
        },
        Case {
            label: "sigil_prop_and_value_names",
            arg_decl: r#"arg (int)"[@rev]" sigil="@" { value_names "REV" }"#,
            expected_key: "rev",
            bad_argv: &["sentinel", "@nope"],
            ok_argv: &["sentinel", "@7"],
            bad_value: "nope",
        },
        Case {
            label: "sigil_child_and_value_names",
            arg_decl: r#"arg (int)"[@rev]" { sigil "@"; value_names "REV" }"#,
            expected_key: "rev",
            bad_argv: &["sentinel", "@nope"],
            ok_argv: &["sentinel", "@7"],
            bad_value: "nope",
        },
    ];

    for Case {
        label,
        arg_decl,
        expected_key,
        bad_argv,
        ok_argv,
        bad_value,
    } in cases
    {
        for (visibility, hide_attr) in [("visible", ""), ("hidden", " hide=#true")] {
            let spec_name = format!("vn-{label}-{visibility}.usage.kdl");
            std::fs::write(
                dir.join(&spec_name),
                format!(
                    "name \"echo\"\nbin \"echo\"\ncmd \"sentinel\"{hide_attr} {{\n    {arg_decl}\n}}\n"
                ),
            )
            .unwrap();

            let bad = preview(dir, &spec_name, &[], bad_argv);
            assert_eq!(bad["valid"], false, "{label} ({visibility}): {bad}");
            let issue = bad["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["code"] == "invalid_type")
                .unwrap_or_else(|| panic!("{label} ({visibility}): missing invalid_type in {bad}"));
            assert_eq!(
                issue["path"],
                json!(["args", expected_key]),
                "{label} ({visibility}): {issue}"
            );
            assert_eq!(issue["expected"], "int", "{label} ({visibility}): {issue}");
            assert_eq!(issue["value"], bad_value, "{label} ({visibility}): {issue}");

            let ok = preview(dir, &spec_name, &[], ok_argv);
            assert_eq!(ok["valid"], true, "{label} ({visibility}): {ok}");
        }
    }
}

#[test]
fn wrapper_preview_resolves_shared_long_aliases_by_canonical_flag_name() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();

    for (visibility, hide_attr) in [("visible", ""), ("hidden", " hide=#true")] {
        let spec_name = format!("shared-alias-{visibility}.usage.kdl");
        std::fs::write(
            dir.join(&spec_name),
            format!(
                r#"name "echo"
bin "echo"
cmd "sentinel"{hide_attr} {{
    flag (string)"--left <x>" {{ alias "--value" }}
    flag (int)"--right <x>" {{ alias "--value" }}
}}
"#
            ),
        )
        .unwrap();

        let bad = preview(dir, &spec_name, &[], &["sentinel", "--right", "nope"]);
        assert_eq!(bad["valid"], false, "{visibility}: {bad}");
        let issue = bad["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "invalid_type")
            .unwrap_or_else(|| panic!("{visibility}: missing invalid_type in {bad}"));
        assert_eq!(issue["path"], json!(["flags", "right"]), "{visibility}");
        assert_eq!(issue["expected"], "int", "{visibility}");
        assert_eq!(issue["value"], "nope", "{visibility}");

        let ok_left = preview(dir, &spec_name, &[], &["sentinel", "--left", "nope"]);
        assert_eq!(ok_left["valid"], true, "{visibility}: {ok_left}");

        let ok_both = preview(
            dir,
            &spec_name,
            &[],
            &["sentinel", "--left", "nope", "--right", "42"],
        );
        assert_eq!(ok_both["valid"], true, "{visibility}: {ok_both}");

        if visibility == "visible" {
            let bad_draft = preview(
                dir,
                &spec_name,
                &["--draft-json", &bad["draft"].to_string()],
                &[],
            );
            assert_eq!(bad_draft["valid"], false, "{bad_draft}");
            let draft_issue = bad_draft["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["code"] == "invalid_type")
                .unwrap_or_else(|| panic!("draft replay missing invalid_type: {bad_draft}"));
            assert_eq!(draft_issue["path"], json!(["flags", "right"]));
            assert_eq!(draft_issue["expected"], "int");

            let ok_draft = preview(
                dir,
                &spec_name,
                &["--draft-json", &ok_both["draft"].to_string()],
                &[],
            );
            assert_eq!(ok_draft["valid"], true, "{ok_draft}");
        }
    }
}

#[test]
fn hidden_binary_subcommands_never_advertise_unreplayable_drafts() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let spec = "hidden-choices.usage.kdl";
    std::fs::write(
        dir.join(spec),
        r#"name "echo"
bin "echo"
cmd "sentinel" hide=#true {
    arg "<item>" { choices run="echo allowed" }
}
cmd "typed" hide=#true {
    arg (int)"[limit]"
}
"#,
    )
    .unwrap();

    for words in [
        &["sentinel", "allowed"][..],
        &["sentinel", "nope"][..],
        &["typed", "5"][..],
        &["typed", "nope"][..],
    ] {
        let report = preview(dir, spec, &[], words);
        assert!(report["contract"].is_null(), "{words:?}: {report}");
        assert_eq!(report["editable"], false, "{words:?}: {report}");
        assert!(report["draft"].is_null(), "{words:?}: {report}");
    }

    // Replaying a manually constructed draft for the hidden binary subcommand fails consistently
    // with `unknown_command`.
    let forged = json!({
        "version": 1,
        "command": ["sentinel"],
        "fields": [{"path": ["args", "item"], "value": "allowed"}],
    });
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(["explain", "--draft-json", &forged.to_string(), spec])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let replay: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(replay["valid"], false, "{replay}");
    assert_eq!(replay["diagnostics"][0]["code"], "unknown_command");
}
