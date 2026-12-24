//! End-to-end integration tests for Slice 2 typed errors (`nusage-error`):
//!
//! - Binary wrappers with `stdout` JSON+schema, `stderr` `nusage-decode`, and `channel="none"`
//! - Strict Defect isolation: undeclared exit/HTTP/RPC codes AND schema-violating payloads raise `error make`
//! - Negative domain verdicts (`verdict: "fail"`) on exit 0 remain `Ok` (never coerced to `Err`/`Defect`)
//! - OpenAPI (`typed_errors: true`) -> `.errors.overlay.kdl` -> HTTP wrapper live execution
//! - OpenRPC (`method.errors`) -> `.errors.overlay.kdl` -> JSON-RPC wrapper live execution
//! - Nushell's silent unmatched-`match` hazard blocked statically by `nus check` and `nus plan` via self-describing `@usage 'nusage-error ...'` attributes on imported generated modules.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use nusage::{PlanOptions, check_script, generate_with, plan, spec};
use serde_json::json;

fn make_executable(_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(_path, perms).unwrap();
    }
}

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

#[cfg(unix)]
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
    make_executable(&fake_bin);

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

    // Live Nu execution covering all outcome invariants.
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

    // Demonstrate Nu's silent unmatched-match hazard AND verify nusage blocks it statically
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

    // 1. Confirm Nu itself silently exits 0 with empty stdout on the hazard script.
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
auth "query" name="api_key"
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
let undeclared_500 = (try {{ items get-item crash; null }} catch {{|err| $err | select msg rendered }})
{{
    ok_res: $ok_res,
    nf_res: $nf_res,
    bad_err_raised: $bad_err_raised,
    undeclared_500: $undeclared_500,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let env = [("ITEMS_URL", &*url), ("ITEMS_TOKEN", "t0ken")];
    let out = run_nu(&script, &[], &env);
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
    let undeclared = &parsed["undeclared_500"];
    assert_eq!(
        undeclared["msg"],
        json!(format!(
            "GET {url}/items/crash?api_key=*** answered undeclared status 500\n{{\"error\":\"boom\"}}"
        ))
    );
    assert!(!undeclared.to_string().contains("t0ken"), "{undeclared}");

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

#[test]
fn script_typed_errors_sibling_exhaustiveness_and_process_mise_boundaries() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }
    let dir = temp_dir("script-nusage-error");
    let nus = env!("CARGO_BIN_EXE_nus");

    // 1. Sibling `#!/usr/bin/env nus` script declaring `#NUSAGE nusage-error` variants.
    let callee = dir.join("query.nu");
    std::fs::write(
        &callee,
        r#"#!/usr/bin/env nus
#USAGE flag "--mode <mode>" default="ok"
#USAGE output ("record<rows: int>")"nuon" default=#true
#NUSAGE nusage-error ("record<roots: list<path>>")"NoVertexShards"
#NUSAGE nusage-error "Empty"

match $usage.flags.mode {
    "ok" => { {_tag: "Ok", value: {rows: 3}} }
    "err_shards" => { {_tag: "Err", error: {_tag: "NoVertexShards", data: {roots: ["/data/a"]}}} }
    "err_empty" => { {_tag: "Err", error: {_tag: "Empty", data: null}} }
    "bad_ok" => { {_tag: "Ok", value: {rows: "not-int"}} }
    "bad_err_payload" => { {_tag: "Err", error: {_tag: "NoVertexShards", data: "wrong"}} }
    "undeclared_err" => { {_tag: "Err", error: {_tag: "Ghost", data: null}} }
    "bare_value" => { {rows: 3} }
    _ => { error make --unspanned {msg: "internal defect"} }
}
"#,
    )
    .unwrap();
    make_executable(&callee);

    // Also a `mod.nu` subcommand tree with `#NUSAGE nusage-error` on a subcommand.
    std::fs::create_dir_all(dir.join("tree")).unwrap();
    std::fs::write(
        dir.join("tree/mod.nu"),
        "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("tree/sub.nu"),
        "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\n#NUSAGE nusage-error \"NoVertexShards\"\n{_tag: \"Ok\", value: 1}\n",
    )
    .unwrap();

    // Also a schema-backed error variant script for JSON stderr validation.
    std::fs::write(
        dir.join("schemas/err.schema.json"),
        serde_json::to_string_pretty(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["code"],
            "additionalProperties": false,
            "properties": {
                "code": { "type": "integer", "minimum": 100 }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let json_err_script = dir.join("json_err.nu");
    std::fs::write(
        &json_err_script,
        r#"#!/usr/bin/env nus
#USAGE flag "--mode <m>" default="err"
#USAGE output ("record<ok: bool>")"json" framing="json" default=#true
#NUSAGE nusage-error "ApiError" framing="json" {
#NUSAGE   schema file="schemas/err.schema.json"
#NUSAGE }
match $usage.flags.mode {
    "ok" => { {_tag: "Ok", value: {ok: true}} }
    "err" => { {_tag: "Err", error: {_tag: "ApiError", data: {code: 404}}} }
    _ => { {_tag: "Err", error: {_tag: "ApiError", data: {code: 5}}} }
}
"#,
    )
    .unwrap();

    // 2. Static exhaustiveness across sibling `./query.nu`, `nus query.nu`, `nu query.nu`, and `./tree/mod.nu sub`:
    //    incomplete match, discarded result, and undeclared propagation MUST all fail `nus check` and `nus plan --strict`.
    let bad_match = dir.join("bad_match.nu");
    std::fs::write(
        &bad_match,
        "#!/usr/bin/env nus\nmatch (./query.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
    )
    .unwrap();
    let bad_nus_call = dir.join("bad_nus_call.nu");
    std::fs::write(
        &bad_nus_call,
        "#!/usr/bin/env nus\nmatch (nus query.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
    )
    .unwrap();
    let bad_sub_call = dir.join("bad_sub_call.nu");
    std::fs::write(
        &bad_sub_call,
        "#!/usr/bin/env nus\nmatch (./tree/mod.nu sub) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
    )
    .unwrap();
    let bad_discard = dir.join("bad_discard.nu");
    std::fs::write(&bad_discard, "#!/usr/bin/env nus\n./query.nu\n\"done\"\n").unwrap();
    let bad_propagate = dir.join("bad_propagate.nu");
    std::fs::write(&bad_propagate, "#!/usr/bin/env nus\n./query.nu\n").unwrap();

    for (path, expected_code) in [
        (&bad_match, "non_exhaustive_result_match"),
        (&bad_nus_call, "non_exhaustive_result_match"),
        (&bad_sub_call, "non_exhaustive_result_match"),
        (&bad_discard, "unhandled_expected_error"),
        (&bad_propagate, "undeclared_propagated_error"),
    ] {
        let chk = Command::new(nus)
            .args(["check"])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            !chk.status.success(),
            "nus check must fail for {}: {chk:?}",
            path.display()
        );
        let stderr = String::from_utf8_lossy(&chk.stderr);
        assert!(
            stderr.contains(expected_code),
            "{}: {stderr}",
            path.display()
        );
        assert!(
            stderr.contains("NoVertexShards"),
            "{}: {stderr}",
            path.display()
        );

        let pln = Command::new(nus)
            .args(["plan", "--strict"])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            !pln.status.success(),
            "nus plan --strict must fail for {}: {pln:?}",
            path.display()
        );
        let rep: serde_json::Value = serde_json::from_slice(&pln.stdout).unwrap();
        assert!(
            rep["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["level"] == "error" && d["code"] == expected_code),
            "{}: {rep}",
            path.display()
        );
    }

    // Exhaustive match, declared propagation, and caret-escaped `^./query.nu` ALL pass `nus check`.
    let good_match = dir.join("good_match.nu");
    std::fs::write(
        &good_match,
        r#"#!/usr/bin/env nus
#USAGE flag "--mode <mode>" default="ok"
match (./query.nu --mode $usage.flags.mode) {
    {_tag: "Ok", value: $v} => { {kind: "ok", rows: $v.rows} | to nuon }
    {_tag: "Err", error: {_tag: "NoVertexShards", data: $d}} => { {kind: "shards", count: ($d.roots | length)} | to nuon }
    {_tag: "Err", error: {_tag: "Empty", data: $_}} => { {kind: "empty"} | to nuon }
}
"#,
    )
    .unwrap();
    let good_propagate = dir.join("good_propagate.nu");
    std::fs::write(
        &good_propagate,
        r#"#!/usr/bin/env nus
#USAGE output ("record<rows: int>")"nuon" default=#true
#NUSAGE nusage-error ("record<roots: list<path>>")"NoVertexShards"
#NUSAGE nusage-error "Empty"
./query.nu
"#,
    )
    .unwrap();
    let good_caret = dir.join("good_caret.nu");
    std::fs::write(
        &good_caret,
        "#!/usr/bin/env nus\n^./query.nu | complete | get exit_code\n",
    )
    .unwrap();

    for path in [&good_match, &good_propagate, &good_caret] {
        let chk = Command::new(nus)
            .args(["check"])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            chk.status.success(),
            "nus check must pass for {}: {}",
            path.display(),
            String::from_utf8_lossy(&chk.stderr)
        );
    }

    // 3. In-process nested `./query.nu` and generated module preserve native `Result` records and raise Defect on violations.
    let nested_ok = Command::new(nus)
        .args([good_match.to_str().unwrap(), "--mode", "ok"])
        .output()
        .unwrap();
    assert!(nested_ok.status.success(), "{nested_ok:?}");
    assert_eq!(
        String::from_utf8_lossy(&nested_ok.stdout).trim(),
        "{kind: ok, rows: 3}"
    );

    let nested_shards = Command::new(nus)
        .args([good_match.to_str().unwrap(), "--mode", "err_shards"])
        .output()
        .unwrap();
    assert!(nested_shards.status.success(), "{nested_shards:?}");
    assert_eq!(
        String::from_utf8_lossy(&nested_shards.stdout).trim(),
        "{kind: shards, count: 1}"
    );

    let nested_empty = Command::new(nus)
        .args([good_match.to_str().unwrap(), "--mode", "err_empty"])
        .output()
        .unwrap();
    assert!(nested_empty.status.success(), "{nested_empty:?}");
    assert_eq!(
        String::from_utf8_lossy(&nested_empty.stdout).trim(),
        "{kind: empty}"
    );

    for defect_mode in [
        "bad_ok",
        "bad_err_payload",
        "undeclared_err",
        "bare_value",
        "defect",
    ] {
        let out = Command::new(nus)
            .args([good_match.to_str().unwrap(), "--mode", defect_mode])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "nested defect mode `{defect_mode}` must fail: {out:?}"
        );
    }

    let gen_mod = dir.join("query_mod.nu");
    std::fs::write(&gen_mod, nusage::generate(&callee, Some(&gen_mod)).unwrap()).unwrap();
    let gen_err = run_nu(
        &format!(
            "use {}; query_mod --mode err_shards | to nuon",
            nusage_nu::word(&gen_mod.to_string_lossy())
        ),
        &[],
        &[],
    );
    assert!(gen_err.status.success(), "{gen_err:?}");
    let gen_val = nuon::from_nuon(String::from_utf8_lossy(&gen_err.stdout).trim(), None).unwrap();
    assert_eq!(
        gen_val.as_record().unwrap()["_tag"].as_str().unwrap(),
        "Err"
    );
    assert!(
        !run_nu(
            &format!(
                "use {}; query_mod --mode undeclared_err",
                nusage_nu::word(&gen_mod.to_string_lossy())
            ),
            &[],
            &[]
        )
        .status
        .success()
    );

    // 4. Process-boundary semantics (`^nus query.nu`):
    //    - Ok -> exit 0, unwrapped NUON stdout, empty stderr
    //    - Err -> exit 3, empty stdout, single-line decodable Err envelope on stderr
    //    - Defect / contract violation -> exit 1
    //    - CLI usage error -> exit 2
    let proc_ok = Command::new(nus)
        .args([callee.to_str().unwrap(), "--mode", "ok"])
        .output()
        .unwrap();
    assert_eq!(proc_ok.status.code(), Some(0), "{proc_ok:?}");
    assert_eq!(String::from_utf8_lossy(&proc_ok.stdout).trim(), "{rows: 3}");
    assert_eq!(String::from_utf8_lossy(&proc_ok.stderr).trim(), "");

    let proc_err = Command::new(nus)
        .args([callee.to_str().unwrap(), "--mode", "err_shards"])
        .output()
        .unwrap();
    assert_eq!(proc_err.status.code(), Some(3), "{proc_err:?}");
    assert_eq!(String::from_utf8_lossy(&proc_err.stdout), "");
    let err_line = String::from_utf8_lossy(&proc_err.stderr);
    let err_rec = nuon::from_nuon(err_line.trim(), None)
        .expect("Err stderr line must decode cleanly as NUON");
    assert_eq!(
        err_rec.as_record().unwrap()["_tag"].as_str().unwrap(),
        "Err"
    );
    assert_eq!(
        err_rec.as_record().unwrap()["error"].as_record().unwrap()["_tag"]
            .as_str()
            .unwrap(),
        "NoVertexShards"
    );

    for defect_mode in [
        "bad_ok",
        "bad_err_payload",
        "undeclared_err",
        "bare_value",
        "defect",
    ] {
        let out = Command::new(nus)
            .args([callee.to_str().unwrap(), "--mode", defect_mode])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "process defect mode `{defect_mode}` must exit 1: {out:?}"
        );
    }

    let usage_err = Command::new(nus)
        .args([callee.to_str().unwrap(), "--unknown-flag"])
        .output()
        .unwrap();
    assert_eq!(usage_err.status.code(), Some(2), "{usage_err:?}");

    // JSON-schema error variant emits compact JSON on stderr with exit 3, and rejects invalid schema payload with exit 1.
    let json_err_out = Command::new(nus)
        .args([json_err_script.to_str().unwrap(), "--mode", "err"])
        .output()
        .unwrap();
    assert_eq!(json_err_out.status.code(), Some(3), "{json_err_out:?}");
    assert_eq!(String::from_utf8_lossy(&json_err_out.stdout), "");
    let err_json: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&json_err_out.stderr).trim()).unwrap();
    assert_eq!(
        err_json,
        json!({"_tag": "Err", "error": {"_tag": "ApiError", "data": {"code": 404}}})
    );
    let json_err_bad = Command::new(nus)
        .args([json_err_script.to_str().unwrap(), "--mode", "bad_schema"])
        .output()
        .unwrap();
    assert_eq!(json_err_bad.status.code(), Some(1), "{json_err_bad:?}");

    // 5. Real Mise `depends` facade propagates exit 3, empty stdout, and decodable Err on stderr.
    if Command::new("mise").arg("--version").output().is_ok() {
        let mise_root = dir.join("mise-proj");
        std::fs::create_dir_all(&mise_root).unwrap();
        std::fs::write(
            mise_root.join("mise.toml"),
            format!(
                "[tasks.leaf]\nfile = {:?}\n\n[tasks.facade]\ndepends = [[\"leaf\", \"--mode\", \"err_shards\"]]\n",
                callee.to_string_lossy()
            ),
        )
        .unwrap();
        let nu_exe = Command::new(find_nu().unwrap())
            .args(["-n", "-c", "$nu.current-exe"])
            .output()
            .unwrap();
        let nu_dir = PathBuf::from(String::from_utf8(nu_exe.stdout).unwrap().trim())
            .parent()
            .unwrap()
            .to_path_buf();
        let mut paths = vec![nus_bin_dir(), nu_dir];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(
                std::env::split_paths(&existing)
                    .filter(|p| !p.ends_with(Path::new("mise").join("shims"))),
            );
        }
        let mut cmd = Command::new("mise");
        cmd.current_dir(&mise_root)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("XDG_CACHE_HOME", dir.join("mise-cache"))
            .env("XDG_CONFIG_HOME", dir.join("mise-config"))
            .env("XDG_DATA_HOME", dir.join("mise-xdg-data"))
            .env("MISE_DATA_DIR", dir.join("mise-data"))
            .env("MISE_CEILING_PATHS", &dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", &mise_root)
            .env("MISE_CONFIG_DIR", dir.join("mise-cfg"))
            .env("MISE_GLOBAL_CONFIG_FILE", dir.join("mise-global.toml"))
            .env("MISE_YES", "1")
            .env_remove("MISE_ENV")
            .env_remove("MISE_TASK_NAME")
            .env_remove("NUS_MISE")
            .env_remove("NUS_MISE_VARS")
            .env_remove("NUS_MODULES")
            .env_remove("NUS_TOOLS")
            .args(["run", "-q", "facade"]);
        for (k, _) in std::env::vars() {
            if k.starts_with("__MISE_") {
                cmd.env_remove(k);
            }
        }
        let mise_out = cmd.output().unwrap();
        assert_eq!(mise_out.status.code(), Some(3), "{mise_out:?}");
        assert_eq!(String::from_utf8_lossy(&mise_out.stdout), "");
        let first_err_line = String::from_utf8_lossy(&mise_out.stderr)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        let parsed = nuon::from_nuon(&first_err_line, None)
            .expect("first stderr line from Mise facade must decode as Err envelope");
        assert_eq!(
            parsed.as_record().unwrap()["error"].as_record().unwrap()["_tag"]
                .as_str()
                .unwrap(),
            "NoVertexShards"
        );
    }

    // 6. Multi-output scripts declaring `#NUSAGE nusage-error` still validate fully literal `Ok` values against the allowed output alternatives.
    let multi_ok_bad = dir.join("multi_ok_bad.nu");
    std::fs::write(
        &multi_ok_bad,
        "#!/usr/bin/env nus\n#USAGE flag \"--bool\"\n#USAGE output (int)\"num\" default=#true\n#USAGE output (bool)\"flag\" select=\"--bool\"\n#NUSAGE nusage-error \"Boom\"\n{_tag: \"Ok\", value: \"bad\"}\n",
    )
    .unwrap();
    let multi_ok_good = dir.join("multi_ok_good.nu");
    std::fs::write(
        &multi_ok_good,
        "#!/usr/bin/env nus\n#USAGE flag \"--bool\"\n#USAGE output (int)\"num\" default=#true\n#USAGE output (bool)\"flag\" select=\"--bool\"\n#NUSAGE nusage-error \"Boom\"\n{_tag: \"Ok\", value: true}\n",
    )
    .unwrap();
    let chk_bad = Command::new(nus)
        .args(["check"])
        .arg(&multi_ok_bad)
        .output()
        .unwrap();
    assert!(!chk_bad.status.success(), "{chk_bad:?}");
    assert!(
        String::from_utf8_lossy(&chk_bad.stderr).contains("output_type_mismatch"),
        "{chk_bad:?}"
    );
    let chk_good = Command::new(nus)
        .args(["check"])
        .arg(&multi_ok_good)
        .output()
        .unwrap();
    assert!(chk_good.status.success(), "{chk_good:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn grpc_server_streaming_typed_errors_validate_jsonl_envelopes() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }
    let dir = temp_dir("grpc-stream-errors");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    std::fs::write(
        dir.join("schemas/event.schema.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"reply":{"type":"string"}},"required":["reply"],"additionalProperties":false}"#,
    )
    .unwrap();
    let spec_path = dir.join("stream.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "stream"
bin "stream"
cmd "watch" {
    flag "--mode <mode>" required=#true
    output "json" framing="jsonl" default=#true {
        schema file="schemas/event.schema.json"
    }
    nusage-error "NotFound" grpc_status="NOT_FOUND"
}
"#,
    )
    .unwrap();
    let grpc_path = dir.join("stream.grpc.kdl");
    std::fs::write(
        &grpc_path,
        r#"endpoint "http://127.0.0.1:50051"
reflection #true
cmd "watch" service="demo.StreamService" method="Watch" request="demo.WatchReq" response="demo.WatchResp" streaming="server" {
    field "mode" flag="mode"
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("stream.nu");
    let generated = generate_with(&spec_path, Some(&mod_path), &[], Some(&grpc_path)).unwrap();
    assert!(generated.contains("nus grpc-invoke-outcome"), "{generated}");
    assert!(generated.contains("streaming: server"), "{generated}");
    std::fs::write(&mod_path, &generated).unwrap();

    // Shim `nus` so `nus validate` delegates to the real binary while `nus grpc call --envelope`
    // emits the exact wire envelope for streaming success, empty stream, schema-violating item,
    // declared NOT_FOUND, and undeclared INTERNAL.
    let real_nus = env!("CARGO_BIN_EXE_nus");
    let shim = bin_dir.join("nus");
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1" = "grpc" ] && [ "$2" = "call" ]; then
    payload=$(cat)
    case "$payload" in
        *'"mode":"ok"'*)
            printf '%s\n' '{{"ok":true,"result":[{{"reply":"a"}},{{"reply":"b"}}]}}'
            ;;
        *'"mode":"empty"'*)
            printf '%s\n' '{{"ok":true,"result":[]}}'
            ;;
        *'"mode":"bad_schema"'*)
            printf '%s\n' '{{"ok":true,"result":[{{"wrong":123}}]}}'
            ;;
        *'"mode":"not_found"'*)
            printf '%s\n' '{{"ok":false,"error":{{"status":"NOT_FOUND","message":"no stream"}}}}'
            ;;
        *)
            printf '%s\n' '{{"ok":false,"error":{{"status":"INTERNAL","message":"boom"}}}}'
            ;;
    esac
    exit 0
fi
exec "{real_nus}" "$@"
"#
        ),
    )
    .unwrap();
    make_executable(&shim);

    let script = format!(
        r#"use {mod_lit:?} *
let ok_res = (stream watch --mode ok)
let empty_res = (stream watch --mode empty)
let bad_raised = (try {{ stream watch --mode bad_schema; false }} catch {{ true }})
let not_found_res = (stream watch --mode not_found)
let internal_raised = (try {{ stream watch --mode internal; false }} catch {{ true }})
{{
    ok_res: $ok_res,
    empty_res: $empty_res,
    bad_raised: $bad_raised,
    not_found_res: $not_found_res,
    internal_raised: $internal_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[&bin_dir], &[]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": [{"reply": "a"}, {"reply": "b"}]})
    );
    assert_eq!(parsed["empty_res"], json!({"_tag": "Ok", "value": []}));
    assert_eq!(parsed["bad_raised"], json!(true));
    assert_eq!(
        parsed["not_found_res"],
        json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": {"status": "NOT_FOUND", "message": "no stream"}}})
    );
    assert_eq!(parsed["internal_raised"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_typed_errors_match_status_classes_and_default() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = temp_dir("http-status-class-default");
    std::fs::write(
        dir.join("schemas/check.schema.json"),
        serde_json::to_string(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["ok"],
            "properties": { "ok": { "type": "boolean" } }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/check.error.404.schema.json"),
        serde_json::to_string(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["missing"],
            "properties": { "missing": { "type": "string" } }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/check.error.5XX.schema.json"),
        serde_json::to_string(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["incident"],
            "properties": { "incident": { "type": "string" } }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/check.error.default.schema.json"),
        serde_json::to_string(&json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["code"],
            "properties": { "code": { "type": "integer" } }
        }))
        .unwrap(),
    )
    .unwrap();

    let spec_path = dir.join("gw.usage.kdl");
    let http_path = dir.join("gw.http.kdl");
    let overlay_path = dir.join("gw.errors.overlay.kdl");
    std::fs::write(
        &spec_path,
        r#"name "gw"
bin "gw"
cmd "check" {
    output "json" framing="json" default=#true {
        schema file="schemas/check.schema.json"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &http_path,
        r#"base "http://127.0.0.1:1"
cmd "check" method="get" path="/check"
"#,
    )
    .unwrap();
    std::fs::write(
        &overlay_path,
        r#"cmd "check" {
    nusage-error "NotFound" status=404 framing="json" {
        schema file="schemas/check.error.404.schema.json"
    }
    nusage-error "ServerError" status="5XX" framing="json" {
        schema file="schemas/check.error.5XX.schema.json"
    }
    nusage-error "DefaultError" status="default" framing="json" {
        schema file="schemas/check.error.default.schema.json"
    }
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("gw.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        Some(&http_path),
    )
    .unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    let (url, server) = serve_http(vec![
        (200, r#"{"ok":true}"#.into()),
        (404, r#"{"missing":"id-1"}"#.into()),
        (503, r#"{"incident":"inc-9"}"#.into()),
        (429, r#"{"code":429}"#.into()),
    ]);

    let script = format!(
        r#"use {mod_lit:?} *
{{
    ok_res: (gw check),
    not_found: (gw check),
    server_err: (gw check),
    default_err: (gw check),
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[], &[("GW_URL", &url)]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": {"ok": true}})
    );
    assert_eq!(
        parsed["not_found"],
        json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": {"missing": "id-1"}}})
    );
    assert_eq!(
        parsed["server_err"],
        json!({"_tag": "Err", "error": {"_tag": "ServerError", "data": {"incident": "inc-9"}}})
    );
    assert_eq!(
        parsed["default_err"],
        json!({"_tag": "Err", "error": {"_tag": "DefaultError", "data": {"code": 429}}})
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn graphql_typed_errors_match_extensions_code() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = temp_dir("graphql-typed-errors");
    let spec_path = dir.join("gapi.usage.kdl");
    let gql_path = dir.join("gapi.graphql.kdl");
    let overlay_path = dir.join("gapi.errors.overlay.kdl");
    std::fs::write(
        &spec_path,
        r#"name "gapi"
bin "gapi"
cmd "user" {
    flag "--id <id>" required=#true
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    std::fs::write(
        &gql_path,
        r#"endpoint "http://127.0.0.1:1/graphql"
cmd "user" operation="query" field="user" {
    document "query($id: ID!) { user(id: $id) { name } }"
    var "id" flag="id"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &overlay_path,
        r#"cmd "user" {
    nusage-error "NotFound" graphql_code="NOT_FOUND"
    nusage-error "Forbidden" graphql_code="FORBIDDEN"
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("gapi.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        Some(&gql_path),
    )
    .unwrap();
    assert!(generated.contains("nus graphql-outcome"), "{generated}");
    std::fs::write(&mod_path, &generated).unwrap();

    let (url, server) = serve_http(vec![
        (200, r#"{"data":{"user":{"name":"Ada"}}}"#.into()),
        (
            200,
            r#"{"errors":[{"message":"Missing user","extensions":{"code":"NOT_FOUND"}}]}"#.into(),
        ),
        (
            200,
            r#"{"errors":[{"message":"Internal crash","extensions":{"code":"INTERNAL"}}]}"#.into(),
        ),
    ]);

    let script = format!(
        r#"use {mod_lit:?} *
let ok_res = (gapi user --id 1)
let nf_res = (gapi user --id 2)
let undeclared_raised = (try {{ gapi user --id 3; false }} catch {{ true }})
{{
    ok_res: $ok_res,
    nf_res: $nf_res,
    undeclared_raised: $undeclared_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[], &[("GAPI_URL", &url)]);
    server.join().unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": {"name": "Ada"}})
    );
    assert_eq!(parsed["nf_res"]["_tag"], json!("Err"));
    assert_eq!(parsed["nf_res"]["error"]["_tag"], json!("NotFound"));
    assert_eq!(
        parsed["nf_res"]["error"]["data"]["code"],
        json!("NOT_FOUND")
    );
    assert_eq!(parsed["undeclared_raised"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn mcp_typed_errors_match_tool_is_error_and_rpc_code() {
    use std::os::unix::fs::PermissionsExt;

    if find_nu().is_none() {
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = temp_dir("mcp-typed-errors");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    let spec_path = dir.join("tool.usage.kdl");
    let mcp_path = dir.join("tool.mcp.kdl");
    let overlay_path = dir.join("tool.errors.overlay.kdl");
    std::fs::write(
        &spec_path,
        r#"name "tool"
bin "tool"
cmd "run" {
    flag "--mode <mode>" required=#true
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    std::fs::write(
        &mcp_path,
        r#"transport "http"
endpoint "http://127.0.0.1:1/mcp"
cmd "run" kind="tool" target="run_job" {
    arg "mode" flag="mode"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &overlay_path,
        r#"cmd "run" {
    nusage-error "ToolFailed" mcp_error=#true
    nusage-error "InvalidParams" rpc_code=-32602
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("tool.nu");
    let generated = generate_with(
        &spec_path,
        Some(&mod_path),
        std::slice::from_ref(&overlay_path),
        Some(&mcp_path),
    )
    .unwrap();
    assert!(generated.contains("nus mcp-invoke-outcome"), "{generated}");
    std::fs::write(&mod_path, &generated).unwrap();

    let real_nus = env!("CARGO_BIN_EXE_nus");
    let shim = bin_dir.join("nus");
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1" = "mcp" ] && [ "$2" = "call" ]; then
    payload=$(cat)
    case "$payload" in
        *'"mode":"ok"'*)
            printf '%s\n' '{{"ok":true,"result":{{"done":true}}}}'
            ;;
        *'"mode":"tool_err"'*)
            printf '%s\n' '{{"ok":false,"error":{{"kind":"tool","message":"disk full","content":[{{"type":"text","text":"disk full"}}]}} }}'
            ;;
        *'"mode":"bad_params"'*)
            printf '%s\n' '{{"ok":false,"error":{{"kind":"rpc","code":-32602,"message":"bad mode","data":null}}}}'
            ;;
        *)
            printf '%s\n' '{{"ok":false,"error":{{"kind":"rpc","code":-32603,"message":"server crash","data":null}}}}'
            ;;
    esac
    exit 0
fi
exec "{real_nus}" "$@"
"#
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&shim).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&shim, perms).unwrap();

    let script = format!(
        r#"use {mod_lit:?} *
let ok_res = (tool run --mode ok)
let tool_err_res = (tool run --mode tool_err)
let bad_params_res = (tool run --mode bad_params)
let undeclared_raised = (try {{ tool run --mode crash; false }} catch {{ true }})
{{
    ok_res: $ok_res,
    tool_err_res: $tool_err_res,
    bad_params_res: $bad_params_res,
    undeclared_raised: $undeclared_raised,
}} | to json -r
"#,
        mod_lit = mod_path.to_string_lossy()
    );
    let out = run_nu(&script, &[&bin_dir], &[]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["ok_res"],
        json!({"_tag": "Ok", "value": {"done": true}})
    );
    assert_eq!(parsed["tool_err_res"]["_tag"], json!("Err"));
    assert_eq!(parsed["tool_err_res"]["error"]["_tag"], json!("ToolFailed"));
    assert_eq!(
        parsed["tool_err_res"]["error"]["data"]["message"],
        json!("disk full")
    );
    assert_eq!(parsed["bad_params_res"]["_tag"], json!("Err"));
    assert_eq!(
        parsed["bad_params_res"]["error"]["_tag"],
        json!("InvalidParams")
    );
    assert_eq!(
        parsed["bad_params_res"]["error"]["data"]["code"],
        json!(-32602)
    );
    assert_eq!(parsed["undeclared_raised"], json!(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn decoded_strict_raises_defect_when_neither_plugin_nor_nus_is_available() {
    let Some(nu) = find_nu() else {
        eprintln!("skipped: nu is not available");
        return;
    };
    let dir = temp_dir("missing-nus");
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_bin = bin_dir.join("strictbin");
    std::fs::write(
        &fake_bin,
        "#!/bin/sh\nprintf '{\"ok\":\"wrong_type\"}\\n'\n",
    )
    .unwrap();
    make_executable(&fake_bin);

    std::fs::write(
        dir.join("schemas/out.schema.json"),
        r#"{"type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}}"#,
    )
    .unwrap();
    let spec_path = dir.join("strictbin.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "strictbin"
bin "strictbin"
cmd "go" {
    output "json" framing="json" default=#true {
        schema file="schemas/out.schema.json"
    }
    nusage-error "Boom" code=2 channel="none"
}
"#,
    )
    .unwrap();
    let mod_path = dir.join("strictbin.nu");
    let generated = generate_with(&spec_path, Some(&mod_path), &[], None).unwrap();
    assert!(
        !generated.contains("mktemp"),
        "strict helpers must not create temp files:\n{generated}"
    );
    std::fs::write(&mod_path, &generated).unwrap();

    // Resolve the actual `nu` binary (not a mise command-wrapper/shim that would re-inject `nus` into PATH).
    let real_nu_out = Command::new(&nu)
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(
        real_nu_out.status.success(),
        "failed to resolve real nu exe: {real_nu_out:?}"
    );
    let real_nu = String::from_utf8_lossy(&real_nu_out.stdout)
        .trim()
        .to_string();

    // Run Nu with PATH stripped of any directory containing `nus` (keeping `bin_dir` + system bins).
    let clean_paths: Vec<PathBuf> = std::iter::once(bin_dir)
        .chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|p| !p.join("nus").exists() && !p.join("nus.exe").exists()),
        )
        .collect();
    let joined = std::env::join_paths(clean_paths).unwrap();
    let script = format!(
        r#"use {:?} *; try {{ strictbin go; "SILENTLY_ACCEPTED" }} catch {{|e| $e.msg }}"#,
        mod_path.to_string_lossy()
    );
    let out = Command::new(&real_nu)
        .args(["-n", "-c", &script])
        .env("PATH", joined)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg = String::from_utf8_lossy(&out.stdout);
    assert!(
        !msg.contains("SILENTLY_ACCEPTED"),
        "nus decoded-strict must NOT silently accept invalid payload when nus is missing: {msg}"
    );
    assert!(
        msg.contains("neither `nu_plugin_nus` nor `nus` on PATH is available"),
        "expected clear Defect message, got: {msg}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn large_schema_exceeding_argv_limit_validates_without_argument_list_too_long() {
    if find_nu().is_none() {
        eprintln!("skipped: nu is not available");
        return;
    }
    let dir = temp_dir("large-schema");
    let mut props = serde_json::Map::new();
    props.insert("ok".into(), json!({"type": "boolean"}));
    // Generate >140 KB schema (exceeding Linux MAX_ARG_STRLEN = 128 KiB).
    for i in 0..1600 {
        props.insert(
            format!("field_{i:04}"),
            json!({
                "type": "string",
                "description": format!("padding description number {i:04} to exceed 140KB argv limit cleanly")
            }),
        );
    }
    let schema_text = serde_json::to_string(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "required": ["ok"],
        "properties": props
    }))
    .unwrap();
    assert!(
        schema_text.len() > 140_000,
        "expected >140 KB schema, got {} bytes",
        schema_text.len()
    );
    std::fs::write(dir.join("schemas/huge.schema.json"), &schema_text).unwrap();

    let script = dir.join("huge.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE output "json" framing="json" default=#true {
#USAGE   schema file="schemas/huge.schema.json"
#USAGE }
{ok: true}
"#,
    )
    .unwrap();

    let nus = env!("CARGO_BIN_EXE_nus");
    let out = Command::new(nus).arg(&script).output().unwrap();
    assert!(
        out.status.success(),
        "large schema script failed (E2BIG?)\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed, json!({"ok": true}));

    let _ = std::fs::remove_dir_all(&dir);
}
