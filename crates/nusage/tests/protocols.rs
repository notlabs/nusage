//! End-to-end codegen & conformance tests for all 4 non-HTTP protocol sidecars: `.graphql.kdl`, `.rpc.kdl` (OpenRPC / JSON-RPC 2.0 / ACP), `.mcp.kdl`, and `.grpc.kdl`.

use std::path::PathBuf;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-proto-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schemas")).unwrap();
    dir
}

#[test]
fn generates_and_checks_graphql_module() {
    let dir = temp_dir("graphql");
    let spec = dir.join("gql.usage.kdl");
    let sidecar = dir.join("gql.graphql.kdl");
    std::fs::write(
        dir.join("schemas/traces.schema.json"),
        r#"{"type":"object","properties":{"items":{"type":"array"}},"required":["items"],"additionalProperties":true}"#,
    )
    .unwrap();
    std::fs::write(
        &spec,
        r#"
name "gql"
bin "gql"
cmd "traces" effect="read" {
    flag (int)"--limit <limit>"
    flag "--select <field>" var=#true {
        choices "spans"
    }
    flag "--fields <selection>"
    output "json" framing="json" default=#true {
        schema file="schemas/traces.schema.json"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        r#"
endpoint "http://127.0.0.1:4319/graphql"
cmd "traces" operation="query" field="traces" {
    document "query Traces($limit: Int) { traces(limit: $limit) { __SELECTION__ } }"
    default_selection "items { traceId __EXTRA__ }"
    select "spans" "spans { spanId }"
    select_flag "select"
    fields_flag "fields"
    var "limit" flag="limit"
}
"#,
    )
    .unwrap();

    let module = nusage::generate_with(&spec, None, &[], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "gql traces""#));
    assert!(module.contains("nus graphql"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generates_and_checks_rpc_stdio_acp_module() {
    let dir = temp_dir("acp");
    let spec = dir.join("acp.usage.kdl");
    let sidecar = dir.join("acp.rpc.kdl");
    std::fs::write(
        dir.join("schemas/prompt.input.schema.json"),
        r#"{"type":"array","items":{"type":"object","properties":{"type":{"type":"string"}},"required":["type"]}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("schemas/prompt.schema.json"),
        r#"{"type":"object","properties":{"stopReason":{"type":"string"}},"required":["stopReason"]}"#,
    )
    .unwrap();
    std::fs::write(
        &spec,
        r#"
name "acp"
bin "acp"
cmd "session" {
    cmd "prompt" effect="write" {
        flag "--session-id <session_id>" required=#true
        output "json" framing="json" default=#true {
            schema file="schemas/prompt.schema.json"
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        r#"
transport "stdio"
command "agy"
arg "acp"
arg "--stdio"
cmd "session prompt" method="session/prompt" param_structure="by-name" {
    param "sessionId" flag="session-id"
    body_param "prompt" schema="schemas/prompt.input.schema.json" required=#true
}
"#,
    )
    .unwrap();

    let module = nusage::generate_with(&spec, None, &[], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "acp session prompt""#));
    assert!(module.contains("nus rpc-invoke"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generates_and_checks_mcp_module() {
    let dir = temp_dir("mcp");
    let spec = dir.join("kb.usage.kdl");
    let sidecar = dir.join("kb.mcp.kdl");
    std::fs::write(
        &spec,
        r#"
name "kb"
bin "kb"
cmd "search" effect="read" {
    flag "--query <query>" required=#true
    output "json" framing="json" default=#true
}
cmd "resources" {
    cmd "list" effect="read" {
        output "json" framing="json" default=#true
    }
    cmd "read" effect="read" {
        arg "<uri>"
        output "json" framing="json" default=#true
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        r#"
transport "stdio"
command "likec4"
arg "mcp"
cmd "search" kind="tool" target="search_pages" {
    arg "query" flag="query"
}
cmd "resources list" kind="resources_list"
cmd "resources read" kind="resource_read" uri_arg="uri"
"#,
    )
    .unwrap();

    let module = nusage::generate_with(&spec, None, &[], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "kb search""#));
    assert!(module.contains(r#"export def "kb resources read""#));
    assert!(module.contains("nus mcp-invoke"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generates_and_checks_grpc_module() {
    let dir = temp_dir("grpc");
    let spec = dir.join("echo.usage.kdl");
    let sidecar = dir.join("echo.grpc.kdl");
    std::fs::write(
        dir.join("schemas/say.schema.json"),
        r#"{"type":"object","properties":{"reply":{"type":"string"}},"additionalProperties":true}"#,
    )
    .unwrap();
    std::fs::write(
        &spec,
        r#"
name "echo"
bin "echo"
cmd "echo-service" {
    cmd "say" {
        flag "--msg <msg>"
        output "json" framing="json" default=#true {
            schema file="schemas/say.schema.json"
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        r#"
endpoint "http://127.0.0.1:50051"
reflection #true
cmd "echo-service say" service="demo.EchoService" method="Say" request="demo.EchoReq" response="demo.EchoResp" streaming="unary" {
    field "msg" flag="msg"
}
"#,
    )
    .unwrap();

    let module = nusage::generate_with(&spec, None, &[], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "echo echo-service say""#));
    assert!(module.contains("nus grpc-invoke"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generates_and_checks_cdp_protocol_module() {
    let dir = temp_dir("cdp");
    let spec = dir.join("cdp.usage.kdl");
    let sidecar = dir.join("cdp.rpc.kdl");
    std::fs::write(
        dir.join("schemas/page-navigate.schema.json"),
        r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"frameId":{"type":"string"}},"required":["frameId"]}"#,
    )
    .unwrap();
    std::fs::write(
        &spec,
        r#"
name "cdp"
bin "cdp"
cmd "page" {
    cmd "navigate" help="Navigate current page to a URL" {
        flag "--url <url>" required=#true
        flag "--transition-type <transition_type>" {
            choices "link" "typed"
        }
        output "json" framing="json" default=#true {
            schema file="schemas/page-navigate.schema.json"
        }
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        r#"
transport "ws"
omit_jsonrpc #true
endpoint "ws://127.0.0.1:9222/devtools/browser/test"
cmd "page navigate" method="Page.navigate" param_structure="by-name" {
    param "url" flag="url"
    param "transitionType" flag="transition-type"
}
"#,
    )
    .unwrap();

    let module = nusage::generate_with(&spec, None, &[], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "cdp page navigate""#));
    assert!(module.contains("nus rpc-invoke"));
    assert!(module.contains("SESSION_ID"));
    assert!(module.contains("omit_jsonrpc: true"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_spec_exposes_bridge_headers_file_ws_binary_and_mcp_webmcp_session_id() {
    let kdl = nusage::cli::Nusage::to_kdl();
    let spec: usage::Spec = kdl.parse().expect("valid CLI usage spec");

    let bridge = spec.cmd.subcommands.get("bridge").expect("bridge cmd");
    assert!(
        bridge.flags.iter().any(|f| f.name == "headers-file"),
        "nus bridge must expose --headers-file"
    );

    let ws_send = spec
        .cmd
        .subcommands
        .get("ws")
        .expect("ws cmd")
        .subcommands
        .get("send")
        .expect("ws send cmd");
    assert!(
        ws_send.flags.iter().any(|f| f.name == "binary"),
        "nus ws send must expose --binary"
    );

    let mcp = spec.cmd.subcommands.get("mcp").expect("mcp cmd");
    for sub in [
        "call",
        "spec",
        "exec",
        "resources",
        "read-resource",
        "prompts",
        "prompt",
        "complete",
    ] {
        let cmd = mcp
            .subcommands
            .get(sub)
            .unwrap_or_else(|| panic!("missing mcp subcommand `{sub}`"));
        assert!(
            cmd.flags.iter().any(|f| f.name == "session-id"),
            "nus mcp {sub} must expose --session-id for webmcp parity"
        );
    }
}

#[cfg(unix)]
#[test]
fn cli_rpc_call_honors_raw_flag_compact_vs_pretty() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let nus = env!("CARGO_BIN_EXE_nus");
    let awk_prog = r#"/"method"/ { id = 0; if (match($0, /"id":[0-9]+/)) { id = substr($0, RSTART + 5, RLENGTH - 5) + 0 } print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"a\":1,\"b\":\"two\"}}"; fflush() }"#;
    let args_json = serde_json::to_string(&vec![awk_prog]).unwrap();

    let run = |extra: &[&str]| {
        let mut child = Command::new(nus)
            .env("NUSAGE_SUPERVISOR", "inprocess")
            .args([
                "rpc",
                "call",
                "--transport",
                "stdio",
                "--target",
                "awk",
                "--args-json",
                &args_json,
                "--method",
                "demo/ping",
            ])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"{}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let raw_out = run(&["--raw"]);
    assert_eq!(
        raw_out.trim().lines().count(),
        1,
        "--raw must emit single-line compact JSON, got: {raw_out:?}"
    );
    let pretty_out = run(&[]);
    assert!(
        pretty_out.trim().lines().count() > 1,
        "without --raw must emit pretty-printed JSON, got: {pretty_out:?}"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw_out).unwrap(),
        serde_json::from_str::<serde_json::Value>(&pretty_out).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn cli_bridge_reads_0600_headers_file_and_unlinks_it() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let dir = temp_dir("bridge-headers-file");
    let headers_file = dir.join("headers.json");
    let ep_file = dir.join("ep.json");
    std::fs::write(
        &headers_file,
        r#"{"Authorization":"Bearer secret-from-file"}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&headers_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut content_len = 0usize;
        let mut auth = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("authorization") {
                    auth = v.trim().to_string();
                }
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).unwrap();
        let req_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let reply = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_json.get("id").cloned().unwrap_or(serde_json::json!(1)),
            "result": { "auth": auth }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        reader.get_mut().write_all(resp.as_bytes()).unwrap();
    });

    let nus = env!("CARGO_BIN_EXE_nus");
    let mut bridge = Command::new(nus)
        .args([
            "bridge",
            "--kind",
            "rpc",
            "--transport",
            "http",
            "--target",
            &format!("http://{upstream_addr}"),
            "--listen",
            "127.0.0.1:0",
            "--headers-file",
        ])
        .arg(&headers_file)
        .arg("--endpoint-file")
        .arg(&ep_file)
        .args(["--idle", "10s"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !ep_file.is_file() {
        if bridge.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if !ep_file.is_file() {
        let _ = bridge.kill();
        let out = bridge.wait_with_output().unwrap();
        panic!(
            "bridge endpoint file was not written; status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        !headers_file.exists(),
        "bridge must unlink --headers-file immediately after reading"
    );

    let ep: serde_json::Value = serde_json::from_slice(&std::fs::read(&ep_file).unwrap()).unwrap();
    let bridge_url = format!("{}/rpc", ep["url"].as_str().unwrap());
    let bridge_token = ep["token"].as_str().unwrap();
    let bridge_headers =
        serde_json::json!({ "Authorization": format!("Bearer {bridge_token}") }).to_string();

    let mut rpc = Command::new(nus)
        .env("NUSAGE_SUPERVISOR", "inprocess")
        .args([
            "rpc",
            "call",
            "--transport",
            "http",
            "--target",
            &bridge_url,
            "--headers-json",
            &bridge_headers,
            "--method",
            "demo/whoami",
            "--raw",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    rpc.stdin.take().unwrap().write_all(b"{}").unwrap();
    let out = rpc.wait_with_output().unwrap();

    let _ = bridge.kill();
    let _ = bridge.wait();
    server.join().unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({ "auth": "Bearer secret-from-file" })
    );

    // Symlinked `--headers-file` must be rejected without reading or deleting the target.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let target_file = dir.join("secret-target.json");
        std::fs::write(&target_file, r#"{"Authorization":"Bearer do-not-read"}"#).unwrap();
        std::fs::set_permissions(&target_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let sym_headers = dir.join("headers-link.json");
        symlink(&target_file, &sym_headers).unwrap();

        let sym_out = Command::new(nus)
            .args([
                "bridge",
                "--kind",
                "rpc",
                "--transport",
                "http",
                "--target",
                "http://127.0.0.1:1",
                "--listen",
                "127.0.0.1:0",
                "--headers-file",
            ])
            .arg(&sym_headers)
            .output()
            .unwrap();
        assert!(
            !sym_out.status.success(),
            "symlinked --headers-file must be rejected"
        );
        let stderr = String::from_utf8_lossy(&sym_out.stderr);
        assert!(
            stderr.to_ascii_lowercase().contains("symlink"),
            "expected symlink error, got: {stderr}"
        );
        assert!(
            target_file.exists(),
            "rejected symlink target must not be deleted"
        );

        // Existing `0755` parent directory for `--endpoint-file` must stay `0755` while the
        // endpoint file itself is created `0600`.
        let pub_dir = dir.join("pub-0755");
        std::fs::create_dir_all(&pub_dir).unwrap();
        std::fs::set_permissions(&pub_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pub_ep = pub_dir.join("ep.json");
        let mut pub_bridge = Command::new(nus)
            .args([
                "bridge",
                "--kind",
                "rpc",
                "--transport",
                "http",
                "--target",
                "http://127.0.0.1:1",
                "--listen",
                "127.0.0.1:0",
                "--endpoint-file",
            ])
            .arg(&pub_ep)
            .args(["--idle", "10s"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pub_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < pub_deadline && !pub_ep.is_file() {
            if pub_bridge.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(pub_ep.is_file(), "endpoint file must be created");
        let dir_mode = std::fs::metadata(&pub_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o755,
            "bridge --endpoint-file must not tighten existing 0755 parent directory"
        );
        let ep_mode = std::fs::metadata(&pub_ep).unwrap().permissions().mode() & 0o777;
        assert_eq!(ep_mode, 0o600, "endpoint file itself must remain 0600");
        let _ = pub_bridge.kill();
        let _ = pub_bridge.wait();

        // Readable `0600` `--headers-file` inside a `0500` non-writable directory must be
        // rejected because the bridge cannot unlink the credentials file.
        let ro_dir = dir.join("ro-0500");
        std::fs::create_dir_all(&ro_dir).unwrap();
        let ro_headers = ro_dir.join("headers.json");
        std::fs::write(&ro_headers, r#"{"Authorization":"Bearer stuck-secret"}"#).unwrap();
        std::fs::set_permissions(&ro_headers, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let ro_out = Command::new(nus)
            .args([
                "bridge",
                "--kind",
                "rpc",
                "--transport",
                "http",
                "--target",
                "http://127.0.0.1:1",
                "--listen",
                "127.0.0.1:0",
                "--headers-file",
            ])
            .arg(&ro_headers)
            .output()
            .unwrap();

        // Restore write bit before assertions/cleanup.
        let _ = std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700));
        assert!(
            !ro_out.status.success(),
            "bridge must fail when --headers-file cannot be unlinked from a 0500 directory"
        );
        let ro_stderr = String::from_utf8_lossy(&ro_out.stderr);
        assert!(
            ro_stderr.contains("unlink credential file"),
            "expected unlink failure in stderr, got: {ro_stderr}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn cli_mcp_exec_supports_complex_params_stdin_body_and_cached_bridge_catalog() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    let dir = temp_dir("mcp-exec-complex");
    let list_count_file = dir.join("tools_list_count.txt");
    let server_script = dir.join("mock_mcp.sh");

    // Tiny pure-POSIX stdio MCP server: handles initialize, notifications/initialized,
    // tools/list (counting calls into list_count_file), resources/list, prompts/list, and
    // tools/call (echoing params.arguments as JSON text).
    std::fs::write(
        &server_script,
        format!(
            r#"#!/bin/sh
COUNT_FILE='{count_file}'
awk -v cf="$COUNT_FILE" '
function extract_id(line,    s) {{
    if (match(line, /"id":[0-9]+/)) {{
        return substr(line, RSTART + 5, RLENGTH - 5)
    }}
    return "null"
}}
/"method":"initialize"/ {{
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"mock\",\"version\":\"0.1.0\"}}}}}}"
    fflush()
    next
}}
/"method":"tools\/list"/ {{
    print "1" >> cf
    close(cf)
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"tools\":[{{\"name\":\"batch_update\",\"description\":\"Update batch\",\"inputSchema\":{{\"type\":\"object\",\"required\":[\"title\",\"filter\",\"items\"],\"properties\":{{\"title\":{{\"type\":\"string\"}},\"filter\":{{\"type\":\"object\",\"properties\":{{\"tag\":{{\"type\":\"string\"}}}}}},\"items\":{{\"type\":\"array\",\"items\":{{\"type\":\"object\",\"properties\":{{\"id\":{{\"type\":\"integer\"}}}}}}}}}}}}}}]}}}}"
    fflush()
    next
}}
/"method":"resources\/list"/ {{
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"resources\":[]}}}}"
    fflush()
    next
}}
/"method":"prompts\/list"/ {{
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"prompts\":[]}}}}"
    fflush()
    next
}}
/"method":"tools\/call"/ {{
    id = extract_id($0)
    args = "{{}}"
    if (match($0, /"arguments":\{{.*/)) {{
        s = substr($0, RSTART + 12)
        sub(/\}}\}}[[:space:]]*$/, "", s)
        args = s
    }}
    gsub(/\\/, "\\\\", args)
    gsub(/"/, "\\\"", args)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"" args "\"}}]}}}}"
    fflush()
    next
}}
'
"#,
            count_file = list_count_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let pool = nusage_client::ClientPool::with_supervisor(
        nusage_client::pitchfork::PitchforkSupervisor::from_env(),
        nusage_client::pitchfork::SupervisorMode::InProcess,
    )
    .unwrap();
    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        let cat = mcp_usage::Catalog {
            tools: intro.tools.clone(),
            resources: intro.resources.clone(),
            prompts: intro.prompts.clone(),
        };
        mcp_usage::transform(
            &cat,
            &mcp_usage::Options {
                mount: true,
                ..Default::default()
            },
        )
        .map(|t| t.spec)
        .unwrap_or_default()
    });
    let running = pool
        .block_on(nusage_client::bridge::start_mcp(
            nusage_client::mcp::McpTarget::Stdio {
                command: server_script.to_string_lossy().into_owned(),
                args: Vec::new(),
            },
            renderer,
            nusage_client::bridge::BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let bridge_mcp_url = format!("{}/mcp", running.endpoint.url);
    let token = running.endpoint.token.clone().unwrap();
    let headers_json =
        serde_json::json!({ "Authorization": format!("Bearer {token}") }).to_string();
    let nus = env!("CARGO_BIN_EXE_nus");

    let run_exec = |stdin_data: Option<&str>, raw: bool, tail: &[&str]| {
        let mut cmd = Command::new(nus);
        cmd.env("NUSAGE_SUPERVISOR", "inprocess").args([
            "mcp",
            "exec",
            "--transport",
            "http",
            "--target",
            &bridge_mcp_url,
            "--headers-json",
            &headers_json,
        ]);
        if raw {
            cmd.arg("--raw");
        }
        cmd.arg("--").args(tail);
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        if let Some(data) = stdin_data {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(data.as_bytes())
                .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // 1. Complex object & array-of-objects flags parsed via mount KDL `--<param> <json>`.
    let out1 = run_exec(
        None,
        true,
        &[
            "batch-update",
            "--title",
            "hi",
            "--filter",
            r#"{"tag":"v1"}"#,
            "--items",
            r#"[{"id":1},{"id":2}]"#,
        ],
    );
    assert_eq!(out1.trim().lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out1).unwrap(),
        serde_json::json!({
            "title": "hi",
            "filter": { "tag": "v1" },
            "items": [{ "id": 1 }, { "id": 2 }]
        })
    );

    // 2. Stdin JSON object body supplies required complex params cleanly.
    let out2 = run_exec(
        Some(r#"{"title":"from-stdin","filter":{"tag":"v2"},"items":[{"id":9}]}"#),
        true,
        &["batch-update"],
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out2).unwrap(),
        serde_json::json!({
            "title": "from-stdin",
            "filter": { "tag": "v2" },
            "items": [{ "id": 9 }]
        })
    );

    // 3. Stdin JSON body merged with CLI flag override, and without `--raw` emits pretty JSON.
    let out3 = run_exec(
        Some(r#"{"title":"base","filter":{"tag":"old"},"items":[{"id":3}]}"#),
        false,
        &["batch-update", "--filter", r#"{"tag":"new"}"#],
    );
    assert!(
        out3.trim().lines().count() > 1,
        "without --raw must pretty-print JSON: {out3}"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out3).unwrap(),
        serde_json::json!({
            "title": "base",
            "filter": { "tag": "new" },
            "items": [{ "id": 3 }]
        })
    );

    // 4. Bridge `/catalog` cache served all 3 `nus mcp exec` calls with only 1 upstream `tools/list`!
    let list_calls = std::fs::read_to_string(&list_count_file)
        .unwrap_or_default()
        .lines()
        .count();
    assert_eq!(
        list_calls, 1,
        "expected bridge /catalog cache to avoid repeated tools/list RPCs, got {list_calls}"
    );

    pool.block_on(running.shutdown()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_ws_send_binary_sends_binary_frame() {
    use base64::Engine as _;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};

    // Minimal pure-Rust SHA-1 (RFC 3174) for RFC 6455 Sec-WebSocket-Accept handshake in tests.
    fn sha1(data: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xEFCD_AB89,
            0x98BA_DCFE,
            0x1032_5476,
            0xC3D2_E1F0,
        ];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64) * 8;
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([
                    chunk[4 * i],
                    chunk[4 * i + 1],
                    chunk[4 * i + 2],
                    chunk[4 * i + 3],
                ]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                    _ => (b ^ c ^ d, 0xCA62_C1D6),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut ws_key = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("sec-websocket-key")
            {
                ws_key = v.trim().to_string();
            }
        }
        let accept_src = format!("{ws_key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = base64::engine::general_purpose::STANDARD.encode(sha1(accept_src.as_bytes()));
        let handshake = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        reader.get_mut().write_all(handshake.as_bytes()).unwrap();

        // Read one masked client WebSocket frame and verify opcode == 0x2 (binary).
        let mut hdr = [0u8; 2];
        reader.read_exact(&mut hdr).unwrap();
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let len = (hdr[1] & 0x7f) as usize;
        assert!(masked, "client WS frames must be masked");
        let mut mask = [0u8; 4];
        reader.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        (opcode, payload)
    });

    let raw_bytes: &[u8] = &[0x00, 0xfe, 0xca, 0xff, 0x42];
    let nus = env!("CARGO_BIN_EXE_nus");
    let mut child = Command::new(nus)
        .env("NUSAGE_SUPERVISOR", "inprocess")
        .args(["ws", "send", "--url", &format!("ws://{addr}"), "--binary"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(raw_bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    let (opcode, payload) = server.join().unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(opcode, 0x2, "expected WebSocket binary frame opcode (0x2)");
    assert_eq!(payload, raw_bytes);
}
