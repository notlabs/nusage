//! Regression tests for issue #99 covering explain, drafts, wrapper preview, diagnostics, results, dependencies, task.rs, mise_output.rs, mise_host.rs, and the typed `$mise` prelude.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use nu_protocol::engine::StateWorkingSet;
use nu_protocol::{Span, Value as NuValue};
use nushell_schema::validate::Schema;
use serde_json::{Value, json};

fn validate_explain_report(report: &Value) {
    let schema_doc: Value =
        serde_json::from_str(include_str!("../schemas/explain-report.schema.json")).unwrap();
    let findings = Schema::new(&schema_doc).unwrap().findings(report);
    assert!(
        findings.is_empty(),
        "explain report schema findings: {findings:#?}\nreport:\n{}",
        serde_json::to_string_pretty(report).unwrap()
    );
}

fn run_explain(args: &[&str], env: &[(&str, &str)]) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    cmd.arg("explain").args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "explain {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    validate_explain_report(&report);
    report
}

fn has_mise_and_nu() -> bool {
    for tool in ["nu", "mise"] {
        if Command::new(tool).arg("--version").output().is_err() {
            assert_ne!(std::env::var("CI").as_deref(), Ok("true"), "missing {tool}");
            return false;
        }
    }
    true
}

fn isolated_mise_command(dir: &Path, program: &Path) -> Command {
    let nu = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(nu.status.success(), "{nu:?}");
    let nu_bin = String::from_utf8(nu.stdout).unwrap();
    let nus_exe = Path::new(env!("CARGO_BIN_EXE_nus"));
    let mut paths = vec![
        nus_exe.parent().unwrap().to_path_buf(),
        Path::new(nu_bin.trim()).parent().unwrap().to_path_buf(),
    ];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(
            std::env::split_paths(&existing)
                .filter(|p| !p.ends_with(Path::new("mise").join("shims"))),
        );
    }
    let path_env = std::env::join_paths(paths).unwrap();
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .env("PATH", path_env)
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("MISE_DATA_DIR", dir.join("mise-data"))
        .env("MISE_CONFIG_DIR", dir.join("config/mise"))
        .env(
            "MISE_GLOBAL_CONFIG_FILE",
            dir.join("config/mise/config.toml"),
        )
        .env("MISE_TRUSTED_CONFIG_PATHS", dir)
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env("MISE_YES", "1")
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_ENV")
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS");
    for (k, _) in std::env::vars() {
        if k.starts_with("__MISE_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

#[test]
fn explain_value_optional_and_default_missing_draft_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("color.nu");
    fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag "--color [mode]" default_missing="always"
#USAGE arg "[file]"
$usage
"#,
    )
    .unwrap();
    let script_str = script.to_str().unwrap();

    // Bare flag followed by `--` and a positional value
    let bare = run_explain(&[script_str, "--", "--color", "--", "main.rs"], &[]);
    assert_eq!(bare["valid"], true, "{bare}");
    assert_eq!(bare["editable"], true, "{bare}");
    assert_eq!(bare["usage"]["flags"]["color"], "always");
    assert_eq!(bare["usage"]["args"]["file"], "main.rs");
    assert_eq!(bare["occurrences"][0]["path"], json!(["flags", "color"]));
    assert!(bare["occurrences"][0]["value"].is_null());

    // Round-trip the emitted draft back through `--draft-json`
    let resumed = run_explain(
        &["--draft-json", &bare["draft"].to_string(), script_str],
        &[],
    );
    assert_eq!(resumed["valid"], true, "{resumed}");
    assert_eq!(resumed["usage"], bare["usage"]);

    // Explicit value round-trip
    let explicit = run_explain(&[script_str, "--", "--color=never", "main.rs"], &[]);
    assert_eq!(explicit["valid"], true, "{explicit}");
    assert_eq!(explicit["usage"]["flags"]["color"], "never");
    let resumed_explicit = run_explain(
        &["--draft-json", &explicit["draft"].to_string(), script_str],
        &[],
    );
    assert_eq!(resumed_explicit["valid"], true, "{resumed_explicit}");
    assert_eq!(resumed_explicit["usage"], explicit["usage"]);

    // Scalar `value_optional=#true` without `default_missing` binds bare `--color` as null
    // across `explain`, draft replay, and `nus parse`.
    let bare_opt = temp.path().join("bare_opt.nu");
    fs::write(
        &bare_opt,
        r#"#!/usr/bin/env nus
#USAGE flag "--color [mode]" value_optional=#true
#USAGE arg "[file]"
$usage
"#,
    )
    .unwrap();
    let bare_opt_str = bare_opt.to_str().unwrap();
    let opt_bare = run_explain(&[bare_opt_str, "--", "--color", "--", "main.rs"], &[]);
    assert_eq!(opt_bare["valid"], true, "{opt_bare}");
    assert!(opt_bare["usage"]["flags"]["color"].is_null(), "{opt_bare}");
    assert_eq!(opt_bare["usage"]["args"]["file"], "main.rs");
    assert!(opt_bare["occurrences"][0]["value"].is_null());

    let opt_replayed = run_explain(
        &["--draft-json", &opt_bare["draft"].to_string(), bare_opt_str],
        &[],
    );
    assert_eq!(opt_replayed["valid"], true, "{opt_replayed}");
    assert_eq!(opt_replayed["usage"], opt_bare["usage"]);

    let parse_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["parse", bare_opt_str, "--", "--color", "--", "main.rs"])
        .output()
        .unwrap();
    assert!(
        parse_out.status.success(),
        "nus parse bare value_optional failed: {}",
        String::from_utf8_lossy(&parse_out.stderr)
    );
    let parsed_nuon = nuon::from_nuon(&String::from_utf8_lossy(&parse_out.stdout), None).unwrap();
    assert!(
        parsed_nuon
            .get_data_by_key("flags")
            .and_then(|f| f.get_data_by_key("color"))
            .is_some_and(|v| v.is_nothing()),
        "expected null color in {parsed_nuon:?}"
    );
}

#[test]
fn explain_out_of_order_clause_rows_and_preserve_double_dash_collisions() {
    let temp = tempfile::tempdir().unwrap();
    let clause_script = temp.path().join("clause.nu");
    fs::write(
        &clause_script,
        r#"#!/usr/bin/env nus
#USAGE clause "item" separator="+" {
#USAGE   flag "--tag <t>"
#USAGE   arg "<name>"
#USAGE }
$usage
"#,
    )
    .unwrap();
    let clause_str = clause_script.to_str().unwrap();

    // Out-of-order and interleaved clause rows (row 1 before row 0) must group and encode cleanly.
    let draft = json!({
        "command": [],
        "fields": [
            {"path": ["clauses", "item", 1, "flags", "tag"], "value": "second"},
            {"path": ["clauses", "item", 0, "args", "name"], "value": "first-name"},
            {"path": ["clauses", "item", 1, "args", "name"], "value": "second-name"},
            {"path": ["clauses", "item", 0, "flags", "tag"], "value": "first"}
        ]
    });
    let grouped = run_explain(&["--draft-json", &draft.to_string(), clause_str], &[]);
    assert_eq!(grouped["valid"], true, "{grouped}");
    assert_eq!(
        grouped["usage"]["clauses"]["item"],
        json!([
            {"args": {"name": "first-name"}, "flags": {"tag": "first"}},
            {"args": {"name": "second-name"}, "flags": {"tag": "second"}}
        ])
    );

    // Non-contiguous row indices (row 0 and row 2 without row 1) must still be rejected.
    let gap_draft = json!({
        "command": [],
        "fields": [
            {"path": ["clauses", "item", 0, "args", "name"], "value": "a"},
            {"path": ["clauses", "item", 2, "args", "name"], "value": "c"}
        ]
    });
    let gap = run_explain(&["--draft-json", &gap_draft.to_string(), clause_str], &[]);
    assert_eq!(gap["valid"], false, "{gap}");
    assert_eq!(gap["diagnostics"][0]["code"], "invalid_row");

    // `double_dash="preserve"` with a flag-like value colliding with an existing flag must report unrepresentable.
    let preserve_script = temp.path().join("preserve.nu");
    fs::write(
        &preserve_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--verbose"
#USAGE arg "<words>..." double_dash="preserve"
$usage
"#,
    )
    .unwrap();
    let collision_draft = json!({
        "command": [],
        "fields": [
            {"path": ["args", "words"], "value": "--verbose"}
        ]
    });
    let collision = run_explain(
        &[
            "--draft-json",
            &collision_draft.to_string(),
            preserve_script.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(collision["valid"], false, "{collision}");
    assert!(
        collision["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "unrepresentable"),
        "expected unrepresentable collision diagnostic in {collision}"
    );
}

#[test]
fn explain_diagnostics_cover_duplicates_unknown_env_missing_group_ancestors_and_overrides() {
    let temp = tempfile::tempdir().unwrap();

    // 1. UnknownEnv structured prefix/names + MissingGroup members + 3+ DuplicateFlag + duplicate InvalidValue
    let diag_script = temp.path().join("diag.nu");
    fs::write(
        &diag_script,
        r#"#!/usr/bin/env nus
#USAGE args_override_self #false
#USAGE unknown_env prefix="DEMO_"
#USAGE flag "--mode" env="DEMO_MODE" { arg "<m>" validate="value == 'fast' || value == 'slow'" }
#USAGE flag "--item" var=#true { arg "<x>" validate="value == 'a' || value == 'b'" }
#USAGE flag "--once <v>"
#USAGE flag "--alpha"
#USAGE flag "--beta"
#USAGE group "choice" "--alpha" "--beta" required=#true
$usage
"#,
    )
    .unwrap();
    let diag_str = diag_script.to_str().unwrap();

    // UnknownEnv
    let env_ctx = json!({"usage_env": {"DEMO_BOGUS": "1"}});
    let unknown_env = run_explain(
        &[
            "--context-json",
            &env_ctx.to_string(),
            diag_str,
            "--",
            "--alpha",
        ],
        &[],
    );
    assert_eq!(unknown_env["valid"], false, "{unknown_env}");
    let ue = unknown_env["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "unknown_env")
        .unwrap_or_else(|| panic!("expected unknown_env diagnostic: {unknown_env}"));
    assert_eq!(ue["prefix"], "DEMO_");
    assert_eq!(ue["names"], json!(["DEMO_BOGUS"]));

    // MissingGroup includes members
    let empty_env = json!({"usage_env": {}});
    let missing_group = run_explain(&["--context-json", &empty_env.to_string(), diag_str], &[]);
    let mg = missing_group["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "missing_group")
        .unwrap_or_else(|| panic!("expected missing_group diagnostic: {missing_group}"));
    assert_eq!(mg["group"], "choice");
    assert_eq!(mg["members"], json!(["--alpha", "--beta"]));

    // 3+ DuplicateFlag occurrences locate every duplicate token
    let dup_flags = run_explain(
        &[
            "--context-json",
            &empty_env.to_string(),
            diag_str,
            "--",
            "--alpha",
            "--once",
            "1",
            "--once",
            "2",
            "--once",
            "3",
        ],
        &[],
    );
    let dup_tokens: Vec<_> = dup_flags["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "duplicate_flag")
        .map(|d| d["tokens"].clone())
        .collect();
    assert!(
        dup_tokens.len() >= 2,
        "expected >=2 duplicate_flag diagnostics with distinct tokens: {dup_flags}"
    );
    assert_ne!(dup_tokens[0], dup_tokens[1], "{dup_flags}");

    // Duplicate identical InvalidValue occurrences on a repeated flag still locate the first failing token
    let dup_invalid = run_explain(
        &[
            "--context-json",
            &empty_env.to_string(),
            diag_str,
            "--",
            "--alpha",
            "--item",
            "bad",
            "--item",
            "bad",
        ],
        &[],
    );
    let iv_diag = dup_invalid["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_value")
        .unwrap_or_else(|| panic!("expected invalid_value diagnostic: {dup_invalid}"));
    assert_eq!(iv_diag["path"], json!(["flags", "item"]), "{dup_invalid}");
    assert_eq!(iv_diag["tokens"], json!([3]), "{dup_invalid}");
    assert_eq!(iv_diag["occurrence"], 0, "{dup_invalid}");

    // Duplicate identical InvalidValue occurrences across clause rows locate each distinct row and token
    let clause_invalid_script = temp.path().join("clause_invalid.nu");
    fs::write(
        &clause_invalid_script,
        r#"#!/usr/bin/env nus
#USAGE clause "step" separator="+" {
#USAGE   flag "--item" { arg "<x>" validate="value == 'a' || value == 'b'" }
#USAGE   arg "<label>"
#USAGE }
$usage
"#,
    )
    .unwrap();
    let clause_dup_invalid = run_explain(
        &[
            clause_invalid_script.to_str().unwrap(),
            "--",
            "--item",
            "bad",
            "one",
            "+",
            "--item",
            "bad",
            "two",
        ],
        &[],
    );
    let clause_ivs: Vec<_> = clause_dup_invalid["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "invalid_value")
        .collect();
    assert_eq!(clause_ivs.len(), 2, "{clause_dup_invalid}");
    assert_eq!(
        clause_ivs[0]["path"],
        json!(["clauses", "step", 0, "flags", "item"]),
        "{clause_dup_invalid}"
    );
    assert_eq!(
        clause_ivs[1]["path"],
        json!(["clauses", "step", 1, "flags", "item"]),
        "{clause_dup_invalid}"
    );
    assert_ne!(
        clause_ivs[0]["tokens"], clause_ivs[1]["tokens"],
        "{clause_dup_invalid}"
    );

    // Env-origin InvalidValue locates the field path even with no argv tokens
    let bad_env = json!({"usage_env": {"DEMO_MODE": "invalid"}});
    let env_invalid = run_explain(
        &[
            "--context-json",
            &bad_env.to_string(),
            diag_str,
            "--",
            "--alpha",
        ],
        &[],
    );
    let env_iv = env_invalid["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_value")
        .unwrap_or_else(|| panic!("expected invalid_value for env origin: {env_invalid}"));
    assert_eq!(env_iv["path"], json!(["flags", "mode"]));
    assert_eq!(env_iv["value"], "invalid");

    // 2. Ancestor param type-checking + cross-flag overrides + clause self-override
    let tree_dir = temp.path().join("tree");
    fs::create_dir_all(&tree_dir).unwrap();
    fs::write(
        tree_dir.join("mod.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag (int)"--port <p>"
$usage
"#,
    )
    .unwrap();
    fs::write(
        tree_dir.join("sub.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag (int)"--first <n>"
#USAGE flag (int)"--second <n>" overrides="--first"
#USAGE clause "step" separator="+" {
#USAGE   flag (int)"--retries <n>"
#USAGE   arg "<label>"
#USAGE }
$usage
"#,
    )
    .unwrap();

    // Bad ancestor `(int)` parameter must produce a located `type` diagnostic with owner `[]`
    let bad_anc = run_explain(
        &[
            tree_dir.join("mod.nu").to_str().unwrap(),
            "--",
            "--port",
            "not-an-int",
            "sub",
            "build",
        ],
        &[],
    );
    assert_eq!(bad_anc["valid"], false, "{bad_anc}");
    let anc_diag = bad_anc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_type" && d["path"] == json!(["flags", "port"]))
        .unwrap_or_else(|| panic!("expected ancestor type diagnostic: {bad_anc}"));
    assert_eq!(anc_diag["owner"], json!([]));

    // Ancestor self-override (`--port bad --port 8080`) and cross-flag override
    // (`--first bad --second 2`) must succeed without spurious type errors.
    let overridden_ok = run_explain(
        &[
            tree_dir.join("mod.nu").to_str().unwrap(),
            "--",
            "--port",
            "bad",
            "--port",
            "8080",
            "sub",
            "--first",
            "bad",
            "--second",
            "2",
            "--retries",
            "3",
            "build",
        ],
        &[],
    );
    assert_eq!(overridden_ok["valid"], true, "{overridden_ok}");
    assert_eq!(overridden_ok["overridden"]["first"], "second");
    assert_eq!(overridden_ok["usage"]["flags"]["port"], 8080);
    assert_eq!(overridden_ok["usage"]["flags"]["second"], 2);
    assert_eq!(
        overridden_ok["usage"]["clauses"]["step"][0]["flags"]["retries"],
        3
    );

    // Repeated clause scalar flag (`--retries bad --retries 3`): clause flags are strict in
    // Usage, so both `duplicate_flag` and `invalid_type` on `"bad"` are reported.
    let clause_repeat = run_explain(
        &[
            tree_dir.join("mod.nu").to_str().unwrap(),
            "--",
            "sub",
            "--retries",
            "bad",
            "--retries",
            "3",
            "build",
        ],
        &[],
    );
    let clause_diags = clause_repeat["diagnostics"].as_array().unwrap();
    assert!(
        clause_diags.iter().any(|d| d["code"] == "duplicate_flag"),
        "expected duplicate_flag for repeated clause flag: {clause_repeat}"
    );
    assert!(
        clause_diags
            .iter()
            .any(|d| d["code"] == "invalid_type" && d["value"] == "bad"),
        "expected invalid_type on rejected repeated clause flag: {clause_repeat}"
    );
}

#[test]
fn explain_results_input_and_dependencies_completeness() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("rich.nu");
    fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag "--a" { arg "<v>" validate="value != ''" }
#USAGE flag "--b <v>" overrides="--a"
#USAGE flag "--c" exclusive=#true
#USAGE flag "--fmt <f>" default="text"
#USAGE flag "--debug-json"
#USAGE arg "[pick]" {
#USAGE   choices run="echo one" strict=#false
#USAGE }
#USAGE complete "pick" run="echo one"
#USAGE output "text" default=#true
#USAGE output "json" framing="json"
#USAGE output "debug" framing="json" select="--debug-json"
#USAGE select "--fmt"
#NUSAGE nusage-input "payload" framing="json" media_type="application/json" required=#true
$usage
"#,
    )
    .unwrap();

    let report = run_explain(&[script.to_str().unwrap(), "--", "--a", "ok"], &[]);
    assert_eq!(report["valid"], true, "{report}");

    // Input section exposed
    assert_eq!(report["input"]["name"], "payload");
    assert_eq!(report["input"]["framing"], "json");
    assert_eq!(report["input"]["required"], true);

    // Result exposes command-level select and per-alternative hide/select
    assert_eq!(report["result"]["select"], "--fmt");
    let alts = report["result"]["alternatives"].as_array().unwrap();
    let debug = alts.iter().find(|a| a["name"] == "debug").unwrap();
    assert_eq!(debug["hide"], false);
    assert_eq!(debug["select"], "--debug-json");

    // Dependencies include overrides, exclusive, validate, and non-strict completers
    let deps = report["dependencies"].as_array().unwrap();
    for expected_kind in ["overrides", "exclusive", "validate", "complete_run"] {
        assert!(
            deps.iter().any(|d| d["kind"] == expected_kind),
            "expected dependency kind `{expected_kind}` in {deps:#?}"
        );
    }
}

#[test]
fn explain_wrapper_provenance_and_protocol_wire_preview() {
    let bin_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/binary-overlay");
    let report = run_explain(
        &[
            "--overlay",
            bin_dir.join("tool.overlay.kdl").to_str().unwrap(),
            bin_dir.join("tool.usage.kdl").to_str().unwrap(),
            "--",
            "ls",
        ],
        &[],
    );
    assert_eq!(report["mode"], "wrapper");
    assert_eq!(report["valid"], true);
    // Injected `--json` selector MUST report `"wrapper"` provenance, NOT `"argv"`!
    assert_eq!(
        report["origins"]["flags"]["json"][0]["kind"], "wrapper",
        "injected selector must have wrapper provenance: {report}"
    );
    assert_eq!(report["injected"], json!([2]));

    // HTTP protocol wrapper exposes wire preview + effect + requirements
    let http_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/http-petstore");
    let http = run_explain(
        &[
            "--http",
            http_dir.join("petstore.http.kdl").to_str().unwrap(),
            http_dir.join("petstore.usage.kdl").to_str().unwrap(),
            "--",
            "show-pet-by-id",
            "99",
        ],
        &[],
    );
    assert_eq!(http["wire"]["protocol"], "http");
    assert_eq!(http["wire"]["method"], "get");
    assert_eq!(http["wire"]["resolved_path"], "/pets/99");
    assert_eq!(http["wire"]["auths"], json!(["bearer"]));
    assert_eq!(http["effect"]["kind"], "observe");
    assert_eq!(http["effect"]["authority"], "network");

    // Wrapper spec with explicit `nusage-require` surfaces `requirements` cleanly
    let temp = tempfile::tempdir().unwrap();
    let req_spec = temp.path().join("req.usage.kdl");
    fs::write(
        &req_spec,
        r#"name "req"
bin "req"
cmd "run" {
    nusage-effect "mutate" authority="network"
    nusage-require "credential:api" env="API_TOKEN"
    arg "<id>"
}
"#,
    )
    .unwrap();
    let req_report = run_explain(&[req_spec.to_str().unwrap(), "--", "run", "42"], &[]);
    assert_eq!(req_report["effect"]["kind"], "mutate");
    assert_eq!(
        req_report["requirements"][0]["capability"],
        "credential:api"
    );
    assert_eq!(req_report["requirements"][0]["env"], "API_TOKEN");

    // Injected selector with Usage `effect="write"` contributes to `effect.usage_effect`
    // while retaining `"wrapper"` origin attribution.
    let eff_spec = temp.path().join("eff.usage.kdl");
    fs::write(
        &eff_spec,
        r#"bin "eff"
cmd "run" {
    flag "--json" effect="write"
    output "json" framing="json" select="--json"
}
"#,
    )
    .unwrap();
    let eff_report = run_explain(&[eff_spec.to_str().unwrap(), "--", "run"], &[]);
    assert_eq!(eff_report["valid"], true, "{eff_report}");
    assert_eq!(eff_report["injected"], json!([2]));
    assert_eq!(eff_report["origins"]["flags"]["json"][0]["kind"], "wrapper");
    assert_eq!(eff_report["effect"]["usage_effect"], "write");

    // HTTP path parameters are URL-encoded to match `http-helpers.nu`.
    let http_encoded = run_explain(
        &[
            "--http",
            http_dir.join("petstore.http.kdl").to_str().unwrap(),
            http_dir.join("petstore.usage.kdl").to_str().unwrap(),
            "--",
            "show-pet-by-id",
            "a b?x=1",
        ],
        &[],
    );
    assert_eq!(
        http_encoded["wire"]["resolved_path"], "/pets/a%20b%3Fx%3D1",
        "{http_encoded}"
    );

    // GraphQL `__EXTRA__` placeholder is substituted in place (matching `graphql-helpers.nu`).
    let gql_spec = temp.path().join("gql.usage.kdl");
    let gql_map = temp.path().join("gql.graphql.kdl");
    fs::write(
        &gql_spec,
        r#"name "gql"
bin "gql"
cmd "user" {
    flag "--select <field>" var=#true {
        choices "email"
    }
}
"#,
    )
    .unwrap();
    fs::write(
        &gql_map,
        r#"endpoint "https://api.example/graphql"
cmd "user" operation="query" field="user" {
    document "query { user { __SELECTION__ } }"
    default_selection "id __EXTRA__ name"
    select "email" "email"
    select_flag "select"
}
"#,
    )
    .unwrap();
    let gql_with_extra = run_explain(
        &[
            "--protocol",
            gql_map.to_str().unwrap(),
            gql_spec.to_str().unwrap(),
            "--",
            "user",
            "--select",
            "email",
        ],
        &[],
    );
    assert_eq!(
        gql_with_extra["wire"]["document"], "query { user { id email name } }",
        "{gql_with_extra}"
    );
    let gql_without_extra = run_explain(
        &[
            "--protocol",
            gql_map.to_str().unwrap(),
            gql_spec.to_str().unwrap(),
            "--",
            "user",
        ],
        &[],
    );
    assert_eq!(
        gql_without_extra["wire"]["document"], "query { user { id  name } }",
        "{gql_without_extra}"
    );
}

#[test]
fn explain_task_mod_nu_backing_script_and_usage_7_6_parity() {
    // 1. Backing script inside a mod.nu tree with custom `dir` resolves `config_root` and ancestor types
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/subcommands/mycli");
    let snapshot = json!({
        "name": "db:seed",
        "source": fixture.join(".config/mise/tasks/db/seed.nu"),
        "dir": fixture.join("other-workdir"),
        "file": "db/seed.nu",
        "usage_spec": {
            "name": "db:seed",
            "version": "2.0.0",
            "multicall": false,
            "unknown_env": {"prefix": "SEED_", "allow": ["SEED_ALLOWED"]},
            "exit_codes": [{"code": 0, "help": "ok"}, {"code": 2, "help": "usage error"}],
            "cmd": {
                "name": "db:seed",
                "effect": "write",
                "deprecated": "use db:load",
                "envs": [{"name": "SEED_ENV", "help": "target env"}],
                "complete": {"fixture": {"name": "fixture", "run": "echo dev"}},
                "args": [{"name": "fixture", "usage": "<fixture>", "required": true, "effect": "read"}],
                "flags": [
                    {"name": "verbose", "short": ["v"], "long": ["verbose"], "count": true, "action": "set"},
                    {"name": "show-version", "long": ["show-version"], "action": "version"}
                ]
            }
        }
    });
    let ctx = json!({"task": snapshot, "usage_env": {}});
    let report = run_explain(
        &[
            "--context-json",
            &ctx.to_string(),
            "db:seed",
            "--",
            "-vv",
            "demo",
        ],
        &[],
    );
    assert_eq!(report["valid"], true, "{report}");
    assert_eq!(report["usage"]["cmd"], json!(["db", "seed"]));
    assert_eq!(report["usage"]["flags"]["verbose"], 2);
    assert_eq!(report["effect"]["usage_effect"], "write");
    assert!(
        report["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"] == "complete_run"),
        "Usage 7.6 `complete` should survive spec_from_usage_json: {report}"
    );

    // 2. Malformed element inside `usage_spec` JSON fails cleanly rather than being silently dropped
    let bad_spec = json!({
        "name": "bad:spec",
        "usage_spec": {
            "name": "bad:spec",
            "cmd": {
                "name": "bad:spec",
                "flags": [{"name": "ok", "long": [123]}]
            }
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "explain",
            "--context-json",
            &bad_spec.to_string(),
            "bad:spec",
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "malformed usage_spec.cmd.flags[].long element must fail cleanly"
    );

    // 3. Duplicate or empty positional/flag names (including in clauses) fail cleanly without panicking.
    for malformed in [
        json!({
            "name": "dup:arg",
            "usage_spec": {
                "name": "dup:arg",
                "cmd": {
                    "name": "dup:arg",
                    "args": [{"name": "x"}, {"name": "x", "var": true}]
                }
            }
        }),
        json!({
            "name": "empty:arg",
            "usage_spec": {
                "name": "empty:arg",
                "cmd": {
                    "name": "empty:arg",
                    "args": [{"name": ""}]
                }
            }
        }),
        json!({
            "name": "dup:flag",
            "usage_spec": {
                "name": "dup:flag",
                "cmd": {
                    "name": "dup:flag",
                    "flags": [{"name": "mode", "long": ["mode"]}, {"name": "mode", "long": ["m2"]}]
                }
            }
        }),
        json!({
            "name": "dup:clause",
            "usage_spec": {
                "name": "dup:clause",
                "cmd": {
                    "name": "dup:clause",
                    "clause": {
                        "name": "step",
                        "args": [{"name": "a"}, {"name": "a"}]
                    }
                }
            }
        }),
    ] {
        let task_name = malformed["name"].as_str().unwrap();
        let res = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "explain",
                "--context-json",
                &malformed.to_string(),
                task_name,
                "--",
            ])
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "expected clean rejection for {task_name}: {}",
            String::from_utf8_lossy(&res.stdout)
        );
    }

    // 4. Nested Mise task preserves sibling provider identity and normalizes sibling choices before parsing.
    let temp = tempfile::tempdir().unwrap();
    let sib_dir = temp.path().join("db");
    fs::create_dir_all(&sib_dir).unwrap();
    fs::write(sib_dir.join("mod.nu"), "#!/usr/bin/env nus\n$usage\n").unwrap();
    fs::write(
        sib_dir.join("targets.nu"),
        r#"#!/usr/bin/env nus
#USAGE output ("list<string>")"nuon" default=#true
["dev" "staging"]
"#,
    )
    .unwrap();
    fs::write(
        sib_dir.join("migrate.nu"),
        r#"#!/usr/bin/env nus
#USAGE arg "<target>" {
#USAGE   choices run="./targets.nu"
#USAGE }
$usage
"#,
    )
    .unwrap();
    let sib_ctx = json!({
        "task": {
            "name": "db:migrate",
            "source": temp.path().join("mise.toml"),
            "file": "db/migrate.nu",
            "usage_spec": {
                "name": "db:migrate",
                "cmd": {
                    "name": "db:migrate",
                    "args": [{
                        "name": "target",
                        "required": true,
                        "usage": "<target>",
                        "choices": {"choices": [], "strict": true, "run": "./targets.nu"}
                    }]
                }
            }
        },
        "usage_env": {}
    });
    let sib_model_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "model",
            "--json",
            "--context-json",
            &sib_ctx.to_string(),
            "db:migrate",
        ])
        .output()
        .unwrap();
    assert!(
        sib_model_out.status.success(),
        "sibling model failed: {}",
        String::from_utf8_lossy(&sib_model_out.stderr)
    );
    let sib_model: Value = serde_json::from_slice(&sib_model_out.stdout).unwrap();
    assert_eq!(
        sib_model["commands"][0]["positionals"][0]["completer"],
        json!({"command": ["targets"]}),
        "{sib_model}"
    );
    let sib_explain = run_explain(
        &[
            "--context-json",
            &sib_ctx.to_string(),
            "db:migrate",
            "--",
            "staging",
        ],
        &[],
    );
    assert_eq!(sib_explain["valid"], true, "{sib_explain}");
    assert_eq!(sib_explain["usage"]["args"]["target"], "staging");

    // 5. Superseded scalar `InvalidValue` locates the effective occurrence (ordinal 1, not 0).
    let sup_script = temp.path().join("sup.nu");
    fs::write(
        &sup_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--mode" { arg "<m>" validate="value == 'fast' || value == 'safe'" }
$usage
"#,
    )
    .unwrap();
    let sup_report = run_explain(
        &[
            sup_script.to_str().unwrap(),
            "--",
            "--mode",
            "bad",
            "--mode",
            "bad",
        ],
        &[],
    );
    assert_eq!(sup_report["valid"], false, "{sup_report}");
    let inv = sup_report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_value")
        .unwrap_or_else(|| panic!("expected invalid_value diagnostic: {sup_report}"));
    assert_eq!(inv["occurrence"], 1, "{inv}");
}

#[test]
fn mise_output_hardening_flags_pipeline_typed_errors_schema_formats_and_facades() {
    if !has_mise_and_nu() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    let nu_out = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(nu_out.status.success());
    let nu_exe = String::from_utf8(nu_out.stdout).unwrap();
    let shell = serde_json::to_string(&format!(r#""{}" -n -c"#, nu_exe.trim())).unwrap();

    fs::write(
        dir.join("mise.toml"),
        format!(
            r##"[task_config]
shell = {shell}

[vars]
env_name = "staging"

[tasks.json_ok]
usage = 'output "json" framing="json" default=#true'
run = '''print '{{"ok":true}}' '''

# On Windows, mise runs a file by the shell of `task_config` unless the task has its own.
[tasks.pipe_kv]
file = "pipe_kv.nu"
shell = "nus"

[tasks.yaml_out]
usage = 'output "yaml" media_type="application/yaml" default=#true'
run = 'print "at: 0\nname: demo"'

[tasks.yaml_schema]
usage = '''
output "yaml" media_type="application/yaml" default=#true {{
  schema #"{{"type":"object","required":["at"],"properties":{{"at":{{"type":"integer","x-nu":{{"type":"datetime","unit":"sec"}}}}}}}}"#
}}
'''
run = 'print "at: 0"'

[tasks.yaml_schema_bad]
usage = '''
output "yaml" media_type="application/yaml" default=#true {{
  schema #"{{"type":"object","required":["at"],"properties":{{"at":{{"type":"integer","x-nu":{{"type":"datetime","unit":"sec"}}}}}}}}"#
}}
'''
run = 'print "at: nope"'

[tasks.toml_out]
usage = 'output "toml" media_type="application/toml" default=#true'
run = 'print "at = 0"'

[tasks.nuon_out]
usage = 'output "nuon" media_type="application/nuon" default=#true'
run = 'print "{{at: 0}}"'

[tasks.err_script]
file = "err_script.nu"
shell = "nus"

[tasks.leaf_fmt]
usage = '''
flag "--format <format>" default="text"
output "text" default=#true
output "json" framing="json"
select "--format"
'''
run = '''if $env.usage_format == "json" {{ print '{{"step":3}}' }} else {{ print "text" }}'''

[tasks.mid_facade]
usage = 'flag "--format <format>" default="json"'
depends = [{{ task = "leaf_fmt", args = ["--format={{{{ usage.format }}}}"] }}]

[tasks.top_facade]
usage = 'flag "--format <format>" default="json"'
depends = [{{ task = "mid_facade", args = ["--format={{{{ usage.format }}}}"] }}]

[tasks.leaf_uncond]
usage = '''
flag "--env <env>" default="dev"
output "json" framing="json" default=#true
'''
run = '''print '{{"env":"ok"}}' '''

[tasks.tera_facade]
depends = [{{ task = "leaf_uncond", args = ["--env={{{{ vars.env_name }}}}"] }}]
"##
        ),
    )
    .unwrap();

    fs::write(
        dir.join("pipe_kv.nu"),
        r#"#!/usr/bin/env nus
#USAGE output "pairs" default=#true { nusage-decode "lines | parse '{k}={v}'" }
"a=1\nb=2"
"#,
    )
    .unwrap();

    fs::write(
        dir.join("err_script.nu"),
        r#"#!/usr/bin/env nus
#USAGE flag "--fail"
#USAGE output "json" framing="json" default=#true
#NUSAGE nusage-error ("record<id: int>")"NotFound"
if $usage.flags.fail {
    {_tag: "Err", error: {_tag: "NotFound", data: {id: 42}}}
} else {
    {_tag: "Ok", value: {found: true}}
}
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["err_script.nu", "pipe_kv.nu"] {
            let p = dir.join(name);
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
        }
    }

    let nus_exe = Path::new(env!("CARGO_BIN_EXE_nus"));
    let mise_output = |args: &[&str]| -> Value {
        let out = isolated_mise_command(dir, nus_exe)
            .arg("mise-output")
            .arg("--")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Widened flags
    for allowed in [
        &["--profile=dev", "json_ok"][..],
        &["-E=dev", "json_ok"][..],
        &["-C=.", "json_ok"][..],
        &[
            "-j",
            "2",
            "--no-cache",
            "-c",
            "--no-timings",
            "-y",
            "json_ok",
        ][..],
        &["-o", "interleave", "json_ok"][..],
        &["-o=quiet", "json_ok"][..],
    ] {
        let plan = mise_output(allowed);
        assert_eq!(plan["format"], "json", "{allowed:?}: {plan}");
    }
    for passthrough in [
        &["-n", "json_ok"][..],
        &["--dry-run", "json_ok"][..],
        &["-S", "json_ok"][..],
        &["--silent", "json_ok"][..],
        &["-o", "prefix", "json_ok"][..],
        &["--output=summary", "json_ok"][..],
    ] {
        assert!(
            mise_output(passthrough).is_null(),
            "expected null passthrough for {passthrough:?}"
        );
    }

    // 2. Multi-step (3-hop) `{{ usage.format }}` Tera facade and non-usage Tera unconditional facade
    let top_json = mise_output(&["top_facade"]);
    assert_eq!(top_json["format"], "json", "{top_json}");
    let top_text = mise_output(&["top_facade", "--format", "text"]);
    assert!(
        top_text.is_null(),
        "text format should not decode: {top_text}"
    );
    let tera_uncond = mise_output(&["tera_facade"]);
    assert_eq!(tera_uncond["format"], "json", "{tera_uncond}");

    // 3. Standalone `nus mise-output --decode` supports schema-backed YAML/TOML/NUON directly
    let schema = r#"{"type":"object","required":["at"],"properties":{"at":{"type":"integer","x-nu":{"type":"datetime","unit":"sec"}}}}"#;
    for (format, text) in [
        ("yaml", "at: 0\n"),
        ("toml", "at = 0\n"),
        ("nuon", "{at: 0}"),
    ] {
        let mut child = isolated_mise_command(dir, nus_exe)
            .args(["mise-output", "--decode"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({"schema": schema, "format": format, "lines": false, "text": text});
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{format}: {out:?}");
        let decoded = nuon::from_nuon(&String::from_utf8_lossy(&out.stdout), None).unwrap();
        assert!(
            matches!(decoded.get_data_by_key("at"), Some(NuValue::Date { .. })),
            "{format}: expected datetime, got {decoded:?}"
        );
    }

    // 4. End-to-end execution through `mise run` wrapper (`mise-run.nu`):
    //    Decoder::Pipeline, schema-backed YAML/TOML/NUON, typed error exit code 0 and 3, multi-step facade
    let run_caller = |body: &str| {
        let caller = dir.join("caller.nu");
        fs::write(&caller, format!("#!/usr/bin/env nus\n{body}\n")).unwrap();
        let out = isolated_mise_command(dir, nus_exe)
            .arg(&caller)
            .output()
            .unwrap();
        assert!(out.status.success(), "{body}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_eq!(
        run_caller("mise run pipe_kv | to json -r"),
        r#"[{"k":"a","v":"1"},{"k":"b","v":"2"}]"#
    );
    assert_eq!(run_caller("mise run yaml_out | get name"), "demo");
    let yaml_schema_plan = mise_output(&["yaml_schema"]);
    assert_eq!(yaml_schema_plan["format"], "yaml", "{yaml_schema_plan}");
    assert!(yaml_schema_plan["schema"].is_string(), "{yaml_schema_plan}");
    assert_eq!(
        run_caller("mise run yaml_schema | get at | describe"),
        "datetime"
    );
    let bad_caller = dir.join("caller_bad.nu");
    fs::write(
        &bad_caller,
        "#!/usr/bin/env nus\nmise run yaml_schema_bad\n",
    )
    .unwrap();
    let bad_yaml = isolated_mise_command(dir, nus_exe)
        .arg(&bad_caller)
        .output()
        .unwrap();
    assert!(
        !bad_yaml.status.success(),
        "invalid schema-backed YAML should fail: {bad_yaml:?}"
    );
    assert_eq!(run_caller("mise run toml_out | get at"), "0");
    assert_eq!(run_caller("mise run nuon_out | get at"), "0");
    assert_eq!(
        run_caller("mise run err_script | to json -r"),
        r#"{"_tag":"Ok","value":{"found":true}}"#
    );
    assert_eq!(
        run_caller("mise run err_script --fail | to json -r"),
        r#"{"_tag":"Err","error":{"_tag":"NotFound","data":{"id":42}}}"#
    );
    assert_eq!(run_caller("mise run top_facade | get step"), "3");
    assert_eq!(run_caller("mise run tera_facade | get env"), "ok");
}

#[test]
fn mise_host_plain_tera_template_fallback_and_shared_kind_arg() {
    if !has_mise_and_nu() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let tasks_dir = dir.join(".config/mise/tasks/demo");
    fs::create_dir_all(&tasks_dir).unwrap();

    fs::write(
        dir.join("mise.toml"),
        r#"[vars]
region = "eu-west-1"

[task_templates.with_tera]
usage = 'flag "--region <region>" default="{{ vars.region }}"'

[tasks."shared:kind"]
alias = "shared:alias"
file = "shared_provider.nu"
args = ["custom-kind"]
"#,
    )
    .unwrap();

    // Plain Tera template (no `include`, no KDL type annotations) resolves automatically via `mise tasks info --json`
    let tera_task = tasks_dir.join("deploy.nu");
    fs::write(
        &tera_task,
        r#"#!/usr/bin/env nus
#MISE extends="with_tera"
#USAGE arg "<target>"
$usage | to json -r
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&tera_task).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tera_task, perms).unwrap();
    }

    // Shared 2-arg provider module
    fs::write(
        dir.join("shared_provider.nu"),
        r#"export def lookup [kind: string, value: string]: nothing -> record<kind: string, id: string> {
    {kind: $kind, id: $value}
}
"#,
    )
    .unwrap();

    // Script referencing shared task type through its alias
    let consumer = dir.join("consumer.nu");
    fs::write(
        &consumer,
        r#"#!/usr/bin/env nus
#USAGE arg (shared:alias)"<item>"
$usage.args.item | to json -r
"#,
    )
    .unwrap();

    let nus_exe = Path::new(env!("CARGO_BIN_EXE_nus"));

    let deploy_out = isolated_mise_command(dir, nus_exe)
        .args([tera_task.to_str().unwrap(), "prod"])
        .output()
        .unwrap();
    assert!(deploy_out.status.success(), "{deploy_out:?}");
    let deploy_val: Value = serde_json::from_slice(&deploy_out.stdout).unwrap();
    assert_eq!(deploy_val["flags"]["region"], "eu-west-1");
    assert_eq!(deploy_val["args"]["target"], "prod");

    let consumer_out = isolated_mise_command(dir, nus_exe)
        .args([consumer.to_str().unwrap(), "alpha"])
        .output()
        .unwrap();
    assert!(consumer_out.status.success(), "{consumer_out:?}");
    let consumer_val: Value = serde_json::from_slice(&consumer_out.stdout).unwrap();
    assert_eq!(consumer_val["kind"], "shared:kind");
    assert_eq!(consumer_val["id"], "alpha");
}

#[test]
fn typed_mise_prelude_checks_known_fields_and_rejects_unknown_nested_fields() {
    let temp = tempfile::tempdir().unwrap();
    let ok_script = temp.path().join("ok.nu");
    let ok_source = r#"#!/usr/bin/env nus
{
    name: $mise.task.name
    root: $mise.project.root
    cfg: $mise.config_root
    env: $mise.mise_env
    var: $mise.vars.channel
    tool: $mise.tools.nu.version
}
"#;
    fs::write(&ok_script, ok_source).unwrap();

    let parse_with_prelude = |script: &Path, source: &str| -> Vec<String> {
        let (line, _) = nusage::prelude(script).unwrap();
        assert!(!line.contains('\n'), "prelude must be one line");
        assert!(line.contains("let mise: record<"), "{line}");
        let rest = source.split_once('\n').unwrap().1;
        let check = format!("{line}\n{rest}");
        let mut engine_state =
            nu_command::add_shell_command_context(nu_cmd_lang::create_default_context());
        engine_state.add_env_var(
            "PWD".into(),
            NuValue::string(script.parent().unwrap().to_string_lossy(), Span::unknown()),
        );
        let mut working_set = StateWorkingSet::new(&engine_state);
        nu_parser::parse(
            &mut working_set,
            Some(&script.to_string_lossy()),
            check.as_bytes(),
            false,
        );
        working_set
            .parse_errors
            .iter()
            .map(|e| format!("{e:?}"))
            .collect()
    };

    assert_eq!(
        parse_with_prelude(&ok_script, ok_source),
        Vec::<String>::new()
    );

    let bad_script = temp.path().join("bad.nu");
    let bad_source = "#!/usr/bin/env nus\ndef takes-int [x: int] { $x }\ntakes-int $mise\n";
    fs::write(&bad_script, bad_source).unwrap();
    let errors = parse_with_prelude(&bad_script, bad_source);
    assert!(
        errors.iter().any(|e| {
            e.contains("TypeMismatch")
                && e.contains("Int")
                && e.contains("Record")
                && e.contains("\"task\"")
                && e.contains("\"config_root\"")
        }),
        "expected typed `record<...>` mismatch for `takes-int $mise`, got {errors:#?}"
    );
}
