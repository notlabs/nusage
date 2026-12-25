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
    assert!(!module.contains("http post"));
    assert!(!module.contains("nus timeout"));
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
            resource_templates: intro.resource_templates.clone(),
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

#[cfg(unix)]
#[test]
fn protocol_wrappers_cover_graphql_opname_fields_rpc_position_either_events_mcp_templates_and_portable_grpc_descriptor()
 {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = std::env::temp_dir().join(format!("nusage-protocol-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schemas")).unwrap();
    std::fs::create_dir_all(dir.join("bin")).unwrap();

    // 1. GraphQL: `operation_name`, extra InputObject `json=#true`, and `--fields` schema bypass.
    std::fs::write(
        dir.join("schemas/item.schema.json"),
        serde_json::to_string(&serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "required": ["id", "title"],
            "properties": {
                "id": { "type": "string" },
                "title": { "type": "string" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let gql_spec = dir.join("gql.usage.kdl");
    let gql_map = dir.join("gql.graphql.kdl");
    std::fs::write(
        &gql_spec,
        r#"name "gql"
bin "gql"
cmd "item" {
    flag "--id <id>" required=#true
    flag "--filter <json>"
    flag "--fields <fields>"
    output "json" framing="json" default=#true {
        schema file="schemas/item.schema.json"
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &gql_map,
        r#"endpoint "http://127.0.0.1:1/graphql"
cmd "item" operation="query" field="item" operation_name="GetItem" {
    document "query GetItem($id: ID!, $filter: Filter) { item(id: $id, filter: $filter) { __SELECTION__ } }"
    default_selection "id title"
    fields_flag "fields"
    var "id" flag="id"
    var "filter" flag="filter" json=#true
}
"#,
    )
    .unwrap();
    let gql_mod = dir.join("gql.nu");
    let gql_code = nusage::generate_with(&gql_spec, Some(&gql_mod), &[], Some(&gql_map)).unwrap();
    std::fs::write(&gql_mod, &gql_code).unwrap();

    // 2. OpenRPC: `by-position` body `index=0`, `either`, and `event=#true`.
    let rpc_spec = dir.join("rpc.usage.kdl");
    let rpc_map = dir.join("rpc.rpc.kdl");
    std::fs::write(
        &rpc_spec,
        r#"name "rpc"
bin "rpc"
cmd "submit" {
    flag "--mode <mode>" required=#true
    output "json" framing="json" default=#true
}
cmd "flex" {
    flag "--a <a>" required=#true
    output "json" framing="json" default=#true
}
cmd "events" {
    cmd "updated" {
        flag (int)"--timeout-ms <ms>"
        flag (int)"--after <seq>"
        output "json" framing="json" default=#true
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &rpc_map,
        r#"transport "http"
endpoint "http://127.0.0.1:1/rpc"
cmd "submit" method="jobs/submit" param_structure="by-position" {
    body_param "payload" required=#true index=0
    param "mode" flag="mode"
}
cmd "flex" method="jobs/flex" param_structure="either" {
    param "a" flag="a"
}
cmd "events updated" method="Job.updated" event=#true {
    param "timeout_ms" flag="timeout-ms"
    param "after" flag="after"
}
"#,
    )
    .unwrap();
    let rpc_mod = dir.join("rpc.nu");
    let rpc_code = nusage::generate_with(&rpc_spec, Some(&rpc_mod), &[], Some(&rpc_map)).unwrap();
    assert!(rpc_code.contains("body_index: 0"), "{rpc_code}");
    assert!(rpc_code.contains("event: true"), "{rpc_code}");
    assert!(rpc_code.contains("nus rpc wait-event"), "{rpc_code}");
    std::fs::write(&rpc_mod, &rpc_code).unwrap();

    // 3. MCP: `webmcp`, `session_id`, and `resource_templates_list`.
    let mcp_spec = dir.join("wmcp.usage.kdl");
    let mcp_map = dir.join("wmcp.mcp.kdl");
    std::fs::write(
        &mcp_spec,
        r#"name "wmcp"
bin "wmcp"
cmd "resources" {
    cmd "templates" {
        output "json" framing="json" default=#true
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        &mcp_map,
        r#"transport "webmcp"
endpoint "ws://127.0.0.1:9222/devtools/browser"
session_id "cdp-sess-7"
cmd "resources templates" kind="resource_templates_list"
"#,
    )
    .unwrap();
    let mcp_mod = dir.join("wmcp.nu");
    let mcp_code = nusage::generate_with(&mcp_spec, Some(&mcp_mod), &[], Some(&mcp_map)).unwrap();
    assert!(mcp_code.contains("transport: webmcp"), "{mcp_code}");
    assert!(
        mcp_code.contains("session_id: \"cdp-sess-7\""),
        "{mcp_code}"
    );
    std::fs::write(&mcp_mod, &mcp_code).unwrap();

    // 4. gRPC: relative `descriptor` resolved via `path self` works from a different CWD.
    let grpc_spec = dir.join("gsvc.usage.kdl");
    let grpc_map = dir.join("gsvc.grpc.kdl");
    std::fs::write(dir.join("descriptors.binpb"), b"fake-pb").unwrap();
    std::fs::write(
        &grpc_spec,
        r#"name "gsvc"
bin "gsvc"
cmd "ping" {
    flag "--msg <msg>"
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    std::fs::write(
        &grpc_map,
        r#"endpoint "http://127.0.0.1:50051"
descriptor "descriptors.binpb"
cmd "ping" service="demo.Svc" method="Ping" request="demo.PingReq" response="demo.PingResp" streaming="unary" {
    field "msg" flag="msg"
}
"#,
    )
    .unwrap();
    let grpc_mod = dir.join("gsvc.nu");
    let grpc_code =
        nusage::generate_with(&grpc_spec, Some(&grpc_mod), &[], Some(&grpc_map)).unwrap();
    assert!(
        grpc_code.contains("path self | path dirname | path join"),
        "{grpc_code}"
    );
    std::fs::write(&grpc_mod, &grpc_code).unwrap();

    // Live HTTP server handling 4 requests: 2 GraphQL + 2 OpenRPC.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut bodies = Vec::new();
        for idx in 0..4 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let mut len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                let t = hdr.trim_end();
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).unwrap();
            let body_json: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            bodies.push(body_json);
            let reply = match idx {
                0 => r#"{"data":{"item":{"id":"1","title":"Hello"}}}"#,
                1 => r#"{"data":{"item":{"id":"1"}}}"#,
                2 => r#"{"jsonrpc":"2.0","id":1,"result":{"accepted":true}}"#,
                _ => r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).unwrap();
        }
        bodies
    });

    // Shim `nus` to verify `nus mcp resource-templates` + `nus grpc call --descriptor <abs-path>`
    // even when invoked from a different working directory!
    let real_nus = env!("CARGO_BIN_EXE_nus");
    let shim = dir.join("bin/nus");
    std::fs::write(
        &shim,
        format!(
            r#"#!/bin/sh
if [ "$1" = "mcp" ] && [ "$2" = "resource-templates" ]; then
    printf '%s\n' '[{{"uriTemplate":"file:///{{path}}","name":"ws"}}]'
    exit 0
fi
if [ "$1" = "grpc" ] && [ "$2" = "call" ]; then
    desc=""
    shift 2
    while [ $# -gt 0 ]; do
        if [ "$1" = "--descriptor" ]; then
            desc="$2"
            shift 2
            continue
        fi
        shift
    done
    printf '{{"descriptor":"%s"}}\n' "$desc"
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

    let path_env = std::env::join_paths(std::iter::once(dir.join("bin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let script = format!(
        r#"use {gql:?} *
use {rpc:?} *
use {mcp:?} *
use {grpc:?} *
let g1 = (gql item --id "1" --filter '{{"tag":"v"}}')
let g2 = (gql item --id "1" --fields "id")
let r1 = ({{a: 1}} | rpc submit --mode fast)
let r2 = (rpc flex --a hello)
let tmpls = (wmcp resources templates)
let grpc_out = (gsvc ping --msg hi)
{{
    g1: $g1,
    g2: $g2,
    r1: $r1,
    r2: $r2,
    tmpls: $tmpls,
    grpc_out: $grpc_out,
}} | to json -r
"#,
        gql = gql_mod.to_string_lossy(),
        rpc = rpc_mod.to_string_lossy(),
        mcp = mcp_mod.to_string_lossy(),
        grpc = grpc_mod.to_string_lossy(),
    );

    // Run from `/tmp` (a DIFFERENT CWD than `dir`) to prove portable descriptor path resolution!
    let other_cwd = std::env::temp_dir();
    let output = Command::new("nu")
        .current_dir(&other_cwd)
        .args(["-n", "-c", &script])
        .env("PATH", &path_env)
        .env("GQL_URL", &http_url)
        .env("RPC_URL", &http_url)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let seen_bodies = server.join().unwrap();

    // Verify GraphQL `operationName` + JSON-parsed extra InputObject variable.
    assert_eq!(
        seen_bodies[0]["operationName"],
        serde_json::json!("GetItem")
    );
    assert_eq!(
        seen_bodies[0]["variables"]["filter"],
        serde_json::json!({"tag": "v"})
    );
    // Verify GraphQL `--fields` selection override.
    assert!(
        seen_bodies[1]["query"].as_str().unwrap().contains("{ id }"),
        "{}",
        seen_bodies[1]
    );
    // Verify OpenRPC `by-position` placed body at true index 0 BEFORE `--mode fast`.
    assert_eq!(
        seen_bodies[2]["params"],
        serde_json::json!([{"a": 1}, "fast"])
    );
    // Verify OpenRPC `either` sent named object params cleanly.
    assert_eq!(seen_bodies[3]["params"], serde_json::json!({"a": "hello"}));

    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["g1"]["title"], serde_json::json!("Hello"));
    assert_eq!(parsed["g2"], serde_json::json!({"id": "1"}));
    assert_eq!(parsed["r1"]["accepted"], serde_json::json!(true));
    assert_eq!(parsed["r2"]["ok"], serde_json::json!(true));
    assert_eq!(
        parsed["tmpls"][0]["uriTemplate"],
        serde_json::json!("file:///{path}")
    );
    let expected_desc = dir.join("descriptors.binpb");
    let actual_desc = std::path::PathBuf::from(parsed["grpc_out"]["descriptor"].as_str().unwrap());
    assert_eq!(
        actual_desc.canonicalize().unwrap(),
        expected_desc.canonicalize().unwrap(),
        "relative gRPC descriptor path must resolve against module directory regardless of CWD"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn protocol_helpers_preserve_positional_and_explicit_nulls_and_grpc_streaming_lists() {
    use std::process::Command;

    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = temp_dir("nulls-and-grpc-list");
    let rpc_spec = dir.join("rpc.usage.kdl");
    let rpc_map = dir.join("rpc.rpc.kdl");
    std::fs::write(
        &rpc_spec,
        r#"name "rpc"
bin "rpc"
cmd "stream" {
    flag "--topic <topic>"
    output "json" framing="jsonl" default=#true
}
"#,
    )
    .unwrap();
    std::fs::write(
        &rpc_map,
        r#"transport "stdio"
command "fake-rpc"
cmd "stream" method="demo/stream" streaming=#true {
    param "topic" flag="topic"
}
"#,
    )
    .unwrap();
    let rpc_mod = dir.join("rpc.nu");
    let rpc_code = nusage::generate_with(&rpc_spec, Some(&rpc_mod), &[], Some(&rpc_map)).unwrap();
    assert!(rpc_code.contains("jsonl: true"), "{rpc_code}");
    assert!(rpc_code.contains("--jsonl --raw"), "{rpc_code}");
    std::fs::write(&rpc_mod, &rpc_code).unwrap();

    let grpc_spec = dir.join("gsvc.usage.kdl");
    let grpc_map = dir.join("gsvc.grpc.kdl");
    std::fs::write(
        &grpc_spec,
        r#"name "gsvc"
bin "gsvc"
cmd "upload" {
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    std::fs::write(
        &grpc_map,
        r#"endpoint "http://127.0.0.1:50051"
reflection #true
cmd "upload" service="demo.Svc" method="Upload" request="demo.Chunk" response="demo.Ack" streaming="client" {
    body required=#true
}
"#,
    )
    .unwrap();
    let grpc_mod = dir.join("gsvc.nu");
    let grpc_code =
        nusage::generate_with(&grpc_spec, Some(&grpc_mod), &[], Some(&grpc_map)).unwrap();
    std::fs::write(&grpc_mod, &grpc_code).unwrap();

    let script = format!(
        r#"source {rpc:?}
source {grpc:?}
let pos = (nus rpc-prepare {{
    service: "rpc"
    transport: "http"
    endpoint: "http://127.0.0.1:1/rpc"
    method: "pos/call"
    param_structure: "by-position"
    param_list: [null "tail"]
    body: {{a: null, b: [1 null 3]}}
    body_index: 1
}} | get params)
let pos_left_out = (nus rpc-prepare {{
    service: "rpc"
    transport: "http"
    endpoint: "http://127.0.0.1:1/rpc"
    method: "pos/call"
    param_structure: "by-position"
    param_list: [null "x" false null null]
}} | get params)
let named = (nus rpc-prepare {{
    service: "rpc"
    transport: "http"
    endpoint: "http://127.0.0.1:1/rpc"
    method: "named/call"
    param_structure: "by-name"
    params: {{omitted_flag: null, kept_flag: "ok", json_opt: ('{{"a":null,"b":[1,null,3]}}' | nus protocol-json-value)}}
    body: {{explicit_null: null, list_with_null: [null 2]}}
}} | get params)
let grpc_stream_table = (nus grpc-prepare {{
    service_name: "gsvc"
    endpoint: "http://127.0.0.1:50051"
    service: "demo.Svc"
    method: "Upload"
    streaming: "client"
    fields: {{}}
    body: [{{msg: "first"}} {{msg: null}}]
}} | get payload_json | from json)
let grpc_stream_list = (nus grpc-prepare {{
    service_name: "gsvc"
    endpoint: "http://127.0.0.1:50051"
    service: "demo.Svc"
    method: "Upload"
    streaming: "bidi"
    fields: {{}}
    body: [{{msg: "one"}} {{msg: "two", extra: null}}]
}} | get payload_json | from json)
{{
    pos: $pos
    pos_left_out: $pos_left_out
    named: $named
    grpc_stream_table: $grpc_stream_table
    grpc_stream_list: $grpc_stream_list
}} | to json -r
"#,
        rpc = rpc_mod.to_string_lossy(),
        grpc = grpc_mod.to_string_lossy(),
    );

    let output = Command::new("nu")
        .args(["-n", "-c", &script])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        parsed["pos"],
        serde_json::json!([null, { "a": null, "b": [1, null, 3] }, "tail"])
    );
    assert_eq!(
        parsed["pos_left_out"],
        serde_json::json!([null, "x", false])
    );
    assert_eq!(
        parsed["named"],
        serde_json::json!({
            "kept_flag": "ok",
            "json_opt": { "a": null, "b": [1, null, 3] },
            "explicit_null": null,
            "list_with_null": [null, 2]
        })
    );
    assert!(parsed["named"].get("omitted_flag").is_none());
    assert_eq!(
        parsed["grpc_stream_table"],
        serde_json::json!([{ "msg": "first" }, { "msg": null }])
    );
    assert_eq!(
        parsed["grpc_stream_list"],
        serde_json::json!([{ "msg": "one" }, { "msg": "two", "extra": null }])
    );
}

#[test]
fn proto_commands_round_trip_from_the_command_line() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use prost::Message;
    use prost_types::field_descriptor_proto::{Label, Type};
    use prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    };

    let dir = temp_dir("proto-cli");
    let descriptor = dir.join("hello.binpb");
    let set = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("hello.proto".into()),
            package: Some("demo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Hello".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("name".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    std::fs::write(&descriptor, set.encode_to_vec()).unwrap();
    let run = |command: &str, message: &str, input: &[u8]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["proto", command, "--message", message, "--descriptor"])
            .arg(&descriptor)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    };
    let json = br#"{"name":"nusage"}"#;
    let encoded = run("encode", "demo.Hello", json).stdout;
    assert_eq!(encoded, b"\x0a\x06nusage");
    let decoded = run("decode", "demo.Hello", &encoded).stdout;
    assert_eq!(decoded.trim_ascii_end(), json);
    let unknown = run("encode", "demo.Goodbye", json);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("demo.Goodbye"));
}
