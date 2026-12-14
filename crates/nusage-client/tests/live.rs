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
    BridgeConfig, bearer_headers, fetch_usage_kdl, start_mcp, start_rpc, start_webmcp, start_ws,
    ws_bridge_recv, ws_bridge_send_text,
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
