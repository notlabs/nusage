//! End-to-end integration tests for Slice 2 typed errors (`nusage-error`):
//!
//! - Binary wrappers with `stdout` JSON+schema, `stderr` `nusage-decode`, and `channel="none"`
//! - Strict Defect isolation: undeclared exit/HTTP/RPC codes AND schema-violating payloads raise `error make`
//! - Negative domain verdicts (`verdict: "fail"`) on exit 0 remain `Ok` (never coerced to `Err`/`Defect`)
//! - OpenAPI (`typed_errors: true`) -> `.errors.overlay.kdl` -> HTTP wrapper live execution
//! - OpenRPC (`method.errors`) -> `.errors.overlay.kdl` -> JSON-RPC wrapper live execution
//! - Nu 0.117.0 silent unmatched-`match` hazard blocked statically by `nus check` and `nus plan` via self-describing `@usage 'nusage-error ...'` attributes on imported generated modules.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use nusage::{PlanOptions, check_script, generate_with, plan, spec};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("nusage-typed-errors-{name}-{}", std::process::id()));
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

fn run_nu(script: &str, extra_path: &[&Path], env_vars: &[(&str, &str)]) -> std::process::Output {
    let nu = find_nu().expect("nu available");
    let mut paths: Vec<PathBuf> = extra_path.iter().map(|p| p.to_path_buf()).collect();
    paths.push(nus_bin_dir());
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let joined = std::env::join_paths(paths).unwrap();
    let mut cmd = Command::new(nu);
    cmd.args(["-n", "-c", script]).env("PATH", joined);
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn serve_http(replies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let mut content_len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                let trimmed = hdr.trim_end();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut buf = vec![0u8; content_len];
                reader.read_exact(&mut buf).unwrap();
            }
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).unwrap();
        }
    });
    (url, handle)
}

#[test]
fn binary_typed_errors_and_static_checks_end_to_end() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("binary");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Fake CLI executable driven by `--mode <case>`.
    let fake_bin = bin_dir.join("checker");
    std::fs::write(
        &fake_bin,
        r#"#!/bin/sh
mode=""
while [ $# -gt 0 ]; do
    case "$1" in
        --mode) mode="$2"; shift 2 ;;
        *) shift ;;
    esac
done
case "$mode" in
    ok_pass)
        printf '{"verdict":"pass","findings":[]}\n'
        exit 0
        ;;
    ok_negative_verdict)
        printf '{"verdict":"fail","findings":["drift detected"]}\n'
        exit 0
        ;;
    ok_bad_schema)
        printf '{"verdict":"invalid_enum_value"}\n'
        exit 0
        ;;
    err_validation)
        printf '{"field":"owner","message":"required"}\n'
        exit 2
        ;;
    err_validation_bad_schema)
        printf '{"unexpected":123}\n'
        exit 2
        ;;
    err_dirty)
        printf 'uncommitted changes\n' >&2
        exit 3
        ;;
    err_not_found)
        exit 4
        ;;
    defect_undeclared)
        printf 'internal crash\n' >&2
        exit 1
        ;;
esac
exit 99
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_bin, perms).unwrap();

    std::fs::write(
        dir.join("schemas/review.ok.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["verdict", "findings"],
            "additionalProperties": false,
            "properties": {
                "verdict": { "type": "string", "enum": ["pass", "fail", "escalate"] },
                "findings": { "type": "array", "items": { "type": "string" } }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(
        dir.join("schemas/validation.err.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["field", "message"],
            "additionalProperties": false,
            "properties": {
                "field": { "type": "string" },
                "message": { "type": "string" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let spec_path = dir.join("checker.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "checker"
bin "checker"
cmd "review" {
    flag "--mode <mode>" required=#true
    output "json" framing="json" default=#true {
        schema file="schemas/review.ok.schema.json"
    }
}
"#,
    )
    .unwrap();

    let overlay_path = dir.join("checker.errors.overlay.kdl");
    std::fs::write(
        &overlay_path,
        r#"cmd "review" {
    nusage-error "ValidationFailed" code=2 channel="stdout" framing="json" {
        schema file="schemas/validation.err.schema.json"
    }
    nusage-error ("record<reason: string>")"DirtyWorkspace" code=3 channel="stderr" {
        nusage-decode "lines | {reason: ($in | str join '\n')}"
    }
    nusage-error "NotFound" code=4 channel="none"
}
"#,
    )
    .unwrap();

    // Assembled Usage spec remains 100% canonical (nusage-error stripped).
    let canonical = spec(&spec_path, std::slice::from_ref(&overlay_path)).unwrap();
    assert!(!canonical.contains("nusage-error"), "{canonical}");

    // Generate & conform-check `checker.nu`.
    let mod_path = dir.join("checker.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        None,
    )
    .unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    // Live Nu 0.117.0 execution covering all outcome invariants.
    let live_script = format!(
        r#"use {mod_lit:?} *
let ok_pass = (checker review --mode ok_pass)
let ok_neg = (checker review --mode ok_negative_verdict)
let err_val = (checker review --mode err_validation)
let err_dirty = (checker review --mode err_dirty)
let err_nf = (checker review --mode err_not_found)
let ok_bad_raised = (try {{ checker review --mode ok_bad_schema; false }} catch {{ true }})
let err_bad_raised = (try {{ checker review --mode err_validation_bad_schema; false }} catch {{ true }})
let defect_raised = (try {{ checker review --mode defect_undeclared; false }} catch {{ true }})
{{
    ok_pass: $ok_pass,
    ok_neg: $ok_neg,
    err_val: $err_val,
    err_dirty: $err_dirty,
    err_nf: $err_nf,
    ok_bad_raised: $ok_bad_raised,
    err_bad_raised: $err_bad_raised,
    defect_raised: $defect_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&live_script, &[&bin_dir], &[]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_pass"],
        json!({"_tag": "Ok", "value": {"verdict": "pass", "findings": []}})
    );
    // Negative domain verdict on exit 0 stays Ok!
    assert_eq!(
        parsed["ok_neg"],
        json!({"_tag": "Ok", "value": {"verdict": "fail", "findings": ["drift detected"]}})
    );
    // Declared error retains full validated typed payload!
    assert_eq!(
        parsed["err_val"],
        json!({"_tag": "Err", "error": {"_tag": "ValidationFailed", "data": {"field": "owner", "message": "required"}}})
    );
    assert_eq!(
        parsed["err_dirty"],
        json!({"_tag": "Err", "error": {"_tag": "DirtyWorkspace", "data": {"reason": "uncommitted changes"}}})
    );
    assert_eq!(
        parsed["err_nf"],
        json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": null}})
    );
    // Invalid success payload, invalid error payload, and undeclared exit code ALL raise Defect!
    assert_eq!(parsed["ok_bad_raised"], json!(true));
    assert_eq!(parsed["err_bad_raised"], json!(true));
    assert_eq!(parsed["defect_raised"], json!(true));

    // Demonstrate the Nu 0.117.0 silent unmatched-match hazard AND verify nusage blocks it statically
    // directly from the imported `checker.nu` module (no `--spec` flag required!).
    let hazard_script = dir.join("hazard.nu");
    std::fs::write(
        &hazard_script,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nlet r = (checker review --mode err_not_found)\nmatch $r {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n}}\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();

    // 1. Confirm Nu 0.117.0 itself silently exits 0 with empty stdout on the hazard script.
    let nu_hazard = run_nu(
        &std::fs::read_to_string(&hazard_script).unwrap(),
        &[&bin_dir],
        &[],
    );
    assert!(nu_hazard.status.success());
    assert!(String::from_utf8_lossy(&nu_hazard.stdout).trim().is_empty());

    // 2. Confirm `check_script` blocks it with `non_exhaustive_result_match` naming all 3 variants.
    let err = check_script(&hazard_script, &[]).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("non_exhaustive_result_match"), "{msg}");
    assert!(msg.contains("ValidationFailed"), "{msg}");
    assert!(msg.contains("DirtyWorkspace"), "{msg}");
    assert!(msg.contains("NotFound"), "{msg}");

    // 3. Confirm `plan` also emits the blocking error diagnostic.
    let report = plan(&hazard_script, &PlanOptions::default()).unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.level == "error" && d.code == "non_exhaustive_result_match"),
        "{:?}",
        report.diagnostics
    );

    // 4. Exhaustive match passes `check_script` cleanly.
    let good_script = dir.join("good.nu");
    std::fs::write(
        &good_script,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nmatch (checker review --mode ok_pass) {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n    {{ _tag: \"Err\", error: {{ _tag: \"ValidationFailed\", data: $d }} }} => $d\n    {{ _tag: \"Err\", error: {{ _tag: \"DirtyWorkspace\", data: $d }} }} => $d\n    {{ _tag: \"Err\", error: {{ _tag: \"NotFound\", data: $_ }} }} => null\n}}\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();
    check_script(&good_script, &[]).unwrap();

    // 5. Propagation requires `#USAGE nusage-error` declarations for all escaping variants.
    let unannotated_prop = dir.join("unannotated_prop.nu");
    std::fs::write(
        &unannotated_prop,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nchecker review --mode ok_pass\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();
    let prop_err = check_script(&unannotated_prop, &[])
        .unwrap_err()
        .to_string();
    assert!(
        prop_err.contains("undeclared_propagated_error"),
        "{prop_err}"
    );

    let declared_prop = dir.join("declared_prop.nu");
    std::fs::write(
        &declared_prop,
        format!(
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"ValidationFailed\"\n#NUSAGE nusage-error \"DirtyWorkspace\"\n#NUSAGE nusage-error \"NotFound\"\nuse {:?} *\nchecker review --mode ok_pass\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();
    check_script(&declared_prop, &[]).unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_typed_errors_end_to_end() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("http");
    std::fs::write(
        dir.join("schemas/get-item.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["id", "name"],
            "additionalProperties": false,
            "properties": {
                "id": { "type": "string" },
                "name": { "type": "string" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/get-item.error.404.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["code", "detail"],
            "additionalProperties": false,
            "properties": {
                "code": { "type": "string" },
                "detail": { "type": "string" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let spec_path = dir.join("items.usage.kdl");
    let http_path = dir.join("items.http.kdl");
    let overlay_path = dir.join("items.errors.overlay.kdl");
    std::fs::write(
        &spec_path,
        r#"name "items"
bin "items"
about "Items API"
cmd "get-item" {
    arg "<id>" required=#true
    output "json" framing="json" default=#true {
        schema file="schemas/get-item.schema.json"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &http_path,
        r#"base "http://127.0.0.1:1"
cmd "get-item" method="get" path="/items/{id}" {
    path "id" arg="id"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &overlay_path,
        r#"cmd "get-item" {
    nusage-error "NotFound" status=404 framing="json" {
        schema file="schemas/get-item.error.404.schema.json"
    }
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("items.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        Some(&http_path),
    )
    .unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    let (url, server) = serve_http(vec![
        (200, r#"{"id":"a1","name":"Widget"}"#.into()),
        (404, r#"{"code":"ITEM_404","detail":"no such item"}"#.into()),
        (404, r#"{"wrong_field":true}"#.into()),
        (500, r#"{"error":"boom"}"#.into()),
    ]);

    let script = format!(
        r#"use {mod_lit:?} *
let ok_res = (items get-item a1)
let nf_res = (items get-item missing)
let bad_err_raised = (try {{ items get-item broken; false }} catch {{ true }})
let undeclared_500_raised = (try {{ items get-item crash; false }} catch {{ true }})
{{
    ok_res: $ok_res,
    nf_res: $nf_res,
    bad_err_raised: $bad_err_raised,
    undeclared_500_raised: $undeclared_500_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[], &[("ITEMS_URL", &url)]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": {"id": "a1", "name": "Widget"}})
    );
    assert_eq!(
        parsed["nf_res"],
        json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": {"code": "ITEM_404", "detail": "no such item"}}})
    );
    assert_eq!(parsed["bad_err_raised"], json!(true));
    assert_eq!(parsed["undeclared_500_raised"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rpc_typed_errors_http_end_to_end() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }

    let dir = temp_dir("openrpc");
    std::fs::write(
        dir.join("schemas/math-divide.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["value"],
            "additionalProperties": false,
            "properties": { "value": { "type": "number" } }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/math-divide.error.32001.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["divisor"],
            "additionalProperties": false,
            "properties": { "divisor": { "type": "integer" } }
        }))
        .unwrap(),
    )
    .unwrap();

    let spec_path = dir.join("calc.usage.kdl");
    let rpc_path = dir.join("calc.rpc.kdl");
    let overlay_path = dir.join("calc.errors.overlay.kdl");
    std::fs::write(
        &spec_path,
        r#"name "calc"
bin "calc"
about "Calc RPC"
cmd "math" {
    cmd "divide" {
        flag (int)"--a <a>" required=#true
        flag (int)"--b <b>" required=#true
        output "json" framing="json" default=#true {
            schema file="schemas/math-divide.schema.json"
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &rpc_path,
        r#"transport "http"
endpoint "http://127.0.0.1:1/rpc"
cmd "math divide" method="math/divide" param_structure="by-name" {
    param "a" flag="a"
    param "b" flag="b"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &overlay_path,
        r#"cmd "math" {
    cmd "divide" {
        nusage-error "DivisionByZero" rpc_code=-32001 framing="json" {
            schema file="schemas/math-divide.error.32001.schema.json"
        }
        nusage-error "InvalidParams" rpc_code=-32602
    }
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("calc.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        Some(&rpc_path),
    )
    .unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    let (url, server) = serve_http(vec![
        (200, r#"{"jsonrpc":"2.0","id":1,"result":{"value":5}}"#.into()),
        (
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"Division by zero","data":{"divisor":0}}}"#.into(),
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"Division by zero","data":{"wrong":1}}}"#.into(),
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid params"}}"#.into(),
        ),
        (
            200,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"Internal error"}}"#.into(),
        ),
    ]);

    let script = format!(
        r#"use {mod_lit:?} *
let ok_res = (calc math divide --a 10 --b 2)
let div0_res = (calc math divide --a 10 --b 0)
let bad_div0_raised = (try {{ calc math divide --a 10 --b 0; false }} catch {{ true }})
let inv_res = (calc math divide --a 10 --b 1)
let undeclared_raised = (try {{ calc math divide --a 10 --b 1; false }} catch {{ true }})
{{
    ok_res: $ok_res,
    div0_res: $div0_res,
    bad_div0_raised: $bad_div0_raised,
    inv_res: $inv_res,
    undeclared_raised: $undeclared_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[], &[("CALC_URL", &url)]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": {"value": 5}})
    );
    assert_eq!(
        parsed["div0_res"],
        json!({"_tag": "Err", "error": {"_tag": "DivisionByZero", "data": {"divisor": 0}}})
    );
    assert_eq!(parsed["bad_div0_raised"], json!(true));
    assert_eq!(
        parsed["inv_res"],
        json!({"_tag": "Err", "error": {"_tag": "InvalidParams", "data": {"code": -32602, "message": "Invalid params", "data": null}}})
    );
    assert_eq!(parsed["undeclared_raised"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_check_and_plan_strict_reject_non_exhaustive_match() {
    let dir = temp_dir("cli-strict");
    let spec_path = dir.join("gate.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "gate"
bin "gate"
cmd "verify" {
    nusage-error "Drift" code=2 channel="none"
    nusage-error "Blocked" code=3 channel="none"
}
"#,
    )
    .unwrap();
    let mod_path = dir.join("gate.nu");
    let generated = generate_with(&spec_path, Some(&mod_path), &[], None).unwrap();
    std::fs::write(&mod_path, generated).unwrap();

    let bad = dir.join("bad.nu");
    std::fs::write(
        &bad,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nmatch (gate verify) {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n}}\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();

    let good = dir.join("good.nu");
    std::fs::write(
        &good,
        format!(
            "#!/usr/bin/env nus\nuse {:?} *\nmatch (gate verify) {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n    {{ _tag: \"Err\", error: {{ _tag: \"Drift\", data: $_ }} }} => \"drift\"\n    {{ _tag: \"Err\", error: {{ _tag: \"Blocked\", data: $_ }} }} => \"blocked\"\n}}\n",
            mod_path.to_string_lossy()
        ),
    )
    .unwrap();

    let nus = env!("CARGO_BIN_EXE_nus");

    // `nus check <bad.nu>` exits non-zero naming missing variants.
    let check_bad = Command::new(nus)
        .args(["check"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!check_bad.status.success());
    let stderr = String::from_utf8_lossy(&check_bad.stderr);
    assert!(stderr.contains("non_exhaustive_result_match"), "{stderr}");
    assert!(stderr.contains("Drift"), "{stderr}");
    assert!(stderr.contains("Blocked"), "{stderr}");

    // `nus check <good.nu>` exits 0.
    let check_good = Command::new(nus)
        .args(["check"])
        .arg(&good)
        .output()
        .unwrap();
    assert!(
        check_good.status.success(),
        "{}",
        String::from_utf8_lossy(&check_good.stderr)
    );

    // `nus plan --strict <bad.nu>` exits non-zero with error diagnostic in JSON report.
    let plan_bad = Command::new(nus)
        .args(["plan", "--strict"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!plan_bad.status.success());
    let report: serde_json::Value = serde_json::from_slice(&plan_bad.stdout).unwrap();
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["level"] == "error" && d["code"] == "non_exhaustive_result_match"),
        "{report}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
