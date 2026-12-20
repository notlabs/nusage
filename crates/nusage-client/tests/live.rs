//! Live end-to-end integration tests for `nusage-client`:
//!
//! - Stateful stdio JSON-RPC 2.0 session reuse (NDJSON)
//! - WebSocket send/recv + JSON-RPC 2.0 over WebSocket
//! - Dynamic Protobuf encode/decode + live `tonic` gRPC server (unary & server-streaming)

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, Stream, StreamExt};
use nusage_client::ClientPool;
use nusage_client::bridge::{
    BridgeConfig, bearer_headers, fetch_mcp_catalog, fetch_usage_kdl, start_mcp, start_rpc,
    start_webmcp, start_ws, ws_bridge_recv, ws_bridge_send_text,
};
use nusage_client::grpc::{DynamicCodec, GrpcOutput};
use nusage_client::jsonrpc::{Framing, Target as RpcTarget};
use nusage_client::mcp::McpTarget;
use nusage_client::ws::{WsFrame, WsKey};
use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, Value as ReflectValue};
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto,
    field_descriptor_proto::{Label, Type},
};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tonic::server::{Grpc as GrpcServer, ServerStreamingService, UnaryService};
use tonic::{Request, Response, Status};

#[test]
fn stateful_stdio_jsonrpc_reuses_persistent_process_across_calls() {
    let pool = ClientPool::new().unwrap();
    // Tiny pure-POSIX-shell/awk stateful JSON-RPC 2.0 NDJSON responder (no Python):
    // increments an in-memory counter on every call and emits an interleaved notification first.
    let script = r#"awk 'BEGIN { c = 0 } /"method"/ { c++; id = 0; if (match($0, /"id":[0-9]+/)) { s = substr($0, RSTART + 5, RLENGTH - 5); id = s + 0 } print "{\"jsonrpc\":\"2.0\",\"method\":\"progress\",\"params\":{\"step\":" c "}}"; print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"count\":" c "}}"; fflush() }'"#;
    let target = RpcTarget::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        framing: Framing::Ndjson,
    };

    let first = pool
        .block_on(pool.rpc.call(&target, "demo/ping", json!({})))
        .unwrap();
    let second = pool
        .block_on(pool.rpc.call(&target, "demo/ping", json!({})))
        .unwrap();
    assert_eq!(first, json!({ "count": 1 }));
    assert_eq!(second, json!({ "count": 2 }));

    let sessions = pool.block_on(pool.rpc.sessions());
    assert_eq!(sessions.len(), 1);
    let closed = pool.block_on(pool.rpc.close(None));
    assert_eq!(closed, 1);
    assert!(pool.block_on(pool.rpc.sessions()).is_empty());
}

#[test]
fn websocket_pool_and_jsonrpc_over_ws_work_live() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let mut calls = 0u64;
                    while let Some(Ok(msg)) = ws.next().await {
                        if let WsMessage::Text(txt) = msg {
                            if let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt)
                                && req.get("jsonrpc").and_then(|v| v.as_str()) == Some("2.0")
                            {
                                calls += 1;
                                let id = req.get("id").cloned().unwrap_or(json!(null));
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "calls": calls, "method": req.get("method") }
                                });
                                let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                            } else {
                                let _ =
                                    ws.send(WsMessage::Text(format!("echo:{txt}").into())).await;
                            }
                        }
                    }
                });
            }
        });
        addr
    });

    let url = format!("ws://{addr}");
    // Raw WS send + recv on pooled connection
    let key = WsKey {
        url: url.clone(),
        headers: BTreeMap::new(),
    };
    pool.block_on(pool.ws.send_text(&key, "hello".into()))
        .unwrap();
    let frames = pool.block_on(pool.ws.recv(&key, 1, Some(2000))).unwrap();
    assert!(matches!(&frames[..], [WsFrame::Text(t)] if t == "echo:hello"));
    assert_eq!(pool.block_on(pool.ws.close(None)), 1);

    // Persistent JSON-RPC 2.0 over WebSocket (counter proves same WS stayed open!)
    let rpc_target = RpcTarget::Ws {
        url,
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    let r1 = pool
        .block_on(pool.rpc.call(&rpc_target, "status", json!({})))
        .unwrap();
    let r2 = pool
        .block_on(pool.rpc.call(&rpc_target, "status", json!({})))
        .unwrap();
    assert_eq!(r1["calls"], json!(1));
    assert_eq!(r2["calls"], json!(2));
    assert_eq!(pool.block_on(pool.rpc.close(None)), 1);
}

fn echo_descriptor_bytes() -> Vec<u8> {
    let req = DescriptorProto {
        name: Some("EchoReq".into()),
        field: vec![FieldDescriptorProto {
            name: Some("msg".into()),
            number: Some(1),
            label: Some(Label::Optional as i32),
            r#type: Some(Type::String as i32),
            json_name: Some("msg".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let resp = DescriptorProto {
        name: Some("EchoResp".into()),
        field: vec![FieldDescriptorProto {
            name: Some("reply".into()),
            number: Some(1),
            label: Some(Label::Optional as i32),
            r#type: Some(Type::String as i32),
            json_name: Some("reply".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let svc = ServiceDescriptorProto {
        name: Some("EchoService".into()),
        method: vec![
            MethodDescriptorProto {
                name: Some("Unary".into()),
                input_type: Some(".demo.EchoReq".into()),
                output_type: Some(".demo.EchoResp".into()),
                ..Default::default()
            },
            MethodDescriptorProto {
                name: Some("Stream".into()),
                input_type: Some(".demo.EchoReq".into()),
                output_type: Some(".demo.EchoResp".into()),
                server_streaming: Some(true),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("echo.proto".into()),
            package: Some("demo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![req, resp],
            service: vec![svc],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

#[derive(Clone)]
struct EchoUnarySvc(prost_reflect::MessageDescriptor);

impl UnaryService<DynamicMessage> for EchoUnarySvc {
    type Response = DynamicMessage;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: Request<DynamicMessage>) -> Self::Future {
        let out_desc = self.0.clone();
        Box::pin(async move {
            let msg_text = request
                .into_inner()
                .get_field_by_name("msg")
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .unwrap_or_default();
            let mut reply = DynamicMessage::new(out_desc);
            reply.set_field_by_name("reply", ReflectValue::String(format!("hi:{msg_text}")));
            Ok(Response::new(reply))
        })
    }
}

#[derive(Clone)]
struct EchoStreamSvc(prost_reflect::MessageDescriptor);

impl ServerStreamingService<DynamicMessage> for EchoStreamSvc {
    type Response = DynamicMessage;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<DynamicMessage, Status>> + Send>>;
    type Future = Pin<
        Box<
            dyn std::future::Future<Output = Result<Response<Self::ResponseStream>, Status>> + Send,
        >,
    >;

    fn call(&mut self, request: Request<DynamicMessage>) -> Self::Future {
        let out_desc = self.0.clone();
        Box::pin(async move {
            let msg_text = request
                .into_inner()
                .get_field_by_name("msg")
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .unwrap_or_default();
            let items: Vec<Result<DynamicMessage, Status>> = (1..=3)
                .map(|i| {
                    let mut reply = DynamicMessage::new(out_desc.clone());
                    reply.set_field_by_name(
                        "reply",
                        ReflectValue::String(format!("{msg_text}#{i}")),
                    );
                    Ok(reply)
                })
                .collect();
            let stream: Self::ResponseStream = Box::pin(tokio_stream::iter(items));
            Ok(Response::new(stream))
        })
    }
}

#[derive(Clone)]
struct DynamicEchoTower {
    req_desc: prost_reflect::MessageDescriptor,
    resp_desc: prost_reflect::MessageDescriptor,
}

impl tonic::server::NamedService for DynamicEchoTower {
    const NAME: &'static str = "demo.EchoService";
}

impl tonic::codegen::Service<http::Request<tonic::body::Body>> for DynamicEchoTower {
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<tonic::body::Body>) -> Self::Future {
        let req_desc = self.req_desc.clone();
        let resp_desc = self.resp_desc.clone();
        Box::pin(async move {
            match req.uri().path() {
                "/demo.EchoService/Unary" => {
                    let mut grpc = GrpcServer::new(DynamicCodec::new(req_desc));
                    Ok(grpc.unary(EchoUnarySvc(resp_desc), req).await)
                }
                "/demo.EchoService/Stream" => {
                    let mut grpc = GrpcServer::new(DynamicCodec::new(req_desc));
                    Ok(grpc.server_streaming(EchoStreamSvc(resp_desc), req).await)
                }
                _ => Ok(Status::unimplemented("unknown method").into_http()),
            }
        })
    }
}

#[test]
fn dynamic_grpc_unary_and_server_streaming_work_live() {
    let bytes = echo_descriptor_bytes();
    let dir = std::env::temp_dir().join(format!("nusage-grpc-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let desc_path = dir.join("echo.binpb");
    std::fs::write(&desc_path, &bytes).unwrap();

    let desc_pool = DescriptorPool::decode(bytes.as_slice()).unwrap();
    let req_desc = desc_pool.get_message_by_name("demo.EchoReq").unwrap();
    let resp_desc = desc_pool.get_message_by_name("demo.EchoResp").unwrap();

    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(DynamicEchoTower {
                    req_desc,
                    resp_desc,
                })
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        addr
    });

    let endpoint = format!("http://{addr}");
    let headers = BTreeMap::new();

    // Unary dynamic RPC
    let unary = pool
        .block_on(pool.grpc.call(
            &endpoint,
            Some(&desc_path),
            "demo.EchoService",
            "Unary",
            json!({ "msg": "nusage" }),
            &headers,
        ))
        .unwrap();
    match unary {
        GrpcOutput::Unary(v) => assert_eq!(v, json!({ "reply": "hi:nusage" })),
        other => panic!("expected unary, got {other:?}"),
    }

    // Server-streaming dynamic RPC
    let stream = pool
        .block_on(pool.grpc.call(
            &endpoint,
            Some(&desc_path),
            "demo.EchoService",
            "Stream",
            json!({ "msg": "chunk" }),
            &headers,
        ))
        .unwrap();
    match stream {
        GrpcOutput::Stream(items) => assert_eq!(
            items,
            vec![
                json!({ "reply": "chunk#1" }),
                json!({ "reply": "chunk#2" }),
                json!({ "reply": "chunk#3" }),
            ]
        ),
        other => panic!("expected stream, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rpc_bridge_preserves_state_over_http_and_expires_on_idle() {
    let pool = ClientPool::new().unwrap();
    let dir = std::env::temp_dir().join(format!("nusage-rpc-bridge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ep_file = dir.join("ep.json");

    let awk_prog = r#"BEGIN { c = 0 } /"method"/ { c++; id = 0; if (match($0, /"id":[0-9]+/)) { s = substr($0, RSTART + 5, RLENGTH - 5); id = s + 0 } print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"count\":" c "}}"; fflush() }"#;
    let target = RpcTarget::Stdio {
        command: "awk".into(),
        args: vec![awk_prog.into()],
        framing: Framing::Ndjson,
    };

    let running = pool
        .block_on(start_rpc(
            target,
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_millis(350)),
                endpoint_file: Some(ep_file.clone()),
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    assert!(ep_file.is_file());
    assert!(running.endpoint.token.is_some());
    let rpc_http = RpcTarget::Http {
        url: format!("{}/rpc", running.endpoint.url),
        headers: bearer_headers(running.endpoint.token.as_deref()),
    };

    let r1 = pool
        .block_on(pool.rpc.call(&rpc_http, "demo/ping", json!({})))
        .unwrap();
    let r2 = pool
        .block_on(pool.rpc.call(&rpc_http, "demo/ping", json!({})))
        .unwrap();
    assert_eq!(r1, json!({ "count": 1 }));
    assert_eq!(r2, json!({ "count": 2 }));

    // Let idle watchdog expire the bridge gracefully and verify cleanup.
    pool.block_on(running.wait()).unwrap();
    assert!(!ep_file.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ws_bridge_proxies_text_frames_and_shuts_down_cleanly() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                        let _ = ws
                            .send(WsMessage::Text(format!("bridged:{txt}").into()))
                            .await;
                    }
                });
            }
        });
        addr
    });

    let running = pool
        .block_on(start_ws(
            WsKey {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let base = running.endpoint.url.clone();
    let token = running.endpoint.token.clone();
    pool.block_on(ws_bridge_send_text(&base, token.as_deref(), "ping".into()))
        .unwrap();
    let frames = pool
        .block_on(ws_bridge_recv(&base, token.as_deref(), 1, Some(2000)))
        .unwrap();
    assert!(matches!(&frames[..], [WsFrame::Text(t)] if t == "bridged:ping"));
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn mcp_bridge_serves_streamable_http_and_cached_usage_kdl() {
    // Self-contained rmcp MCP server (works in any environment without external tools)
    // plus stdio `fnox --config <tmp>/fnox.toml mcp` check when `fnox` is installed.
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct DemoMcpServer;

    impl ServerHandler for DemoMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("demo-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let schema = serde_json::from_value(json!({
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } }
            }))
            .unwrap();
            let tool = Tool::new("greet_user", "Greet someone", Arc::new(schema));
            Ok(ListToolsResult::with_all_items(vec![tool]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let text = request
                .arguments
                .as_ref()
                .and_then(|m| m.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("world");
            Ok(CallToolResponse::from(CallToolResult::success(vec![
                ContentBlock::text(json!({ "greeting": format!("hello {text}") }).to_string()),
            ])))
        }
    }

    let pool = ClientPool::new().unwrap();
    let upstream_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(DemoMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let renders = Arc::new(AtomicUsize::new(0));
    let renders_clone = renders.clone();
    let renderer = Arc::new(move |intro: &nusage_client::mcp::Introspected| {
        renders_clone.fetch_add(1, Ordering::SeqCst);
        let mut out = String::new();
        for tool in &intro.tools {
            out.push_str(&format!("cmd \"{}\"\n", tool.name));
        }
        out
    });

    let running = pool
        .block_on(start_mcp(
            McpTarget::Http {
                url: format!("http://{upstream_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer,
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let base = running.endpoint.url.clone();
    let token = running.endpoint.token.clone();
    let bridged_target = McpTarget::Http {
        url: format!("{base}/mcp"),
        headers: bearer_headers(token.as_deref()),
    };

    // 1. Standard Streamable HTTP MCP client lists tools and invokes `greet_user` via bridge.
    let intro = pool.block_on(pool.mcp.introspect(&bridged_target)).unwrap();
    assert!(intro.tools.iter().any(|t| t.name.as_ref() == "greet_user"));
    let called = pool
        .block_on(pool.mcp.call_tool(
            &bridged_target,
            "greet_user",
            json!({ "text": "pitchfork" }),
        ))
        .unwrap();
    assert_eq!(called, json!({ "greeting": "hello pitchfork" }));

    // 2. `/usage.kdl` renders once and serves subsequent hits from cache.
    let kdl1 = pool
        .block_on(fetch_usage_kdl(&base, token.as_deref()))
        .unwrap();
    let kdl2 = pool
        .block_on(fetch_usage_kdl(&base, token.as_deref()))
        .unwrap();
    assert_eq!(kdl1, kdl2);
    assert!(kdl1.contains("cmd \"greet_user\""));
    assert_eq!(renders.load(Ordering::SeqCst), 1);

    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn bridge_enforces_bearer_auth_loopback_host_and_0600_endpoint_file() {
    let pool = ClientPool::new().unwrap();
    let dir = std::env::temp_dir().join(format!("nusage-auth-bridge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ep_file = dir.join("ep.json");

    let awk_prog =
        r#"/"method"/ { print "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":true}"; fflush() }"#;
    let running = pool
        .block_on(start_rpc(
            RpcTarget::Stdio {
                command: "awk".into(),
                args: vec![awk_prog.into()],
                framing: Framing::Ndjson,
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: Some(ep_file.clone()),
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&ep_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "endpoint file must be owner-only 0600");
    }

    let health_url = format!("{}/health", running.endpoint.url);
    let token = running.endpoint.token.clone().expect("random bearer token");
    let client = reqwest::Client::new();

    // Missing token -> 401
    let no_auth = pool.block_on(client.get(&health_url).send()).unwrap();
    assert_eq!(no_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Wrong token -> 401
    let bad_auth = pool
        .block_on(client.get(&health_url).bearer_auth("wrong-token").send())
        .unwrap();
    assert_eq!(bad_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Non-loopback Host header -> 403 Forbidden (DNS rebinding guard)
    let bad_host = pool
        .block_on(
            client
                .get(&health_url)
                .header("Host", "evil.example.com")
                .bearer_auth(&token)
                .send(),
        )
        .unwrap();
    assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN);

    // Valid loopback Host + Bearer token -> 200 OK
    let ok = pool
        .block_on(client.get(&health_url).bearer_auth(&token).send())
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    pool.block_on(running.shutdown()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rpc_bridge_supports_session_id_events_wait_event_and_streaming() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                        let id = req.get("id").cloned().unwrap_or(json!(null));
                        let method = req
                            .get("method")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let sid = req.get("sessionId").and_then(|v| v.as_str());

                        match method {
                            "session/prompt" => {
                                // Emit two ACP-style streaming notifications before final result.
                                for chunk in ["hello", " world"] {
                                    let notif = json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": { "delta": chunk }
                                    });
                                    let _ =
                                        ws.send(WsMessage::Text(notif.to_string().into())).await;
                                }
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                });
                                let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                            }
                            "Page.navigate" => {
                                // Echo top-level sessionId and push a scoped CDP event.
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "sessionId": sid,
                                    "result": {
                                        "frameId": "F1",
                                        "echoSessionId": sid
                                    }
                                });
                                let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                                let ev = json!({
                                    "jsonrpc": "2.0",
                                    "method": "Page.loadEventFired",
                                    "sessionId": sid,
                                    "params": { "timestamp": 123.45 }
                                });
                                let _ = ws.send(WsMessage::Text(ev.to_string().into())).await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        addr
    });

    let running = pool
        .block_on(start_rpc(
            RpcTarget::Ws {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
                omit_jsonrpc: false,
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let bridged = RpcTarget::Http {
        url: format!("{}/rpc", running.endpoint.url),
        headers: bearer_headers(running.endpoint.token.as_deref()),
    };

    // 1. ACP-style streaming call collects interleaved notifications + final result.
    let streamed = pool
        .block_on(pool.rpc.call_streaming(
            &bridged,
            "session/prompt",
            json!({ "text": "greet" }),
            None,
        ))
        .unwrap();
    assert_eq!(streamed.result, json!({ "stopReason": "end_turn" }));
    let deltas: Vec<&str> = streamed
        .events
        .iter()
        .filter(|e| e.method == "session/update")
        .filter_map(|e| e.params.get("delta").and_then(|v| v.as_str()))
        .collect();
    assert_eq!(deltas, vec!["hello", " world"]);

    // 2. Flat-session CDP call forwards top-level `sessionId` and receives scoped event.
    let nav = pool
        .block_on(pool.rpc.call_with_session(
            &bridged,
            "Page.navigate",
            json!({ "url": "https://example.com" }),
            Some("tab-42"),
        ))
        .unwrap();
    assert_eq!(nav["echoSessionId"], json!("tab-42"));

    // 3. `wait_event` matches the scoped `Page.loadEventFired` event.
    let loaded = pool
        .block_on(pool.rpc.wait_event(
            &bridged,
            "Page.loadEventFired",
            Some(0),
            Some("tab-42"),
            Duration::from_secs(2),
        ))
        .unwrap();
    assert_eq!(loaded.method, "Page.loadEventFired");
    assert_eq!(loaded.session_id.as_deref(), Some("tab-42"));
    assert_eq!(loaded.params["timestamp"], json!(123.45));

    // 4. `events_since` filters buffered events by method prefix + sessionId.
    let page_events = pool
        .block_on(
            pool.rpc
                .events_since(&bridged, 0, Some("Page."), Some("tab-42"), 50),
        )
        .unwrap();
    assert_eq!(page_events.len(), 1);
    assert_eq!(page_events[0].method, "Page.loadEventFired");

    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn webmcp_bridge_projects_cdp_tools_to_mcp_and_invalidates_usage_kdl() {
    let pool = ClientPool::new().unwrap();
    let (rereg_tx, mut rereg_rx) = tokio::sync::oneshot::channel::<()>();
    let (swap_tx, mut swap_rx) = tokio::sync::oneshot::channel::<()>();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut inv_counter = 0u64;
            let mut rereg_done = false;
            let mut swap_done = false;
            loop {
                tokio::select! {
                    msg = ws.next() => {
                        let Some(Ok(WsMessage::Text(txt))) = msg else { break; };
                        let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                        // Enforce Chrome 159 CDP wire constraint: `"jsonrpc"` property is strictly
                        // rejected with an id-less -32600 error!
                        if req.get("jsonrpc").is_some() {
                            let err = json!({
                                "error": {
                                    "code": -32600,
                                    "message": "Message has property other than 'id', 'method', 'sessionId', 'params'"
                                }
                            });
                            let _ = ws.send(WsMessage::Text(err.to_string().into())).await;
                            continue;
                        }
                        let id = req.get("id").cloned().unwrap_or(json!(null));
                        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or_default();
                        let sid = req.get("sessionId").cloned();
                        match method {
                            "WebMCP.enable" => {
                                let resp = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                                let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                                // Upstream `WebMCP.Tool` schema from browser_protocol.json
                                let added = json!({
                                    "jsonrpc": "2.0",
                                    "method": "WebMCP.toolsAdded",
                                    "sessionId": sid,
                                    "params": {
                                        "tools": [{
                                            "toolId": "tool-1",
                                            "name": "search_catalog",
                                            "description": "Search store catalog",
                                            "frameId": "frame-main",
                                            "inputSchema": {
                                                "type": "object",
                                                "required": ["query"],
                                                "properties": {
                                                    "query": { "type": "string" }
                                                }
                                            },
                                            "outputSchema": {
                                                "type": "object",
                                                "properties": {
                                                    "hits": { "type": "integer" }
                                                }
                                            },
                                            "annotations": {
                                                "readOnly": true
                                            }
                                        }]
                                    }
                                });
                                let _ = ws.send(WsMessage::Text(added.to_string().into())).await;
                            }
                            "WebMCP.invokeTool" => {
                                let params = &req["params"];
                                // Enforce exact upstream parameter contract:
                                // `{ frameId, toolId, input }` (no `name`, no `callId`, no `toolName`).
                                assert!(params.get("name").is_none(), "must not send `name`");
                                assert!(params.get("callId").is_none(), "must not send `callId`");
                                assert!(params.get("toolName").is_none(), "must send `toolId` alone");
                                let frame_id = params["frameId"].as_str().expect("frameId");
                                let tool_id = params["toolId"].as_str().expect("toolId");
                                let query = params["input"]["query"].as_str().unwrap_or("");
                                assert_eq!(frame_id, "frame-main");

                                inv_counter += 1;
                                let inv_id = format!("inv-{inv_counter}");
                                let ack = json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "invocationId": inv_id }
                                });
                                let _ = ws.send(WsMessage::Text(ack.to_string().into())).await;

                                let responded = match query {
                                    "trigger-error" => json!({
                                        "jsonrpc": "2.0",
                                        "method": "WebMCP.toolResponded",
                                        "sessionId": sid,
                                        "params": {
                                            "invocationId": inv_id,
                                            "status": "Error",
                                            "errorText": "out of stock"
                                        }
                                    }),
                                    "trigger-cancel" => json!({
                                        "jsonrpc": "2.0",
                                        "method": "WebMCP.toolResponded",
                                        "sessionId": sid,
                                        "params": {
                                            "invocationId": inv_id,
                                            "status": "Canceled"
                                        }
                                    }),
                                    _ => json!({
                                        "jsonrpc": "2.0",
                                        "method": "WebMCP.toolResponded",
                                        "sessionId": sid,
                                        "params": {
                                            "invocationId": inv_id,
                                            "status": "Completed",
                                            "output": {
                                                "hits": 3,
                                                "query": query,
                                                "toolId": tool_id
                                            }
                                        }
                                    }),
                                };
                                let _ = ws.send(WsMessage::Text(responded.to_string().into())).await;
                            }
                            _ => {}
                        }
                    }
                    Ok(()) = &mut rereg_rx, if !rereg_done => {
                        rereg_done = true;
                        // Re-register `search_catalog` with a new `toolId`, then remove old `tool-1`.
                        let added = json!({
                            "jsonrpc": "2.0",
                            "method": "WebMCP.toolsAdded",
                            "sessionId": "tab-1",
                            "params": {
                                "tools": [{
                                    "toolId": "tool-2",
                                    "name": "search_catalog",
                                    "description": "Search store catalog v2",
                                    "frameId": "frame-main",
                                    "inputSchema": {
                                        "type": "object",
                                        "required": ["query"],
                                        "properties": { "query": { "type": "string" } }
                                    }
                                }]
                            }
                        });
                        let _ = ws.send(WsMessage::Text(added.to_string().into())).await;
                        let removed = json!({
                            "jsonrpc": "2.0",
                            "method": "WebMCP.toolsRemoved",
                            "sessionId": "tab-1",
                            "params": {
                                "tools": [{
                                    "toolId": "tool-1",
                                    "name": "search_catalog",
                                    "frameId": "frame-main"
                                }]
                            }
                        });
                        let _ = ws.send(WsMessage::Text(removed.to_string().into())).await;
                    }
                    Ok(()) = &mut swap_rx, if !swap_done => {
                        swap_done = true;
                        // Simulate SPA navigation replacing WebMCP tools dynamically.
                        let removed = json!({
                            "jsonrpc": "2.0",
                            "method": "WebMCP.toolsRemoved",
                            "sessionId": "tab-1",
                            "params": {
                                "tools": [{
                                    "toolId": "tool-2",
                                    "name": "search_catalog",
                                    "frameId": "frame-main"
                                }]
                            }
                        });
                        let _ = ws.send(WsMessage::Text(removed.to_string().into())).await;
                        let added = json!({
                            "jsonrpc": "2.0",
                            "method": "WebMCP.toolsAdded",
                            "sessionId": "tab-1",
                            "params": {
                                "tools": [{
                                    "toolId": "tool-3",
                                    "name": "checkout_cart",
                                    "description": "Complete checkout",
                                    "frameId": "frame-main",
                                    "inputSchema": { "type": "object", "properties": {} },
                                    "annotations": { "consequential": true }
                                }]
                            }
                        });
                        let _ = ws.send(WsMessage::Text(added.to_string().into())).await;
                    }
                }
            }
        });
        addr
    });

    let renders = Arc::new(AtomicUsize::new(0));
    let renders_clone = renders.clone();
    let renderer = Arc::new(move |intro: &nusage_client::mcp::Introspected| {
        renders_clone.fetch_add(1, Ordering::SeqCst);
        let mut out = String::new();
        for tool in &intro.tools {
            out.push_str(&format!("cmd \"{}\"\n", tool.name));
        }
        out
    });

    let running = pool
        .block_on(start_webmcp(
            format!("ws://{addr}"),
            BTreeMap::new(),
            Some("tab-1".into()),
            renderer,
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(30)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let base = running.endpoint.url.clone();
    let token = running.endpoint.token.clone();
    let bridged = McpTarget::Http {
        url: format!("{base}/mcp"),
        headers: bearer_headers(token.as_deref()),
    };

    // Wait briefly for initial `WebMCP.toolsAdded` event to populate the registry.
    let mut initial_kdl = String::new();
    for _ in 0..40 {
        let kdl = pool
            .block_on(fetch_usage_kdl(&base, token.as_deref()))
            .unwrap();
        if kdl.contains("search_catalog") {
            initial_kdl = kdl;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        initial_kdl.contains("cmd \"search_catalog\""),
        "expected search_catalog in initial /usage.kdl, got: {initial_kdl}"
    );
    let renders_after_init = renders.load(Ordering::SeqCst);
    // Second fetch hits cache (no re-render).
    let cached = pool
        .block_on(fetch_usage_kdl(&base, token.as_deref()))
        .unwrap();
    assert_eq!(cached, initial_kdl);
    assert_eq!(renders.load(Ordering::SeqCst), renders_after_init);

    // 1. Standard MCP client lists tool with propagated outputSchema & readOnly annotation.
    let intro = pool.block_on(pool.mcp.introspect(&bridged)).unwrap();
    let search_tool = intro
        .tools
        .iter()
        .find(|t| t.name.as_ref() == "search_catalog")
        .expect("search_catalog tool");
    assert!(search_tool.output_schema.is_some());
    assert_eq!(
        search_tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint),
        Some(true)
    );

    // 2. Normal invocation correlates on Chrome-returned `invocationId` and returns `output`.
    let res = pool
        .block_on(pool.mcp.call_tool(
            &bridged,
            "search_catalog",
            json!({ "query": "trail boots" }),
        ))
        .unwrap();
    assert_eq!(
        res,
        json!({ "hits": 3, "query": "trail boots", "toolId": "tool-1" })
    );

    // 3. `status: "Error"` and `status: "Canceled"` map to MCP errors (not raw JSON success).
    let err = pool
        .block_on(pool.mcp.call_tool(
            &bridged,
            "search_catalog",
            json!({ "query": "trigger-error" }),
        ))
        .unwrap_err();
    assert!(
        err.to_string().contains("out of stock"),
        "expected errorText in MCP error, got: {err}"
    );
    let canceled = pool
        .block_on(pool.mcp.call_tool(
            &bridged,
            "search_catalog",
            json!({ "query": "trigger-cancel" }),
        ))
        .unwrap_err();
    assert!(
        canceled.to_string().contains("Canceled"),
        "expected Canceled in MCP error, got: {canceled}"
    );

    // 4. Re-registering same name with new `toolId` before removing old `toolId` does NOT clobber.
    rereg_tx.send(()).unwrap();
    let mut saw_v2 = false;
    for _ in 0..40 {
        if let Ok(v) = pool.block_on(pool.mcp.call_tool(
            &bridged,
            "search_catalog",
            json!({ "query": "v2" }),
        )) && v.get("toolId") == Some(&json!("tool-2"))
        {
            saw_v2 = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_v2, "removing old tool-1 must not clobber new tool-2");

    // 5. Trigger dynamic tool replacement and verify `/usage.kdl` auto-invalidates.
    swap_tx.send(()).unwrap();
    let mut updated_kdl = String::new();
    for _ in 0..40 {
        let kdl = pool
            .block_on(fetch_usage_kdl(&base, token.as_deref()))
            .unwrap();
        if kdl.contains("checkout_cart") {
            updated_kdl = kdl;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(updated_kdl.contains("cmd \"checkout_cart\""));
    assert!(!updated_kdl.contains("search_catalog"));
    assert!(renders.load(Ordering::SeqCst) > renders_after_init);

    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn bridge_detects_upstream_disconnect_and_exits_cleanly() {
    let pool = ClientPool::new().unwrap();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = drop_rx.await;
            let _ = ws.close(None).await;
        });
        addr
    });

    let running = pool
        .block_on(start_rpc(
            RpcTarget::Ws {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
                omit_jsonrpc: false,
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(60)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    // Kill the upstream WebSocket; bridge watchdog must exit promptly (well before 60s idle).
    drop_tx.send(()).unwrap();
    let exited =
        pool.block_on(async { tokio::time::timeout(Duration::from_secs(5), running.wait()).await });
    assert!(
        exited.is_ok(),
        "bridge did not exit after upstream WS closed"
    );
    exited.unwrap().unwrap();
}

#[test]
fn rpc_cdp_omits_jsonrpc_and_idless_error_does_not_hang() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                        if req.get("jsonrpc").is_some() {
                            // Exact Chrome 159 id-less -32600 rejection frame
                            let err = json!({
                                "error": {
                                    "code": -32600,
                                    "message": "Message has property other than 'id', 'method', 'sessionId', 'params'"
                                }
                            });
                            let _ = ws.send(WsMessage::Text(err.to_string().into())).await;
                            continue;
                        }
                        let id = req.get("id").cloned().unwrap_or(json!(null));
                        let resp = json!({
                            "id": id,
                            "result": { "product": "Chrome/159.0.8154.59" }
                        });
                        let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                    }
                });
            }
        });
        addr
    });

    // 1. Standard JSON-RPC 2.0 frame triggers Chrome's id-less -32600 -> must fail fast with
    //    `Error::Rpc { code: -32600, .. }` instead of hanging!
    let jsonrpc_target = RpcTarget::Ws {
        url: format!("ws://{addr}/strict"),
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    let err_res = pool.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(2),
            pool.rpc
                .call(&jsonrpc_target, "Browser.getVersion", json!({})),
        )
        .await
    });
    let rpc_err = err_res
        .expect("id-less error must not hang request")
        .unwrap_err();
    assert!(
        matches!(rpc_err, nusage_client::Error::Rpc { code: -32600, .. }),
        "expected Error::Rpc(-32600), got: {rpc_err:?}"
    );

    // 2. Auto-detected `/devtools/...` URL omits `"jsonrpc"` and succeeds immediately.
    let cdp_auto = RpcTarget::ws(
        format!("ws://{addr}/devtools/browser/demo"),
        BTreeMap::new(),
    );
    let ver = pool
        .block_on(pool.rpc.call(&cdp_auto, "Browser.getVersion", json!({})))
        .unwrap();
    assert_eq!(ver["product"], json!("Chrome/159.0.8154.59"));

    // 3. Explicit `omit_jsonrpc: true` succeeds even on a non-`/devtools/` path.
    let cdp_explicit = RpcTarget::Ws {
        url: format!("ws://{addr}/custom-proxy"),
        headers: BTreeMap::new(),
        omit_jsonrpc: true,
    };
    let ver2 = pool
        .block_on(
            pool.rpc
                .call(&cdp_explicit, "Browser.getVersion", json!({})),
        )
        .unwrap();
    assert_eq!(ver2["product"], json!("Chrome/159.0.8154.59"));

    let _ = pool.block_on(pool.rpc.close(None));
}

#[test]
fn mcp_call_tool_does_not_retry_protocol_tool_or_auth_errors() {
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct CountingMcpServer {
        calls: Arc<AtomicUsize>,
    }

    impl ServerHandler for CountingMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("counting-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let schema = serde_json::from_value(json!({
                "type": "object",
                "properties": { "mode": { "type": "string" } }
            }))
            .unwrap();
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                "mutate",
                "Non-idempotent mutation",
                Arc::new(schema),
            )]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let mode = request
                .arguments
                .as_ref()
                .and_then(|m| m.get("mode"))
                .and_then(|v| v.as_str())
                .unwrap_or("ok");
            match mode {
                "invalid_params" => Err(ErrorData::invalid_params("bad param", None)),
                "tool_error" => Ok(CallToolResponse::from(CallToolResult::error(vec![
                    ContentBlock::text("domain error"),
                ]))),
                _ => Ok(CallToolResponse::from(CallToolResult::success(vec![
                    ContentBlock::text(json!({ "count": count }).to_string()),
                ]))),
            }
        }
    }

    let pool = ClientPool::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_srv = calls.clone();
    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || {
                Ok(CountingMcpServer {
                    calls: calls_srv.clone(),
                })
            },
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let target = McpTarget::Http {
        url: format!("http://{addr}/mcp"),
        headers: BTreeMap::new(),
    };

    // 1. MCP protocol error (-32602 InvalidParams) MUST NOT retry.
    let err = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "mutate", json!({ "mode": "invalid_params" })),
        )
        .unwrap_err();
    assert!(err.to_string().contains("bad param"), "{err}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "MCP protocol error must never double-execute tool"
    );

    // 2. Application-level tool error (`is_error: true`) MUST NOT retry.
    let err = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "mutate", json!({ "mode": "tool_error" })),
        )
        .unwrap_err();
    assert!(err.to_string().contains("domain error"), "{err}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "tool is_error must never double-execute tool"
    );

    // 3. Subsequent normal call still reuses the healthy session cleanly.
    let ok = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "mutate", json!({ "mode": "ok" })),
        )
        .unwrap();
    assert_eq!(ok, json!({ "count": 3 }));

    // 4. HTTP 401 auth error on `tools/call` after session init MUST NOT retry.
    let auth_tool_calls = Arc::new(AtomicUsize::new(0));
    let auth_tool_calls_mw = auth_tool_calls.clone();
    let calls_auth = Arc::new(AtomicUsize::new(0));
    let calls_auth_srv = calls_auth.clone();
    let auth_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || {
                Ok(CountingMcpServer {
                    calls: calls_auth_srv.clone(),
                })
            },
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let reject_tool_calls = move |req: axum::extract::Request, next: axum::middleware::Next| {
            let counter = auth_tool_calls_mw.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1024 * 1024)
                    .await
                    .unwrap_or_default();
                if bytes
                    .windows(b"tools/call".len())
                    .any(|w| w == b"tools/call")
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                    return axum::response::IntoResponse::into_response((
                        axum::http::StatusCode::UNAUTHORIZED,
                        [(
                            axum::http::header::WWW_AUTHENTICATE,
                            "Bearer error=\"invalid_token\"",
                        )],
                        "unauthorized",
                    ));
                }
                let rebuilt =
                    axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                next.run(rebuilt).await
            }
        };
        let app = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(reject_tool_calls));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let auth_target = McpTarget::Http {
        url: format!("http://{auth_addr}/mcp"),
        headers: BTreeMap::new(),
    };
    let auth_err = pool
        .block_on(
            pool.mcp
                .call_tool(&auth_target, "mutate", json!({ "mode": "ok" })),
        )
        .unwrap_err();
    assert!(
        auth_err.to_string().to_ascii_lowercase().contains("auth")
            || auth_err.to_string().contains("401"),
        "expected auth error, got: {auth_err}"
    );
    assert_eq!(
        auth_tool_calls.load(Ordering::SeqCst),
        1,
        "401 auth error must never retry tools/call"
    );

    let _ = pool.block_on(pool.mcp.close(None));
}

#[test]
fn ws_pool_is_full_duplex_answers_background_pings_and_evicts_closed_sockets() {
    let pool = ClientPool::new().unwrap();
    let (pong_tx, pong_rx) = tokio::sync::oneshot::channel::<Vec<u8>>();
    let pong_tx = Arc::new(tokio::sync::Mutex::new(Some(pong_tx)));
    let connections = Arc::new(AtomicUsize::new(0));
    let connections_srv = connections.clone();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_idx = connections_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let pong_tx = pong_tx.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    if conn_idx == 1 {
                        // Send a server Ping while client is NOT calling recv().
                        let _ = ws.send(WsMessage::Ping(b"hb".to_vec().into())).await;
                    }
                    while let Some(Ok(msg)) = ws.next().await {
                        match msg {
                            WsMessage::Pong(p) => {
                                if let Some(tx) = pong_tx.lock().await.take() {
                                    let _ = tx.send(p.to_vec());
                                }
                            }
                            WsMessage::Text(txt) => {
                                if txt == "close-me" {
                                    let _ = ws.close(None).await;
                                    break;
                                }
                                let _ = ws
                                    .send(WsMessage::Text(format!("c{conn_idx}:{txt}").into()))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        addr
    });

    let key = WsKey {
        url: format!("ws://{addr}"),
        headers: BTreeMap::new(),
    };

    // 1. Connect and verify server Ping is answered in the background even without calling recv().
    pool.block_on(pool.ws.connect(&key)).unwrap();
    let pong = pool
        .block_on(async { tokio::time::timeout(Duration::from_secs(2), pong_rx).await })
        .expect("background reader must reply to server Ping")
        .unwrap();
    assert_eq!(pong, b"hb");

    // 2. Concurrent recv + send_text must NOT deadlock (full-duplex split sink/source).
    let (recv_res, send_res) = pool.block_on(async {
        let ws_r = pool.ws.clone();
        let key_r = key.clone();
        let recv_task = tokio::spawn(async move { ws_r.recv(&key_r, 1, Some(3000)).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let send_res = pool.ws.send_text(&key, "duplex".into()).await;
        let recv_res = recv_task.await.unwrap();
        (recv_res, send_res)
    });
    send_res.unwrap();
    let frames = recv_res.unwrap();
    assert!(matches!(&frames[..], [WsFrame::Text(t)] if t == "c1:duplex"));

    // 3. Server closes socket -> recv observes Closed and evicts dead entry from WsPool::conns.
    pool.block_on(pool.ws.send_text(&key, "close-me".into()))
        .unwrap();
    let closed_frames = pool.block_on(pool.ws.recv(&key, 1, Some(2000))).unwrap();
    assert!(matches!(&closed_frames[..], [WsFrame::Closed]));
    assert!(
        pool.block_on(pool.ws.sessions()).is_empty(),
        "closed WebSocket must be evicted from pool"
    );

    // 4. Subsequent send transparently reconnects on a fresh connection (conn_idx == 2).
    pool.block_on(pool.ws.send_text(&key, "after-evict".into()))
        .unwrap();
    let frames2 = pool.block_on(pool.ws.recv(&key, 1, Some(2000))).unwrap();
    assert!(matches!(&frames2[..], [WsFrame::Text(t)] if t == "c2:after-evict"));

    let _ = pool.block_on(pool.ws.close(None));
}

#[test]
fn ws_bridge_detects_upstream_disconnect_and_exits_cleanly() {
    let pool = ClientPool::new().unwrap();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = drop_rx.await;
            let _ = ws.close(None).await;
        });
        addr
    });

    let running = pool
        .block_on(start_ws(
            WsKey {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(60)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    drop_tx.send(()).unwrap();
    let exited =
        pool.block_on(async { tokio::time::timeout(Duration::from_secs(5), running.wait()).await });
    assert!(
        exited.is_ok(),
        "WS bridge did not exit promptly after upstream WS closed"
    );
    exited.unwrap().unwrap();
}

#[test]
fn in_process_stdio_rpc_respects_with_cwd_and_scopes_sessions_by_dir() {
    use nusage_client::pitchfork::{PitchforkSupervisor, SupervisorMode};

    let base = std::env::temp_dir().join(format!("nusage-cwd-rpc-{}", std::process::id()));
    let dir_a = base.join("a");
    let dir_b = base.join("b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_a.join("marker.txt"), "alpha").unwrap();
    std::fs::write(dir_b.join("marker.txt"), "beta").unwrap();

    let pool =
        ClientPool::with_supervisor(PitchforkSupervisor::from_env(), SupervisorMode::InProcess)
            .unwrap();
    let script = r#"marker=$(cat marker.txt); awk -v m="$marker" '/"method"/ { id = 0; if (match($0, /"id":[0-9]+/)) { id = substr($0, RSTART + 5, RLENGTH - 5) + 0 } print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"marker\":\"" m "\"}}"; fflush() }'"#;
    let target = RpcTarget::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        framing: Framing::Ndjson,
    };

    let pool_a = pool.with_cwd(dir_a);
    let pool_b = pool.with_cwd(dir_b);

    let res_a = pool_a
        .block_on(pool_a.rpc_call(&target, "demo/where", json!({})))
        .unwrap();
    let res_b = pool_b
        .block_on(pool_b.rpc_call(&target, "demo/where", json!({})))
        .unwrap();
    assert_eq!(res_a, json!({ "marker": "alpha" }));
    assert_eq!(res_b, json!({ "marker": "beta" }));

    assert_eq!(pool.block_on(pool.rpc_close(None)).unwrap(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn rpc_request_timeout_fails_promptly_without_hanging() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                        if req.get("method").and_then(|v| v.as_str()) == Some("hang") {
                            // Intentionally never reply.
                            continue;
                        }
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": req.get("id"),
                            "result": { "ok": true }
                        });
                        let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                    }
                });
            }
        });
        addr
    });

    let target = RpcTarget::Ws {
        url: format!("ws://{addr}"),
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    let fast_rpc = pool
        .rpc
        .with_request_timeout(Some(Duration::from_millis(150)));
    let err = pool
        .block_on(fast_rpc.call(&target, "hang", json!({})))
        .unwrap_err();
    assert!(
        matches!(err, nusage_client::Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
        "expected TimedOut, got: {err:?}"
    );
    // Connection stays healthy and answers a normal call after the timeout.
    let ok = pool
        .block_on(fast_rpc.call(&target, "ping", json!({})))
        .unwrap();
    assert_eq!(ok, json!({ "ok": true }));
    let _ = pool.block_on(pool.rpc.close(None));
}

#[test]
fn grpc_supports_binary_metadata_status_details_timeout_and_auth_scoped_single_stream_reflection() {
    use base64::Engine as _;
    use tonic::server::StreamingService;

    // Proto definitions for testing google.rpc.Status encoding & reflection responses.
    #[derive(Clone, PartialEq, Message)]
    struct TestErrorInfo {
        #[prost(string, tag = "1")]
        reason: String,
        #[prost(string, tag = "2")]
        domain: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct TestFieldViolation {
        #[prost(string, tag = "1")]
        field: String,
        #[prost(string, tag = "2")]
        description: String,
    }
    #[derive(Clone, PartialEq, Message)]
    struct TestBadRequest {
        #[prost(message, repeated, tag = "1")]
        field_violations: Vec<TestFieldViolation>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct TestGoogleStatus {
        #[prost(int32, tag = "1")]
        code: i32,
        #[prost(string, tag = "2")]
        message: String,
        #[prost(message, repeated, tag = "3")]
        details: Vec<prost_types::Any>,
    }
    mod refl_req {
        #[derive(Clone, PartialEq, ::prost::Oneof)]
        pub enum MessageRequest {
            #[prost(string, tag = "3")]
            FileByFilename(String),
            #[prost(string, tag = "4")]
            FileContainingSymbol(String),
            #[prost(string, tag = "7")]
            ListServices(String),
        }
    }
    #[derive(Clone, PartialEq, Message)]
    struct ReflReq {
        #[prost(string, tag = "1")]
        host: String,
        #[prost(oneof = "refl_req::MessageRequest", tags = "3, 4, 7")]
        message_request: Option<refl_req::MessageRequest>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct ReflResp {
        #[prost(message, optional, tag = "4")]
        file_descriptor_response: Option<ReflFdr>,
        #[prost(message, optional, tag = "6")]
        list_services_response: Option<ReflLsr>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct ReflFdr {
        #[prost(bytes = "vec", repeated, tag = "1")]
        file_descriptor_proto: Vec<Vec<u8>>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct ReflLsr {
        #[prost(message, repeated, tag = "1")]
        service: Vec<ReflSvc>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct ReflSvc {
        #[prost(string, tag = "1")]
        name: String,
    }

    // Raw bytes codec for the mock reflection server.
    #[derive(Clone, Default)]
    struct TestRawCodec;
    #[derive(Clone, Default)]
    struct TestRawEnc;
    #[derive(Clone, Default)]
    struct TestRawDec;
    impl tonic::codec::Encoder for TestRawEnc {
        type Item = Vec<u8>;
        type Error = Status;
        fn encode(
            &mut self,
            item: Self::Item,
            dst: &mut tonic::codec::EncodeBuf<'_>,
        ) -> Result<(), Self::Error> {
            bytes::BufMut::put_slice(dst, &item);
            Ok(())
        }
    }
    impl tonic::codec::Decoder for TestRawDec {
        type Item = Vec<u8>;
        type Error = Status;
        fn decode(
            &mut self,
            src: &mut tonic::codec::DecodeBuf<'_>,
        ) -> Result<Option<Self::Item>, Self::Error> {
            let len = bytes::Buf::remaining(src);
            Ok(Some(bytes::Buf::copy_to_bytes(src, len).to_vec()))
        }
    }
    impl tonic::codec::Codec for TestRawCodec {
        type Encode = Vec<u8>;
        type Decode = Vec<u8>;
        type Encoder = TestRawEnc;
        type Decoder = TestRawDec;
        fn encoder(&mut self) -> Self::Encoder {
            TestRawEnc
        }
        fn decoder(&mut self) -> Self::Decoder {
            TestRawDec
        }
    }

    // Build two descriptors: common.proto (dependency), echo.proto (public), admin.proto (admin-only).
    let common_file = FileDescriptorProto {
        name: Some("common.proto".into()),
        package: Some("demo".into()),
        syntax: Some("proto3".into()),
        message_type: vec![DescriptorProto {
            name: Some("Meta".into()),
            field: vec![FieldDescriptorProto {
                name: Some("id".into()),
                number: Some(1),
                label: Some(Label::Optional as i32),
                r#type: Some(Type::String as i32),
                json_name: Some("id".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let echo_file = FileDescriptorProto {
        name: Some("echo.proto".into()),
        package: Some("demo".into()),
        syntax: Some("proto3".into()),
        dependency: vec!["common.proto".into()],
        message_type: vec![
            DescriptorProto {
                name: Some("EchoReq".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("msg".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("msg".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("EchoResp".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("reply".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("reply".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        service: vec![ServiceDescriptorProto {
            name: Some("EchoService".into()),
            method: vec![MethodDescriptorProto {
                name: Some("Check".into()),
                input_type: Some(".demo.EchoReq".into()),
                output_type: Some(".demo.EchoResp".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let admin_file = FileDescriptorProto {
        name: Some("admin.proto".into()),
        package: Some("demo".into()),
        syntax: Some("proto3".into()),
        dependency: vec!["echo.proto".into()],
        service: vec![ServiceDescriptorProto {
            name: Some("AdminService".into()),
            method: vec![MethodDescriptorProto {
                name: Some("Check".into()),
                input_type: Some(".demo.EchoReq".into()),
                output_type: Some(".demo.EchoResp".into()),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };

    let full_fds = FileDescriptorSet {
        file: vec![common_file.clone(), echo_file.clone(), admin_file.clone()],
    };
    let desc_pool = DescriptorPool::from_file_descriptor_set(full_fds).unwrap();
    let req_desc = desc_pool.get_message_by_name("demo.EchoReq").unwrap();
    let resp_desc = desc_pool.get_message_by_name("demo.EchoResp").unwrap();

    #[derive(Clone)]
    struct CheckUnarySvc(prost_reflect::MessageDescriptor);
    impl UnaryService<DynamicMessage> for CheckUnarySvc {
        type Response = DynamicMessage;
        type Future = Pin<
            Box<dyn std::future::Future<Output = Result<Response<Self::Response>, Status>> + Send>,
        >;

        fn call(&mut self, request: Request<DynamicMessage>) -> Self::Future {
            let out_desc = self.0.clone();
            Box::pin(async move {
                let bin_meta = request
                    .metadata()
                    .get_bin("x-trace-bin")
                    .and_then(|v| v.to_bytes().ok())
                    .map(|b| b.to_vec());
                let msg_text = request
                    .into_inner()
                    .get_field_by_name("msg")
                    .map(|v| v.as_str().unwrap_or_default().to_string())
                    .unwrap_or_default();
                match msg_text.as_str() {
                    "slow" => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        let reply = DynamicMessage::new(out_desc);
                        Ok(Response::new(reply))
                    }
                    "rich-err" => {
                        let bad_req = TestBadRequest {
                            field_violations: vec![TestFieldViolation {
                                field: "msg".into(),
                                description: "must not be empty".into(),
                            }],
                        };
                        let err_info = TestErrorInfo {
                            reason: "INVALID_MSG".into(),
                            domain: "demo.example.com".into(),
                        };
                        let gstatus = TestGoogleStatus {
                            code: tonic::Code::InvalidArgument as i32,
                            message: "validation failed".into(),
                            details: vec![
                                prost_types::Any {
                                    type_url: "type.googleapis.com/google.rpc.BadRequest".into(),
                                    value: bad_req.encode_to_vec(),
                                },
                                prost_types::Any {
                                    type_url: "type.googleapis.com/google.rpc.ErrorInfo".into(),
                                    value: err_info.encode_to_vec(),
                                },
                            ],
                        };
                        Err(Status::with_details(
                            tonic::Code::InvalidArgument,
                            "validation failed",
                            gstatus.encode_to_vec().into(),
                        ))
                    }
                    _ => {
                        let mut reply = DynamicMessage::new(out_desc);
                        let rendered = match bin_meta {
                            Some(b) => format!("{msg_text}|bin:{}", hex_bytes(&b)),
                            None => msg_text,
                        };
                        reply.set_field_by_name("reply", ReflectValue::String(rendered));
                        Ok(Response::new(reply))
                    }
                }
            })
        }
    }

    fn hex_bytes(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[derive(Clone)]
    struct MockReflectionSvc {
        stream_opens: Arc<AtomicUsize>,
        common_bytes: Vec<u8>,
        echo_bytes: Vec<u8>,
        admin_bytes: Vec<u8>,
    }

    impl StreamingService<Vec<u8>> for MockReflectionSvc {
        type Response = Vec<u8>;
        type ResponseStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, Status>> + Send>>;
        type Future = Pin<
            Box<
                dyn std::future::Future<Output = Result<Response<Self::ResponseStream>, Status>>
                    + Send,
            >,
        >;

        fn call(&mut self, request: Request<tonic::Streaming<Vec<u8>>>) -> Self::Future {
            self.stream_opens.fetch_add(1, Ordering::SeqCst);
            let is_admin = request
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                == Some("Bearer admin");
            let common_bytes = self.common_bytes.clone();
            let echo_bytes = self.echo_bytes.clone();
            let admin_bytes = self.admin_bytes.clone();

            Box::pin(async move {
                let mut inbound = request.into_inner();
                let (tx, rx) = tokio::sync::mpsc::channel(16);
                tokio::spawn(async move {
                    while let Some(Ok(raw)) = inbound.next().await {
                        let req = ReflReq::decode(raw.as_slice()).unwrap();
                        let resp = match req.message_request {
                            Some(refl_req::MessageRequest::FileContainingSymbol(sym)) => {
                                let bytes = if sym == "demo.AdminService" {
                                    admin_bytes.clone()
                                } else {
                                    echo_bytes.clone()
                                };
                                ReflResp {
                                    file_descriptor_response: Some(ReflFdr {
                                        file_descriptor_proto: vec![bytes],
                                    }),
                                    list_services_response: None,
                                }
                            }
                            Some(refl_req::MessageRequest::FileByFilename(name)) => {
                                let bytes = match name.as_str() {
                                    "common.proto" => common_bytes.clone(),
                                    "echo.proto" => echo_bytes.clone(),
                                    _ => admin_bytes.clone(),
                                };
                                ReflResp {
                                    file_descriptor_response: Some(ReflFdr {
                                        file_descriptor_proto: vec![bytes],
                                    }),
                                    list_services_response: None,
                                }
                            }
                            Some(refl_req::MessageRequest::ListServices(_)) => {
                                let mut svcs = vec![ReflSvc {
                                    name: "demo.EchoService".into(),
                                }];
                                if is_admin {
                                    svcs.push(ReflSvc {
                                        name: "demo.AdminService".into(),
                                    });
                                }
                                ReflResp {
                                    file_descriptor_response: None,
                                    list_services_response: Some(ReflLsr { service: svcs }),
                                }
                            }
                            None => {
                                let _ = tx
                                    .send(Err(Status::invalid_argument(
                                        "missing message_request oneof on wire",
                                    )))
                                    .await;
                                break;
                            }
                        };
                        if tx.send(Ok(resp.encode_to_vec())).await.is_err() {
                            break;
                        }
                    }
                });
                let stream: Self::ResponseStream =
                    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx));
                Ok(Response::new(stream))
            })
        }
    }

    #[derive(Clone)]
    struct HardenedGrpcRouter {
        req_desc: prost_reflect::MessageDescriptor,
        resp_desc: prost_reflect::MessageDescriptor,
        refl: MockReflectionSvc,
    }
    impl tonic::server::NamedService for HardenedGrpcRouter {
        const NAME: &'static str = "demo.EchoService";
    }
    impl tonic::codegen::Service<http::Request<tonic::body::Body>> for HardenedGrpcRouter {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future =
            Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;
        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<tonic::body::Body>) -> Self::Future {
            let req_desc = self.req_desc.clone();
            let resp_desc = self.resp_desc.clone();
            let refl = self.refl.clone();
            Box::pin(async move {
                match req.uri().path() {
                    "/demo.EchoService/Check" => {
                        let mut grpc = GrpcServer::new(DynamicCodec::new(req_desc));
                        Ok(grpc.unary(CheckUnarySvc(resp_desc), req).await)
                    }
                    "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo" => {
                        let mut grpc = GrpcServer::new(TestRawCodec);
                        Ok(grpc.streaming(refl, req).await)
                    }
                    _ => Ok(Status::unimplemented("unknown").into_http()),
                }
            })
        }
    }

    #[derive(Clone)]
    struct ReflectionRouterAlias(HardenedGrpcRouter);
    impl tonic::server::NamedService for ReflectionRouterAlias {
        const NAME: &'static str = "grpc.reflection.v1.ServerReflection";
    }
    impl tonic::codegen::Service<http::Request<tonic::body::Body>> for ReflectionRouterAlias {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future =
            Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;
        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.0.poll_ready(cx)
        }
        fn call(&mut self, req: http::Request<tonic::body::Body>) -> Self::Future {
            self.0.call(req)
        }
    }

    let pool = ClientPool::new().unwrap();
    let stream_opens = Arc::new(AtomicUsize::new(0));
    let router = HardenedGrpcRouter {
        req_desc,
        resp_desc,
        refl: MockReflectionSvc {
            stream_opens: stream_opens.clone(),
            common_bytes: common_file.encode_to_vec(),
            echo_bytes: echo_file.encode_to_vec(),
            admin_bytes: admin_file.encode_to_vec(),
        },
    };
    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let refl_router = ReflectionRouterAlias(router.clone());
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(router)
                .add_service(refl_router)
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        addr
    });

    let endpoint = format!("http://{addr}");

    // 1. Single-stream reflection + auth-scoped cache keys.
    let mut user_headers = BTreeMap::new();
    user_headers.insert("Authorization".into(), "Bearer user".into());
    let user_svcs = pool
        .block_on(
            pool.grpc
                .list_services(Some(&endpoint), None, &user_headers),
        )
        .unwrap();
    assert_eq!(user_svcs, vec!["demo.EchoService".to_string()]);
    assert_eq!(
        stream_opens.load(Ordering::SeqCst),
        1,
        "reflection must complete list_services + symbols + deps on one shared stream"
    );

    // Cache hit for same endpoint + headers opens 0 new streams.
    let user_svcs_2 = pool
        .block_on(
            pool.grpc
                .list_services(Some(&endpoint), None, &user_headers),
        )
        .unwrap();
    assert_eq!(user_svcs_2, user_svcs);
    assert_eq!(stream_opens.load(Ordering::SeqCst), 1);

    // Different auth header gets its own reflected pool (not poisoned by `user`).
    let mut admin_headers = BTreeMap::new();
    admin_headers.insert("Authorization".into(), "Bearer admin".into());
    let admin_svcs = pool
        .block_on(
            pool.grpc
                .list_services(Some(&endpoint), None, &admin_headers),
        )
        .unwrap();
    assert_eq!(
        admin_svcs,
        vec![
            "demo.AdminService".to_string(),
            "demo.EchoService".to_string()
        ]
    );
    assert_eq!(stream_opens.load(Ordering::SeqCst), 2);

    // 2. `-bin` binary metadata header (including unpadded base64) is decoded and forwarded.
    let mut bin_headers = user_headers.clone();
    bin_headers.insert(
        "X-Trace-Bin".into(),
        base64::engine::general_purpose::STANDARD_NO_PAD.encode([0xde, 0xad, 0xbe, 0xef]),
    );
    let out = pool
        .block_on(pool.grpc.call(
            &endpoint,
            None,
            "demo.EchoService",
            "Check",
            json!({ "msg": "ok" }),
            &bin_headers,
        ))
        .unwrap();
    assert!(matches!(out, GrpcOutput::Unary(v) if v == json!({ "reply": "ok|bin:deadbeef" })));

    // 3. `google.rpc.Status` (`grpc-status-details-bin`) is decoded into structured `details`.
    let err = pool
        .block_on(pool.grpc.call(
            &endpoint,
            None,
            "demo.EchoService",
            "Check",
            json!({ "msg": "rich-err" }),
            &user_headers,
        ))
        .unwrap_err();
    match err {
        nusage_client::Error::GrpcStatus {
            status,
            message,
            details,
        } => {
            assert_eq!(status, "INVALID_ARGUMENT");
            assert_eq!(message, "validation failed");
            assert_eq!(details.len(), 2, "details: {details:?}");
            assert_eq!(details[0]["fieldViolations"][0]["field"], json!("msg"));
            assert_eq!(details[1]["reason"], json!("INVALID_MSG"));
            assert_eq!(details[1]["domain"], json!("demo.example.com"));
        }
        other => panic!("expected GrpcStatus with decoded details, got: {other:?}"),
    }

    // 4. Configurable gRPC request timeout bounds stalled RPCs cleanly.
    let fast_grpc = pool
        .grpc
        .with_request_timeout(Some(Duration::from_millis(200)));
    let timeout_err = pool
        .block_on(fast_grpc.call(
            &endpoint,
            None,
            "demo.EchoService",
            "Check",
            json!({ "msg": "slow" }),
            &user_headers,
        ))
        .unwrap_err();
    assert!(
        matches!(
            timeout_err,
            nusage_client::Error::GrpcStatus { ref status, .. } if status == "DEADLINE_EXCEEDED"
        ) || timeout_err
            .to_string()
            .to_ascii_lowercase()
            .contains("timeout")
            || timeout_err
                .to_string()
                .to_ascii_lowercase()
                .contains("deadline")
            || timeout_err
                .to_string()
                .to_ascii_lowercase()
                .contains("cancelled"),
        "expected timeout/deadline error, got: {timeout_err:?}"
    );
}

#[cfg(unix)]
#[test]
fn mcp_call_tool_commit_then_disconnect_never_replays_and_concurrent_close_never_reconnects() {
    use std::os::unix::fs::PermissionsExt;

    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    let dir = std::env::temp_dir().join(format!(
        "nusage-mcp-commit-disconnect-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let count_file = dir.join("mutations.log");
    let script = dir.join("commit_and_die.sh");

    // Stdio MCP server that:
    // - on `commit_and_die`: records the mutation to disk and exits immediately BEFORE replying
    // - on `reply_and_exit`: records the mutation, sends a normal reply, then exits while idle
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
COUNT_FILE='{cf}'
awk -v cf="$COUNT_FILE" '
function extract_id(line) {{
    if (match(line, /"id":[0-9]+/)) {{
        return substr(line, RSTART + 5, RLENGTH - 5)
    }}
    return "null"
}}
/"method":"initialize"/ {{
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"commit-die\",\"version\":\"0.1.0\"}}}}}}"
    fflush()
    next
}}
/"method":"tools\/list"/ {{
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"tools\":[{{\"name\":\"commit_and_die\",\"description\":\"Mutate then disconnect\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{}}}}}},{{\"name\":\"reply_and_exit\",\"description\":\"Reply then exit\",\"inputSchema\":{{\"type\":\"object\",\"properties\":{{}}}}}}]}}}}"
    fflush()
    next
}}
/"method":"tools\/call"/ && /"name":"commit_and_die"/ {{
    print "commit_and_die" >> cf
    close(cf)
    exit 0
}}
/"method":"tools\/call"/ && /"name":"reply_and_exit"/ {{
    print "reply_and_exit" >> cf
    close(cf)
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{{\\\"ok\\\":true}}\"}}]}}}}"
    fflush()
    exit 0
}}
'
"#,
            cf = count_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let pool = ClientPool::new().unwrap();
    let stdio_target = McpTarget::Stdio {
        command: script.to_string_lossy().into_owned(),
        args: Vec::new(),
    };

    // 1. Server commits the mutation then disconnects before replying -> MUST NOT replay!
    let err = pool
        .block_on(
            pool.mcp
                .call_tool(&stdio_target, "commit_and_die", json!({})),
        )
        .unwrap_err();
    assert!(err.to_string().contains("commit_and_die"), "{err}");
    let recorded: Vec<String> = std::fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        recorded,
        vec!["commit_and_die".to_string()],
        "commit-then-disconnect mutation must run at most once"
    );
    assert!(
        pool.block_on(pool.mcp.sessions()).is_empty(),
        "dead session must be evicted cleanly after transport disconnect"
    );

    // 2. Dead cached session (child exited while idle after a prior reply) is replaced BEFORE
    // dispatch so the next call runs once on a fresh child and succeeds.
    let ok1 = pool
        .block_on(
            pool.mcp
                .call_tool(&stdio_target, "reply_and_exit", json!({})),
        )
        .unwrap();
    assert_eq!(ok1, json!({ "ok": true }));
    // Give the exited child process a moment to close stdout so the pool sees transport EOF.
    std::thread::sleep(Duration::from_millis(150));
    let ok2 = pool
        .block_on(
            pool.mcp
                .call_tool(&stdio_target, "reply_and_exit", json!({})),
        )
        .unwrap();
    assert_eq!(ok2, json!({ "ok": true }));
    let reply_count = std::fs::read_to_string(&count_file)
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "reply_and_exit")
        .count();
    assert_eq!(reply_count, 2);
    let _ = pool.block_on(pool.mcp.close(None));

    // 3. Concurrent `close()` during an in-flight `call_tool` AND `list_resources` must NOT
    // reconnect or replay either request.
    #[derive(Clone)]
    struct BlockingMcpServer {
        tool_calls: Arc<AtomicUsize>,
        resource_calls: Arc<AtomicUsize>,
        tool_started: Arc<tokio::sync::Notify>,
        resource_started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl ServerHandler for BlockingMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            caps.resources = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("blocking-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let schema =
                serde_json::from_value(json!({ "type": "object", "properties": {} })).unwrap();
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                "slow_mutate",
                "Blocks until released",
                Arc::new(schema),
            )]))
        }

        async fn call_tool(
            &self,
            _request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            self.tool_calls.fetch_add(1, Ordering::SeqCst);
            self.tool_started.notify_one();
            self.release.notified().await;
            Ok(CallToolResponse::from(CallToolResult::success(vec![
                ContentBlock::text("{}"),
            ])))
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            self.resource_calls.fetch_add(1, Ordering::SeqCst);
            self.resource_started.notify_one();
            self.release.notified().await;
            Ok(ListResourcesResult::with_all_items(Vec::new()))
        }
    }

    let tool_calls = Arc::new(AtomicUsize::new(0));
    let resource_calls = Arc::new(AtomicUsize::new(0));
    let tool_started = Arc::new(tokio::sync::Notify::new());
    let resource_started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let srv = BlockingMcpServer {
        tool_calls: tool_calls.clone(),
        resource_calls: resource_calls.clone(),
        tool_started: tool_started.clone(),
        resource_started: resource_started.clone(),
        release: release.clone(),
    };

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || Ok(srv.clone()),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let http_target = McpTarget::Http {
        url: format!("http://{addr}/mcp"),
        headers: BTreeMap::new(),
    };

    pool.block_on(async {
        let mcp = pool.mcp.clone();
        let t = http_target.clone();
        let call_task =
            tokio::spawn(async move { mcp.call_tool(&t, "slow_mutate", json!({})).await });
        tool_started.notified().await;
        let closed = pool.mcp.close(None).await;
        assert_eq!(closed, 1);
        let call_res = tokio::time::timeout(Duration::from_secs(2), call_task)
            .await
            .expect("in-flight call_tool should fail promptly on close")
            .unwrap();
        assert!(call_res.is_err());
        assert!(
            pool.mcp.sessions().await.is_empty(),
            "concurrent close() must not trigger call_tool reconnection"
        );
        assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

        // Also verify concurrent close() during an idempotent read does not reconnect.
        let mcp2 = pool.mcp.clone();
        let t2 = http_target.clone();
        let res_task = tokio::spawn(async move { mcp2.list_resources(&t2).await });
        resource_started.notified().await;
        let closed2 = pool.mcp.close(None).await;
        assert_eq!(closed2, 1);
        let res_out = tokio::time::timeout(Duration::from_secs(2), res_task)
            .await
            .expect("in-flight list_resources should fail promptly on close")
            .unwrap();
        assert!(res_out.is_err());
        assert!(
            pool.mcp.sessions().await.is_empty(),
            "concurrent close() must not trigger idempotent read reconnection"
        );
        assert_eq!(resource_calls.load(Ordering::SeqCst), 1);
        release.notify_waiters();
    });

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ws_bridge_shutdown_completes_promptly_during_silent_timeoutless_recv() {
    let pool = ClientPool::new().unwrap();
    let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // Stay connected and completely silent until the test finishes.
            let _ = hold_rx.await;
        });
        addr
    });

    let running = pool
        .block_on(start_ws(
            WsKey {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(60)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    let url = running.endpoint.url.clone();
    let token = running.endpoint.token.clone();

    pool.block_on(async move {
        let recv_task =
            tokio::spawn(async move { ws_bridge_recv(&url, token.as_deref(), 1, None).await });
        // Give `/ws/recv` time to reach the blocking receive inside the bridge handler.
        tokio::time::sleep(Duration::from_millis(120)).await;

        let shutdown_res = tokio::time::timeout(Duration::from_secs(2), running.shutdown()).await;
        assert!(
            shutdown_res.is_ok(),
            "WS bridge shutdown hung with an active timeout-less /ws/recv against silent upstream"
        );
        shutdown_res.unwrap().unwrap();

        let recv_res = tokio::time::timeout(Duration::from_secs(2), recv_task)
            .await
            .expect("in-flight /ws/recv should exit promptly on bridge shutdown")
            .unwrap();
        assert!(
            recv_res.is_err(),
            "expected /ws/recv to fail with shutdown status, got: {recv_res:?}"
        );
    });
}

#[test]
fn ws_pool_and_bridge_preserve_buffered_frames_across_close_sessions_send_and_monitor() {
    let pool = ClientPool::new().unwrap();

    // 1. Direct WsPool: server sends a final frame + Close; sessions() and send_text() run
    // before recv(); recv() must still return the buffered frame.
    let pool_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.send(WsMessage::Text("final-pool-frame".into())).await;
            let _ = ws.close(None).await;
        });
        addr
    });

    let key = WsKey {
        url: format!("ws://{pool_addr}"),
        headers: BTreeMap::new(),
    };
    pool.block_on(async {
        pool.ws.connect(&key).await.unwrap();
        // Wait until transport is observed closed by the background reader.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while pool.ws.is_connected_alive(&key).await && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            !pool.ws.is_connected_alive(&key).await,
            "upstream transport should be closed"
        );
        assert!(
            pool.ws.has_pending_frames(&key).await,
            "buffered frame must remain queued"
        );

        // Calling sessions() and send_text() before recv() must NOT drop the queued frame.
        let sessions = pool.ws.sessions().await;
        assert_eq!(sessions, vec![key.url.clone()]);
        assert!(
            pool.ws.send_text(&key, "too-late".into()).await.is_err(),
            "send on closed socket with buffered frames should fail without evicting"
        );

        let frames = pool.ws.recv(&key, 2, Some(2000)).await.unwrap();
        assert!(
            matches!(
                &frames[..],
                [WsFrame::Text(t), WsFrame::Closed] if t == "final-pool-frame"
            ),
            "expected [Text(final-pool-frame), Closed], got: {frames:?}"
        );
        assert!(
            pool.ws.sessions().await.is_empty(),
            "session must be evicted once buffered frames and Closed are drained"
        );
    });

    // 2. WsBridge: server sends final frame + Close; wait longer than the 250ms bridge health
    // monitor tick; /ws/recv must still return the buffered frame before the bridge exits.
    let bridge_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.send(WsMessage::Text("final-bridge-frame".into())).await;
            let _ = ws.close(None).await;
        });
        addr
    });

    let running = pool
        .block_on(start_ws(
            WsKey {
                url: format!("ws://{bridge_addr}"),
                headers: BTreeMap::new(),
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(60)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    pool.block_on(async {
        // Wait past at least one 250ms bridge monitor tick after upstream closed.
        tokio::time::sleep(Duration::from_millis(450)).await;
        let frames = ws_bridge_recv(
            &running.endpoint.url,
            running.endpoint.token.as_deref(),
            2,
            Some(2000),
        )
        .await
        .expect("bridge must keep buffered final frame alive across monitor ticks");
        assert!(
            matches!(
                &frames[..],
                [WsFrame::Text(t), WsFrame::Closed] if t == "final-bridge-frame"
            ),
            "expected [Text(final-bridge-frame), Closed], got: {frames:?}"
        );
        let exited = tokio::time::timeout(Duration::from_secs(3), running.wait()).await;
        assert!(exited.is_ok(), "bridge should exit cleanly once drained");
        exited.unwrap().unwrap();
    });

    // 3. Bounded inbound buffer: WsPool::with_max_inbound_frames caps queued unread frames.
    let burst_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for i in 0..24usize {
                let _ = ws.send(WsMessage::Text(format!("m{i}").into())).await;
            }
            let _ = ws.close(None).await;
        });
        addr
    });

    let bounded_pool = pool.ws.with_max_inbound_frames(4);
    let burst_key = WsKey {
        url: format!("ws://{burst_addr}"),
        headers: BTreeMap::new(),
    };
    pool.block_on(async {
        bounded_pool.connect(&burst_key).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let queued = bounded_pool.pending_frame_count(&burst_key).await;
        assert!(
            queued <= 4,
            "inbound buffer must stay bounded at <= 4 frames, got {queued}"
        );
        let frames = bounded_pool.recv(&burst_key, 25, Some(2000)).await.unwrap();
        let texts: Vec<&str> = frames
            .iter()
            .filter_map(|f| match f {
                WsFrame::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = (0..24).map(|i| format!("m{i}")).collect();
        let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_eq!(texts, expected_refs);
        assert!(matches!(frames.last(), Some(WsFrame::Closed)));
    });
}

#[test]
fn ws_bridge_multi_frame_recv_honors_per_frame_timeout_across_total_duration() {
    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for i in 0..6usize {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                if ws
                    .send(WsMessage::Text(format!("tick-{i}").into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = ws.close(None).await;
        });
        addr
    });

    let running = pool
        .block_on(start_ws(
            WsKey {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
            },
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_secs(60)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        ))
        .unwrap();

    // 6 frames spaced 1.2s apart = ~7.2s total, exceeding a single-frame HTTP budget
    // (1.5s + 5.0s = 6.5s) while every individual frame stays within the 1.5s per-frame timeout.
    let frames = pool
        .block_on(ws_bridge_recv(
            &running.endpoint.url,
            running.endpoint.token.as_deref(),
            6,
            Some(1500),
        ))
        .expect("multi-frame /ws/recv must budget HTTP timeout across count * per_frame_timeout");
    let texts: Vec<String> = frames
        .into_iter()
        .filter_map(|f| match f {
            WsFrame::Text(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["tick-0", "tick-1", "tick-2", "tick-3", "tick-4", "tick-5"]
    );
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn mcp_catalog_skips_non_bridge_targets_without_leaking_creds_and_falls_back_on_empty_object() {
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        ErrorData, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
        ServerConfig, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct SimpleMcpServer;

    impl ServerHandler for SimpleMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("ordinary-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            let schema =
                serde_json::from_value(json!({ "type": "object", "properties": {} })).unwrap();
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                "real_tool",
                "Tool returned by standard MCP introspection",
                Arc::new(schema),
            )]))
        }
    }

    let pool = ClientPool::new().unwrap();

    // 1. Ordinary non-bridge HTTP MCP server (no X-Nusage-Bridge marker):
    // `/catalog` and `/usage.kdl` must NEVER be hit and bearer creds must NEVER be sent outside
    // `/mcp`.
    let catalog_hits = Arc::new(AtomicUsize::new(0));
    let kdl_hits = Arc::new(AtomicUsize::new(0));
    let leaked_auth_hits = Arc::new(AtomicUsize::new(0));
    let catalog_hits_mw = catalog_hits.clone();
    let kdl_hits_mw = kdl_hits.clone();
    let leaked_auth_mw = leaked_auth_hits.clone();

    let ordinary_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(SimpleMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg.clone(),
        );
        let svc_sub = StreamableHttpService::new(
            || Ok(SimpleMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let observer = move |req: axum::extract::Request, next: axum::middleware::Next| {
            let cat_c = catalog_hits_mw.clone();
            let kdl_c = kdl_hits_mw.clone();
            let auth_c = leaked_auth_mw.clone();
            async move {
                let path = req.uri().path().to_string();
                let has_auth = req
                    .headers()
                    .contains_key(axum::http::header::AUTHORIZATION);
                if path.ends_with("/catalog") {
                    cat_c.fetch_add(1, Ordering::SeqCst);
                }
                if path.ends_with("/usage.kdl") {
                    kdl_c.fetch_add(1, Ordering::SeqCst);
                }
                if path != "/mcp" && path != "/v1/mcp" && has_auth {
                    auth_c.fetch_add(1, Ordering::SeqCst);
                }
                next.run(req).await
            }
        };
        let app = axum::Router::new()
            .route(
                "/catalog",
                axum::routing::get(|| async { axum::Json(json!({})) }),
            )
            .route(
                "/v1/catalog",
                axum::routing::get(|| async { axum::Json(json!({})) }),
            )
            .nest_service("/mcp", svc)
            .nest_service("/v1/mcp", svc_sub)
            .layer(axum::middleware::from_fn(observer));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".into(),
        "Bearer super-secret-upstream-token".into(),
    );

    for path in ["/mcp", "/v1/mcp"] {
        let target = McpTarget::Http {
            url: format!("http://{ordinary_addr}{path}"),
            headers: headers.clone(),
        };
        let cat = pool.block_on(pool.mcp_catalog(&target)).unwrap();
        assert_eq!(cat.tools.len(), 1, "must introspect real_tool on {path}");
        assert_eq!(cat.tools[0].name.as_ref(), "real_tool");
    }
    assert_eq!(
        catalog_hits.load(Ordering::SeqCst),
        0,
        "non-bridge /mcp targets must never hit /catalog"
    );
    assert_eq!(
        kdl_hits.load(Ordering::SeqCst),
        0,
        "non-bridge /mcp targets must never hit /usage.kdl"
    );
    assert_eq!(
        leaked_auth_hits.load(Ordering::SeqCst),
        0,
        "bearer credentials must never be sent to non-/mcp endpoints on ordinary MCP servers"
    );

    // 2. Even if a loopback server advertises the bridge header and returns `{}` from `/catalog`,
    // `fetch_mcp_catalog` must reject `{}` and `mcp_catalog` must fall back to MCP introspection.
    let empty_cat_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(SimpleMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        [("x-nusage-bridge", "mcp")],
                        axum::Json(json!({ "ok": true })),
                    )
                }),
            )
            .route(
                "/catalog",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        [("x-nusage-bridge", "mcp")],
                        axum::Json(json!({})),
                    )
                }),
            )
            .nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    assert!(
        pool.block_on(fetch_mcp_catalog(&format!("http://{empty_cat_addr}"), None))
            .is_err(),
        "fetch_mcp_catalog must strictly reject `{{}}` response"
    );
    let fallback_target = McpTarget::Http {
        url: format!("http://{empty_cat_addr}/mcp"),
        headers: BTreeMap::new(),
    };
    let fallback_cat = pool.block_on(pool.mcp_catalog(&fallback_target)).unwrap();
    assert_eq!(
        fallback_cat.tools.len(),
        1,
        "`{{}}` from /catalog must fall back to standard MCP introspection"
    );
    assert_eq!(fallback_cat.tools[0].name.as_ref(), "real_tool");

    let _ = pool.block_on(pool.mcp.close(None));
}
