//! End-to-end integration tests for Slice 1 (`nusage-input` typed stdin & absent-vs-`null` `PipelineInput` / `Option<FiniteValue>`):
//!
//! - Canonical `.usage.kdl` lifting (`nusage-input`, `nusage-encode`, `nusage-via`)
//! - Binary wrapper with `via="-"`, `replaces="arg:file"`, JSON + Draft 2020-12 schema validation, JSONL framing, custom `nusage-encode`, and composition with `nusage-error` Result envelopes
//! - Script shim + `nus` interpreter enforcement of `#USAGE nusage-input`
//! - Explicit distinction between `PipelineInput::Absent` and `PipelineInput::Present { value: null }` and rejection of undeclared `$in` as a pure/closed input.

use std::path::{Path, PathBuf};
use std::process::Command;

use nusage::{AnalysisKind, EffectStatus, PipelineInput, PlanOptions, generate_with, plan, spec};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("nusage-typed-input-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schemas")).unwrap();
    dir
}

fn find_nu() -> Option<String> {
    if Command::new("nu").arg("--version").output().is_ok() {
        return Some("nu".to_string());
    }
    if let Ok(home) = std::env::var("HOME") {
        let mise_nu = format!("{home}/.local/share/mise/installs/nu/latest/.mise-bins/nu");
        if Path::new(&mise_nu).is_file() {
            return Some(mise_nu);
        }
    }
    assert!(
        std::env::var("CI").as_deref() != Ok("true"),
        "nu is not on PATH"
    );
    None
}

fn nus_bin_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nus"))
        .parent()
        .expect("nus binary parent dir")
        .to_path_buf()
}

fn run_nu(script: &str, extra_path: &[&Path]) -> std::process::Output {
    let nu = find_nu().expect("nu available");
    let mut paths: Vec<PathBuf> = extra_path.iter().map(|p| p.to_path_buf()).collect();
    paths.push(nus_bin_dir());
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let joined = std::env::join_paths(paths).unwrap();
    Command::new(nu)
        .args(["-n", "-c", script])
        .env("PATH", joined)
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn binary_nusage_input_via_replaces_schema_jsonl_encode_and_errors_live() {
    use std::os::unix::fs::PermissionsExt;
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("binary");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Fake CLI `docproc`:
    // - `docproc check <file-or-->`: reads file or stdin, returns JSON; exits 2 on name=="reject"
    // - `docproc batch`: reads JSONL from stdin, counts non-empty lines, returns JSON `{count: N}`
    // - `docproc csv`: echoes stdin lines as raw text
    let fake_bin = bin_dir.join("docproc");
    std::fs::write(
        &fake_bin,
        r#"#!/bin/sh
sub="$1"
shift
case "$sub" in
  check)
    src="$1"
    if [ "$src" = "-" ]; then
      payload="$(cat)"
      via="stdin"
    else
      payload="$(cat "$src")"
      via="file:$src"
    fi
    case "$payload" in
      *'"name":"reject"'*)
        printf '{"reason":"rejected-name"}\n'
        exit 2
        ;;
      *)
        printf '{"via":"%s","raw":%s}\n' "$via" "$payload"
        exit 0
        ;;
    esac
    ;;
  batch)
    n=0
    while IFS= read -r line; do
      [ -n "$line" ] && n=$((n + 1))
    done
    printf '{"count":%d}\n' "$n"
    exit 0
    ;;
  csv)
    cat
    exit 0
    ;;
esac
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_bin, perms).unwrap();

    std::fs::write(
        dir.join("schemas/doc-in.schema.json"),
        r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "required": ["id", "name"],
  "properties": {
    "id": { "type": "integer", "minimum": 1 },
    "name": { "type": "string", "minLength": 1 }
  }
}"#,
    )
    .unwrap();

    let spec_path = dir.join("docproc.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "docproc"
bin "docproc"

cmd "check" help="Validate a document from file or stdin" {
    arg "[file]" help="Path to JSON document"
    nusage-input "json" framing="json" media_type="application/json" required=#false via="-" replaces="arg:file" {
        schema file="schemas/doc-in.schema.json"
    }
    output ("record<via: string, raw: record<id: int, name: string>>")"json" framing="json" default=#true
    nusage-error ("record<reason: string>")"Rejected" code=2 channel="stdout" framing="json"
}

cmd "batch" help="Process JSONL items on stdin" {
    nusage-input ("list<record<id: int>>")"jsonl" framing="jsonl" required=#true
    output ("record<count: int>")"json" framing="json" default=#true
}

cmd "csv" help="Accept CSV via custom encoder" {
    nusage-input ("table<k: string, v: int>")"csv" required=#true {
        nusage-encode "to csv --noheaders"
    }
}
"#,
    )
    .unwrap();

    // Canonical usage spec keeps zero `nusage-input` / `nusage-encode` / `nusage-error` nodes.
    let canonical = spec(&spec_path, &[]).unwrap();
    assert!(!canonical.contains("nusage-input"), "{canonical}");
    assert!(!canonical.contains("nusage-encode"), "{canonical}");
    assert!(!canonical.contains("nusage-error"), "{canonical}");

    let mod_path = dir.join("docproc.nu");
    let module_src = generate_with(&spec_path, Some(&mod_path), &[], None).unwrap();
    assert!(
        module_src.contains("def \"nus encoded-strict\""),
        "expected input schema helper:\n{module_src}"
    );
    assert!(
        module_src.contains("@usage 'nusage-input \"json\""),
        "expected self-describing input attr:\n{module_src}"
    );
    std::fs::write(&mod_path, &module_src).unwrap();

    let sample_file = dir.join("sample.json");
    std::fs::write(&sample_file, r#"{"id":42,"name":"from-file"}"#).unwrap();

    // 1. Live Nu test: piped stdin injects `via="-"`, validates input schema, returns Ok!
    let script = format!(
        r#"
use {} *
let r_stdin = ({{id: 7, name: "ok"}} | docproc check)
let r_file = (docproc check {})
let r_err = ({{id: 9, name: "reject"}} | docproc check)
let r_conflict = (try {{ ({{id: 7, name: "ok"}} | docproc check {}); "unexpected" }} catch {{|e| $e.msg }})
let r_bad_schema = (try {{ ({{id: 0, name: "bad"}} | docproc check); "unexpected" }} catch {{|e| $e.msg }})
let r_batch = ([{{id: 1}}, {{id: 2}}, {{id: 3}}] | docproc batch)
let r_csv = ([[k, v]; [a, 1], [b, 2]] | docproc csv | str trim)
{{
    r_stdin: $r_stdin,
    r_file: $r_file,
    r_err: $r_err,
    r_conflict: $r_conflict,
    r_bad_schema: $r_bad_schema,
    r_batch: $r_batch,
    r_csv: $r_csv
}} | to json --raw
"#,
        mod_path.display(),
        sample_file.display(),
        sample_file.display()
    );
    let out = run_nu(&script, &[&bin_dir]);
    assert!(
        out.status.success(),
        "nu failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["r_stdin"]["_tag"], "Ok");
    assert_eq!(val["r_stdin"]["value"]["via"], "stdin");
    assert_eq!(val["r_stdin"]["value"]["raw"]["id"], 7);
    assert_eq!(val["r_file"]["_tag"], "Ok");
    assert!(
        val["r_file"]["value"]["via"]
            .as_str()
            .unwrap()
            .starts_with("file:")
    );
    assert_eq!(val["r_err"]["_tag"], "Err");
    assert_eq!(val["r_err"]["error"]["_tag"], "Rejected");
    assert_eq!(val["r_err"]["error"]["data"]["reason"], "rejected-name");
    assert!(
        val["r_conflict"]
            .as_str()
            .unwrap()
            .contains("cannot supply both pipeline input and `arg:file`"),
        "unexpected conflict msg: {}",
        val["r_conflict"]
    );
    assert!(
        val["r_bad_schema"]
            .as_str()
            .unwrap()
            .contains("input does not match declared schema"),
        "unexpected schema defect msg: {}",
        val["r_bad_schema"]
    );
    assert_eq!(val["r_batch"]["count"], 3);
    assert_eq!(val["r_csv"], "a,1\nb,2");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn script_shim_and_interpreter_enforce_nusage_input() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("script");
    let script_path = dir.join("double.nu");
    std::fs::write(
        &script_path,
        r#"#!/usr/bin/env nus
#USAGE output (int)"result" default=#true
#NUSAGE nusage-input (int)"number" required=#true

$in * 2
"#,
    )
    .unwrap();

    let shim_path = dir.join("double-shim.nu");
    let shim_src = generate_with(&script_path, Some(&shim_path), &[], None).unwrap();
    assert!(
        shim_src.contains("]: int -> int {"),
        "expected typed int -> int shim signature:\n{shim_src}"
    );
    std::fs::write(&shim_path, &shim_src).unwrap();

    // Run via generated shim in Nu (`export def main` is called by the module stem).
    let out = run_nu(
        &format!("use {}; 21 | double-shim", shim_path.display()),
        &[],
    );
    assert!(
        out.status.success(),
        "shim failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");

    // Direct CLI `nus <script>` with piped stdin succeeds; with closed/null stdin? Check missing
    // stdin on a tty/non-stream returns exit code 2 via `interpret`, and piped stdin returns 42.
    let nus_exe = PathBuf::from(env!("CARGO_BIN_EXE_nus"));
    let mut child = Command::new(&nus_exe)
        .arg(&script_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env(
            "PATH",
            format!(
                "{}:{}",
                Path::new(&find_nu().unwrap())
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"21\n").unwrap();
    }
    let cli_out = child.wait_with_output().unwrap();
    assert!(
        cli_out.status.success(),
        "cli interpret failed:\n{}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&cli_out.stdout).trim(), "42");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_input_preserves_wire_json_and_replays_the_same_native_values_as_stdin() {
    let dir = temp_dir("schema-types");
    let script = dir.join("event.nu");
    std::fs::write(
        dir.join("schemas/event.json"),
        r#"{
  "type": "object",
  "required": ["at", "epoch", "elapsed", "size", "data"],
  "properties": {
    "at": {"type": "string", "format": "date-time"},
    "epoch": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}},
    "elapsed": {"type": "number", "x-nu": {"type": "duration", "unit": "ms"}},
    "extra": {"type": "integer", "x-nu": {"type": "duration", "unit": "sec"}},
    "size": {"type": "integer", "minimum": 2, "x-nu": {"type": "filesize", "unit": "kB"}},
    "data": {"type": "string", "contentEncoding": "base64"}
  }
}"#,
    )
    .unwrap();
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#NUSAGE nusage-input "event" framing="json" required=#true {
#NUSAGE   schema file="schemas/event.json"
#NUSAGE }
$in | to nuon
"#,
    )
    .unwrap();

    let mut event = json!({
        "at": "2026-03-22T01:02:03+01:00", "epoch": 5, "elapsed": 12, "size": 8, "data": "AP8="
    });
    let strict = |value: &serde_json::Value| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["plan", "--strict", "--input-json", &value.to_string()])
            .arg(&script)
            .output()
            .unwrap()
    };
    let out = strict(&event);
    assert!(out.status.success(), "{out:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report.call.pipeline_input,
        PipelineInput::Present {
            value: event.clone()
        }
    );

    let live = |value: &serde_json::Value| {
        run_nu(
            &format!(
                "'{value}' | ^nus {}",
                nusage_nu::word(&script.to_string_lossy())
            ),
            &[],
        )
    };
    let has_nu = find_nu().is_some();
    if has_nu {
        for result in [
            live(&event),
            run_nu(&report.partial_eval.residual_script, &[]),
        ] {
            assert!(result.status.success(), "{result:?}");
            let value =
                nuon::from_nuon(String::from_utf8_lossy(&result.stdout).trim(), None).unwrap();
            let row = value.as_record().unwrap();
            assert_eq!(row["at"].as_date().unwrap().to_rfc3339(), event["at"]);
            assert_eq!(row["epoch"].as_date().unwrap().timestamp().as_second(), 5);
            assert_eq!(row["elapsed"].as_duration().unwrap(), 12_000_000);
            assert!(row["extra"].is_nothing());
            assert_eq!(row["size"].as_filesize().unwrap().get(), 8000);
            assert_eq!(row["data"].as_binary().unwrap(), &[0, 255]);
        }
    }

    // The minimum applies to the count of kB before conversion to bytes.
    event["size"] = json!(1);
    let mut failures = vec![strict(&event)];
    if has_nu {
        failures.push(live(&event));
    }
    for bad in failures {
        assert!(
            !bad.status.success()
                && String::from_utf8_lossy(&bad.stderr).contains("does not match declared schema"),
            "{bad:?}"
        );
    }

    // JSONL uses one schema per line. A second row exercises the optional field and a fraction.
    let rows = dir.join("rows.nu");
    std::fs::write(
        &rows,
        std::fs::read_to_string(&script)
            .unwrap()
            .replace("framing=\"json\"", "framing=\"jsonl\""),
    )
    .unwrap();
    event["size"] = json!(8);
    let mut second = event.clone();
    second["elapsed"] = json!(1.5);
    second["extra"] = json!(3);
    let batch = json!([event, second]);
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["plan", "--strict", "--input-json", &batch.to_string()])
        .arg(&rows)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report.call.pipeline_input,
        PipelineInput::Present { value: batch }
    );
    if has_nu {
        let pipe = format!(
            "'{event}\n{second}' | ^nus {}",
            nusage_nu::word(&rows.to_string_lossy())
        );
        for result in [
            run_nu(&pipe, &[]),
            run_nu(&report.partial_eval.residual_script, &[]),
        ] {
            assert!(result.status.success(), "{result:?}");
            let value =
                nuon::from_nuon(String::from_utf8_lossy(&result.stdout).trim(), None).unwrap();
            let rows = value.as_list().unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows[0].as_record().unwrap()["extra"].is_nothing());
            let row = rows[1].as_record().unwrap();
            assert_eq!(row["elapsed"].as_duration().unwrap(), 1_500_000);
            assert_eq!(row["extra"].as_duration().unwrap(), 3_000_000_000);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn planner_distinguishes_absent_input_from_explicit_null_and_flags_undeclared_stdin() {
    let dir = temp_dir("plan-input");

    // 1. Script declaring a required nullable `nusage-input` (`oneof<record<x: int>, nothing>`)
    //    via `#NUSAGE` while keeping `#USAGE` 100% canonical for Mise and raw `usage`.
    let declared_script = dir.join("nullable-in.nu");
    std::fs::write(
        &declared_script,
        r#"#!/usr/bin/env nus
#MISE description="Handle nullable JSON hook payload"
#USAGE output (int)"result" default=#true
#NUSAGE nusage-input ("oneof<record<x: int>, nothing>")"payload" framing="json" required=#true

if $in == null { 0 } else { $in.x }
"#,
    )
    .unwrap();

    // Absent pipeline input -> OpenAnalysis with `still_requires: ["input:payload"]`!
    let rep_absent = plan(
        &declared_script,
        &PlanOptions {
            pipeline_input: PipelineInput::Absent,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rep_absent.call.pipeline_input, PipelineInput::Absent);
    assert_eq!(rep_absent.analysis.kind, AnalysisKind::Open);
    assert!(!rep_absent.analysis.pure);
    assert!(
        rep_absent
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "input:payload"),
        "{:?}",
        rep_absent.analysis.still_requires
    );

    // Explicit `null` pipeline input -> Present { value: null } -> Closed + EffectFree = Pure!
    let rep_null = plan(
        &declared_script,
        &PlanOptions {
            pipeline_input: PipelineInput::Present { value: json!(null) },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        rep_null.call.pipeline_input,
        PipelineInput::Present { value: json!(null) }
    );
    assert_eq!(rep_null.analysis.kind, AnalysisKind::Closed);
    assert_eq!(rep_null.analysis.effect_status, EffectStatus::EffectFree);
    assert!(rep_null.analysis.pure);
    assert!(rep_null.analysis.still_requires.is_empty());
    assert_eq!(rep_null.partial_eval.residual_script, "0");

    // Explicit `{"x": 42}` and record with extra fields -> Closed + EffectFree = Pure, folds to `42`!
    for valid_record in [json!({ "x": 42 }), json!({ "x": 42, "extra": "ok" })] {
        let rep_val = plan(
            &declared_script,
            &PlanOptions {
                pipeline_input: PipelineInput::Present {
                    value: valid_record.clone(),
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_val.analysis.kind, AnalysisKind::Closed);
        assert_eq!(rep_val.analysis.effect_status, EffectStatus::EffectFree);
        assert!(rep_val.analysis.pure);
        assert_eq!(rep_val.partial_eval.residual_script, "42");
    }

    // Negative regressions: invalid pipeline inputs MUST be rejected natively BEFORE binding `Known`!
    for invalid_payload in [
        json!({ "x": "42" }),
        json!({}),
        json!("wrong"),
        json!({ "x": null }),
    ] {
        let err = plan(
            &declared_script,
            &PlanOptions {
                pipeline_input: PipelineInput::Present {
                    value: invalid_payload.clone(),
                },
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(
            err.message.contains("invalid pipeline input"),
            "expected planner to reject invalid input {invalid_payload}, got: {err}"
        );
    }

    // Also verify failing cell-path on an `any`-typed input diagnoses `Unsupported` instead of
    // silently claiming `Closed`/`Pure` with residual `$in.x`.
    let any_script = dir.join("any-in.nu");
    std::fs::write(
        &any_script,
        r#"#!/usr/bin/env nus
#USAGE output (int)"result" default=#true
#NUSAGE nusage-input "payload" framing="json" required=#true

$in.x
"#,
    )
    .unwrap();
    for bad_any in [json!({}), json!("wrong")] {
        let rep_bad = plan(
            &any_script,
            &PlanOptions {
                pipeline_input: PipelineInput::Present {
                    value: bad_any.clone(),
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            rep_bad.analysis.kind,
            AnalysisKind::Unsupported,
            "expected Unsupported for failing cell-path on {bad_any}: {:?}",
            rep_bad.analysis
        );
        assert!(!rep_bad.analysis.pure);
    }

    // Also verify schema-backed `nusage-input` validates against Draft 2020-12 JSON Schema in `plan`.
    let schema_script = dir.join("schema-in.nu");
    std::fs::write(
        &schema_script,
        r#"#!/usr/bin/env nus
#USAGE output (int)"result" default=#true
#NUSAGE nusage-input "payload" framing="json" required=#true {
#NUSAGE   schema "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"integer\",\"minimum\":1}},\"required\":[\"x\"],\"additionalProperties\":false}"
#NUSAGE }

$in.x
"#,
    )
    .unwrap();
    let rep_schema_ok = plan(
        &schema_script,
        &PlanOptions {
            pipeline_input: PipelineInput::Present {
                value: json!({ "x": 7 }),
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(rep_schema_ok.analysis.pure);
    assert_eq!(rep_schema_ok.partial_eval.residual_script, "7");
    let err_schema_min = plan(
        &schema_script,
        &PlanOptions {
            pipeline_input: PipelineInput::Present {
                value: json!({ "x": 0 }),
            },
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err_schema_min
            .message
            .contains("does not match declared schema"),
        "expected schema violation for x=0, got: {err_schema_min}"
    );

    // 2. Run the SAME `nullable-in.nu` fixture through native Nu shim AND the `nus` interpreter,
    //    verifying JSON framing parity and distinct diagnostics for missing stream, empty pipe,
    //    malformed JSON, and wrong JSON type.
    if let Some(nu_bin) = find_nu() {
        let shim_path = dir.join("nullable-shim.nu");
        let shim_src = generate_with(&declared_script, Some(&shim_path), &[], None).unwrap();
        std::fs::write(&shim_path, &shim_src).unwrap();

        let shim_42 = run_nu(
            &format!("use {}; {{x: 42}} | nullable-shim", shim_path.display()),
            &[],
        );
        assert!(
            shim_42.status.success(),
            "native Nu shim {{x: 42}} failed:\n{}",
            String::from_utf8_lossy(&shim_42.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&shim_42.stdout).trim(), "42");

        let shim_null = run_nu(
            &format!("use {}; null | nullable-shim", shim_path.display()),
            &[],
        );
        assert!(
            shim_null.status.success(),
            "native Nu shim null failed:\n{}",
            String::from_utf8_lossy(&shim_null.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&shim_null.stdout).trim(), "0");

        let nus_exe = PathBuf::from(env!("CARGO_BIN_EXE_nus"));
        let nu_exe = Command::new(&nu_bin)
            .args(["-n", "-c", "print $nu.current-exe"])
            .env_remove("MISE_LOCKED")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from(&nu_bin));
        let test_bin = dir.join("test-bin");
        std::fs::create_dir_all(&test_bin).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let _ = symlink(&nus_exe, test_bin.join("nus"));
            if nu_exe.is_file() {
                let _ = symlink(&nu_exe, test_bin.join("nu"));
            }
        }
        // `mise run` leaves its own installs out of a task's PATH, so `nu` is here too.
        #[cfg(windows)]
        std::fs::copy(&nu_exe, test_bin.join("nu.exe")).unwrap();
        let mut path_entries = vec![test_bin, nus_exe.parent().unwrap().to_path_buf()];
        if let Some(nu_dir) = nu_exe.parent().filter(|p| !p.as_os_str().is_empty()) {
            path_entries.push(nu_dir.to_path_buf());
        }
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let path_with_tools = std::env::join_paths(path_entries).unwrap();
        let run_interp = |stdin_bytes: Option<&[u8]>| -> std::process::Output {
            let mut cmd = Command::new(&nus_exe);
            cmd.arg(&declared_script)
                .env("PATH", &path_with_tools)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            match stdin_bytes {
                Some(bytes) => {
                    cmd.stdin(std::process::Stdio::piped());
                    let mut child = cmd.spawn().unwrap();
                    {
                        use std::io::Write;
                        child.stdin.as_mut().unwrap().write_all(bytes).unwrap();
                    }
                    child.wait_with_output().unwrap()
                }
                None => {
                    cmd.stdin(std::process::Stdio::null());
                    cmd.output().unwrap()
                }
            }
        };

        // Valid JSON object (including extra fields) -> 42
        for valid_bytes in [
            br#"{"x":42}"#.as_slice(),
            br#"{"x":42,"extra":"ok"}"#.as_slice(),
        ] {
            let out_42 = run_interp(Some(valid_bytes));
            assert!(
                out_42.status.success(),
                "interpreter {} failed:\n{}",
                String::from_utf8_lossy(valid_bytes),
                String::from_utf8_lossy(&out_42.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&out_42.stdout).trim(), "42");
        }

        // Explicit JSON `null` -> 0
        let out_null = run_interp(Some(b"null"));
        assert!(
            out_null.status.success(),
            "interpreter null failed:\n{}",
            String::from_utf8_lossy(&out_null.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out_null.stdout).trim(), "0");

        // Missing required input (/dev/null) -> exit 2 + missing-stream diagnostic
        let out_missing = run_interp(None);
        assert_eq!(out_missing.status.code(), Some(2));
        let err_missing = String::from_utf8_lossy(&out_missing.stderr);
        assert!(
            err_missing.contains("missing required stdin input"),
            "expected missing stdin diagnostic, got: {err_missing}"
        );

        // Empty pipe -> exit 2 + distinct empty-pipe diagnostic (never treated as JSON null!)
        let out_empty = run_interp(Some(b""));
        assert_eq!(out_empty.status.code(), Some(2));
        let err_empty = String::from_utf8_lossy(&out_empty.stderr);
        assert!(
            err_empty.contains("empty stdin pipe"),
            "expected empty pipe diagnostic, got: {err_empty}"
        );

        let out_ws = run_interp(Some(b"   \n"));
        assert_eq!(out_ws.status.code(), Some(2));
        let err_ws = String::from_utf8_lossy(&out_ws.stderr);
        assert!(
            err_ws.contains("empty stdin pipe"),
            "expected empty pipe diagnostic on whitespace, got: {err_ws}"
        );

        // Malformed JSON -> exit 2 + distinct malformed-json diagnostic
        let out_bad = run_interp(Some(b"{bad"));
        assert_eq!(out_bad.status.code(), Some(2));
        let err_bad = String::from_utf8_lossy(&out_bad.stderr);
        assert!(
            err_bad.contains("malformed json"),
            "expected malformed json diagnostic, got: {err_bad}"
        );

        // Valid JSON but wrong Nu type -> exit 2 + invalid-type diagnostic (parity with planner!)
        for wrong_json in [
            br#"{"x":"42"}"#.as_slice(),
            br#"{}"#.as_slice(),
            br#""wrong""#.as_slice(),
            br#"{"x":null}"#.as_slice(),
        ] {
            let out_wrong_ty = run_interp(Some(wrong_json));
            assert_eq!(
                out_wrong_ty.status.code(),
                Some(2),
                "expected exit 2 for {}",
                String::from_utf8_lossy(wrong_json)
            );
            let err_wrong_ty = String::from_utf8_lossy(&out_wrong_ty.stderr);
            assert!(
                err_wrong_ty.contains("invalid input type"),
                "expected invalid input type diagnostic for {}, got: {err_wrong_ty}",
                String::from_utf8_lossy(wrong_json)
            );
        }

        // 3. Mise file-task discovery + raw `usage lint` + `nus spec` + actual `mise run` execution
        //    on the single `#USAGE` + `#NUSAGE` authoring surface (zero warnings, output preserved).
        if Command::new("mise").arg("--version").output().is_ok()
            && Command::new("usage").arg("--version").output().is_ok()
        {
            let mise_dir = dir.join("mise-proj");
            let task_dir = mise_dir.join(".mise/tasks");
            let mise_cfg = dir.join("mise-cfg");
            let xdg_cfg = dir.join("xdg-cfg");
            std::fs::create_dir_all(&task_dir).unwrap();
            std::fs::create_dir_all(&mise_cfg).unwrap();
            std::fs::create_dir_all(&xdg_cfg).unwrap();
            std::fs::write(mise_cfg.join("config.toml"), "").unwrap();
            let task_file = task_dir.join("nullable-in");
            std::fs::copy(&declared_script, &task_file).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&task_file).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&task_file, perms).unwrap();
            }

            let mise_cmd = || {
                let mut cmd = Command::new("mise");
                cmd.current_dir(&mise_dir)
                    .env("PATH", &path_with_tools)
                    .env("MISE_CONFIG_DIR", &mise_cfg)
                    .env("XDG_CONFIG_HOME", &xdg_cfg)
                    .env("MISE_TRUSTED_CONFIG_PATHS", &mise_dir)
                    .env("MISE_CEILING_PATHS", &dir)
                    .env("MISE_IGNORED_CONFIG_PATHS", "")
                    .env_remove("MISE_LOCKED")
                    .env_remove("MISE_GLOBAL_CONFIG_FILE")
                    .env_remove("MISE_ENV")
                    .env_remove("MISE_TASK_NAME")
                    .env_remove("MISE_TASK_DIR")
                    .env_remove("MISE_PROJECT_ROOT")
                    .env_remove("MISE_CONFIG_ROOT")
                    .env_remove("__MISE_DIFF")
                    .env_remove("__MISE_ORIG_PATH")
                    .env_remove("__MISE_SESSION");
                cmd
            };

            // Raw `usage lint` must accept the file task cleanly with zero errors/warnings.
            let lint_out = Command::new("usage")
                .args(["lint", "-f", "json"])
                .arg(&task_file)
                .output()
                .unwrap();
            assert!(
                lint_out.status.success(),
                "raw usage lint failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&lint_out.stdout),
                String::from_utf8_lossy(&lint_out.stderr)
            );
            let lint_items: serde_json::Value = serde_json::from_slice(&lint_out.stdout).unwrap();
            let non_info: Vec<_> = lint_items
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["severity"] != "info")
                .collect();
            assert!(
                non_info.is_empty(),
                "unexpected usage lint findings: {non_info:?}"
            );

            // `mise tasks info --json nullable-in` must emit ZERO stderr warnings and preserve `output result`.
            let info_out = mise_cmd()
                .args(["tasks", "info", "--json", "nullable-in"])
                .output()
                .unwrap();
            assert!(
                info_out.status.success(),
                "mise tasks info failed:\n{}",
                String::from_utf8_lossy(&info_out.stderr)
            );
            let info_stderr = String::from_utf8_lossy(&info_out.stderr);
            assert!(
                !info_stderr.contains("invalid") && !info_stderr.contains("WARN"),
                "mise tasks info emitted warnings:\n{info_stderr}"
            );
            let info_json: serde_json::Value = serde_json::from_slice(&info_out.stdout).unwrap();
            let outputs = info_json["usage_spec"]["outputs"]
                .as_array()
                .expect("mise usage_spec must preserve outputs");
            assert!(
                outputs
                    .iter()
                    .any(|o| o["name"] == "result" && o["default"] == true),
                "mise tasks info dropped output `result`: {outputs:?}"
            );

            // `nus spec` projection must agree with Mise and contain no `nusage-input`.
            let projected = nusage::spec(&task_file, &[]).unwrap();
            assert!(
                projected.contains("output result default=#true"),
                "{projected}"
            );
            assert!(!projected.contains("nusage-input"), "{projected}");

            // Actual execution via `mise run -q nullable-in` with piped JSON & `null`!
            let run_mise = |payload: &[u8]| -> std::process::Output {
                let mut child = mise_cmd()
                    .args(["run", "-q", "nullable-in"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                {
                    use std::io::Write;
                    child.stdin.as_mut().unwrap().write_all(payload).unwrap();
                }
                child.wait_with_output().unwrap()
            };
            let mise_42 = run_mise(br#"{"x":42}"#);
            assert!(
                mise_42.status.success(),
                "mise run {{\"x\":42}} failed:\n{}",
                String::from_utf8_lossy(&mise_42.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&mise_42.stdout).trim(), "42");

            let mise_null = run_mise(b"null");
            assert!(
                mise_null.status.success(),
                "mise run null failed:\n{}",
                String::from_utf8_lossy(&mise_null.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&mise_null.stdout).trim(), "0");

            let mise_bad = run_mise(b"{bad");
            assert!(!mise_bad.status.success());
            assert!(
                String::from_utf8_lossy(&mise_bad.stderr).contains("malformed json"),
                "expected malformed json from mise run: {}",
                String::from_utf8_lossy(&mise_bad.stderr)
            );

            // Also verify scoped Mise task name (`hook:nullable-in`) input parity via `nus plan --strict`:
            // valid `{"x":42}`, `{"x":42,"extra":"ok"}`, `null` pass; invalid shapes exit non-zero!
            let scoped_dir = mise_dir.join(".mise/tasks/hook");
            std::fs::create_dir_all(&scoped_dir).unwrap();
            let scoped_file = scoped_dir.join("nullable-in");
            std::fs::copy(&declared_script, &scoped_file).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&scoped_file).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&scoped_file, perms).unwrap();
            }
            for (payload, expected_res) in [
                (r#"{"x":42}"#, "42"),
                (r#"{"x":42,"extra":"ok"}"#, "42"),
                ("null", "0"),
            ] {
                let out = Command::new(&nus_exe)
                    .args([
                        "plan",
                        "--strict",
                        "--workspace",
                        ".",
                        "--input-json",
                        payload,
                        "hook:nullable-in",
                    ])
                    .current_dir(&mise_dir)
                    .env("PATH", &path_with_tools)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "scoped plan {payload} failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(rep["call"]["public_task"], "hook:nullable-in");
                assert_eq!(rep["analysis"]["pure"], true);
                assert_eq!(rep["partial_eval"]["residual_script"], expected_res);
            }
            for bad_payload in [r#"{"x":"42"}"#, "{}", r#""wrong""#, r#"{"x":null}"#] {
                let out = Command::new(&nus_exe)
                    .args([
                        "plan",
                        "--strict",
                        "--workspace",
                        ".",
                        "--input-json",
                        bad_payload,
                        "hook:nullable-in",
                    ])
                    .current_dir(&mise_dir)
                    .env("PATH", &path_with_tools)
                    .output()
                    .unwrap();
                assert!(
                    !out.status.success(),
                    "expected scoped plan to reject {bad_payload}, stdout: {}",
                    String::from_utf8_lossy(&out.stdout)
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(
                    stderr.contains("invalid pipeline input"),
                    "expected invalid pipeline input diagnostic for {bad_payload}, got: {stderr}"
                );
            }
        }
    }

    // 4. Script reading `$in` WITHOUT declaring `nusage-input` -> NEVER pure/closed!
    let undeclared_script = dir.join("undeclared-in.nu");
    std::fs::write(
        &undeclared_script,
        r#"#!/usr/bin/env nus
let v = $in
$v
"#,
    )
    .unwrap();
    let rep_undeclared = plan(&undeclared_script, &PlanOptions::default()).unwrap();
    assert!(!rep_undeclared.analysis.pure);
    assert!(
        rep_undeclared
            .analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "stdin:undeclared"),
        "expected stdin:undeclared requirement, got: {:?}",
        rep_undeclared.analysis
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn event_schema_input_enforced_identically_across_stdin_nested_and_generated_calls() {
    if find_nu().is_none() {
        return;
    }
    let dir = temp_dir("event-boundaries");
    std::fs::write(
        dir.join("schemas/event.json"),
        r#"{
  "type": "object",
  "required": ["at", "epoch", "elapsed", "size", "data"],
  "additionalProperties": false,
  "properties": {
    "at": {"type": "string", "format": "date-time"},
    "epoch": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}},
    "elapsed": {"type": "number", "x-nu": {"type": "duration", "unit": "ms"}},
    "extra": {"type": "integer", "x-nu": {"type": "duration", "unit": "sec"}},
    "size": {"type": "integer", "minimum": 2, "x-nu": {"type": "filesize", "unit": "kB"}},
    "data": {"type": "string", "contentEncoding": "base64"}
  }
}"#,
    )
    .unwrap();
    let event_script = dir.join("event.nu");
    std::fs::write(
        &event_script,
        r#"#!/usr/bin/env nus
#NUSAGE nusage-input "event" framing="json" required=#true {
#NUSAGE   schema file="schemas/event.json"
#NUSAGE }
#USAGE output ("record<at: datetime, epoch: datetime, elapsed: duration, extra: oneof<duration, nothing>, size: filesize, data: binary>")"nuon" default=#true
$in
"#,
    )
    .unwrap();
    let caller_script = dir.join("caller.nu");
    std::fs::write(
        &caller_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--size-kb <n>" default="8"
#USAGE flag "--fractional"
#USAGE flag "--with-extra-null"
let sz = if $usage.flags.fractional { 1500B } else { ($usage.flags.size_kb | into int) * 1kB }
let base = {
  at: ("2026-03-22T01:02:03+01:00" | into datetime)
  epoch: ("1970-01-01T00:00:05Z" | into datetime)
  elapsed: 12ms
  size: $sz
  data: 0x[00ff]
}
let payload = if $usage.flags.with_extra_null { $base | insert extra null } else { $base }
$payload | ./event.nu | to nuon
"#,
    )
    .unwrap();

    // Generate module for `event.nu`.
    let mod_path = dir.join("event_mod.nu");
    let generated = nusage::generate(&event_script, Some(&mod_path)).unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    // 1. Valid 8kB succeeds across direct stdin, nested `./event.nu`, and generated module,
    //    filling optional `extra` to `null` identically in all three paths.
    let valid_json = json!({
        "at": "2026-03-22T01:02:03+01:00", "epoch": 5, "elapsed": 12, "size": 8, "data": "AP8="
    });
    let direct_ok = run_nu(
        &format!(
            "'{valid_json}' | ^nus {}",
            nusage_nu::word(&event_script.to_string_lossy())
        ),
        &[],
    );
    let nested_ok = run_nu(
        &format!("^nus {}", nusage_nu::word(&caller_script.to_string_lossy())),
        &[],
    );
    let nested_null_extra = run_nu(
        &format!(
            "^nus {} --with-extra-null",
            nusage_nu::word(&caller_script.to_string_lossy())
        ),
        &[],
    );
    let gen_ok = run_nu(
        &format!(
            "use {}; {{at: (\"2026-03-22T01:02:03+01:00\" | into datetime), epoch: (\"1970-01-01T00:00:05Z\" | into datetime), elapsed: 12ms, size: 8kB, data: 0x[00ff]}} | event_mod | to nuon",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &[],
    );
    for (label, out) in [
        ("direct", direct_ok),
        ("nested", nested_ok),
        ("nested_with_extra_null", nested_null_extra),
        ("generated", gen_ok),
    ] {
        assert!(out.status.success(), "{label}: {out:?}");
        let val = nuon::from_nuon(String::from_utf8_lossy(&out.stdout).trim(), None).unwrap();
        let rec = val.as_record().unwrap();
        assert_eq!(rec["size"].as_filesize().unwrap().get(), 8000, "{label}");
        assert_eq!(rec["elapsed"].as_duration().unwrap(), 12_000_000, "{label}");
        assert!(
            rec["extra"].is_nothing(),
            "{label} must fill optional extra: null"
        );
        assert_eq!(rec["data"].as_binary().unwrap(), &[0, 255], "{label}");
    }

    // 2. 1 kB violates `minimum: 2` across direct stdin, nested `./event.nu`, and generated module!
    let mut small_json = valid_json.clone();
    small_json["size"] = json!(1);
    let direct_small = run_nu(
        &format!(
            "'{small_json}' | ^nus {}",
            nusage_nu::word(&event_script.to_string_lossy())
        ),
        &[],
    );
    let nested_small = run_nu(
        &format!(
            "^nus {} --size-kb 1",
            nusage_nu::word(&caller_script.to_string_lossy())
        ),
        &[],
    );
    let nested_frac = run_nu(
        &format!(
            "^nus {} --fractional",
            nusage_nu::word(&caller_script.to_string_lossy())
        ),
        &[],
    );
    let gen_small = run_nu(
        &format!(
            "use {}; {{at: (\"2026-03-22T01:02:03+01:00\" | into datetime), epoch: (\"1970-01-01T00:00:05Z\" | into datetime), elapsed: 12ms, size: 1kB, data: 0x[00ff]}} | event_mod",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &[],
    );
    for (label, out) in [
        ("direct_1kB", direct_small),
        ("nested_1kB", nested_small),
        ("nested_1500B", nested_frac),
        ("generated_1kB", gen_small),
    ] {
        assert!(!out.status.success(), "{label} must fail: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("does not match declared schema"),
            "{label}: expected schema error, got: {err}"
        );
    }

    // 3. Optional vs required schema inputs distinguish absent/null cleanly.
    std::fs::write(
        dir.join("schemas/box.json"),
        r#"{"type": "object", "required": ["x"], "properties": {"x": {"type": "integer"}}}"#,
    )
    .unwrap();
    let opt_script = dir.join("opt.nu");
    std::fs::write(
        &opt_script,
        "#!/usr/bin/env nus\n#NUSAGE nusage-input \"box\" framing=\"json\" {\n#NUSAGE   schema file=\"schemas/box.json\"\n#NUSAGE }\n$in | describe\n",
    )
    .unwrap();
    let req_script = dir.join("req.nu");
    std::fs::write(
        &req_script,
        "#!/usr/bin/env nus\n#NUSAGE nusage-input \"box\" framing=\"json\" required=#true {\n#NUSAGE   schema file=\"schemas/box.json\"\n#NUSAGE }\n$in | describe\n",
    )
    .unwrap();
    let opt_mod = dir.join("opt_mod.nu");
    std::fs::write(
        &opt_mod,
        nusage::generate(&opt_script, Some(&opt_mod)).unwrap(),
    )
    .unwrap();
    let req_mod = dir.join("req_mod.nu");
    std::fs::write(
        &req_mod,
        nusage::generate(&req_script, Some(&req_mod)).unwrap(),
    )
    .unwrap();

    let opt_absent = run_nu(
        &format!(
            "use {}; opt_mod",
            nusage_nu::word(&opt_mod.to_string_lossy())
        ),
        &[],
    );
    assert!(opt_absent.status.success(), "{opt_absent:?}");
    assert_eq!(
        String::from_utf8_lossy(&opt_absent.stdout).trim(),
        "nothing"
    );
    // Explicitly piping `null` into an optional non-nullable schema MUST fail (matching JSON `null` on stdin).
    for (label, cmd) in [
        (
            "opt_mod_do_null",
            format!(
                "use {}; (do {{ null }}) | opt_mod",
                nusage_nu::word(&opt_mod.to_string_lossy())
            ),
        ),
        (
            "opt_mod_null_lit",
            format!(
                "use {}; null | opt_mod",
                nusage_nu::word(&opt_mod.to_string_lossy())
            ),
        ),
        (
            "opt_stdin_null",
            format!(
                "'null' | ^nus {}",
                nusage_nu::word(&opt_script.to_string_lossy())
            ),
        ),
    ] {
        let out = run_nu(&cmd, &[]);
        assert!(
            !out.status.success(),
            "{label} must reject explicit null against non-nullable schema: {out:?}"
        );
    }
    // Nested `./opt.nu` also allows absent input and rejects explicit `null`.
    let opt_caller = dir.join("opt_caller.nu");
    std::fs::write(
        &opt_caller,
        "#!/usr/bin/env nus\n#USAGE flag \"--pass-null\"\nif $usage.flags.pass_null { (do { null }) | ./opt.nu } else { ./opt.nu }\n",
    )
    .unwrap();
    let nested_opt_absent = run_nu(
        &format!("^nus {}", nusage_nu::word(&opt_caller.to_string_lossy())),
        &[],
    );
    assert!(nested_opt_absent.status.success(), "{nested_opt_absent:?}");
    assert_eq!(
        String::from_utf8_lossy(&nested_opt_absent.stdout).trim(),
        "nothing"
    );
    let nested_opt_null = run_nu(
        &format!(
            "^nus {} --pass-null",
            nusage_nu::word(&opt_caller.to_string_lossy())
        ),
        &[],
    );
    assert!(
        !nested_opt_null.status.success(),
        "nested optional non-nullable schema must reject explicit null: {nested_opt_null:?}"
    );
    let req_null = run_nu(
        &format!(
            "use {}; (do {{ null }}) | req_mod",
            nusage_nu::word(&req_mod.to_string_lossy())
        ),
        &[],
    );
    assert!(!req_null.status.success(), "{req_null:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binary_and_scalar_text_stdin_inputs_preserve_types() {
    let Some(nu_bin) = find_nu() else {
        eprintln!("skipped: nu is not available");
        return;
    };
    let dir = temp_dir("binary-and-scalars");
    let nus_exe = PathBuf::from(env!("CARGO_BIN_EXE_nus"));
    let mut path_entries = vec![nus_bin_dir()];
    if let Some(nu_dir) = Path::new(&nu_bin)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        path_entries.push(nu_dir.to_path_buf());
    }
    if let Some(existing) = std::env::var_os("PATH") {
        path_entries.extend(std::env::split_paths(&existing));
    }
    let path_env = std::env::join_paths(path_entries).unwrap();

    let run_stdin = |script: &Path, payload: &[u8]| -> std::process::Output {
        use std::io::Write;
        let mut child = Command::new(&nus_exe)
            .arg(script)
            .env("PATH", &path_env)
            .env("XDG_CACHE_HOME", dir.join(".cache"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload).unwrap();
        child.wait_with_output().unwrap()
    };

    // 1. Required binary stdin preserves arbitrary non-UTF8 bytes and UTF-8 bytes as `binary`.
    let bin_req = dir.join("bin_req.nu");
    std::fs::write(
        &bin_req,
        r#"#!/usr/bin/env nus
#NUSAGE nusage-input (binary)"raw" required=#true
{kind: ($in | describe), len: ($in | length), hex: ($in | encode hex)} | to json --raw
"#,
    )
    .unwrap();
    for (bytes, expected_hex) in [
        (b"\x00\xff\xfe\x01".as_slice(), "00FFFE01"),
        (b"hello".as_slice(), "68656C6C6F"),
    ] {
        let out = run_stdin(&bin_req, bytes);
        assert!(out.status.success(), "{out:?}");
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(val["kind"], "binary");
        assert_eq!(val["len"], bytes.len());
        assert_eq!(val["hex"], expected_hex);
    }
    let bin_empty = run_stdin(&bin_req, b"");
    assert_eq!(bin_empty.status.code(), Some(2), "{bin_empty:?}");
    assert!(
        String::from_utf8_lossy(&bin_empty.stderr).contains("empty stdin pipe"),
        "{bin_empty:?}"
    );

    // 2. Optional binary stdin maps empty pipe to `null` and non-empty bytes to `binary`.
    let bin_opt = dir.join("bin_opt.nu");
    std::fs::write(
        &bin_opt,
        r#"#!/usr/bin/env nus
#NUSAGE nusage-input (binary)"raw" required=#false
if $in == null { "null" } else { $"($in | describe):($in | encode hex)" }
"#,
    )
    .unwrap();
    let opt_empty = run_stdin(&bin_opt, b"");
    assert!(opt_empty.status.success(), "{opt_empty:?}");
    assert_eq!(String::from_utf8_lossy(&opt_empty.stdout).trim(), "null");
    let opt_bytes = run_stdin(&bin_opt, b"\x00\xff");
    assert!(opt_bytes.status.success(), "{opt_bytes:?}");
    assert_eq!(
        String::from_utf8_lossy(&opt_bytes.stdout).trim(),
        "binary:00FF"
    );

    // 3. Text-framed datetime, duration, and filesize inputs decode into native Nu values
    //    and reject malformed text with exit code 2.
    for (ty, valid_input, expected_nuon, bad_input) in [
        (
            "datetime",
            "2026-03-22T01:02:03Z\n",
            "2026-03-22T01:02:03+00:00",
            "not-a-date\n",
        ),
        ("duration", "250ms\n", "250000000ns", "not-a-duration\n"),
        ("filesize", "8kB\n", "8000b", "not-a-filesize\n"),
    ] {
        let script = dir.join(format!("scalar_{ty}.nu"));
        std::fs::write(
            &script,
            format!(
                "#!/usr/bin/env nus\n#NUSAGE nusage-input ({ty})\"val\" required=#true\n[($in | describe) ($in | to nuon)] | to json --raw\n"
            ),
        )
        .unwrap();
        let ok = run_stdin(&script, valid_input.as_bytes());
        assert!(ok.status.success(), "{ty}: {ok:?}");
        let val: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
        assert_eq!(val[0], ty, "{ty}: {val}");
        assert_eq!(val[1], expected_nuon, "{ty}: {val}");

        let bad = run_stdin(&script, bad_input.as_bytes());
        assert_eq!(bad.status.code(), Some(2), "{ty}: {bad:?}");
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            stderr.contains(&format!("malformed {ty}")),
            "{ty}: expected malformed {ty} diagnostic, got: {stderr}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn binary_replaces_handles_rest_and_switch_params_without_false_positives() {
    use std::os::unix::fs::PermissionsExt;
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("replaces-rest-switch");
    let bin_path = dir.join("echoer");
    std::fs::write(&bin_path, "#!/bin/sh\ncat\n").unwrap();
    std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let spec_path = dir.join("echoer.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"
name "echoer"
bin "echoer"
cmd "files" {
    arg "[files]..."
    nusage-input "body" framing="text" replaces="arg:files"
}
cmd "inline" {
    flag "--inline"
    nusage-input "body" framing="text" replaces="flag:--inline"
}
"#,
    )
    .unwrap();
    let mod_path = dir.join("echoer.nu");
    let generated = nusage::generate(&spec_path, Some(&mod_path)).unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    // `Rest` parameter must use `is-not-empty`, not `!= null`.
    assert!(generated.contains("is-not-empty"), "{generated}");
    // `Switch` parameter must use `$inline`, not `$inline != null`.
    assert!(!generated.contains("$inline != null"), "{generated}");
    assert!(!generated.contains("$files != null"), "{generated}");

    let extra = [dir.as_path()];
    // Pipeline input with empty rest args succeeds.
    let ok_rest = run_nu(
        &format!(
            "use {} *; \"hello\" | echoer files",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &extra,
    );
    assert!(ok_rest.status.success(), "{ok_rest:?}");
    // Pipeline input WITH rest args fails.
    let bad_rest = run_nu(
        &format!(
            "use {} *; \"hello\" | echoer files a.txt",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &extra,
    );
    assert!(!bad_rest.status.success(), "{bad_rest:?}");
    assert!(
        String::from_utf8_lossy(&bad_rest.stderr).contains("cannot supply both pipeline input"),
        "{bad_rest:?}"
    );

    // Pipeline input without `--inline` switch succeeds.
    let ok_switch = run_nu(
        &format!(
            "use {} *; \"hello\" | echoer inline",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &extra,
    );
    assert!(ok_switch.status.success(), "{ok_switch:?}");
    // Pipeline input WITH `--inline` switch fails.
    let bad_switch = run_nu(
        &format!(
            "use {} *; \"hello\" | echoer inline --inline",
            nusage_nu::word(&mod_path.to_string_lossy())
        ),
        &extra,
    );
    assert!(!bad_switch.status.success(), "{bad_switch:?}");
    assert!(
        String::from_utf8_lossy(&bad_switch.stderr).contains("cannot supply both pipeline input"),
        "{bad_switch:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
