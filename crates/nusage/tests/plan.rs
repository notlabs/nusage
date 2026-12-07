//! End-to-end integration tests for `nusage::plan` (`nus plan`):
//! - workspace `.usage.kdl` `nusage-effect` auto-discovery
//! - side-effect-free `#USAGE` argument parsing into `$usage`
//! - Phase A static effect/authority/tool-graph audit + Phase B partial evaluation & residualization
//! - Draft 2020-12 JSON Schema conformance against `schemas/plan-report.schema.json`

use std::path::PathBuf;

use nusage::{PlanOptions, plan, validate};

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
    std::fs::write(
        dir.join(".config/mise/conf.d/demo/demo.usage.kdl"),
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

    // 1. Offline mode (--live omitted -> false): prunes `demo export` and classifies as pure!
    let report_offline = plan(
        &script,
        &PlanOptions {
            cli_args: vec!["--out".into(), "merged.kdl".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report_offline.static_audit.verdict, "observe");
    assert_eq!(report_offline.partial_eval.verdict, "pure");
    assert_eq!(report_offline.partial_eval.cell_kind, "derivation");
    assert!(report_offline.partial_eval.cacheable);
    assert_eq!(report_offline.partial_eval.pruned_branches, 1);
    assert_eq!(
        report_offline.partial_eval.concrete_reads,
        vec!["a.kdl", "b.kdl", "c.kdl"]
    );
    assert_eq!(report_offline.partial_eval.concrete_writes, vec!["merged.kdl"]);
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
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report_live.partial_eval.verdict, "observe");
    assert_eq!(report_live.partial_eval.cell_kind, "observation");
    assert!(!report_live.partial_eval.cacheable);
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
