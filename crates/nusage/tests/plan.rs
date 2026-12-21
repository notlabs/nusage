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
    // Phase A sees unbounded `--out` (`$usage.flags.out`), which may escape the workspace (`mutate`);
    // Phase B binds `--out merged.kdl` and refines the verdict to `workspace`.
    assert_eq!(report_offline.static_audit.verdict, "mutate");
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
        rep_file.call.helper_script.as_deref(),
        Some(helper.to_string_lossy().as_ref())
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
        rep_file_by_path.call.helper_script.as_deref(),
        Some(helper.to_string_lossy().as_ref())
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
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected --strict to exit 1 on {}:\n{}",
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
fn plan_rejects_script_in_usage_specs_and_never_executes_mount_command() {
    let dir =
        std::env::temp_dir().join(format!("nusage-plan-no-mount-exec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let marker = dir.join("mount_ran.marker");
    let mount_script = dir.join("mounted.nu");
    std::fs::write(
        &mount_script,
        format!(
            "#!/usr/bin/env nus\n#USAGE mount run=\"touch {}\"\n",
            marker.display()
        ),
    )
    .unwrap();

    let target_script = dir.join("target.nu");
    std::fs::write(&target_script, "#!/usr/bin/env nus\n1 + 1\n").unwrap();

    let ctx = MiseContext {
        workspace_root: Some(dir.clone()),
        usage_specs: vec![mount_script],
        ..Default::default()
    };

    let err = plan(
        &target_script,
        &PlanOptions {
            context: Some(ctx),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err.message.contains("unsupported catalog spec file type"),
        "expected unsupported catalog spec file type error, got: {err}"
    );
    assert!(
        !marker.exists(),
        "static planning MUST NEVER execute #USAGE mount commands from context.usage_specs"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_strict_rejects_graphql_usage_generated_raw_query_mutations_and_honors_spec_overrides() {
    let dir = std::env::temp_dir().join(format!(
        "nusage-plan-gql-and-override-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schemas")).unwrap();

    // 1. Exercise an actual `graphql-usage`-generated `.usage.kdl` + `.graphql.kdl` pair on
    //    `^gql query "mutation { deleteAll }"`.
    let sdl = r#"
        type Query { viewer: String }
        type Mutation { deleteAll: Boolean }
    "#;
    let generated = graphql_usage::transform_sdl(
        sdl,
        &graphql_usage::Options {
            name: Some("gql".into()),
            endpoint: Some("https://api.example.com/graphql".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let gql_spec = dir.join("gql.usage.kdl");
    std::fs::write(&gql_spec, &generated.spec).unwrap();
    std::fs::write(dir.join("gql.graphql.kdl"), &generated.graphql).unwrap();
    for (rel, schema) in &generated.schemas {
        std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
    }

    let gql_script = dir.join("mutate.nu");
    std::fs::write(
        &gql_script,
        "#!/usr/bin/env nus\n^gql query \"mutation { deleteAll }\"\n",
    )
    .unwrap();

    let gql_report = plan(
        &gql_script,
        &PlanOptions {
            specs: vec![gql_spec.clone()],
            tools: vec!["gql".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(gql_report.partial_eval.verdict, "unknown");
    assert_eq!(gql_report.analysis.effect_status, EffectStatus::Unknown);
    assert!(!gql_report.analysis.pure);
    assert_eq!(
        gql_report.partial_eval.concrete_calls[0].authority,
        "network"
    );

    let strict_gql = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "gql",
            "--spec",
            gql_spec.to_str().unwrap(),
            gql_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        strict_gql.status.code(),
        Some(1),
        "nus plan --strict must reject raw GraphQL mutation escape hatch: stdout={}",
        String::from_utf8_lossy(&strict_gql.stdout)
    );

    // 1b. Loading a second spec declaring `bin "gql"\ncmd "query" effect="read"` in EITHER order
    //     must NEVER weaken the raw GraphQL mutation runner below `unknown`/`network` (strict exit 1).
    let weak_gql_spec = dir.join("gql-weak.usage.kdl");
    std::fs::write(
        &weak_gql_spec,
        "bin \"gql\"\ncmd \"query\" effect=\"read\"\n",
    )
    .unwrap();
    for (label, spec_order) in [
        ("gql_then_weak", [&gql_spec, &weak_gql_spec]),
        ("weak_then_gql", [&weak_gql_spec, &gql_spec]),
    ] {
        let rep = plan(
            &gql_script,
            &PlanOptions {
                specs: spec_order.iter().map(|p| (*p).clone()).collect(),
                tools: vec!["gql".into()],
                workspace_root: Some(dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.partial_eval.verdict, "unknown", "{label}");
        assert_eq!(rep.analysis.effect_status, EffectStatus::Unknown, "{label}");
        assert_eq!(
            rep.partial_eval.concrete_calls[0].authority, "network",
            "{label}"
        );

        let strict_both = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "gql",
                "--spec",
                spec_order[0].to_str().unwrap(),
                "--spec",
                spec_order[1].to_str().unwrap(),
                gql_script.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict_both.status.code(),
            Some(1),
            "{label}: nus plan --strict must reject raw GraphQL mutation even with weaker second spec: stdout={}",
            String::from_utf8_lossy(&strict_both.stdout)
        );
    }

    // 2. User `--spec` declaring `bin "git"\ncmd "status" effect="destructive"` overrides builtin read/workspace.
    let git_spec = dir.join("git.usage.kdl");
    std::fs::write(
        &git_spec,
        "bin \"git\"\ncmd \"status\" effect=\"destructive\"\n",
    )
    .unwrap();
    let git_script = dir.join("git_status.nu");
    std::fs::write(&git_script, "#!/usr/bin/env nus\n^git status\n").unwrap();

    let git_report = plan(
        &git_script,
        &PlanOptions {
            specs: vec![git_spec],
            tools: vec!["git".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git_report.static_audit.verdict, "mutate");
    assert_eq!(git_report.partial_eval.verdict, "mutate");
    assert_eq!(
        git_report.partial_eval.concrete_calls[0].kind,
        nusage_spec::EffectKind::Mutate
    );

    // 3. `git diff` clustered short option `-pO/tmp/order` and `--no-index /etc/hosts /dev/null`
    //    must detect external-fs reads rather than certifying read/workspace.
    for (file, body, expected_read) in [
        (
            "git_diff_cluster.nu",
            "#!/usr/bin/env nus\n^git diff -pO/tmp/order HEAD~ HEAD\n",
            "/tmp/order",
        ),
        (
            "git_diff_no_index.nu",
            "#!/usr/bin/env nus\n^git diff --no-index /etc/hosts /dev/null\n",
            "/etc/hosts",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let rep = plan(
            &p,
            &PlanOptions {
                tools: vec!["git".into()],
                workspace_root: Some(dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.static_audit.verdict, "observe", "{file}");
        assert_eq!(rep.partial_eval.verdict, "observe", "{file}");
        assert_eq!(
            rep.partial_eval.concrete_calls[0].authority, "external-fs",
            "{file}"
        );
        assert!(
            rep.partial_eval
                .concrete_reads
                .contains(&expected_read.to_string()),
            "{file}: expected `{expected_read}` in {:?}",
            rep.partial_eval.concrete_reads
        );
    }

    // 4. `usage generate completion --usage-cmd ... --install` rejects under `--strict`, and
    //    `usage generate markdown -f /tmp/spec.kdl` tracks the external-fs read.
    let usage_install = dir.join("usage_install.nu");
    std::fs::write(
        &usage_install,
        "#!/usr/bin/env nus\n^usage generate completion bash demo --usage-cmd \"demo --usage-spec\" --install\n",
    )
    .unwrap();
    let usage_install_rep = plan(
        &usage_install,
        &PlanOptions {
            tools: vec!["usage".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(usage_install_rep.partial_eval.verdict, "unknown");
    assert_eq!(
        usage_install_rep.analysis.effect_status,
        EffectStatus::Unknown
    );
    let strict_usage_install = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "usage",
            "--workspace",
            dir.to_str().unwrap(),
            usage_install.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        strict_usage_install.status.code(),
        Some(1),
        "nus plan --strict must reject `usage generate completion --usage-cmd ... --install`: stdout={}",
        String::from_utf8_lossy(&strict_usage_install.stdout)
    );

    let usage_md = dir.join("usage_md.nu");
    std::fs::write(
        &usage_md,
        "#!/usr/bin/env nus\n^usage generate markdown -f /tmp/spec.kdl\n",
    )
    .unwrap();
    let usage_md_rep = plan(
        &usage_md,
        &PlanOptions {
            tools: vec!["usage".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(usage_md_rep.static_audit.verdict, "observe");
    assert_eq!(usage_md_rep.partial_eval.verdict, "observe");
    assert_eq!(
        usage_md_rep.partial_eval.concrete_calls[0].authority,
        "external-fs"
    );
    assert!(
        usage_md_rep
            .partial_eval
            .concrete_reads
            .contains(&"/tmp/spec.kdl".to_string())
    );

    // 5. Global flags (`--verbose`, `--endpoint <url>`) on a raw GraphQL spec combined with a
    //    weaker root `nusage-effect "read" authority="workspace"` (in EITHER load order) must
    //    NEVER weaken `^gql --verbose query "mutation { deleteAll }"` below `unknown`/`network`.
    let gql_global_spec = dir.join("gql-global.usage.kdl");
    std::fs::write(
        &gql_global_spec,
        r#"bin "gql"
flag "-v --verbose" global=#true
flag "--endpoint <url>" global=#true
cmd "query" {
    arg "<query>"
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-global.graphql.kdl"),
        "endpoint \"https://api.example.com/graphql\"\ncmd \"query\" raw=#true {\n    query_arg \"query\"\n}\n",
    )
    .unwrap();
    let gql_root_weak = dir.join("gql-root-weak.usage.kdl");
    std::fs::write(
        &gql_root_weak,
        "bin \"gql\"\nnusage-effect \"read\" authority=\"workspace\"\n",
    )
    .unwrap();
    let gql_verbose_script = dir.join("gql_verbose_mutate.nu");
    std::fs::write(
        &gql_verbose_script,
        "#!/usr/bin/env nus\n^gql --verbose query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    let gql_endpoint_script = dir.join("gql_endpoint_mutate.nu");
    std::fs::write(
        &gql_endpoint_script,
        "#!/usr/bin/env nus\n^gql --endpoint https://api.example.com/graphql query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    for (label, spec_order) in [
        ("global_then_root", [&gql_global_spec, &gql_root_weak]),
        ("root_then_global", [&gql_root_weak, &gql_global_spec]),
    ] {
        for (script_label, script_path) in [
            ("verbose", &gql_verbose_script),
            ("endpoint", &gql_endpoint_script),
        ] {
            let rep = plan(
                script_path,
                &PlanOptions {
                    specs: spec_order.iter().map(|p| (*p).clone()).collect(),
                    tools: vec!["gql".into()],
                    workspace_root: Some(dir.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                rep.static_audit.verdict, "unknown",
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.partial_eval.verdict, "unknown",
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.analysis.effect_status,
                EffectStatus::Unknown,
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.partial_eval.concrete_calls[0].authority, "network",
                "{label}/{script_label}"
            );

            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    script_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{label}/{script_label}: nus plan --strict must reject global-flagged raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
        }
    }

    // 6. Implicit `git diff` external paths without `--no-index` escalate as external-fs reads,
    //    while pure git refspecs (`HEAD~ HEAD`, `main..HEAD`) remain workspace reads.
    let git_implicit_ext = dir.join("git_diff_implicit_ext.nu");
    std::fs::write(
        &git_implicit_ext,
        "#!/usr/bin/env nus\n^git diff /etc/hosts /dev/null\n",
    )
    .unwrap();
    let git_ext_rep = plan(
        &git_implicit_ext,
        &PlanOptions {
            tools: vec!["git".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git_ext_rep.static_audit.verdict, "observe");
    assert_eq!(git_ext_rep.partial_eval.verdict, "observe");
    assert_eq!(
        git_ext_rep.partial_eval.concrete_calls[0].authority,
        "external-fs"
    );
    assert!(
        git_ext_rep
            .partial_eval
            .concrete_reads
            .contains(&"/etc/hosts".to_string())
    );
    assert!(
        git_ext_rep
            .partial_eval
            .concrete_reads
            .contains(&"/dev/null".to_string())
    );
    let git_ext_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            dir.to_str().unwrap(),
            git_implicit_ext.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        git_ext_cli.status.success(),
        "external-fs observe has known effects: stderr={}",
        String::from_utf8_lossy(&git_ext_cli.stderr)
    );
    let git_ext_json: serde_json::Value = serde_json::from_slice(&git_ext_cli.stdout).unwrap();
    assert_eq!(git_ext_json["partial_eval"]["verdict"], json!("observe"));
    assert_eq!(
        git_ext_json["partial_eval"]["concrete_calls"][0]["authority"],
        json!("external-fs")
    );
    assert_eq!(
        git_ext_json["partial_eval"]["concrete_reads"],
        json!(["/dev/null", "/etc/hosts"])
    );

    for (file, body) in [
        (
            "git_diff_refs.nu",
            "#!/usr/bin/env nus\n^git diff HEAD~ HEAD\n",
        ),
        (
            "git_diff_range.nu",
            "#!/usr/bin/env nus\n^git diff main..HEAD\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let rep = plan(
            &p,
            &PlanOptions {
                tools: vec!["git".into()],
                workspace_root: Some(dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.static_audit.verdict, "workspace", "{file}");
        assert_eq!(rep.partial_eval.verdict, "workspace", "{file}");
        assert_eq!(
            rep.partial_eval.concrete_calls[0].authority, "workspace",
            "{file}"
        );
        assert!(rep.partial_eval.concrete_reads.is_empty(), "{file}");

        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: workspace-safe git diff should pass strict mode: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
    }

    // 7. Computed dynamic `usage generate` flags before `--` must escalate to `unknown` and fail `--strict`.
    for (file, body) in [
        (
            "usage_gen_json_dyn.nu",
            "#!/usr/bin/env nus\n^usage generate json -f spec.kdl ([\"--view=demo\"] | reverse | first)\n",
        ),
        (
            "usage_gen_comp_dyn.nu",
            "#!/usr/bin/env nus\n^usage generate completion bash demo -f spec.kdl ([\"--install\"] | reverse | first)\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let rep = plan(
            &p,
            &PlanOptions {
                tools: vec!["usage".into()],
                workspace_root: Some(dir.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.static_audit.verdict, "unknown", "{file}");
        assert_eq!(rep.partial_eval.verdict, "unknown", "{file}");
        assert_eq!(rep.analysis.effect_status, EffectStatus::Unknown, "{file}");

        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "usage",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{file}: nus plan --strict must reject computed dynamic usage generate flags: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
    }

    // 8. Parent command aliases (`admin` -> `a`) and deep (>4 word) nested commands (`one two
    //    three four query`) MUST preserve the raw GraphQL `unknown`/`network` effect floor
    //    (strict exit 1) in BOTH spec load orders alongside a weaker root `read/workspace` spec.
    let gql_nested_spec = dir.join("gql-nested.usage.kdl");
    std::fs::write(
        &gql_nested_spec,
        r#"bin "gql"
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
cmd "one" {
    cmd "two" {
        cmd "three" {
            cmd "four" {
                cmd "query" {
                    arg "<query>"
                }
            }
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-nested.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
cmd "one two three four query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();
    let gql_alias_script = dir.join("gql_parent_alias_mutate.nu");
    std::fs::write(
        &gql_alias_script,
        "#!/usr/bin/env nus\n^gql a query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    let gql_deep_script = dir.join("gql_deep_nested_mutate.nu");
    std::fs::write(
        &gql_deep_script,
        "#!/usr/bin/env nus\n^gql one two three four query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    for (label, spec_order) in [
        ("nested_then_root", [&gql_nested_spec, &gql_root_weak]),
        ("root_then_nested", [&gql_root_weak, &gql_nested_spec]),
    ] {
        for (script_label, script_path) in [
            ("parent_alias", &gql_alias_script),
            ("five_level_nested", &gql_deep_script),
        ] {
            let rep = plan(
                script_path,
                &PlanOptions {
                    specs: spec_order.iter().map(|p| (*p).clone()).collect(),
                    tools: vec!["gql".into()],
                    workspace_root: Some(dir.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                rep.static_audit.verdict, "unknown",
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.partial_eval.verdict, "unknown",
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.analysis.effect_status,
                EffectStatus::Unknown,
                "{label}/{script_label}"
            );
            assert_eq!(
                rep.partial_eval.concrete_calls[0].authority, "network",
                "{label}/{script_label}"
            );

            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    script_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{label}/{script_label}: nus plan --strict must reject aliased/deep raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
        }
    }

    // 9. Computed `git diff` operands after `--` escalate conservatively to `observe`/`external-fs`
    //    rather than reporting `workspace`, while revision-only `^git diff HEAD~ HEAD` remains `workspace`.
    let git_dyn_after_dd = dir.join("git_diff_dyn_after_dd.nu");
    std::fs::write(
        &git_dyn_after_dd,
        "#!/usr/bin/env nus\n^git diff -- ([\"/etc/hosts\"] | reverse | first) Cargo.toml\n",
    )
    .unwrap();
    let git_dyn_rep = plan(
        &git_dyn_after_dd,
        &PlanOptions {
            tools: vec!["git".into()],
            workspace_root: Some(dir.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(git_dyn_rep.static_audit.verdict, "observe");
    assert_eq!(git_dyn_rep.partial_eval.verdict, "observe");
    assert_eq!(
        git_dyn_rep.partial_eval.concrete_calls[0].authority,
        "external-fs"
    );
    let git_dyn_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            dir.to_str().unwrap(),
            git_dyn_after_dd.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        git_dyn_cli.status.success(),
        "external-fs observe has known effects: stderr={}",
        String::from_utf8_lossy(&git_dyn_cli.stderr)
    );
    let git_dyn_json: serde_json::Value = serde_json::from_slice(&git_dyn_cli.stdout).unwrap();
    assert_eq!(git_dyn_json["static_audit"]["verdict"], json!("observe"));
    assert_eq!(git_dyn_json["partial_eval"]["verdict"], json!("observe"));
    assert_eq!(
        git_dyn_json["partial_eval"]["concrete_calls"][0]["authority"],
        json!("external-fs")
    );

    // Computed `git diff` operand BEFORE `--` can also inject write flags, so it escalates to
    // `unknown`/`external-fs` and exits 1 under `--strict`.
    let git_dyn_before_dd = dir.join("git_diff_dyn_before_dd.nu");
    std::fs::write(
        &git_dyn_before_dd,
        "#!/usr/bin/env nus\n^git diff ([\"/etc/hosts\"] | reverse | first) Cargo.toml\n",
    )
    .unwrap();
    let git_dyn_before_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            dir.to_str().unwrap(),
            git_dyn_before_dd.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        git_dyn_before_cli.status.code(),
        Some(1),
        "computed git diff operand before `--` must fail strict mode: stdout={}",
        String::from_utf8_lossy(&git_dyn_before_cli.stdout)
    );
    let git_dyn_before_json: serde_json::Value =
        serde_json::from_slice(&git_dyn_before_cli.stdout).unwrap();
    assert_eq!(
        git_dyn_before_json["partial_eval"]["verdict"],
        json!("unknown")
    );
    assert_eq!(
        git_dyn_before_json["partial_eval"]["concrete_calls"][0]["authority"],
        json!("external-fs")
    );

    // 10. `for` loops with `break` / `continue` MUST be rejected by `nus plan --strict` (exit 1,
    //     `unsupported`), while unrolled `for` loops MUST discard each iteration's return value.
    for (file, body) in [
        (
            "for_break.nu",
            "#!/usr/bin/env nus\nfor i in [1 2] { print $i; break }\n",
        ),
        (
            "for_continue.nu",
            "#!/usr/bin/env nus\nfor i in [1 2] { print $i; continue }\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{file}: nus plan --strict must reject loop with break/continue: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(parsed["analysis"]["kind"], json!("unsupported"), "{file}");
        assert_eq!(
            parsed["partial_eval"]["residual_parses"],
            json!(true),
            "{file}"
        );
    }

    for (file, body, expected_stdout) in [
        (
            "for_discard_get.nu",
            "#!/usr/bin/env nus\nfor i in [1 2] { print $i; {a: $i} | get a }\n",
            "1\n2\n",
        ),
        (
            "for_discard_whoami.nu",
            "#!/usr/bin/env nus\nfor i in [1 2] { print $i; whoami }\n",
            "1\n2\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: nus plan --strict should succeed: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(parsed["analysis"]["kind"], json!("closed"), "{file}");
        let residual = parsed["partial_eval"]["residual_script"]
            .as_str()
            .expect("residual_script");
        let run_res = Command::new("nu")
            .args(["-n", "-c", residual])
            .output()
            .expect("run nu on residual");
        assert!(
            run_res.status.success(),
            "{file}: residual failed in nu:\n  residual: {residual}\n  stderr: {}",
            String::from_utf8_lossy(&run_res.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&run_res.stdout),
            expected_stdout,
            "{file}: residual leaked final iteration value:\n  residual: {residual}"
        );
    }

    // 11. Optional global flag values (`require_equals=#true` + `default_missing="auto"`, and
    //     `default_missing="auto"` without `require_equals`) MUST preserve the raw GraphQL
    //     `unknown`/`network` floor (strict exit 1) in BOTH spec load orders.
    let gql_opt_req_eq = dir.join("gql-opt-req-eq.usage.kdl");
    std::fs::write(
        &gql_opt_req_eq,
        r#"bin "gql"
flag "--color <mode>" global=#true default_missing="auto" require_equals=#true
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-opt-req-eq.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();
    let gql_opt_detached = dir.join("gql-opt-detached.usage.kdl");
    std::fs::write(
        &gql_opt_detached,
        r#"bin "gql"
flag "--color <mode>" global=#true default_missing="auto"
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-opt-detached.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();
    let gql_color_script = dir.join("gql_color_mutate.nu");
    std::fs::write(
        &gql_color_script,
        "#!/usr/bin/env nus\n^gql --color a query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    for (spec_label, gql_spec) in [
        ("require_equals", &gql_opt_req_eq),
        ("default_missing_only", &gql_opt_detached),
    ] {
        for (order_label, spec_order) in [
            ("gql_then_root", [gql_spec, &gql_root_weak]),
            ("root_then_gql", [&gql_root_weak, gql_spec]),
        ] {
            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    gql_color_script.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{spec_label}/{order_label}: nus plan --strict must reject optional-flag raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
            assert_eq!(
                parsed["partial_eval"]["verdict"],
                json!("unknown"),
                "{spec_label}/{order_label}"
            );
            assert_eq!(
                parsed["partial_eval"]["concrete_calls"][0]["authority"],
                json!("network"),
                "{spec_label}/{order_label}"
            );
        }
    }

    // 12. `git init` enforces workspace containment on `arg:0`, `--separate-git-dir`, and
    //     `--template`, keeping `^git init local` as `workspace` while escalating external paths.
    for (file, body, expected_verdict, expected_auth) in [
        (
            "git_init_ext_dir.nu",
            "#!/usr/bin/env nus\n^git init /tmp/new-repo\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_ext_gitdir.nu",
            "#!/usr/bin/env nus\n^git init --separate-git-dir=/tmp/gitdata local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_ext_tpl.nu",
            "#!/usr/bin/env nus\n^git init --template=/tmp/tpl local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_local.nu",
            "#!/usr/bin/env nus\n^git init local\n",
            "workspace",
            "workspace",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: nus plan --strict should succeed for known git init effect: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!(expected_auth),
            "{file}"
        );
    }

    let git_init_dyn = dir.join("git_init_dyn.nu");
    std::fs::write(
        &git_init_dyn,
        "#!/usr/bin/env nus\n^git init ([\"/tmp/new-repo\"] | reverse | first)\n",
    )
    .unwrap();
    let git_init_dyn_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            dir.to_str().unwrap(),
            git_init_dyn.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        git_init_dyn_cli.status.code(),
        Some(1),
        "dynamic git init path before `--` must fail strict mode: stdout={}",
        String::from_utf8_lossy(&git_init_dyn_cli.stdout)
    );

    // 13. Abbreviated & unrecognized `git init` / global Git options MUST preserve containment,
    //     while safe `git init` boolean flags (`-q`, `--quiet`, `--bare`) keep `workspace`.
    for (file, body, expected_verdict, expected_auth) in [
        (
            "git_init_abbr_gitdir_eq.nu",
            "#!/usr/bin/env nus\n^git init --separate-git-d=/tmp/gitdata local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_abbr_gitdir_sp.nu",
            "#!/usr/bin/env nus\n^git init --separate-git-d /tmp/gitdata local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_abbr_tpl_eq.nu",
            "#!/usr/bin/env nus\n^git init --templ=/tmp/tpl local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_abbr_tpl_sp.nu",
            "#!/usr/bin/env nus\n^git init --templ /tmp/tpl local\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_init_quiet_short.nu",
            "#!/usr/bin/env nus\n^git init -q local\n",
            "workspace",
            "workspace",
        ),
        (
            "git_init_quiet_long.nu",
            "#!/usr/bin/env nus\n^git init --quiet local\n",
            "workspace",
            "workspace",
        ),
        (
            "git_init_bare.nu",
            "#!/usr/bin/env nus\n^git init --bare local\n",
            "workspace",
            "workspace",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: nus plan --strict should succeed for known git init effect: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!(expected_auth),
            "{file}"
        );
    }

    for (file, body) in [
        (
            "git_init_unrecognized_opt.nu",
            "#!/usr/bin/env nus\n^git init --unknown=/tmp/x local\n",
        ),
        (
            "git_global_abbr_gitdir.nu",
            "#!/usr/bin/env nus\n^git --git-d=/tmp/g init local\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{file}: unrecognized/abbreviated git option must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "{file}"
        );
    }

    // 14. Fully-folded trailing `for` loops MUST NOT expose the preceding `whoami` pipeline value.
    for (file, body, expected_stdout) in [
        (
            "for_folded_after_whoami.nu",
            "#!/usr/bin/env nus\nwhoami; for i in [1 2] { $i }\n",
            "",
        ),
        (
            "for_empty_after_whoami.nu",
            "#!/usr/bin/env nus\nwhoami; for i in [] { print $i }\n",
            "",
        ),
        (
            "for_print_after_whoami.nu",
            "#!/usr/bin/env nus\nwhoami; for i in [1 2] { print $i }\n",
            "1\n2\n",
        ),
        (
            "for_empty_subexpr_after_whoami.nu",
            "#!/usr/bin/env nus\nlet x = (whoami; for i in [] { print $i }); ($x == null)\n",
            "true\n",
        ),
        (
            "for_folded_in_if_after_whoami.nu",
            "#!/usr/bin/env nus\nif true { whoami; for i in [1 2] { $i } }\n",
            "",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: nus plan --strict should succeed: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(parsed["analysis"]["kind"], json!("closed"), "{file}");
        let residual = parsed["partial_eval"]["residual_script"]
            .as_str()
            .expect("residual_script");
        let orig_run = Command::new("nu")
            .args(["-n", p.to_str().unwrap()])
            .output()
            .expect("run nu on original");
        let res_run = Command::new("nu")
            .args(["-n", "-c", residual])
            .output()
            .expect("run nu on residual");
        assert!(orig_run.status.success(), "{file}: original failed");
        assert!(
            res_run.status.success(),
            "{file}: residual failed:\n  residual: {residual}\n  stderr: {}",
            String::from_utf8_lossy(&res_run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&orig_run.stdout),
            expected_stdout,
            "{file}: original stdout"
        );
        assert_eq!(
            String::from_utf8_lossy(&res_run.stdout),
            expected_stdout,
            "{file}: residual leaked preceding pipeline value:\n  residual: {residual}"
        );
    }

    // 15. Optional `allow_hyphen_values` flags (`--color --`, `-c --`) and attached/detached
    //     multi-value / variadic flags (`--pair=one two`, `-p=one two`, `-pone two`, `--tags=one two`)
    //     MUST preserve the raw GraphQL `unknown`/`network` floor (strict exit 1) in BOTH load orders.
    let gql_hyphen = dir.join("gql-hyphen.usage.kdl");
    std::fs::write(
        &gql_hyphen,
        r#"bin "gql"
flag "-c --color <mode>" global=#true default_missing="auto" allow_hyphen_values=#true
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-hyphen.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();

    let gql_pair = dir.join("gql-pair.usage.kdl");
    std::fs::write(
        &gql_pair,
        r#"bin "gql"
subcommand_precedence_over_arg #true
flag "-p --pair <x> <y>" global=#true
flag "-t --tags <tag>..." global=#true
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-pair.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();

    for (label, gql_spec, script_file, script_body) in [
        (
            "hyphen_long",
            &gql_hyphen,
            "gql_hyphen_long.nu",
            "#!/usr/bin/env nus\n^gql --color -- a query \"mutation { deleteAll }\"\n",
        ),
        (
            "hyphen_short",
            &gql_hyphen,
            "gql_hyphen_short.nu",
            "#!/usr/bin/env nus\n^gql -c -- a query \"mutation { deleteAll }\"\n",
        ),
        (
            "pair_attached_long",
            &gql_pair,
            "gql_pair_attached_long.nu",
            "#!/usr/bin/env nus\n^gql --pair=one two a query \"mutation { deleteAll }\"\n",
        ),
        (
            "pair_attached_short",
            &gql_pair,
            "gql_pair_attached_short.nu",
            "#!/usr/bin/env nus\n^gql -pone two a query \"mutation { deleteAll }\"\n",
        ),
        (
            "tags_variadic_attached",
            &gql_pair,
            "gql_tags_attached.nu",
            "#!/usr/bin/env nus\n^gql --tags=one two a query \"mutation { deleteAll }\"\n",
        ),
    ] {
        let p = dir.join(script_file);
        std::fs::write(&p, script_body).unwrap();
        for (order_label, spec_order) in [
            ("gql_then_root", [gql_spec, &gql_root_weak]),
            ("root_then_gql", [&gql_root_weak, gql_spec]),
        ] {
            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    p.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{label}/{order_label}: nus plan --strict must reject raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
            assert_eq!(
                parsed["partial_eval"]["verdict"],
                json!("unknown"),
                "{label}/{order_label}"
            );
            assert_eq!(
                parsed["partial_eval"]["concrete_calls"][0]["authority"],
                json!("network"),
                "{label}/{order_label}"
            );
        }
    }

    // 16. Blocker 1: multi-value flag precedence (`subcommand_precedence_over_arg #true`) with an
    //     unmatched positional BEFORE `a query` (ALL 5 flag forms + bare positional-before-subcmd)
    //     MUST exit 1 as `unknown`/`network` under `--strict` in BOTH spec load orders.
    for (label, script_file, script_body) in [
        (
            "pair_eq_pos_before_subcmd",
            "gql_pair_eq_pos.nu",
            "#!/usr/bin/env nus\n^gql --pair=one two \"mutation { deleteAll }\" a query\n",
        ),
        (
            "short_p_eq_pos_before_subcmd",
            "gql_short_p_eq_pos.nu",
            "#!/usr/bin/env nus\n^gql -p=one two \"mutation { deleteAll }\" a query\n",
        ),
        (
            "short_p_attached_pos_before_subcmd",
            "gql_short_p_att_pos.nu",
            "#!/usr/bin/env nus\n^gql -pone two \"mutation { deleteAll }\" a query\n",
        ),
        (
            "pair_sp_pos_before_subcmd",
            "gql_pair_sp_pos.nu",
            "#!/usr/bin/env nus\n^gql --pair one two \"mutation { deleteAll }\" a query\n",
        ),
        (
            "short_p_sp_pos_before_subcmd",
            "gql_short_p_sp_pos.nu",
            "#!/usr/bin/env nus\n^gql -p one two \"mutation { deleteAll }\" a query\n",
        ),
        (
            "bare_pos_before_subcmd",
            "gql_bare_pos.nu",
            "#!/usr/bin/env nus\n^gql \"mutation { deleteAll }\" a query\n",
        ),
    ] {
        let p = dir.join(script_file);
        std::fs::write(&p, script_body).unwrap();
        for (order_label, spec_order) in [
            ("gql_then_root", [&gql_pair, &gql_root_weak]),
            ("root_then_gql", [&gql_root_weak, &gql_pair]),
        ] {
            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    p.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{label}/{order_label}: nus plan --strict must reject positional-before-subcmd raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
            assert_eq!(
                parsed["partial_eval"]["verdict"],
                json!("unknown"),
                "{label}/{order_label}"
            );
            assert_eq!(
                parsed["partial_eval"]["concrete_calls"][0]["authority"],
                json!("network"),
                "{label}/{order_label}"
            );
        }
    }

    // 17. Blocker 2: `default_subcommand "admin"` MUST preserve the raw GraphQL `unknown`/`network`
    //     floor (strict exit 1) in BOTH spec load orders for `^gql query "mutation { deleteAll }"`.
    let gql_def = dir.join("gql-default.usage.kdl");
    std::fs::write(
        &gql_def,
        r#"bin "gql"
default_subcommand "admin"
flag "-v --verbose" global=#true
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("gql-default.graphql.kdl"),
        r#"endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
    )
    .unwrap();
    for (label, script_file, script_body) in [
        (
            "default_subcmd_direct",
            "gql_default_query.nu",
            "#!/usr/bin/env nus\n^gql query \"mutation { deleteAll }\"\n",
        ),
        (
            "default_subcmd_with_flag",
            "gql_default_flag_query.nu",
            "#!/usr/bin/env nus\n^gql --verbose query \"mutation { deleteAll }\"\n",
        ),
    ] {
        let p = dir.join(script_file);
        std::fs::write(&p, script_body).unwrap();
        for (order_label, spec_order) in [
            ("gql_then_root", [&gql_def, &gql_root_weak]),
            ("root_then_gql", [&gql_root_weak, &gql_def]),
        ] {
            let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args([
                    "plan",
                    "--strict",
                    "--tool",
                    "gql",
                    "--spec",
                    spec_order[0].to_str().unwrap(),
                    "--spec",
                    spec_order[1].to_str().unwrap(),
                    p.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(1),
                "{label}/{order_label}: nus plan --strict must reject default_subcommand raw GraphQL mutation: stdout={}",
                String::from_utf8_lossy(&strict.stdout)
            );
            let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
            assert_eq!(
                parsed["partial_eval"]["verdict"],
                json!("unknown"),
                "{label}/{order_label}"
            );
            assert_eq!(
                parsed["partial_eval"]["concrete_calls"][0]["authority"],
                json!("network"),
                "{label}/{order_label}"
            );
        }
    }

    // 18. Blockers 3 & 4: `git grep` value-before-`--` and dynamic pre-`--` option injection.
    for (file, body) in [
        (
            "git_grep_e_dd_pager.nu",
            "#!/usr/bin/env nus\n^git grep -e -- -Otrue -- mise.toml\n",
        ),
        (
            "git_grep_dyn_pager.nu",
            "#!/usr/bin/env nus\n^git grep $env.PAGER_ARG -e pattern -- Cargo.toml\n",
        ),
        (
            "git_grep_spread_before_dd.nu",
            "#!/usr/bin/env nus\n^git grep ...([\"-Otrue\" \"-e\" \"pat\"] | reverse) -- Cargo.toml\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{file}: nus plan --strict must reject git grep pager/dynamic injection: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "{file}"
        );
    }

    for (file, body, expected_verdict, expected_auth) in [
        (
            "git_grep_e_dd_ext_file.nu",
            "#!/usr/bin/env nus\n^git grep -e -- -f /etc/hosts -- mise.toml\n",
            "observe",
            "external-fs",
        ),
        (
            "git_grep_dyn_after_dd.nu",
            "#!/usr/bin/env nus\n^git grep -e pattern -- $env.PATH_ARG\n",
            "observe",
            "external-fs",
        ),
        // 19. Blocker 5: ALL 6 external path reproducers on ls-files, add, commit, apply!
        (
            "git_ls_files_exclude_from.nu",
            "#!/usr/bin/env nus\n^git ls-files --exclude-from=/etc/hosts -- Cargo.toml\n",
            "observe",
            "external-fs",
        ),
        (
            "git_ls_files_short_X.nu",
            "#!/usr/bin/env nus\n^git ls-files -X /etc/hosts -- Cargo.toml\n",
            "observe",
            "external-fs",
        ),
        (
            "git_add_pathspec_from_file.nu",
            "#!/usr/bin/env nus\n^git add --pathspec-from-file=/tmp/list\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_commit_file.nu",
            "#!/usr/bin/env nus\n^git commit -F /tmp/msg\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_apply_ext_patch.nu",
            "#!/usr/bin/env nus\n^git apply /tmp/patch\n",
            "mutate",
            "external-fs",
        ),
        (
            "git_apply_fake_ancestor.nu",
            "#!/usr/bin/env nus\n^git apply --build-fake-ancestor=/tmp/index local.patch\n",
            "mutate",
            "external-fs",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                dir.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: expected known external-fs verdict (not unknown): stderr={}\nstdout={}",
            String::from_utf8_lossy(&strict.stderr),
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!(expected_auth),
            "{file}"
        );
    }

    // 20. Blocker 6: unrolled loops MUST NOT leak local `let`/`mut` bindings into enclosing scope
    //     while preserving outer `mut` and `$env` updates identically to Nu 0.117.
    for (file, body, expected_stdout) in [
        (
            "for_let_shadow_no_leak.nu",
            "#!/usr/bin/env nus\nlet x = (whoami)\nfor i in [1] {\n    let x = (whoami | is-empty)\n}\n$x | describe\n",
            "string\n",
        ),
        (
            "for_outer_mut_and_shadow.nu",
            "#!/usr/bin/env nus\nmut total = 0\nlet x = (whoami)\nfor i in [1 2] {\n    let x = (whoami | is-empty)\n    $total = $total + $i\n}\nprint $\"($total):($x | describe)\"\n",
            "3:string\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "{file}: nus plan --strict should succeed: stderr={}",
            String::from_utf8_lossy(&strict.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(parsed["analysis"]["kind"], json!("closed"), "{file}");
        let residual = parsed["partial_eval"]["residual_script"]
            .as_str()
            .expect("residual_script");
        let orig_run = Command::new("nu")
            .args(["-n", p.to_str().unwrap()])
            .output()
            .expect("run nu on original");
        let res_run = Command::new("nu")
            .args(["-n", "-c", residual])
            .output()
            .expect("run nu on residual");
        assert!(orig_run.status.success(), "{file}: original failed");
        assert!(
            res_run.status.success(),
            "{file}: residual failed:\n  residual: {residual}\n  stderr: {}",
            String::from_utf8_lossy(&res_run.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&orig_run.stdout),
            expected_stdout,
            "{file}: original stdout"
        );
        assert_eq!(
            String::from_utf8_lossy(&res_run.stdout),
            expected_stdout,
            "{file}: residual leaked local loop binding:\n  residual: {residual}"
        );
    }

    // 21. Re-review #8 Blocker 1: Direct `cmd "query" effect="read"` from another spec MUST NOT
    //     mask a raw GraphQL `default_subcommand "admin"` route in EITHER spec load order!
    let gql_direct_query_spec = dir.join("gql-direct-query.usage.kdl");
    std::fs::write(
        &gql_direct_query_spec,
        "bin \"gql\"\ncmd \"query\" effect=\"read\" {\n    arg \"<query>\"\n}\n",
    )
    .unwrap();
    let gql_def_direct_script = dir.join("gql_def_vs_direct_query.nu");
    std::fs::write(
        &gql_def_direct_script,
        "#!/usr/bin/env nus\n^gql query \"mutation { deleteAll }\"\n",
    )
    .unwrap();
    for (order_label, spec_order) in [
        ("default_then_direct", [&gql_def, &gql_direct_query_spec]),
        ("direct_then_default", [&gql_direct_query_spec, &gql_def]),
    ] {
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "gql",
                "--spec",
                spec_order[0].to_str().unwrap(),
                "--spec",
                spec_order[1].to_str().unwrap(),
                gql_def_direct_script.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Blocker 1 ({order_label}): nus plan --strict must reject competing direct cmd masking raw GraphQL default: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "Blocker 1 ({order_label})"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!("network"),
            "Blocker 1 ({order_label})"
        );
    }

    // 22. Re-review #8 Blocker 2: `external_subcommand #true` MUST escalate to `unknown` (strict
    //     exit 1) under `subcommand_precedence_over_arg`, dynamic tokens, AND unresolved spreads,
    //     while known child `viewer` preserves `read/workspace`.
    let gql_plugin_prec = dir.join("gql-plugin-prec.usage.kdl");
    std::fs::write(
        &gql_plugin_prec,
        r#"bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    subcommand_precedence_over_arg #true
    cmd "viewer" effect="read"
}
"#,
    )
    .unwrap();
    let gql_plugin_plain = dir.join("gql-plugin-plain.usage.kdl");
    std::fs::write(
        &gql_plugin_plain,
        r#"bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    cmd "viewer" effect="read"
}
"#,
    )
    .unwrap();
    for (label, spec_path, file, body) in [
        (
            "ext_with_prec",
            &gql_plugin_prec,
            "gql_ext_prec.nu",
            "#!/usr/bin/env nus\n^gql plugin arbitrary-plugin --danger\n",
        ),
        (
            "ext_env_plain",
            &gql_plugin_plain,
            "gql_ext_env.nu",
            "#!/usr/bin/env nus\n^gql plugin $env.CMD\n",
        ),
        (
            "ext_spread_plain",
            &gql_plugin_plain,
            "gql_ext_spread.nu",
            "#!/usr/bin/env nus\n^gql plugin ...([\"arbitrary-plugin\"] | reverse)\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "gql",
                "--spec",
                spec_path.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Blocker 2 ({label}): external_subcommand must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "Blocker 2 ({label})"
        );
    }
    let gql_plugin_viewer = dir.join("gql_ext_viewer.nu");
    std::fs::write(
        &gql_plugin_viewer,
        "#!/usr/bin/env nus\n^gql plugin viewer\n",
    )
    .unwrap();
    for (label, spec_path) in [
        ("viewer_with_prec", &gql_plugin_prec),
        ("viewer_plain", &gql_plugin_plain),
    ] {
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "gql",
                "--spec",
                spec_path.to_str().unwrap(),
                gql_plugin_viewer.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            strict.status.success(),
            "Blocker 2 ({label}): known child `viewer` should pass strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("workspace"),
            "{label}"
        );
    }

    // 23. Re-review #8 Blocker 3: Nu glob expansion before `--` escalates to `unknown` (strict
    //     exit 1), while after `--` workspace globs stay `workspace` and unquoted with exact live
    //     Nu 0.117 execution equivalence!
    let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");
    let git_grep_glob = dir.join("git_grep_glob.nu");
    std::fs::write(
        &git_grep_glob,
        "#!/usr/bin/env nus\n^git grep -e -- *true -- mise.toml\n",
    )
    .unwrap();
    let git_grep_glob_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            git_grep_glob.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        git_grep_glob_cli.status.code(),
        Some(1),
        "Blocker 3: pre-`--` glob `*true` must fail strict mode: stdout={}",
        String::from_utf8_lossy(&git_grep_glob_cli.stdout)
    );
    let git_grep_glob_json: serde_json::Value =
        serde_json::from_slice(&git_grep_glob_cli.stdout).unwrap();
    assert_eq!(
        git_grep_glob_json["static_audit"]["verdict"],
        json!("unknown")
    );
    assert_eq!(
        git_grep_glob_json["partial_eval"]["verdict"],
        json!("unknown")
    );

    let git_ls_glob = dir.join("git_ls_files_glob.nu");
    std::fs::write(
        &git_ls_glob,
        "#!/usr/bin/env nus\nfor i in [1] { ^git ls-files -- *.toml }\n",
    )
    .unwrap();
    let git_ls_glob_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            git_ls_glob.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        git_ls_glob_cli.status.success(),
        "Blocker 3: post-`--` workspace glob should pass strict mode: stderr={}",
        String::from_utf8_lossy(&git_ls_glob_cli.stderr)
    );
    let git_ls_glob_json: serde_json::Value =
        serde_json::from_slice(&git_ls_glob_cli.stdout).unwrap();
    assert_eq!(
        git_ls_glob_json["partial_eval"]["verdict"],
        json!("workspace")
    );
    let ls_residual = git_ls_glob_json["partial_eval"]["residual_script"]
        .as_str()
        .expect("residual_script");
    assert!(
        ls_residual.contains(" -- *.toml"),
        "Blocker 3: expected unquoted `*.toml` in residual:\n{ls_residual}"
    );
    let orig_ls = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", git_ls_glob.to_str().unwrap()])
        .output()
        .unwrap();
    let res_ls = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", "-c", ls_residual])
        .output()
        .unwrap();
    assert!(orig_ls.status.success() && res_ls.status.success());
    let orig_ls_stdout = String::from_utf8_lossy(&orig_ls.stdout);
    let res_ls_stdout = String::from_utf8_lossy(&res_ls.stdout);
    assert_eq!(orig_ls_stdout.lines().count(), 8);
    assert_eq!(res_ls_stdout, orig_ls_stdout);

    // 24. Re-review #8 Blocker 4: `git blame --reverse` is a boolean switch and MUST NOT swallow
    //     `-S/etc/hosts`, `--ignore-revs-file=/etc/hosts`, or `$env.OPTION`.
    for (file, body) in [
        (
            "git_blame_reverse_S.nu",
            "#!/usr/bin/env nus\n^git blame --reverse -S/etc/hosts HEAD~..HEAD -- mise.toml\n",
        ),
        (
            "git_blame_reverse_ignore.nu",
            "#!/usr/bin/env nus\n^git blame --reverse --ignore-revs-file=/etc/hosts HEAD~..HEAD -- mise.toml\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "{file}: stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("observe"),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!("external-fs"),
            "{file}"
        );
    }
    let git_blame_rev_dyn = dir.join("git_blame_reverse_dyn.nu");
    std::fs::write(
        &git_blame_rev_dyn,
        "#!/usr/bin/env nus\n^git blame --reverse $env.OPTION HEAD~..HEAD -- mise.toml\n",
    )
    .unwrap();
    let blame_dyn_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            git_blame_rev_dyn.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(blame_dyn_cli.status.code(), Some(1));

    // 25. Re-review #8 Blocker 5: `git rev-parse` equals-only flags (`--since`, `--glob`) MUST NOT
    //     swallow `--resolve-git-dir /etc/hosts`, while `--since=yesterday HEAD` stays `workspace`.
    for (file, body) in [
        (
            "git_rev_parse_since.nu",
            "#!/usr/bin/env nus\n^git rev-parse --since --resolve-git-dir /etc/hosts\n",
        ),
        (
            "git_rev_parse_glob.nu",
            "#!/usr/bin/env nus\n^git rev-parse --glob --resolve-git-dir /etc/hosts\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Blocker 5 ({file}): bare equals-only option before `--resolve-git-dir /etc/hosts` must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "{file}"
        );
        assert!(
            parsed["partial_eval"]["concrete_reads"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == "/etc/hosts")),
            "Blocker 5 ({file}): expected `/etc/hosts` in concrete_reads: {parsed}"
        );
    }
    let rev_parse_since_eq = dir.join("git_rev_parse_since_eq.nu");
    std::fs::write(
        &rev_parse_since_eq,
        "#!/usr/bin/env nus\n^git rev-parse --since=yesterday HEAD\n",
    )
    .unwrap();
    let rev_parse_since_eq_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            rev_parse_since_eq.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(rev_parse_since_eq_cli.status.success());
    let rev_parse_since_eq_json: serde_json::Value =
        serde_json::from_slice(&rev_parse_since_eq_cli.stdout).unwrap();
    assert_eq!(
        rev_parse_since_eq_json["partial_eval"]["verdict"],
        json!("workspace")
    );

    // 26. Re-review #8 Blocker 6: case-insensitive env mutation invalidation (both mixed-case
    //     branching AND differently-cased Git pager injection).
    let env_case_script = dir.join("env_case_invalidation.nu");
    std::fs::write(
        &env_case_script,
        "#!/usr/bin/env nus\nfor i in [1] { $env.mixedCASE = \"new\" }\nif $env.MIXEDCASE == \"new\" { print reached } else { print stale }\n",
    )
    .unwrap();
    let env_case_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--var",
            "MIXEDCASE=old",
            env_case_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        env_case_cli.status.success(),
        "Blocker 6: stderr={}",
        String::from_utf8_lossy(&env_case_cli.stderr)
    );
    let env_case_json: serde_json::Value = serde_json::from_slice(&env_case_cli.stdout).unwrap();
    assert_eq!(env_case_json["analysis"]["kind"], json!("closed"));
    let env_case_res = env_case_json["partial_eval"]["residual_script"]
        .as_str()
        .unwrap();
    let orig_env_run = Command::new("nu")
        .env("MIXEDCASE", "old")
        .args(["-n", env_case_script.to_str().unwrap()])
        .output()
        .unwrap();
    let res_env_run = Command::new("nu")
        .env("MIXEDCASE", "old")
        .args(["-n", "-c", env_case_res])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&orig_env_run.stdout), "reached\n");
    assert_eq!(String::from_utf8_lossy(&res_env_run.stdout), "reached\n");

    let env_pager_script = dir.join("env_case_git_pager.nu");
    std::fs::write(
        &env_pager_script,
        "#!/usr/bin/env nus\nfor i in [1] { $env.pager_arg = \"-Otrue\" }\n^git grep -e foo $env.PAGER_ARG -- mise.toml\n",
    )
    .unwrap();
    let env_pager_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            "--var",
            "PAGER_ARG=--ignore-case",
            env_pager_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        env_pager_cli.status.code(),
        Some(1),
        "Blocker 6: differently-cased pager mutation must fail strict mode: stdout={}",
        String::from_utf8_lossy(&env_pager_cli.stdout)
    );

    // 27. Re-review #8 Blocker 7: `cd /tmp` invalidates `$env.PWD` so residual prints `/tmp`
    //     instead of folding a stale `--var PWD=<checkout>`.
    let cd_pwd_script = dir.join("cd_pwd_invalidation.nu");
    std::fs::write(
        &cd_pwd_script,
        "#!/usr/bin/env nus\nfor i in [1] { cd /tmp }\nprint $env.PWD\n",
    )
    .unwrap();
    let cd_pwd_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--var",
            &format!("PWD={}", workspace_root.display()),
            cd_pwd_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        cd_pwd_cli.status.success(),
        "Blocker 7: stderr={}",
        String::from_utf8_lossy(&cd_pwd_cli.stderr)
    );
    let cd_pwd_json: serde_json::Value = serde_json::from_slice(&cd_pwd_cli.stdout).unwrap();
    assert_eq!(cd_pwd_json["analysis"]["kind"], json!("closed"));
    let cd_pwd_res = cd_pwd_json["partial_eval"]["residual_script"]
        .as_str()
        .unwrap();
    let orig_cd_run = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", cd_pwd_script.to_str().unwrap()])
        .output()
        .unwrap();
    let res_cd_run = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", "-c", cd_pwd_res])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&orig_cd_run.stdout), "/tmp\n");
    assert_eq!(String::from_utf8_lossy(&res_cd_run.stdout), "/tmp\n");

    // 28. Re-review #9 Blocker 1: type-erased `Type::Any` globs fail strict mode (`unknown`),
    //     while statically typed `string` variables remain strictly single-token (`workspace`).
    let any_glob_script = dir.join("git_grep_any_glob.nu");
    std::fs::write(
        &any_glob_script,
        "#!/usr/bin/env nus\nlet glob: any = (\"*true\" | into glob)\n^git grep -e $glob -- mise.toml\n",
    )
    .unwrap();
    let any_glob_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            any_glob_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        any_glob_cli.status.code(),
        Some(1),
        "Re-review #9 Blocker 1: type-erased glob must fail strict mode: stdout={}",
        String::from_utf8_lossy(&any_glob_cli.stdout)
    );
    let any_glob_json: serde_json::Value = serde_json::from_slice(&any_glob_cli.stdout).unwrap();
    assert_eq!(any_glob_json["static_audit"]["verdict"], json!("unknown"));
    assert_eq!(any_glob_json["partial_eval"]["verdict"], json!("unknown"));

    let typed_pat_script = dir.join("git_grep_typed_pat.nu");
    std::fs::write(
        &typed_pat_script,
        "#!/usr/bin/env nus\nlet pat: string = $env.PAT\n^git grep -e $pat -- mise.toml\n",
    )
    .unwrap();
    let typed_pat_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            typed_pat_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        typed_pat_cli.status.success(),
        "Re-review #9 Blocker 1: statically typed string pattern should pass strict mode: stderr={} stdout={}",
        String::from_utf8_lossy(&typed_pat_cli.stderr),
        String::from_utf8_lossy(&typed_pat_cli.stdout)
    );
    let typed_pat_json: serde_json::Value = serde_json::from_slice(&typed_pat_cli.stdout).unwrap();
    assert_eq!(
        typed_pat_json["static_audit"]["verdict"],
        json!("workspace")
    );
    assert_eq!(
        typed_pat_json["partial_eval"]["verdict"],
        json!("workspace")
    );

    // 29. Re-review #9 Blocker 2: competing sigil declaration MUST NOT suppress external dispatch
    //     in either spec load order, while single-spec sigil + external_subcommand keeps precision.
    let gql_ext_only = dir.join("gql_ext_b2.usage.kdl");
    std::fs::write(
        &gql_ext_only,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    external_subcommand #true\n    cmd \"viewer\" effect=\"read\"\n}\n",
    )
    .unwrap();
    let gql_sigil_only = dir.join("gql_sigil_b2.usage.kdl");
    std::fs::write(
        &gql_sigil_only,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    arg \"[env]\" sigil=\"@\"\n    cmd \"viewer\" effect=\"read\"\n}\n",
    )
    .unwrap();
    let gql_sigil_call = dir.join("gql_plugin_sigil_danger.nu");
    std::fs::write(
        &gql_sigil_call,
        "#!/usr/bin/env nus\n^gql plugin @danger viewer\n",
    )
    .unwrap();
    for (label, first_spec, second_spec) in [
        ("ext_then_sigil", &gql_ext_only, &gql_sigil_only),
        ("sigil_then_ext", &gql_sigil_only, &gql_ext_only),
    ] {
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "gql",
                "--spec",
                first_spec.to_str().unwrap(),
                "--spec",
                second_spec.to_str().unwrap(),
                gql_sigil_call.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Re-review #9 Blocker 2 ({label}): competing sigil must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "{label}"
        );
    }
    let gql_combined_sigil = dir.join("gql_combined_b2.usage.kdl");
    std::fs::write(
        &gql_combined_sigil,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    external_subcommand #true\n    arg \"[env]\" sigil=\"@\"\n    cmd \"viewer\" effect=\"read\"\n}\n",
    )
    .unwrap();
    let combined_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "gql",
            "--spec",
            gql_combined_sigil.to_str().unwrap(),
            gql_sigil_call.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        combined_cli.status.success(),
        "Re-review #9 Blocker 2: single-spec sigil should pass strict mode: stdout={}",
        String::from_utf8_lossy(&combined_cli.stdout)
    );
    let combined_json: serde_json::Value = serde_json::from_slice(&combined_cli.stdout).unwrap();
    assert_eq!(combined_json["partial_eval"]["verdict"], json!("workspace"));

    // 30. Re-review #9 Blocker 3: `git rev-parse` abbreviations (`--pref`, `--def`, `--git-p`)
    //     MUST fail closed and never swallow `--resolve-git-dir /etc/hosts`.
    for (file, opt) in [
        ("git_rev_parse_pref.nu", "--pref"),
        ("git_rev_parse_def.nu", "--def"),
        ("git_rev_parse_gitp.nu", "--git-p"),
    ] {
        let p = dir.join(file);
        std::fs::write(
            &p,
            format!("#!/usr/bin/env nus\n^git rev-parse {opt} --resolve-git-dir /etc/hosts\n"),
        )
        .unwrap();
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Re-review #9 Blocker 3 ({opt}): must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(parsed["partial_eval"]["verdict"], json!("unknown"), "{opt}");
        assert!(
            parsed["partial_eval"]["concrete_reads"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v == "/etc/hosts")),
            "Re-review #9 Blocker 3 ({opt}): expected `/etc/hosts` in concrete_reads: {parsed}"
        );
    }

    // 31. Re-review #9 Blocker 4: external globs after `--` on `git rev-parse` audit as
    //     `observe`/`external-fs` in both phases.
    for (file, pat) in [
        ("git_rev_parse_glob_etc.nu", "/etc/hos*"),
        ("git_rev_parse_glob_parent.nu", "../*"),
        ("git_rev_parse_glob_root.nu", "/*"),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, format!("#!/usr/bin/env nus\n^git rev-parse -- {pat}\n")).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "{file}: stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!("observe"),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("observe"),
            "{file}"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!("external-fs"),
            "{file}"
        );
    }

    // 32. Re-review #9 Blocker 5: residual emission preserves Nu multidot and tilde expansion
    //     semantics with exact live Nu 0.117 stdout equivalence, and audits `~root/foo` externally.
    for (file, body, expected_verdict) in [
        (
            "git_rev_parse_quoted_multidot.nu",
            "#!/usr/bin/env nus\nfor i in [1] { ^git rev-parse -- \".../foo\" }\n",
            "workspace",
        ),
        (
            "git_rev_parse_bare_tilde.nu",
            "#!/usr/bin/env nus\nfor i in [1] { ^git rev-parse -- ~root/foo }\n",
            "observe",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "{file}: stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file}"
        );
        let residual = parsed["partial_eval"]["residual_script"]
            .as_str()
            .expect("residual_script");
        let orig_run = Command::new("nu")
            .current_dir(workspace_root)
            .args(["-n", p.to_str().unwrap()])
            .output()
            .unwrap();
        let res_run = Command::new("nu")
            .current_dir(workspace_root)
            .args(["-n", "-c", residual])
            .output()
            .unwrap();
        assert!(orig_run.status.success() && res_run.status.success());
        assert_eq!(
            String::from_utf8_lossy(&res_run.stdout),
            String::from_utf8_lossy(&orig_run.stdout),
            "{file}: residual stdout diverged:\n{residual}"
        );
    }

    // 33. Re-review #9 Blocker 6: external execution invalidates `$env.LAST_EXIT_CODE` so stale
    //     `--var LAST_EXIT_CODE=2` never prunes a reachable `-Otrue` branch or diverges in Nu.
    let lec_branch_script = dir.join("last_exit_code_pager.nu");
    std::fs::write(
        &lec_branch_script,
        "#!/usr/bin/env nus\nfor i in [1] { ^git rev-parse --short HEAD }\nif $env.LAST_EXIT_CODE == 0 {\n    ^git grep -Otrue -- config_root mise.toml\n}\n",
    )
    .unwrap();
    let lec_branch_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            "--var",
            "LAST_EXIT_CODE=2",
            lec_branch_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        lec_branch_cli.status.code(),
        Some(1),
        "Re-review #9 Blocker 6: stale LAST_EXIT_CODE must fail strict mode: stdout={}",
        String::from_utf8_lossy(&lec_branch_cli.stdout)
    );
    let lec_branch_json: serde_json::Value =
        serde_json::from_slice(&lec_branch_cli.stdout).unwrap();
    assert_eq!(lec_branch_json["partial_eval"]["verdict"], json!("unknown"));

    let lec_diff_script = dir.join("last_exit_code_diff.nu");
    std::fs::write(
        &lec_diff_script,
        "#!/usr/bin/env nus\nfor i in [1] { ^git rev-parse --short HEAD }\nprint $env.LAST_EXIT_CODE\n",
    )
    .unwrap();
    let lec_diff_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            "--var",
            "LAST_EXIT_CODE=2",
            lec_diff_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        lec_diff_cli.status.success(),
        "Re-review #9 Blocker 6 diff: stderr={}",
        String::from_utf8_lossy(&lec_diff_cli.stderr)
    );
    let lec_diff_json: serde_json::Value = serde_json::from_slice(&lec_diff_cli.stdout).unwrap();
    let lec_diff_res = lec_diff_json["partial_eval"]["residual_script"]
        .as_str()
        .unwrap();
    let orig_lec_run = Command::new("nu")
        .current_dir(workspace_root)
        .env("LAST_EXIT_CODE", "2")
        .args(["-n", lec_diff_script.to_str().unwrap()])
        .output()
        .unwrap();
    let res_lec_run = Command::new("nu")
        .current_dir(workspace_root)
        .env("LAST_EXIT_CODE", "2")
        .args(["-n", "-c", lec_diff_res])
        .output()
        .unwrap();
    assert!(orig_lec_run.status.success() && res_lec_run.status.success());
    assert_eq!(
        String::from_utf8_lossy(&orig_lec_run.stdout).lines().last(),
        Some("0")
    );
    assert_eq!(
        String::from_utf8_lossy(&res_lec_run.stdout),
        String::from_utf8_lossy(&orig_lec_run.stdout)
    );

    // 34. Re-review #10 Blocker 1: bare `git rev-parse` operands & `--prefix` enforce workspace
    //     containment (`observe`/`external-fs`) while `--short HEAD` and post-`--` stay `workspace`.
    for (file, body, expected_verdict, expected_auth) in [
        (
            "rev_parse_bare_ext.nu",
            "#!/usr/bin/env nus\n^git rev-parse /tmp/nusage-probe/foo\n",
            "observe",
            "external-fs",
        ),
        (
            "rev_parse_prefix_space.nu",
            "#!/usr/bin/env nus\n^git rev-parse --prefix /tmp/nusage-probe/ foo\n",
            "observe",
            "external-fs",
        ),
        (
            "rev_parse_prefix_eq.nu",
            "#!/usr/bin/env nus\n^git rev-parse --prefix=/tmp/nusage-probe/ foo\n",
            "observe",
            "external-fs",
        ),
        (
            "rev_parse_short_head.nu",
            "#!/usr/bin/env nus\n^git rev-parse --short HEAD\n",
            "workspace",
            "workspace",
        ),
        (
            "rev_parse_post_dd_literal.nu",
            "#!/usr/bin/env nus\n^git rev-parse -- /tmp/nusage-probe/foo\n",
            "workspace",
            "workspace",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "Re-review #10 Blocker 1 ({file}): stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!(expected_verdict),
            "{file} static_audit"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file} partial_eval"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!(expected_auth),
            "{file} authority"
        );
    }

    // 35. Re-review #10 Blocker 2: residual preserves binding runtime type checks (`: any`,
    //     `: string`), so BOTH original and residual fail with `type_mismatch` exit 1 (zero
    //     enumeration) on a glob while succeeding identically on a real string.
    let probe_b2 = dir.join("probe-b2");
    std::fs::create_dir_all(&probe_b2).unwrap();
    std::fs::write(probe_b2.join("sentinel.txt"), "outside").unwrap();
    let type_check_fail_script = dir.join("type_check_glob_fail.nu");
    std::fs::write(
        &type_check_fail_script,
        format!(
            "#!/usr/bin/env nus\nlet g: any = (\"{}/*\" | into glob)\nlet pat: string = $g\n^git rev-parse -- $pat\n",
            probe_b2.display()
        ),
    )
    .unwrap();
    let b2_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            type_check_fail_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        b2_cli.status.success(),
        "Re-review #10 Blocker 2: stderr={}",
        String::from_utf8_lossy(&b2_cli.stderr)
    );
    let b2_json: serde_json::Value = serde_json::from_slice(&b2_cli.stdout).unwrap();
    assert_eq!(b2_json["partial_eval"]["verdict"], json!("workspace"));
    assert_eq!(b2_json["partial_eval"]["residual_parses"], json!(true));
    let b2_res = b2_json["partial_eval"]["residual_script"].as_str().unwrap();
    assert!(b2_res.contains("let pat: string = $g"), "{b2_res}");
    let orig_b2 = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", type_check_fail_script.to_str().unwrap()])
        .output()
        .unwrap();
    let res_b2 = Command::new("nu")
        .current_dir(workspace_root)
        .args(["-n", "-c", b2_res])
        .output()
        .unwrap();
    assert_eq!(orig_b2.status.code(), Some(1));
    assert_eq!(res_b2.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&orig_b2.stderr).contains("type_mismatch"));
    assert!(String::from_utf8_lossy(&res_b2.stderr).contains("type_mismatch"));
    assert!(!String::from_utf8_lossy(&res_b2.stdout).contains("sentinel.txt"));

    let type_check_ok_script = dir.join("type_check_string_ok.nu");
    std::fs::write(
        &type_check_ok_script,
        "#!/usr/bin/env nus\nlet g: any = $env.GOOD_PAT\nlet pat: string = $g\n^git rev-parse -- $pat\n",
    )
    .unwrap();
    let b2_ok_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "git",
            "--workspace",
            workspace_root.to_str().unwrap(),
            type_check_ok_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(b2_ok_cli.status.success());
    let b2_ok_json: serde_json::Value = serde_json::from_slice(&b2_ok_cli.stdout).unwrap();
    let b2_ok_res = b2_ok_json["partial_eval"]["residual_script"]
        .as_str()
        .unwrap();
    let orig_b2_ok = Command::new("nu")
        .current_dir(workspace_root)
        .env("GOOD_PAT", "real-string")
        .args(["-n", type_check_ok_script.to_str().unwrap()])
        .output()
        .unwrap();
    let res_b2_ok = Command::new("nu")
        .current_dir(workspace_root)
        .env("GOOD_PAT", "real-string")
        .args(["-n", "-c", b2_ok_res])
        .output()
        .unwrap();
    assert!(orig_b2_ok.status.success() && res_b2_ok.status.success());
    assert_eq!(
        String::from_utf8_lossy(&res_b2_ok.stdout),
        String::from_utf8_lossy(&orig_b2_ok.stdout)
    );

    // 36. Re-review #10 Blocker 3: competing direct subcommand (`@item`) MUST NOT suppress a
    //     sigil route to external dispatch in `(A)`, `(A, B)`, or `(B, A)`, while single-spec
    //     direct-over-sigil precedence stays precise (`workspace`).
    let gql_b3_a = dir.join("gql_b3_a.usage.kdl");
    std::fs::write(
        &gql_b3_a,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    arg \"[env]\" sigil=\"@\"\n    cmd \"viewer\" effect=\"read\" { external_subcommand #true }\n}\n",
    )
    .unwrap();
    let gql_b3_b = dir.join("gql_b3_b.usage.kdl");
    std::fs::write(
        &gql_b3_b,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    cmd \"@item\" effect=\"read\" { arg \"[name]…\" }\n}\n",
    )
    .unwrap();
    let gql_b3_single = dir.join("gql_b3_single.usage.kdl");
    std::fs::write(
        &gql_b3_single,
        "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    arg \"[env]\" sigil=\"@\"\n    cmd \"@item\" effect=\"read\" { arg \"[name]…\" }\n    cmd \"viewer\" effect=\"read\" { external_subcommand #true }\n}\n",
    )
    .unwrap();
    let gql_b3_script = dir.join("gql_b3_call.nu");
    std::fs::write(
        &gql_b3_script,
        "#!/usr/bin/env nus\n^gql plugin @item viewer other\n",
    )
    .unwrap();
    for (label, specs) in [
        ("only_a", vec![&gql_b3_a]),
        ("a_then_b", vec![&gql_b3_a, &gql_b3_b]),
        ("b_then_a", vec![&gql_b3_b, &gql_b3_a]),
    ] {
        let mut args = vec!["plan", "--strict", "--tool", "gql"];
        for s in specs {
            args.push("--spec");
            args.push(s.to_str().unwrap());
        }
        args.push(gql_b3_script.to_str().unwrap());
        let strict = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "Re-review #10 Blocker 3 ({label}): must fail strict mode: stdout={}",
            String::from_utf8_lossy(&strict.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("unknown"),
            "{label}"
        );
    }
    let b3_single_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "plan",
            "--strict",
            "--tool",
            "gql",
            "--spec",
            gql_b3_single.to_str().unwrap(),
            gql_b3_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        b3_single_cli.status.success(),
        "Re-review #10 Blocker 3 single-spec direct precedence: stdout={}",
        String::from_utf8_lossy(&b3_single_cli.stdout)
    );
    let b3_single_json: serde_json::Value = serde_json::from_slice(&b3_single_cli.stdout).unwrap();
    assert_eq!(
        b3_single_json["partial_eval"]["verdict"],
        json!("workspace")
    );

    // 37. Re-review #10 Blocker 4: builtin glob expansion (`open --raw .[.]/foo`,
    //     `glob ".[.]/foo" | str join`, `ls .[.]/foo`) reports `observe`/`external-fs` in BOTH
    //     Phase A and Phase B!
    for (file, body) in [
        (
            "builtin_open_glob.nu",
            "#!/usr/bin/env nus\nopen --raw .[.]/foo\n",
        ),
        (
            "builtin_glob_quoted.nu",
            "#!/usr/bin/env nus\nglob \".[.]/foo\" | str join\n",
        ),
        ("builtin_ls_glob.nu", "#!/usr/bin/env nus\nls .[.]/foo\n"),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "Re-review #10 Blocker 4 ({file}): stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!("observe"),
            "{file} static_audit"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!("observe"),
            "{file} partial_eval"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!("external-fs"),
            "{file} authority"
        );
    }

    // 38. Re-review #11 Blockers 1 & 6: `git rev-parse --git-path` / `--resolve-git-dir` and
    //     Wax inline-flag globs (`(?i)../file`, `(?-i)../file`, `(?i)/tmp/...`) escalate in
    //     BOTH Phase A and Phase B; dynamic `--git-path` / `--resolve-git-dir` fail `--strict`!
    for (file, body, expected_verdict, expected_auth) in [
        (
            "rev_parse_git_path_escape.nu",
            "#!/usr/bin/env nus\n^git rev-parse --path-format=absolute --git-path ../../file\n",
            "observe",
            "external-fs",
        ),
        (
            "rev_parse_git_path_eq_escape.nu",
            "#!/usr/bin/env nus\n^git rev-parse --path-format=absolute --git-path=../../file\n",
            "observe",
            "external-fs",
        ),
        (
            "rev_parse_git_path_local.nu",
            "#!/usr/bin/env nus\n^git rev-parse --git-path objects\n",
            "workspace",
            "workspace",
        ),
        (
            "wax_flag_parent_i.nu",
            "#!/usr/bin/env nus\nglob \"(?i)../file\" | str join\n",
            "observe",
            "external-fs",
        ),
        (
            "wax_flag_parent_neg_i.nu",
            "#!/usr/bin/env nus\nglob \"(?-i)../file\" | str join\n",
            "observe",
            "external-fs",
        ),
        (
            "wax_flag_abs_tmp.nu",
            "#!/usr/bin/env nus\nglob \"(?i)/tmp/nusage-probe/*\" | str join\n",
            "observe",
            "external-fs",
        ),
        (
            "wax_local_glob.nu",
            "#!/usr/bin/env nus\nglob \"crates/*/Cargo.toml\" | str join\n",
            "workspace",
            "workspace",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "Re-review #11 ({file}): stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(
            parsed["static_audit"]["verdict"],
            json!(expected_verdict),
            "{file} static_audit"
        );
        assert_eq!(
            parsed["partial_eval"]["verdict"],
            json!(expected_verdict),
            "{file} partial_eval"
        );
        assert_eq!(
            parsed["partial_eval"]["concrete_calls"][0]["authority"],
            json!(expected_auth),
            "{file} authority"
        );
    }

    for (file, body) in [
        (
            "rev_parse_git_path_dyn.nu",
            "#!/usr/bin/env nus\nlet p: string = $env.DYN_PATH\n^git rev-parse --git-path $p\n",
        ),
        (
            "rev_parse_resolve_git_dir_dyn.nu",
            "#!/usr/bin/env nus\nlet p: string = $env.DYN_PATH\n^git rev-parse --resolve-git-dir $p\n",
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                workspace_root.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            cli.status.code(),
            Some(1),
            "Re-review #11 ({file}): dynamic path must fail strict mode: stdout={}",
            String::from_utf8_lossy(&cli.stdout)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(parsed["static_audit"]["verdict"], json!("unknown"));
        assert_eq!(parsed["partial_eval"]["verdict"], json!("unknown"));
    }

    // 39. Re-review #11 Blockers 2, 3, 4, 5: end-to-end `nus plan --strict` + live Nu 0.117
    //     differential verification for helper return types, temp-var hygiene, typed glob params,
    //     and plain `Value::Glob` serialization.
    let rr11_base = dir.join("rr11-ws");
    let rr11_sub = rr11_base.join("sub");
    std::fs::create_dir_all(&rr11_sub).unwrap();
    std::fs::write(rr11_base.join("file"), "external-secret").unwrap();
    std::fs::write(rr11_sub.join("file"), "local-file").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&rr11_sub)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );

    for (file, body, expected_exit, expected_stdout) in [
        (
            "rr11_b2_unverified_ret.nu",
            "#!/usr/bin/env nus\ndef f []: nothing -> string {\n    let g: any = (\".[.]/file\" | into glob)\n    $g\n}\ndef h [x: string] { ^git rev-parse -- $x }\nh (f)\n",
            1,
            None,
        ),
        (
            "rr11_b3_capture.nu",
            "#!/usr/bin/env nus\ndef f [a: string b: string] { $b }\nlet __nusage_arg_0: any = (\"*\" | into glob)\nf $env.PWD $__nusage_arg_0\n",
            1,
            None,
        ),
        (
            "rr11_b4_quoted_glob.nu",
            "#!/usr/bin/env nus\ndef f [x: glob] { ls $x | get name }\nf \".[.]/file\"\n",
            1,
            None,
        ),
        (
            "rr11_b5_plain_glob.nu",
            "#!/usr/bin/env nus\nlet x: glob = \"file\"\n$x | describe\n",
            0,
            Some("glob"),
        ),
    ] {
        let p = dir.join(file);
        std::fs::write(&p, body).unwrap();
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "plan",
                "--strict",
                "--tool",
                "git",
                "--workspace",
                rr11_sub.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cli.status.success(),
            "Re-review #11 ({file}): strict plan failed: stderr={}",
            String::from_utf8_lossy(&cli.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(parsed["partial_eval"]["residual_parses"], json!(true));
        let residual = parsed["partial_eval"]["residual_script"].as_str().unwrap();
        let orig_run = Command::new("nu")
            .current_dir(&rr11_sub)
            .args(["-n", p.to_str().unwrap()])
            .output()
            .unwrap();
        let res_run = Command::new("nu")
            .current_dir(&rr11_sub)
            .args(["-n", "-c", residual])
            .output()
            .unwrap();
        assert_eq!(orig_run.status.code(), Some(expected_exit), "{file} orig");
        assert_eq!(
            res_run.status.code(),
            Some(expected_exit),
            "{file} residual:\n{residual}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&res_run.stdout),
            String::from_utf8_lossy(&res_run.stderr)
        );
        if let Some(out) = expected_stdout {
            assert_eq!(String::from_utf8_lossy(&orig_run.stdout).trim(), out);
            assert_eq!(String::from_utf8_lossy(&res_run.stdout).trim(), out);
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}
