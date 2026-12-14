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
