//! End-to-end integration tests for `nusage::plan` (`nus plan`):
//!
//! - workspace `.usage.kdl` `nusage-effect` auto-discovery
//! - side-effect-free `#USAGE` argument parsing into `$usage`
//! - Phase A static effect/authority/tool-graph audit + Phase B partial evaluation & residualization
//! - Draft 2020-12 JSON Schema conformance against `schemas/plan-report.schema.json`

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use nusage::{
    AnalysisKind, EffectStatus, MiseContext, MiseTaskContext, PlanOptions, parse_context_json,
    plan, validate,
};
use serde_json::json;

#[test]
fn plan_routes_usage_args_discovers_kdl_effects_and_matches_schema() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".config/mise/conf.d/demo")).unwrap();
    std::fs::create_dir_all(dir.join(".config/mise/tasks/demo")).unwrap();

    std::fs::write(
        dir.join(".config/mise/conf.d/demo.toml"),
        "[tools]\ndemo = \"1.0.0\"\nmergiraf = \"0.16.0\"\n",
    )
    .unwrap();
    let demo_spec = dir.join(".config/mise/conf.d/demo/demo.usage.kdl");
    std::fs::write(
        &demo_spec,
        r#"name "demo"
bin "demo"
nusage-effect "observe" authority="store:demo"
cmd "export" help="Export snapshot" {
    flag "--file <path>" help="Output path"
    nusage-effect "observe" authority="store:demo" writes="flag:--file"
}
"#,
    )
    .unwrap();

    let script = dir.join(".config/mise/tasks/demo/run.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#MISE description="Demo task"
#USAGE flag "--live" help="Query external store"
#USAGE flag "--out <file>" default="out.edn" help="Destination file"

if $usage.flags.live {
    demo export --file $usage.flags.out
} else {
    mergiraf merge a.kdl b.kdl c.kdl -o $usage.flags.out
}
"#,
    )
    .unwrap();

    let ctx = MiseContext {
        workspace_root: Some(dir.clone()),
        selected_tools: BTreeMap::from([
            ("demo".into(), "1.0.0".into()),
            ("mergiraf".into(), "0.16.0".into()),
        ]),
        usage_specs: vec![demo_spec],
        ..Default::default()
    };

    // 1. Offline mode (--live omitted -> false): prunes `demo export` and refines observe -> workspace (writes merged.kdl)!
    let report_offline = plan(
        &script,
        &PlanOptions {
            cli_args: vec!["--out".into(), "merged.kdl".into()],
            context: Some(ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        report_offline.schema_version,
        nusage::PLAN_REPORT_SCHEMA_VERSION
    );
    assert_eq!(report_offline.schema_version, 3);
    assert_eq!(report_offline.static_audit.verdict, "observe");
    assert_eq!(report_offline.partial_eval.verdict, "workspace");
    assert_eq!(report_offline.analysis.kind, AnalysisKind::Closed);
    assert_eq!(
        report_offline.analysis.effect_status,
        EffectStatus::Effectful
    );
    assert!(!report_offline.analysis.pure);
    assert_eq!(report_offline.partial_eval.pruned_branches, 1);
    assert_eq!(
        report_offline.partial_eval.concrete_reads,
        vec!["a.kdl", "b.kdl", "c.kdl"]
    );
    assert_eq!(
        report_offline.partial_eval.concrete_writes,
        vec!["merged.kdl"]
    );
    assert_eq!(
        report_offline.partial_eval.concrete_tools,
        std::collections::BTreeMap::from([("mergiraf".into(), "0.16.0".into())])
    );
    assert_eq!(
        report_offline.partial_eval.residual_script,
        "#MISE tools={mergiraf=\"0.16.0\"}\n#MISE sources=[\"a.kdl\", \"b.kdl\", \"c.kdl\"]\n#MISE outputs=[\"merged.kdl\"]\nmergiraf merge a.kdl b.kdl c.kdl -o merged.kdl"
    );
    assert!(report_offline.partial_eval.residual_parses);

    // 2. Live mode (--live): selects `demo export` with store:demo authority and --file binding!
    let report_live = plan(
        &script,
        &PlanOptions {
            cli_args: vec!["--live".into(), "--out".into(), "snap.edn".into()],
            context: Some(ctx),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report_live.partial_eval.verdict, "observe");
    assert_eq!(report_live.analysis.kind, AnalysisKind::Closed);
    assert_eq!(report_live.analysis.effect_status, EffectStatus::Effectful);
    assert!(!report_live.analysis.pure);
    assert_eq!(report_live.partial_eval.concrete_writes, vec!["snap.edn"]);
    assert_eq!(
        report_live.partial_eval.concrete_tools,
        std::collections::BTreeMap::from([("demo".into(), "1.0.0".into())])
    );
    assert_eq!(
        report_live.partial_eval.residual_script,
        "#MISE tools={demo=\"1.0.0\"}\n#MISE outputs=[\"snap.edn\"]\ndemo export --file snap.edn"
    );
    assert!(report_live.partial_eval.residual_parses);

    // 3. Validate JSON output against Draft 2020-12 `plan-report.schema.json`.
    let schema = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/plan-report.schema.json");
    let report_path = dir.join("report.json");
    std::fs::write(
        &report_path,
        serde_json::to_string_pretty(&report_live).unwrap(),
    )
    .unwrap();
    let findings = validate(&schema, &[report_path], false).unwrap();
    assert!(findings.is_empty(), "schema findings: {findings:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_matches_plan_schema(
    report: &nusage_nu::plan::PlanReport,
    dir: &std::path::Path,
    name: &str,
) {
    let schema = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/plan-report.schema.json");
    let report_path = dir.join(format!("{name}.json"));
    std::fs::write(&report_path, serde_json::to_string_pretty(report).unwrap()).unwrap();
    let findings = validate(&schema, &[report_path], false).unwrap();
    assert!(findings.is_empty(), "{name} schema findings: {findings:?}");
}

#[test]
fn requirement_discharge_closes_analysis_without_erasing_external_effects() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-req-eff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".config/mise/conf.d/gh")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();

    std::fs::write(
        dir.join(".config/mise/conf.d/tools.toml"),
        "[tools]\ngh = \"2.70.0\"\n",
    )
    .unwrap();
    let gh_spec = dir.join(".config/mise/conf.d/gh/gh.usage.kdl");
    std::fs::write(
        &gh_spec,
        r#"name "gh"
bin "gh"
cmd "pr" {
    nusage-require "credential:github" env="GH_TOKEN" help="GitHub API token"
    cmd "list" {
        nusage-effect "observe" authority="network"
    }
}
"#,
    )
    .unwrap();
    let script = dir.join("scripts/prs.nu");
    std::fs::write(&script, "#!/usr/bin/env nus\ngh pr list\n").unwrap();

    let gh_ctx = MiseContext {
        workspace_root: Some(dir.clone()),
        selected_tools: BTreeMap::from([("gh".into(), "2.70.0".into())]),
        usage_specs: vec![gh_spec],
        ..Default::default()
    };

    // 1. Without credential capability or GH_TOKEN: Open + Effectful, NOT Pure.
    let rep_open = plan(
        &script,
        &PlanOptions {
            context: Some(gh_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_open.analysis.kind, AnalysisKind::Open);
    assert_eq!(rep_open.analysis.effect_status, EffectStatus::Effectful);
    assert!(!rep_open.analysis.pure);
    assert!(
        rep_open
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "credential:github")
    );
    assert_eq!(rep_open.analysis.remaining_effects.len(), 1);
    assert_eq!(
        rep_open.analysis.remaining_effects[0].operation,
        "observe:network:gh pr list"
    );
    assert_matches_plan_schema(&rep_open, &dir, "open-effectful");

    // 2. Supplying `credential:github` discharges the requirement (Open -> Closed),
    //    while the network effect REMAINS intact (Effectful, pure == false)!
    let rep_closed = plan(
        &script,
        &PlanOptions {
            capabilities: vec!["credential:github".into()],
            context: Some(gh_ctx),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_closed.analysis.kind, AnalysisKind::Closed);
    assert_eq!(rep_closed.analysis.effect_status, EffectStatus::Effectful);
    assert!(!rep_closed.analysis.pure);
    assert!(rep_closed.analysis.still_requires.is_empty());
    assert_eq!(rep_closed.analysis.remaining_effects.len(), 1);
    assert_matches_plan_schema(&rep_closed, &dir, "closed-effectful");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_mise_context_preserves_public_task_and_template_binding_separately_from_helper() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-mise-ctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".config/review")).unwrap();

    let helper = dir.join(".config/review/criterion.nu");
    std::fs::write(
        &helper,
        r#"#!/usr/bin/env nus
#USAGE arg "<question>"
#USAGE flag "--format <fmt>" default="nuon"
mergiraf merge a.toml b.toml c.toml -o out.toml
"#,
    )
    .unwrap();

    // Parse raw `mise tasks info --json` shape directly via `parse_context_json`.
    let findings_json = json!({
        "name": "review:architecture:criterion:findings",
        "tags": ["ownership", "essential"],
        "source": dir.join(".config/mise/config.review.toml").to_string_lossy(),
        "config_sources": [dir.join(".config/mise/config.review.toml").to_string_lossy()],
        "dir": dir.to_string_lossy(),
        "file": null,
        "run": [
            "nus .config/review/criterion.nu --format={{ usage.format | quote }} -- {{ vars.question | quote }}"
        ],
        "usage_spec": {
            "name": "review:architecture:criterion:findings",
            "bin": "review:architecture:criterion:findings",
            "unknown_flags": null,
            "cmd": {
                "name": "review:architecture:criterion:findings",
                "args": [],
                "flags": [
                    {
                        "name": "format",
                        "usage": "--format <format>",
                        "long": ["format"],
                        "arg": {
                            "name": "format",
                            "usage": "<format>",
                            "required": true,
                            "choices": {
                                "choices": ["nu", "nuon", "yaml"]
                            }
                        },
                        "default": ["nu"]
                    },
                    {
                        "name": "packet-dir",
                        "usage": "--packet-dir <directory>",
                        "long": ["packet-dir"],
                        "arg": {
                            "name": "directory",
                            "usage": "<directory>",
                            "required": true
                        },
                        "default": [""]
                    }
                ]
            }
        }
    });
    let mut findings_ctx = parse_context_json(&findings_json.to_string()).unwrap();
    assert!(findings_ctx.active_profiles.is_empty());
    let mut in_ci = findings_json.clone();
    in_ci["mise_env"] = json!("ci,test");
    let in_ci = parse_context_json(&in_ci.to_string()).unwrap();
    assert_eq!(in_ci.active_profiles, ["ci", "test"]);
    findings_ctx.active_profiles = vec!["review.architecture".into()];
    findings_ctx
        .selected_tools
        .insert("mergiraf".into(), "0.16.0".into());

    // Valid control: `review:architecture:criterion:findings --format=nuon` with its own context.
    // Preserves public task identity and authoritative Usage bindings without scraping `run`.
    let report = plan(
        std::path::Path::new("review:architecture:criterion:findings"),
        &PlanOptions {
            cli_args: vec!["--format=nuon".into()],
            context: Some(findings_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(
        report.call.public_task.as_deref(),
        Some("review:architecture:criterion:findings")
    );
    assert_eq!(report.call.tags, vec!["ownership", "essential"]);
    assert_eq!(report.call.helper_script, None);
    assert_eq!(report.call.bound_arguments["flags"]["format"], "nuon");
    assert_eq!(report.call.bound_arguments["flags"]["packet_dir"], "");
    assert_eq!(report.context.active_profiles, vec!["review.architecture"]);
    assert!(
        report
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "mise:run-expansion"),
        "expected explicit mise:run-expansion requirement: {:?}",
        report.analysis.still_requires
    );
    assert_eq!(report.analysis.kind, AnalysisKind::Unsupported);
    assert_eq!(report.analysis.effect_status, EffectStatus::Unknown);
    assert_eq!(report.partial_eval.verdict, "unknown");
    assert!(!report.analysis.pure);
    assert_matches_plan_schema(&report, &dir, "mise-context-task");

    // Finding 3 regression: `--nonexistent` and invalid choice must be rejected by Usage BEFORE
    // presenting any bound arguments!
    let err_nonexistent = plan(
        std::path::Path::new("review:architecture:criterion:findings"),
        &PlanOptions {
            cli_args: vec!["--nonexistent".into()],
            context: Some(findings_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_nonexistent.message.contains("invalid arguments")
            && err_nonexistent.message.contains("--nonexistent"),
        "expected Usage rejection for --nonexistent, got: {err_nonexistent}"
    );

    let err_bad_fmt = plan(
        std::path::Path::new("review:architecture:criterion:findings"),
        &PlanOptions {
            cli_args: vec!["--format=xml".into()],
            context: Some(findings_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_bad_fmt.message.contains("invalid arguments")
            && err_bad_fmt.message.contains("Invalid choice"),
        "expected Usage choice rejection for --format=xml, got: {err_bad_fmt}"
    );

    // Finding 3 regression: `review:review:outcome` valid (`pass`) vs missing arg vs invalid choice!
    let outcome_json = json!({
        "name": "review:review:outcome",
        "dir": dir.to_string_lossy(),
        "file": null,
        "run": [
            "{% if usage.observation == \"pass\" %}exit 0{% else %}exit 1{% endif %}"
        ],
        "usage_spec": {
            "name": "review:review:outcome",
            "bin": "review:review:outcome",
            "unknown_flags": "error",
            "cmd": {
                "name": "review:review:outcome",
                "args": [
                    {
                        "name": "observation",
                        "usage": "<observation>",
                        "required": true,
                        "choices": {
                            "choices": ["pass", "fail", "escalate", "incomplete", "unchanged", "uncovered"]
                        }
                    }
                ],
                "flags": []
            }
        }
    });
    let outcome_ctx = parse_context_json(&outcome_json.to_string()).unwrap();

    let rep_outcome_pass = plan(
        std::path::Path::new("review:review:outcome"),
        &PlanOptions {
            cli_args: vec!["pass".into()],
            context: Some(outcome_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        rep_outcome_pass.call.public_task.as_deref(),
        Some("review:review:outcome")
    );
    assert_eq!(
        rep_outcome_pass.call.bound_arguments["args"]["observation"],
        "pass"
    );
    assert_eq!(rep_outcome_pass.analysis.kind, AnalysisKind::Unsupported);
    assert_eq!(
        rep_outcome_pass.analysis.effect_status,
        EffectStatus::Unknown
    );

    let err_missing_obs = plan(
        std::path::Path::new("review:review:outcome"),
        &PlanOptions {
            cli_args: vec![],
            context: Some(outcome_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_missing_obs.message.contains("invalid arguments")
            && err_missing_obs.message.contains("Missing required arg"),
        "expected Missing required arg for review:review:outcome, got: {err_missing_obs}"
    );

    let err_bad_obs = plan(
        std::path::Path::new("review:review:outcome"),
        &PlanOptions {
            cli_args: vec!["no-such-verdict".into()],
            context: Some(outcome_ctx),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_bad_obs.message.contains("invalid arguments")
            && err_bad_obs.message.contains("Invalid choice"),
        "expected Invalid choice for no-such-verdict, got: {err_bad_obs}"
    );

    // Finding 4 regression: requesting `review:architecture:criterion:findings` with
    // `review:architecture:criterion:authority`'s context (same helper) MUST diagnose mismatch!
    let mut authority_json = findings_json.clone();
    authority_json["name"] = json!("review:architecture:criterion:authority");
    authority_json["usage_spec"]["name"] = json!("review:architecture:criterion:authority");
    authority_json["usage_spec"]["bin"] = json!("review:architecture:criterion:authority");
    let authority_ctx = parse_context_json(&authority_json.to_string()).unwrap();

    let err_mismatch = plan(
        std::path::Path::new("review:architecture:criterion:findings"),
        &PlanOptions {
            cli_args: vec!["--format=nuon".into()],
            context: Some(authority_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_mismatch.message.contains("context task mismatch")
            && err_mismatch
                .message
                .contains("review:architecture:criterion:findings")
            && err_mismatch
                .message
                .contains("review:architecture:criterion:authority"),
        "expected explicit context task mismatch diagnostic, got: {err_mismatch}"
    );

    // Requesting the direct helper file with a run-backed task context must also diagnose mismatch.
    let err_file_vs_run = plan(
        &helper,
        &PlanOptions {
            cli_args: vec!["q1".into()],
            context: Some(authority_ctx),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_file_vs_run.message.contains("context task mismatch"),
        "expected context mismatch for direct helper + run-backed task, got: {err_file_vs_run}"
    );

    // Direct helper file with missing required `<question>` must also be rejected by Usage!
    let err_direct_missing = plan(&helper, &PlanOptions::default()).unwrap_err();
    assert!(
        err_direct_missing.message.contains("invalid arguments")
            && err_direct_missing.message.contains("Missing required arg"),
        "expected Usage rejection on direct script with missing arg, got: {err_direct_missing}"
    );

    // File-backed task via explicit `MiseContext` preserves public task separately from helper.
    let file_ctx = MiseContext {
        task: Some(MiseTaskContext {
            name: "review:file:task".into(),
            tags: vec!["custom".into()],
            dir: Some(dir.clone()),
            file: Some(PathBuf::from(".config/review/criterion.nu")),
            ..Default::default()
        }),
        selected_tools: BTreeMap::from([("mergiraf".into(), "0.16.0".into())]),
        ..Default::default()
    };
    let rep_file = plan(
        std::path::Path::new("review:file:task"),
        &PlanOptions {
            cli_args: vec!["q1".into()],
            context: Some(file_ctx.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        rep_file.call.public_task.as_deref(),
        Some("review:file:task")
    );
    assert_eq!(
        rep_file
            .call
            .helper_script
            .as_deref()
            .map(std::path::Path::new),
        Some(helper.as_path())
    );
    assert_eq!(rep_file.analysis.kind, AnalysisKind::Closed);
    assert_eq!(rep_file.analysis.effect_status, EffectStatus::Effectful);
    assert!(!rep_file.analysis.pure);
    assert_eq!(rep_file.partial_eval.verdict, "workspace");
    assert_matches_plan_schema(&rep_file, &dir, "mise-context-file-task");

    // Passing the matching file path with its own file-backed task context succeeds too.
    let rep_file_by_path = plan(
        &helper,
        &PlanOptions {
            cli_args: vec!["q1".into()],
            context: Some(file_ctx),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        rep_file_by_path.call.public_task.as_deref(),
        Some("review:file:task")
    );
    assert_eq!(
        rep_file_by_path
            .call
            .helper_script
            .as_deref()
            .map(std::path::Path::new),
        Some(helper.as_path())
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn planner_soundness_counterexample_regressions_and_strict_cli() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-regressions-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib")).unwrap();

    // Shared `lib/ctx.nu` reading `$env.MISE_TASK_NAME` and `lib/helper.nu` using `$in` (`Expr::Collect`),
    // `do $compute`, `view source`, `^nu`, and `mv`.
    std::fs::write(
        dir.join("lib/ctx.nu"),
        r#"def main [] {
    if ($env.MISE_TASK_NAME? | is-empty) { error make {msg: "missing task"} }
    { task: $env.MISE_TASK_NAME }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("lib/helper.nu"),
        r#"export def replay [prog: path] {
    ^nu -n $prog --format nuon
}
export def materialize [dest: path, compute: closure] {
    let data = $in
    let src = (view source $compute)
    let res = ($data | do $compute)
    $src | save --force "staged.tmp"
    mv --force "staged.tmp" $dest
}
"#,
    )
    .unwrap();

    // Counterexample 4 pattern: executing an unknown program via `^nu` must stay Unknown/Unsupported.
    let replay_script = dir.join("replay.nu");
    std::fs::write(
        &replay_script,
        r#"#!/usr/bin/env nus
#USAGE arg "<program>"
#USAGE flag "--format <fmt>" default="yaml"
use lib/helper.nu
let result = (helper replay $usage.args.program)
match $usage.flags.format {
    yaml => { $result | to yaml }
    _ => { $result | to nuon }
}
"#,
    )
    .unwrap();
    let rep_replay = plan(
        &replay_script,
        &PlanOptions {
            cli_args: vec!["example.nu".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_replay.analysis.kind, AnalysisKind::Unsupported);
    assert_eq!(rep_replay.analysis.effect_status, EffectStatus::Unknown);
    assert!(!rep_replay.analysis.pure);
    assert_matches_plan_schema(&rep_replay, &dir, "replay");

    // Counterexample 5 pattern: `run lib/ctx.nu` + unresolved return value must NOT become empty pure!
    let criterion_script = dir.join("criterion.nu");
    std::fs::write(
        &criterion_script,
        r#"#!/usr/bin/env nus
#USAGE arg "<q>"
let ctx = (run lib/ctx.nu)
$"($ctx.task):($usage.args.q)"
"#,
    )
    .unwrap();
    let rep_crit = plan(
        &criterion_script,
        &PlanOptions {
            cli_args: vec!["q1".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_crit.analysis.kind, AnalysisKind::Unsupported);
    assert!(!rep_crit.analysis.pure);
    assert!(
        rep_crit
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "env:MISE_TASK_NAME"),
        "expected env:MISE_TASK_NAME requirement: {:?}",
        rep_crit.analysis.still_requires
    );
    assert_matches_plan_schema(&rep_crit, &dir, "criterion");

    // Counterexample 2 & 6 pattern: pipeline into `$in`-collecting helper with `save`, `mv`, `do`, `view source`.
    let scale_script = dir.join("scale.nu");
    std::fs::write(
        &scale_script,
        r#"#!/usr/bin/env nus
#USAGE arg "<id>"
use lib/helper.nu
open "data.nuon" | helper materialize $"residuals/($usage.args.id).nu" {|x| $x }
"#,
    )
    .unwrap();
    let rep_scale = plan(
        &scale_script,
        &PlanOptions {
            cli_args: vec!["example".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_scale.analysis.kind, AnalysisKind::Unsupported);
    assert_eq!(rep_scale.analysis.effect_status, EffectStatus::Unknown);
    assert!(!rep_scale.analysis.pure);
    assert!(
        rep_scale
            .partial_eval
            .concrete_reads
            .contains(&"data.nuon".to_string())
    );
    assert!(
        rep_scale
            .partial_eval
            .concrete_writes
            .contains(&"residuals/example.nu".to_string()),
        "expected concrete write residuals/example.nu, got {:?}",
        rep_scale.partial_eval.concrete_writes
    );
    assert!(
        rep_scale.diagnostics.iter().any(|d| d.level == "error"),
        "expected blocking error diagnostic: {:?}",
        rep_scale.diagnostics
    );
    assert_matches_plan_schema(&rep_scale, &dir, "scale");

    // Verify CLI `nus plan --strict` exits non-zero on every unsupported script AND handles
    // `--input-json null` cleanly!
    let nus_exe = PathBuf::from(env!("CARGO_BIN_EXE_nus"));
    for s in [&replay_script, &criterion_script, &scale_script] {
        let out = Command::new(&nus_exe)
            .args(["plan", "--strict"])
            .arg(s)
            .args(["--", "arg1"])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected --strict to fail on {}:\n{}",
            s.display(),
            String::from_utf8_lossy(&out.stdout)
        );
    }

    let nullable = dir.join("nullable.nu");
    std::fs::write(
        &nullable,
        "#!/usr/bin/env nus\n#NUSAGE nusage-input (\"oneof<int, nothing>\")\"v\" required=#true\nif $in == null { 10 } else { $in }\n",
    )
    .unwrap();
    let out_null = Command::new(&nus_exe)
        .args(["plan", "--strict", "--input-json", "null"])
        .arg(&nullable)
        .output()
        .unwrap();
    assert!(
        out_null.status.success(),
        "expected --strict --input-json null to succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_null.stdout),
        String::from_utf8_lossy(&out_null.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out_null.stdout).unwrap();
    assert_eq!(parsed["call"]["pipeline_input"]["state"], "present");
    assert_eq!(parsed["call"]["pipeline_input"]["value"], json!(null));
    assert_eq!(parsed["analysis"]["pure"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

/// `nu` knows `$nu` when it parses a script, so a constant and a default can use it, as `std/util` does.
/// A plan has none of its values, which are those of this machine and of `nus`, and not of the run.
#[test]
fn a_plan_keeps_what_comes_from_nu_open() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-nu-const-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("host.nu"),
        "export const exe = $nu.current-exe\nexport def show [--exe = $nu.current-exe] { print $exe }\nexport def show-exe [] { print $exe }\n",
    )
    .unwrap();
    for name in ["one.nu", "two.nu"] {
        std::fs::write(dir.join(name), "export def first [] { 'module' }\n").unwrap();
    }
    let script = dir.join("script.nu");
    let report = |source: &str| {
        std::fs::write(&script, format!("#!/usr/bin/env nus\n{source}\n")).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg("check")
            .arg(&script)
            .output()
            .unwrap();
        assert!(out.status.success(), "{source}: {out:?}");
        plan(&script, &PlanOptions::default()).unwrap()
    };
    for (source, residual) in [
        ("use std *\nprint ok", "print ok"),
        // `nu` has this one with its `sqlite` feature.
        ("use std-rfc/kv *\nprint ok", "print ok"),
        ("use std/util [null_device ellie]\nprint ok", "print ok"),
        (
            "def main [--exe = $nu.current-exe] { if $exe =~ 'nus$' { print is-nus } else { print is-nu } }",
            "if (($nu.current-exe) =~ 'nus$') { print is-nus } else { print is-nu }",
        ),
        ("use host.nu *\nshow", "print $nu.current-exe"),
    ] {
        let report = report(source);
        let text = &report.partial_eval.residual_script;
        assert_eq!(
            report.analysis.kind,
            AnalysisKind::Closed,
            "{source}: {:?}",
            report.diagnostics
        );
        assert!(text.contains(residual), "{source}: {text}");
    }
    // A name in the source of a value can mean something else where the value is read, and a file that `$nu` names isn't read.
    std::fs::write(dir.join("temp.nu"), "export def loaded [] { 1 }\n").unwrap();
    let temp = dir.strip_prefix(std::env::temp_dir()).unwrap();
    let by_host = format!(
        "use ($nu.temp-dir | path join {:?}) *\nloaded",
        temp.join("temp.nu")
    );
    for source in [
        "use host.nu [exe]\nprint $exe",
        "use host.nu *\nconst exe = $nu.temp-dir\nshow-exe",
        "const home = $nu.home-dir\nif $home == '/x' { rm a } else { rm b }",
        "const dir = $nu.temp-dir\ndef clean [] { rm $dir }\nlet dir = $nu.home-dir\nclean",
        "const dir = $nu.temp-dir\ndef clean [--dir = $dir] { rm $dir }\nlet dir = $nu.home-dir\nclean",
        // The name of a file that is already loaded.
        "def first [] { 'mine' }\nuse one.nu\nconst f = if $nu.pid > 0 { 'one.nu' } else { 'two.nu' }\nuse $f *\nif (first) == mine { rm a } else { rm b }",
        by_host.as_str(),
    ] {
        let report = report(source);
        assert_eq!(
            report.analysis.kind,
            AnalysisKind::Unsupported,
            "{source}: {}",
            report.partial_eval.residual_script
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A generated module calls its program through a private helper, which isn't the program of nus.
#[test]
fn a_call_of_a_generated_module_is_one_of_its_program() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-module-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("script.nu");
    std::fs::write(&script, "#!/usr/bin/env nus\nrepo describe -m [a b]\n").unwrap();
    let module = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/binary-everyday/expected/repo.nu");
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("NUS_MODULES", format!("{{repo: {module:?}}}"))
        .args(["plan", "--residual"])
        .arg(&script)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let residual = String::from_utf8(out.stdout).unwrap();
    assert!(!residual.contains("nus argv"), "{residual}");
    assert!(residual.contains("^repo describe"), "{residual}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A residual has the bodies of blocks that always run, helpers and called scripts where they are used.
/// It has to print what the script does, or the plan says that it can't.
#[test]
fn a_residual_prints_what_the_script_does() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-output-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, source) in [
        ("child.nu", "let at = $nu.temp-dir\nprint $at"),
        (
            "early.nu",
            "if ($nu.temp-dir | path exists) { print early; return }\nprint late",
        ),
        (
            "both.nu",
            "if ($nu.temp-dir | path exists) { print early; return } else { return 4 }",
        ),
        (
            "main.nu",
            "def main [] { if ($nu.temp-dir | path exists) { print early; return }; print late }",
        ),
        (
            "known.nu",
            "for i in [1 2] { print $i }\nprint a\nprint a\nlet ok = true",
        ),
        ("value.nu", "let at = $nu.temp-dir\nprint $at\nreturn 5"),
    ] {
        std::fs::write(dir.join(name), format!("#!/usr/bin/env nus\n{source}\n")).unwrap();
    }
    let print = |command: &mut Command| {
        let out = command.current_dir(&dir).output().unwrap();
        assert!(out.status.success(), "{command:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let join = "def join [x] { let out = ($nu.temp-dir | path join $x); return $out }";
    let maybe =
        "def maybe [x] { if ($nu.temp-dir | path exists) { print $x; return 1 }; print no }";
    std::thread::scope(|threads| {
        for (index, source) in [
            // Another variable with the name of one outside.
            "let at = $nu.home-dir\nif true { let at = $nu.temp-dir; print $at }\nprint done",
            "let at = $nu.home-dir\nlet at = $nu.temp-dir\nprint $at",
            "let at = $nu.home-dir\nif $at == a { let at = $nu.temp-dir; print $at }\nprint $at",
            "let at = $nu.home-dir\n[1 2] | each {|at| $at } | print\nprint $at",
            "def show [x] { print $x; let at = $nu.temp-dir; print $at }\nlet at = $nu.home-dir\nshow $at",
            "let at = $nu.home-dir\nrun child.nu\nprint $at",
            // The last statement of a body.
            "run child.nu",
            "for i in [1 2] { print $nu.temp-dir $i }",
            "for i in [1 2] { let at = $nu.temp-dir; print $at $i }",
            "for i in [1 2] { $nu.temp-dir | path join a }",
            "def f [] { for i in [1 2] { print $nu.temp-dir $i } }\nlet x = f\nprint $x",
            "def f [x] { print $x; return $x }\nlet r = f 3\nprint $r",
            // A `return` ends only the helper or the called script.
            &format!("{join}\nprint (join a) (join b)"),
            &format!("let out = $nu.home-dir\n{join}\nprint $out (join a)"),
            &format!("{maybe}\nmaybe a\nmaybe b\nprint end"),
            "def f [] { for x in [$nu.temp-dir b] { if ($x | path exists) { return $x } }; print no }\nf\nprint end",
            "run early.nu\nprint end",
            "run both.nu\nprint end",
            "run main.nu\nprint end",
            "run known.nu\nprint end",
            "run value.nu\nprint end",
            "let at = $nu.home-dir\nlet value = run value.nu\nprint $at $value",
            // Two statements that look the same.
            "for i in [1 2] { print a; print a }",
            "def f [] { print a; print a }\nf",
            "def f [x] { print $x; return $x }\nprint (f 3)",
            &format!("{maybe}\ndef twice [] {{ maybe a; maybe a }}\ntwice\nprint end"),
            // A row condition has a variable of its own.
            "let k = $nu.temp-dir\nprint ([{name: a} {name: $k}] | where name == $k | length)",
            "def size [] { let n = ($nu.temp-dir | str length); return $n }\nmut n = 0\nif (size) > 2 { $n = 2 }\nprint $n",
            "let it = $nu.temp-dir\nprint ([$nu.temp-dir b] | where $it == b | length) $it",
        ]
        .into_iter()
        .enumerate()
        {
            let source = source.to_string();
            let (dir, print) = (&dir, &print);
            threads.spawn(move || {
                let script = dir.join(format!("script{index}.nu"));
                std::fs::write(&script, format!("#!/usr/bin/env nus\n{source}\n")).unwrap();
                let report = plan(&script, &PlanOptions::default()).unwrap();
                let residual = &report.partial_eval.residual_script;
                assert_eq!(
                    report.analysis.kind,
                    AnalysisKind::Closed,
                    "{source}: {:?}",
                    report.analysis.unsupported_reasons
                );
                let expected = print(Command::new(env!("CARGO_BIN_EXE_nus")).arg(&script));
                let printed = print(Command::new("nu").args(["-n", "-c", residual]));
                assert_eq!(printed, expected, "{source}\n---\n{residual}");
            });
        }
    });
    let script = dir.join("script.nu");
    for source in [
        "let at = $nu.home-dir\nif true { let at = $nu.temp-dir; print $at }\nprint $at",
        "def show [x] { let at = $nu.temp-dir; print $x $at }\nlet at = $nu.home-dir\nshow $at",
        "for at in (ls | get name) { if true { let at = $nu.temp-dir; print $at }; print $at }",
        "def count [x] { let out = (ls | length) + $x; return $out }\nprint (count 1) (count 2)",
        "def next [] { let n = (^echo 5 | into int); return $n }\nmut n = 0\n$n = (next)\nprint $n",
        "def has [k] { [$nu.temp-dir x] | where $it == $k | length }\n[x y] | each {|it| has $it } | str join , | print",
        "def has [k] { [[name]; [x]] | where name == $k | length }\n[x y] | each {|it| has $it } | str join , | print",
    ] {
        std::fs::write(&script, format!("#!/usr/bin/env nus\n{source}\n")).unwrap();
        let report = plan(&script, &PlanOptions::default()).unwrap();
        assert!(
            report
                .analysis
                .unsupported_reasons
                .iter()
                .any(|reason| reason.starts_with("two variables have the name")),
            "{source}: {:?}\n{}",
            report.analysis.unsupported_reasons,
            report.partial_eval.residual_script
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Nushell reads on after an error, so the commands it found aren't what the script does.
#[test]
fn a_script_that_does_not_parse_is_an_error() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-syntax-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("script.nu");
    for (source, line) in [
        ("print \"~/x\n", 2),
        ("print a\nlet x = (\n", 3),
        ("print a\nprint $typo\n", 3),
    ] {
        std::fs::write(&script, format!("#!/usr/bin/env nus\n{source}")).unwrap();
        let report = plan(&script, &PlanOptions::default()).unwrap();
        assert_ne!(report.analysis.kind, AnalysisKind::Closed, "{source}");
        assert!(!report.analysis.pure, "{source}");
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.level == "error" && d.code == "nu_parse_error" && d.line == line),
            "{source}: {:?}",
            report.diagnostics
        );
        assert_matches_plan_schema(&report, &dir, "syntax");
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict"])
            .arg(&script)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{source}: {out:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn mise_binding_accepts_a_selected_field_without_a_process_environment() {
    let ctx = parse_context_json(r#"{"vars":{"channel":"preview"}}"#).unwrap();
    let report = nusage_nu::plan::plan_script(&nusage_nu::plan::PlanInput {
        source: "$mise.vars.channel".into(),
        context: Some(ctx),
        ..Default::default()
    });
    assert_eq!(report.analysis.kind, AnalysisKind::Closed);
    assert_eq!(report.partial_eval.residual_script.trim(), r#""preview""#);
    for rejected in [
        r#"{"env":{}}"#,
        r#"{"env":{"MISE_TASK_NAME":42}}"#,
        r#"{"env":{"MISE_GITHUB_TOKEN":"sensitive"}}"#,
    ] {
        let err = parse_context_json(rejected).unwrap_err();
        assert!(!err.contains("sensitive"));
    }
}

#[test]
fn mise_binding_preserves_native_tool_keys_and_execution_fields() {
    let tools = json!({"github:owner/tool": {"version": "0.1.1"}, "a b": {"version": "stable"}});
    let ctx = json!({
        "tools": tools, "config_root": "/root", "mise_env": ["work"],
        "env": {
            "MISE_CONFIG_ROOT": "/root/child", "MISE_TASK_NAME": "//child:status",
            "MISE_AFFECTED": "1", "MISE_AFFECTED_BASE": "base", "MISE_AFFECTED_HEAD": "head",
            "MISE_ENV": "work", "MISE_ENV_FILE": "work.env"
        }
    });
    let report = nusage_nu::plan::plan_script(&nusage_nu::plan::PlanInput {
        source: "{tools: $mise.tools, root: $mise.config_root, task: $mise.task.name, affected: $mise.affected, profile: $mise.env, profiles: $mise.mise_env}".into(),
        context: Some(parse_context_json(&ctx.to_string()).unwrap()),
        ..Default::default()
    });
    assert_eq!(
        report.analysis.kind,
        AnalysisKind::Closed,
        "{:?}",
        report.diagnostics
    );
    let record = nuon::from_nuon(report.partial_eval.residual_script.trim(), None).unwrap();
    let expected = nuon::from_nuon(
        r#"{
        tools: {"github:owner/tool": {version: "0.1.1"}, "a b": {version: stable}},
        root: "/root/child",
        task: "//child:status",
        affected: {value: "1", base: base, head: head},
        profile: {value: work, file: "work.env"},
        profiles: [work]
    }"#,
        None,
    )
    .unwrap();
    assert_eq!(record, expected);
}

#[test]
fn native_mise_tera_context_preserves_profiles_tool_paths_and_diagnoses_invalid_inputs() {
    let dir = std::env::temp_dir().join(format!(
        "nusage-plan-native-tera-ctx-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let script = dir.join("recipient.nu");
    std::fs::write(&script, "#!/usr/bin/env nus\n\"ok\"\n").unwrap();

    // 1. Exact dev.301 CLI counterexample from Bri / Mise 2026.12.6 run Tera context.
    let raw_native =
        r#"{"mise_env":["demo"],"tools":{"nu":{"version":"0.117.0","path":"/example/nu"}}}"#;
    let ctx = parse_context_json(raw_native).unwrap();
    assert_eq!(ctx.active_profiles, vec!["demo"]);

    let report = plan(
        &script,
        &PlanOptions {
            context: Some(ctx),
            ..Default::default()
        },
    )
    .unwrap();
    let report_json = serde_json::to_value(&report).unwrap();
    assert_eq!(report.schema_version, 3);
    assert_eq!(
        report_json["context"]["active_profiles"],
        json!(["demo"]),
        "native mise_env must not be dropped into empty context: {report_json}"
    );
    assert_eq!(
        report_json["context"]["selected_tools"]["nu"]["version"],
        json!("0.117.0"),
        "native tools.<name>.version must be preserved: {report_json}"
    );
    assert_eq!(
        report_json["context"]["selected_tools"]["nu"]["path"],
        json!("/example/nu"),
        "native tools.<name>.path must be preserved: {report_json}"
    );
    assert_eq!(
        report_json["context"]["kind"],
        json!("template_context"),
        "must distinguish native template context from task info: {report_json}"
    );
    // Report `context` stays a normalized projection distinct from native Mise keys.
    for raw_key in ["mise_env", "tools", "name", "usage_spec", "env"] {
        assert!(
            report_json["context"].get(raw_key).is_none(),
            "report context projection must not leak raw native key `{raw_key}`: {report_json}"
        );
    }
    assert_matches_plan_schema(&report, &dir, "native-tera-ctx");

    // 2. CLI end-to-end check with ambient MISE_ENV set: explicit context stays authoritative (no ambient leak).
    let cli_native = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--context-json",
            raw_native,
            script.to_str().unwrap(),
        ])
        .env("MISE_ENV", "ambient_leak")
        .output()
        .unwrap();
    assert!(
        cli_native.status.success(),
        "CLI native Tera context failed: {}",
        String::from_utf8_lossy(&cli_native.stderr)
    );
    let cli_json: serde_json::Value = serde_json::from_slice(&cli_native.stdout).unwrap();
    assert_eq!(cli_json["context"]["kind"], json!("template_context"));
    assert_eq!(cli_json["context"]["active_profiles"], json!(["demo"]));
    assert_eq!(
        cli_json["context"]["selected_tools"]["nu"],
        json!({"version": "0.117.0", "path": "/example/nu"})
    );

    // 3. Native Mise 2026.12.6 unset-MISE_ENV shape (`mise_env: null`, `config_root`, `cwd`, `vars`).
    let var_script = dir.join("with_var.nu");
    std::fs::write(
        &var_script,
        "#!/usr/bin/env nus\nif $mise.vars.mode == \"check\" { \"ok\" } else { \"other\" }\n",
    )
    .unwrap();
    let raw_null_env = r#"{"mise_env":null,"tools":{"nu":{"version":"0.117.0","path":"/example/nu"}},"config_root":"/repo","cwd":"/repo/sub","vars":{"mode":"check"}}"#;
    let cli_null = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--context-json",
            raw_null_env,
            var_script.to_str().unwrap(),
        ])
        .env("MISE_ENV", "ambient_leak")
        .output()
        .unwrap();
    assert!(
        cli_null.status.success(),
        "CLI null mise_env template context failed: {}",
        String::from_utf8_lossy(&cli_null.stderr)
    );
    let null_report: nusage_nu::plan::PlanReport =
        serde_json::from_slice(&cli_null.stdout).unwrap();
    let null_json = serde_json::to_value(&null_report).unwrap();
    assert_eq!(null_json["context"]["kind"], json!("template_context"));
    assert!(null_json["context"].get("active_profiles").is_none());
    assert_eq!(null_json["context"]["config_root"], json!("/repo"));
    assert_eq!(null_json["context"]["cwd"], json!("/repo/sub"));
    assert_eq!(
        null_json["context"]["selected_tools"]["nu"],
        json!({"version": "0.117.0", "path": "/example/nu"})
    );
    assert!(null_report.analysis.pure);
    assert!(
        null_report
            .partial_eval
            .residual_script
            .trim()
            .ends_with("\"ok\"")
            && !null_report
                .partial_eval
                .residual_script
                .contains("\"other\""),
        "expected vars.mode=\"check\" to fold branch to \"ok\": {}",
        null_report.partial_eval.residual_script
    );
    assert_matches_plan_schema(&null_report, &dir, "native-tera-null-env");
    assert!(null_report.partial_eval.bindings.get("env.mode").is_none());
    std::fs::write(&var_script, "#!/usr/bin/env nus\n$env.mode\n").unwrap();
    let unexported = plan(
        &var_script,
        &PlanOptions {
            context: Some(parse_context_json(raw_null_env).unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        unexported
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "env:mode")
    );

    // 4. Explicit nusage MiseContext (`kind = "explicit"`) vs native Mise task info (`kind = "task_info"`).
    let raw_explicit = r#"{"active_profiles":["demo"],"selected_tools":{"nu":"0.117.0"}}"#;
    let explicit_report = plan(
        &script,
        &PlanOptions {
            context: Some(parse_context_json(raw_explicit).unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    let explicit_json = serde_json::to_value(&explicit_report).unwrap();
    assert_eq!(explicit_json["context"]["kind"], json!("explicit"));
    assert_eq!(explicit_json["context"]["active_profiles"], json!(["demo"]));
    assert_eq!(
        explicit_json["context"]["selected_tools"]["nu"],
        json!({"version": "0.117.0"})
    );
    assert_matches_plan_schema(&explicit_report, &dir, "explicit-ctx");

    let sub_dir = dir.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let raw_task_info = json!({
        "name": "demo:recipient",
        "retry": null,
        "dir": sub_dir.to_string_lossy(),
        "file": script.to_string_lossy(),
        "config_sources": [dir.join("mise.toml").to_string_lossy()],
        "tools": {"nu": "0.117.0"},
        "env": []
    })
    .to_string();
    let task_info_report = plan(
        &script,
        &PlanOptions {
            context: Some(parse_context_json(&raw_task_info).unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    let task_info_json = serde_json::to_value(&task_info_report).unwrap();
    assert_eq!(task_info_report.schema_version, 3);
    assert_eq!(task_info_json["context"]["kind"], json!("task_info"));
    assert_eq!(
        task_info_json["call"]["public_task"],
        json!("demo:recipient")
    );
    assert_eq!(
        task_info_json["context"]["selected_tools"]["nu"],
        json!({"version": "0.117.0"})
    );
    assert_eq!(
        task_info_json["context"]["cwd"],
        json!(sub_dir.to_string_lossy()),
        "task info `dir` is a working directory (`cwd`), not `config_root`: {task_info_json}"
    );
    assert!(
        task_info_json["context"].get("config_root").is_none(),
        "task info `dir` must not be mislabeled as `config_root`: {task_info_json}"
    );
    assert_matches_plan_schema(&task_info_report, &dir, "task-info-ctx");

    // 4b. Schema v3 explicitly rejects incompatible v2 payloads (schema_version=2 or bare string selected_tools).
    let schema = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/plan-report.schema.json");
    let mut v2_shape = explicit_json.clone();
    v2_shape["schema_version"] = json!(2);
    v2_shape["context"] = json!({"active_profiles": ["demo"], "selected_tools": {"nu": "0.117.0"}});
    let v2_path = dir.join("report-v2-incompatible.json");
    std::fs::write(&v2_path, serde_json::to_string_pretty(&v2_shape).unwrap()).unwrap();
    let v2_findings = nusage::validate(&schema, &[v2_path], false).unwrap();
    assert!(
        !v2_findings.is_empty(),
        "v3 plan-report.schema.json must reject incompatible v2 report payloads"
    );

    // 5. Explicit context authority: a template context without a `task` must NOT shell out to ambient `mise` for a task name.
    let task_missing = plan(
        std::path::Path::new("demo:nonexistent"),
        &PlanOptions {
            context: Some(parse_context_json(raw_native).unwrap()),
            ..Default::default()
        },
    )
    .expect_err(
        "template context must fail closed instead of querying ambient mise for task names",
    );
    assert!(
        task_missing.message.contains("context task missing")
            && task_missing.message.contains("template_context"),
        "{task_missing}"
    );

    // 6. Explicit context authority on `#MISE extends`: template_context without templates fails closed (no ambient mise),
    //    whereas explicit `templates` OR `task_info` carrying `usage_spec` resolves authoritatively.
    let ext_script = dir.join("extends_recipient.nu");
    std::fs::write(
        &ext_script,
        "#!/usr/bin/env nus\n#MISE extends=\"tpl\"\n#USAGE arg \"<name>\"\n$usage.args.name\n",
    )
    .unwrap();
    let ext_missing = plan(
        &ext_script,
        &PlanOptions {
            cli_args: vec!["hello".into()],
            context: Some(parse_context_json(raw_native).unwrap()),
            ..Default::default()
        },
    )
    .expect_err("template_context without `templates` must not fall back to ambient mise");
    assert!(ext_missing.message.contains("tpl"), "{ext_missing}");

    let ext_explicit = json!({
        "active_profiles": ["demo"],
        "templates": {
            "tpl": {
                "usage": "flag \"--loud\"\n"
            }
        }
    })
    .to_string();
    let ext_ok = plan(
        &ext_script,
        &PlanOptions {
            cli_args: vec!["--loud".into(), "hello".into()],
            context: Some(parse_context_json(&ext_explicit).unwrap()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ext_ok.call.bound_arguments["args"]["name"], json!("hello"));
    assert_eq!(ext_ok.call.bound_arguments["flags"]["loud"], json!(true));

    // 7. Unsupported / ambiguous / empty / full-env-dump inputs must be diagnosed (library + CLI), never treated as empty!
    for bad in [
        "{}",
        r#"{"unknown_field": 1}"#,
        r#"{"name": "demo:task", "mise_env": ["demo"]}"#,
        r#"{"name": "demo:task", "tools": {"nu": {"version": "0.117.0"}}}"#,
        r#"{"name": "demo:task", "env": {"PATH": "/usr/bin"}}"#,
        r#"{"mise_env": ["demo"], "active_profiles": ["other"]}"#,
        r#"{"mise_env": ["demo"], "env": {"PATH": "/usr/bin"}}"#,
        r#"{"env": {"PATH": "/usr/bin"}}"#,
        r#"{"mise_env": "demo"}"#,
        r#"{"tools": {"nu": {}}}"#,
        r#"{"tools": {"nu": "0.117.0"}}"#,
        r#"{"tools": {"nu": {"version": "0.117.0", "extra": true}}}"#,
    ] {
        let res = parse_context_json(bad);
        assert!(
            res.is_err(),
            "expected diagnostic error for invalid/ambiguous context JSON `{bad}`, got: {res:?}"
        );
    }

    let cli_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--context-json",
            r#"{"mise_env":["demo"],"env":{"PATH":"/usr/bin"}}"#,
            script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!cli_bad.status.success());
    let cli_bad_err = String::from_utf8_lossy(&cli_bad.stderr);
    assert!(cli_bad_err.contains("env"), "{cli_bad_err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_injects_sibling_prelude_verifies_declared_effects_and_emits_canonical_digest() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-prelude-eff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Sibling `./callee.nu` resolves via injected prelude (no `undeclared_tool` warning!).
    let pure_callee = dir.join("greet.nu");
    std::fs::write(
        &pure_callee,
        "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n$\"hello ($usage.args.who)\"\n",
    )
    .unwrap();
    let caller_pure = dir.join("caller_pure.nu");
    std::fs::write(
        &caller_pure,
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nlet a = (./greet.nu $usage.args.name)\nlet b = (./greet.nu \"world\")\n$\"($a) / ($b)\"\n",
    )
    .unwrap();
    let rep_caller = plan(
        &caller_pure,
        &PlanOptions {
            cli_args: vec!["ada".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !rep_caller
            .diagnostics
            .iter()
            .any(|d| d.code == "undeclared_tool"),
        "sibling ./greet.nu must resolve via injected prelude without undeclared_tool: {:?}",
        rep_caller.diagnostics
    );
    assert_eq!(
        rep_caller.analysis.kind,
        AnalysisKind::Closed,
        "{rep_caller:?}"
    );
    assert!(rep_caller.analysis.pure, "{rep_caller:?}");
    assert_eq!(
        rep_caller
            .known_output
            .as_ref()
            .and_then(|v| v.as_str().ok()),
        Some("hello ada / hello world")
    );
    assert_matches_plan_schema(&rep_caller, &dir, "sibling-pure");

    // 2. Effectful sibling `./writer.nu` propagates its `Write` effect without `undeclared_tool`.
    let eff_callee = dir.join("writer.nu");
    std::fs::write(&eff_callee, "#!/usr/bin/env nus\n\"hi\" o> sibling.txt\n").unwrap();
    let caller_eff = dir.join("caller_eff.nu");
    std::fs::write(&caller_eff, "#!/usr/bin/env nus\n./writer.nu\n").unwrap();
    let rep_eff = plan(
        &caller_eff,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !rep_eff
            .diagnostics
            .iter()
            .any(|d| d.code == "undeclared_tool"),
        "{:?}",
        rep_eff.diagnostics
    );
    assert_eq!(rep_eff.analysis.kind, AnalysisKind::Closed, "{rep_eff:?}");
    assert_eq!(rep_eff.analysis.effect_status, EffectStatus::Effectful);
    assert!(
        rep_eff
            .partial_eval
            .concrete_writes
            .contains(&"sibling.txt".to_string()),
        "{:?}",
        rep_eff.partial_eval.concrete_writes
    );

    // 3. Script-level `#NUSAGE nusage-effect` catches dishonest claims and permits sound over-approximations.
    let dishonest_write = dir.join("dishonest_write.nu");
    std::fs::write(
        &dishonest_write,
        "#!/usr/bin/env nus\n#NUSAGE nusage-effect \"read\" authority=\"workspace\"\nrm tmp.txt\n",
    )
    .unwrap();
    let rep_dw = plan(
        &dishonest_write,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        rep_dw
            .diagnostics
            .iter()
            .any(|d| d.level == "error" && d.code == "declared_effect_violation"),
        "expected declared_effect_violation for rm under read contract: {:?}",
        rep_dw.diagnostics
    );

    let dishonest_auth = dir.join("dishonest_auth.nu");
    std::fs::write(
        &dishonest_auth,
        "#!/usr/bin/env nus\n#NUSAGE nusage-effect \"observe\" authority=\"network\"\nopen /etc/passwd\n",
    )
    .unwrap();
    let rep_da = plan(
        &dishonest_auth,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        rep_da
            .diagnostics
            .iter()
            .any(|d| d.level == "error" && d.code == "declared_effect_violation"),
        "expected declared_effect_violation for external-fs under network authority: {:?}",
        rep_da.diagnostics
    );

    let sound_overapprox = dir.join("sound_overapprox.nu");
    std::fs::write(
        &sound_overapprox,
        "#!/usr/bin/env nus\n#NUSAGE nusage-effect \"write\" authority=\"workspace\"\nopen Cargo.toml\n",
    )
    .unwrap();
    let rep_ok = plan(
        &sound_overapprox,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !rep_ok
            .diagnostics
            .iter()
            .any(|d| d.code == "declared_effect_violation"),
        "read/workspace must satisfy declared write/workspace over-approximation: {:?}",
        rep_ok.diagnostics
    );

    // 4. Canonical `content_digest`: present, valid sha256, deterministic, sensitive to content, schema-valid.
    let digest1 = rep_caller
        .content_digest
        .as_deref()
        .expect("content_digest present");
    assert!(
        digest1.starts_with("sha256:") && digest1.len() == 7 + 64,
        "unexpected digest format: {digest1}"
    );
    let rep_caller_again = plan(
        &caller_pure,
        &PlanOptions {
            cli_args: vec!["ada".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_caller.content_digest, rep_caller_again.content_digest);
    let rep_caller_diff = plan(
        &caller_pure,
        &PlanOptions {
            cli_args: vec!["grace".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_ne!(rep_caller.content_digest, rep_caller_diff.content_digest);
    assert_matches_plan_schema(&rep_caller_diff, &dir, "digest-diff");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn residual_matches_original_execution_under_nu() {
    let dir = std::env::temp_dir().join(format!("nusage-plan-metamorphic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let run_pair = |name: &str, script_src: &str, cli_args: &[&str], env_vars: &[(&str, &str)]| {
        let script = dir.join(format!("{name}.nu"));
        std::fs::write(&script, script_src).unwrap();
        let report = plan(
            &script,
            &PlanOptions {
                cli_args: cli_args.iter().map(|s| (*s).to_string()).collect(),
                workspace_root: Some(dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            report.partial_eval.residual_parses,
            "{name}: residual did not parse:\n{}",
            report.partial_eval.residual_script
        );

        let mut orig_cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        orig_cmd.current_dir(&dir).arg(&script).args(cli_args);
        for (k, v) in env_vars {
            orig_cmd.env(k, v);
        }
        let orig_out = orig_cmd.output().unwrap();
        assert!(
            orig_out.status.success(),
            "{name} orig failed: {}",
            String::from_utf8_lossy(&orig_out.stderr)
        );

        let residual_code = format!(
            "do {{\n{}\n}} | to nuon",
            report.partial_eval.residual_script
        );
        let mut res_cmd = Command::new("nu");
        res_cmd.current_dir(&dir).args(["-n", "-c", &residual_code]);
        for (k, v) in env_vars {
            res_cmd.env(k, v);
        }
        let res_out = res_cmd.output().unwrap();
        assert!(
            res_out.status.success(),
            "{name} residual failed:\nresidual:\n{}\nstderr:\n{}",
            report.partial_eval.residual_script,
            String::from_utf8_lossy(&res_out.stderr)
        );

        let orig_nuon = nuon::from_nuon(String::from_utf8_lossy(&orig_out.stdout).trim(), None)
            .unwrap_or_else(|e| {
                panic!(
                    "{name}: orig output not nuon ({e}): {}",
                    String::from_utf8_lossy(&orig_out.stdout)
                )
            });
        let res_nuon = nuon::from_nuon(String::from_utf8_lossy(&res_out.stdout).trim(), None)
            .unwrap_or_else(|e| {
                panic!(
                    "{name}: residual output not nuon ({e}): {}",
                    String::from_utf8_lossy(&res_out.stdout)
                )
            });
        assert_eq!(
            orig_nuon, res_nuon,
            "{name}: original vs residual diverged!\nresidual:\n{}",
            report.partial_eval.residual_script
        );
    };

    // 1. Mutable state across runtime branch + arithmetic + list append.
    run_pair(
        "mut_branch",
        r#"#!/usr/bin/env nus
#USAGE arg "<base>"
#USAGE output "nuon" default=#true
mut total = ($usage.args.base | into int)
mut items = [1]
if ($env.BUMP == "yes") {
    $total += 10
    $items ++= [2, 3]
}
{ total: $total, items: $items }
"#,
        &["5"],
        &[("BUMP", "yes")],
    );

    // 2. Match with record, list+rest, and guarded arms.
    run_pair(
        "match_patterns",
        r#"#!/usr/bin/env nus
#USAGE arg "<label>"
#USAGE output "nuon" default=#true
let r = { _tag: "Ok", value: $usage.args.label }
let a = (match $r {
    { _tag: "Ok", value: $v } => $"ok:($v)"
    _ => "nope"
})
let b = (match [10, 20, 30, 40] {
    [$first, ..$mid, $last] => ($first + $last + ($mid | length))
    _ => 0
})
let c = (match 25 {
    $x if $x > 20 => ($x * 2)
    _ => 0
})
{ a: $a, b: $b, c: $c }
"#,
        &["hi"],
        &[],
    );

    // 3. Closures specializing `$usage`, `const`, `do`, `...rest`, and folded builtins.
    run_pair(
        "everyday_nu",
        r#"#!/usr/bin/env nus
#USAGE arg "<prefix>"
#USAGE output "nuon" default=#true
const SEP = ":"
def join-rest [...xs] { $xs | str join $SEP }
let mapped = ([1, 2, 3] | each { |n| $"($usage.args.prefix)-($n)" })
let joined = (do { join-rest $usage.args.prefix "end" })
let sum = ([3, 1, 2, 2] | uniq | sort | math sum)
{ mapped: $mapped, joined: $joined, sum: $sum }
"#,
        &["p"],
        &[],
    );

    // 4. Pipeline redirection `o>` preserves file write in both original and residual.
    let redir_script = dir.join("redir.nu");
    std::fs::write(
        &redir_script,
        "#!/usr/bin/env nus\n#USAGE arg \"<msg>\"\n#USAGE arg \"<file>\"\n$usage.args.msg o> $usage.args.file\n",
    )
    .unwrap();
    let orig_file = dir.join("orig.txt");
    let res_file = dir.join("res.txt");
    let rep_orig = plan(
        &redir_script,
        &PlanOptions {
            cli_args: vec!["hello-redir".into(), "res.txt".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_orig.partial_eval.residual_parses);
    let orig_run = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args([redir_script.to_str().unwrap(), "hello-redir", "orig.txt"])
        .output()
        .unwrap();
    assert!(orig_run.status.success(), "{orig_run:?}");
    let res_run = Command::new("nu")
        .current_dir(&dir)
        .args(["-n", "-c", &rep_orig.partial_eval.residual_script])
        .output()
        .unwrap();
    assert!(
        res_run.status.success(),
        "residual failed:\n{}\nstderr: {}",
        rep_orig.partial_eval.residual_script,
        String::from_utf8_lossy(&res_run.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&orig_file).unwrap(),
        std::fs::read_to_string(&res_file).unwrap()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_resolves_nested_script_preludes_beyond_depth_one() {
    let dir = std::env::temp_dir().join(format!(
        "nusage-plan-nested-preludes-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.nu");
    let b = dir.join("b.nu");
    let c = dir.join("c.nu");
    std::fs::write(&c, "#!/usr/bin/env nus\nrm victim.txt\n").unwrap();
    std::fs::write(&b, "#!/usr/bin/env nus\n./c.nu\n").unwrap();
    std::fs::write(&a, "#!/usr/bin/env nus\n./b.nu\n").unwrap();

    let report = plan(
        &a,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!report.analysis.pure, "{report:?}");
    assert_eq!(report.analysis.effect_status, EffectStatus::Effectful);
    assert!(
        report
            .partial_eval
            .concrete_calls
            .iter()
            .any(|call| call.command == "rm" && call.args == vec!["victim.txt"]),
        "expected nested callee ./c.nu `rm victim.txt` to be analyzed: {:?}",
        report.partial_eval.concrete_calls
    );
    assert!(
        report
            .static_audit
            .must_effects
            .iter()
            .any(|eff| eff.command == "rm"),
        "expected Phase A static audit to see nested ./c.nu `rm`: {:?}",
        report.static_audit.must_effects
    );

    // Cycle safety: mutually recursive scripts terminate cleanly.
    let cyc_a = dir.join("cyc_a.nu");
    let cyc_b = dir.join("cyc_b.nu");
    std::fs::write(&cyc_a, "#!/usr/bin/env nus\n./cyc_b.nu\n").unwrap();
    std::fs::write(&cyc_b, "#!/usr/bin/env nus\n./cyc_a.nu\n").unwrap();
    let cyc_report = plan(
        &cyc_a,
        &PlanOptions {
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(cyc_report.schema_version, 3);

    let _ = std::fs::remove_dir_all(&dir);
}
