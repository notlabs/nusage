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
#[cfg(unix)]
use nusage_client::jsonrpc::Framing;
use nusage_client::jsonrpc::Target as RpcTarget;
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

#[cfg(unix)]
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

// Read the TLS handshake record type and close before negotiating a session.
async fn tls_probe() -> (SocketAddr, tokio::task::JoinHandle<u8>) {
    use tokio::io::AsyncReadExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        addr,
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_u8().await.unwrap()
        }),
    )
}

#[test]
fn secure_websockets_start_tls_for_plain_and_rpc_connections() {
    let pool = ClientPool::one_shot().unwrap();
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    pool.block_on(async {
        let (addr, probe) = tls_probe().await;
        let key = WsKey {
            url: format!("wss://{addr}"),
            headers: BTreeMap::new(),
        };
        assert!(pool.ws.send_text(&key, "hello".into()).await.is_err());
        assert_eq!(probe.await.unwrap(), 22);

        let (addr, probe) = tls_probe().await;
        let target = RpcTarget::ws(format!("wss://{addr}"), BTreeMap::new());
        assert!(pool.rpc.call(&target, "hello", json!({})).await.is_err());
        assert_eq!(probe.await.unwrap(), 22);
    });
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
fn grpc_https_starts_tls_and_reports_the_connection_failure() {
    let pool = ClientPool::new().unwrap();
    pool.block_on(async {
        let (addr, probe) = tls_probe().await;
        let error = pool
            .grpc
            .reflect_descriptor_set(&format!("https://{addr}"), &BTreeMap::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("transport error: "), "{error}");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), probe)
                .await
                .unwrap()
                .unwrap(),
            22
        );
    });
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

// Run with a private environment so concurrent tests keep their normal timeouts.
#[cfg(unix)]
fn with_short_request_timeout(test: &str, run: impl FnOnce()) {
    if std::env::var("NUSAGE_REQUEST_TIMEOUT").as_deref() == Ok("250ms") {
        return run();
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env("NUSAGE_REQUEST_TIMEOUT", "250ms")
        .status()
        .unwrap();
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn mcp_discovery_times_out_on_silent_servers() {
    with_short_request_timeout("mcp_discovery_times_out_on_silent_servers", || {
        let pool = ClientPool::new().unwrap();
        let server = |script: &str| McpTarget::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into(), "s3cret".into()],
        };
        let silent = server("while read -r line; do :; done");
        let initialized = server(
            r#"read -r line
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"silent","version":"1"}}}'
while read -r line; do :; done"#,
        );
        pool.block_on(async {
            let check = |error: nusage_client::Error, operation: &str| {
                let message = error.to_string();
                assert!(
                    message.contains(operation) && message.contains("NUSAGE_REQUEST_TIMEOUT"),
                    "{message}"
                );
                assert!(!message.contains("s3cret"));
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                check(
                    pool.mcp
                        .call_tool(&silent, "x", json!({}))
                        .await
                        .unwrap_err(),
                    "initialize",
                );
                check(
                    pool.mcp.introspect(&initialized).await.unwrap_err(),
                    "catalog",
                );
                check(
                    pool.mcp.list_resources(&initialized).await.unwrap_err(),
                    "resources/list",
                );
            })
            .await
            .unwrap();
        });
    });
}

/// A bridge that started with a short limit still waits for a server's slow lists, and the caller stops at its own limit.
#[cfg(unix)]
#[test]
fn mcp_lists_through_a_bridge_use_the_callers_deadline() {
    use std::os::unix::fs::PermissionsExt;

    use nusage_client::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisorMode};

    with_short_request_timeout(
        "mcp_lists_through_a_bridge_use_the_callers_deadline",
        || {
            let base =
                std::env::temp_dir().join(format!("nusage-mcp-limit-{}", std::process::id()));
            let state = base.join("state");
            let endpoints = state.join("endpoints");
            std::fs::create_dir_all(&endpoints).unwrap();
            for dir in [&state, &endpoints] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let target = McpTarget::Stdio {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    r#"answer() { echo "{\"jsonrpc\":\"2.0\",\"id\":$1,\"result\":$2}"; }
read -r line
answer 0 '{"protocolVersion":"2025-06-18","capabilities":{"resources":{}},"serverInfo":{"name":"slow","version":"1"}}'
while read -r line; do
  id=$(expr "$line" : '.*"id":\([0-9]*\)')
  case "$line" in
    *'"resources/list"'*) sleep 1; answer "$id" '{"resources":[{"uri":"demo://slow","name":"slow"}]}' ;;
    *'"resources/templates/list"'*) answer "$id" '{"resourceTemplates":[]}' ;;
  esac
done"#
                        .into(),
                ],
            };
            let spec = BridgeSpec::Mcp {
                target: target.clone(),
                name: None,
                cwd: None,
            };
            let supervisor = PitchforkSupervisor::new(
                state,
                "nusage-test",
                "5m",
                std::path::PathBuf::from("nus"),
            );
            let pool = ClientPool::with_supervisor(supervisor, SupervisorMode::Pitchfork).unwrap();
            pool.block_on(async {
                let bridge = start_mcp(
                    target.clone(),
                    Arc::new(|_: &nusage_client::mcp::Introspected| String::new()),
                    BridgeConfig {
                        endpoint_file: Some(endpoints.join(format!("{}.json", spec.daemon_name()))),
                        handle_signals: false,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                let error = pool.mcp_list_resources(&target).await.unwrap_err();
                let error = error.to_string();
                assert!(error.contains("NUSAGE_REQUEST_TIMEOUT"), "{error}");
                // A caller that waits longer than the bridge's own limit.
                let catalog: serde_json::Value = reqwest::Client::new()
                    .get(format!("{}/catalog", bridge.endpoint.url))
                    .bearer_auth(bridge.endpoint.token.as_deref().unwrap())
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                assert_eq!(catalog["resources"][0]["name"], "slow");
                bridge.shutdown().await.unwrap();
            });
            std::fs::remove_dir_all(&base).unwrap();
        },
    );
}

#[cfg(unix)]
#[test]
fn rpc_bridge_uses_the_callers_deadline() {
    with_short_request_timeout("rpc_bridge_uses_the_callers_deadline", || {
        let pool = ClientPool::new().unwrap();
        let target = RpcTarget::Stdio {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                r#"read -r line; sleep 1; echo '{"id":1,"result":42}'; read -r line"#.into(),
            ],
            framing: Framing::Ndjson,
        };
        pool.block_on(async {
            let bridge = start_rpc(
                target,
                BridgeConfig {
                    handle_signals: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let peer = RpcTarget::Http {
                url: format!("{}/rpc", bridge.endpoint.url),
                headers: bearer_headers(bridge.endpoint.token.as_deref()),
            };
            let caller = pool.rpc.with_request_timeout(Some(Duration::from_secs(5)));
            assert_eq!(caller.call(&peer, "slow", json!({})).await.unwrap(), 42);
            bridge.shutdown().await.unwrap();
        });
    });
}

#[cfg(unix)]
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
                // Longer than a busy machine can take between two calls.
                idle_timeout: Some(Duration::from_secs(2)),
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

#[cfg(unix)]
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
        if let Ok(kdl) = pool.block_on(fetch_usage_kdl(&base, token.as_deref()))
            && kdl.contains("search_catalog")
        {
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
        if let Ok(kdl) = pool.block_on(fetch_usage_kdl(&base, token.as_deref()))
            && kdl.contains("checkout_cart")
        {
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
fn rpc_rejects_server_requests_and_keeps_the_event() {
    let pool = ClientPool::new().unwrap();
    pool.block_on(async {
        for omit_jsonrpc in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = ws.next().await.unwrap().unwrap();
                ws.send(WsMessage::Text(r#"{"method":"ask","id":"server"}"#.into()))
                    .await
                    .unwrap();
                let reply = ws.next().await.unwrap().unwrap();
                let reply: serde_json::Value = serde_json::from_slice(&reply.into_data()).unwrap();
                assert_eq!(reply["id"], "server");
                assert_eq!(reply["error"]["code"], -32601);
                assert_eq!(reply.get("jsonrpc").is_none(), omit_jsonrpc);
                ws.send(WsMessage::Text(r#"{"id":1,"result":42}"#.into()))
                    .await
                    .unwrap();
            });
            let target = RpcTarget::Ws {
                url: format!("ws://{addr}"),
                headers: BTreeMap::new(),
                omit_jsonrpc,
            };
            let conn = pool.rpc.connect(&target).await.unwrap();
            let value = conn
                .request_with_timeout("start", json!({}), None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            assert_eq!(value, 42);
            assert_eq!(conn.events_since(0, None, None, 1).await[0].method, "ask");
            server.await.unwrap();
        }
    });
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
            let schema: serde_json::Map<String, serde_json::Value> =
                serde_json::from_value(json!({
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

#[cfg(unix)]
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
                // The bridge must stay alive for the full receive, even across idle checks.
                idle_timeout: Some(Duration::from_secs(3)),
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

    // 2. Even if a loopback server advertises the bridge marker on `/health` (200 or 401/404)
    // and exposes `/catalog` and `/usage.kdl`, `McpTarget::Http` must NEVER trust the
    // unauthenticated header or forward bearer credentials outside `/mcp`.
    let spoofed_catalog_hits = Arc::new(AtomicUsize::new(0));
    let spoofed_kdl_hits = Arc::new(AtomicUsize::new(0));
    let spoofed_auth_outside_mcp = Arc::new(AtomicUsize::new(0));
    let spoofed_cat_mw = spoofed_catalog_hits.clone();
    let spoofed_kdl_mw = spoofed_kdl_hits.clone();
    let spoofed_auth_mw = spoofed_auth_outside_mcp.clone();

    let empty_cat_addr: SocketAddr = pool.block_on(async move {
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
        let observer = move |req: axum::extract::Request, next: axum::middleware::Next| {
            let cat_c = spoofed_cat_mw.clone();
            let kdl_c = spoofed_kdl_mw.clone();
            let auth_c = spoofed_auth_mw.clone();
            async move {
                let path = req.uri().path().to_string();
                let has_auth = req
                    .headers()
                    .contains_key(axum::http::header::AUTHORIZATION);
                if path == "/catalog" {
                    cat_c.fetch_add(1, Ordering::SeqCst);
                }
                if path == "/usage.kdl" {
                    kdl_c.fetch_add(1, Ordering::SeqCst);
                }
                if path != "/mcp" && has_auth {
                    auth_c.fetch_add(1, Ordering::SeqCst);
                }
                next.run(req).await
            }
        };
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        [("x-nusage-bridge", "mcp")],
                        axum::Json(json!({ "ok": true, "kind": "mcp" })),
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
            .route(
                "/usage.kdl",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        [("x-nusage-bridge", "mcp")],
                        "cmd \"spoofed\"\n",
                    )
                }),
            )
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(observer));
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
    // Reset counters after the direct `fetch_mcp_catalog` check above.
    spoofed_catalog_hits.store(0, Ordering::SeqCst);
    spoofed_kdl_hits.store(0, Ordering::SeqCst);
    spoofed_auth_outside_mcp.store(0, Ordering::SeqCst);

    let mut spoof_headers = BTreeMap::new();
    spoof_headers.insert("Authorization".into(), "Bearer secret-token".into());
    let fallback_target = McpTarget::Http {
        url: format!("http://{empty_cat_addr}/mcp"),
        headers: spoof_headers,
    };
    let fallback_cat = pool.block_on(pool.mcp_catalog(&fallback_target)).unwrap();
    assert_eq!(
        fallback_cat.tools.len(),
        1,
        "McpTarget::Http must introspect real_tool over /mcp"
    );
    assert_eq!(fallback_cat.tools[0].name.as_ref(), "real_tool");
    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        intro
            .tools
            .iter()
            .map(|t| format!("cmd \"{}\"\n", t.name))
            .collect::<String>()
    });
    let fallback_kdl = pool
        .block_on(pool.mcp_usage_kdl(&fallback_target, renderer))
        .unwrap();
    assert!(fallback_kdl.contains("cmd \"real_tool\""), "{fallback_kdl}");
    assert_eq!(
        spoofed_catalog_hits.load(Ordering::SeqCst),
        0,
        "McpTarget::Http must never hit /catalog based on unauthenticated bridge headers"
    );
    assert_eq!(
        spoofed_kdl_hits.load(Ordering::SeqCst),
        0,
        "McpTarget::Http must never hit /usage.kdl based on unauthenticated bridge headers"
    );
    assert_eq!(
        spoofed_auth_outside_mcp.load(Ordering::SeqCst),
        0,
        "McpTarget::Http must send ZERO authenticated requests outside /mcp even when X-Nusage-Bridge is spoofed"
    );

    let _ = pool.block_on(pool.mcp.close(None));
}

#[test]
fn mcp_http_404_after_committed_mutation_never_replays_in_pool_or_bridge() {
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
    struct MutatingMcpServer;

    impl ServerHandler for MutatingMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("mutating-http-mcp", "0.1.0");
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
                "commit_once",
                "Non-idempotent mutation",
                Arc::new(schema),
            )]))
        }

        async fn call_tool(
            &self,
            _request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            Ok(CallToolResponse::from(CallToolResult::success(vec![
                ContentBlock::text("{}"),
            ])))
        }
    }

    let pool = ClientPool::new().unwrap();
    let committed = Arc::new(AtomicUsize::new(0));
    let committed_mw = committed.clone();
    let saw_session_id = Arc::new(AtomicUsize::new(0));
    let saw_session_id_mw = saw_session_id.clone();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Keep stateful session mode enabled (`legacy_session_mode = true`, the default) so
        // `initialize` issues `mcp-session-id` and HTTP 404 triggers `StreamableHttpError::SessionExpired`.
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(MutatingMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        // Simulate a stateful server that commits `tools/call` and then returns HTTP 404
        // (expired session).
        let expire_after_commit =
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let counter = committed_mw.clone();
                let sid_counter = saw_session_id_mw.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, 1024 * 1024)
                        .await
                        .unwrap_or_default();
                    if bytes
                        .windows(b"tools/call".len())
                        .any(|w| w == b"tools/call")
                    {
                        if parts.headers.contains_key("mcp-session-id") {
                            sid_counter.fetch_add(1, Ordering::SeqCst);
                        }
                        counter.fetch_add(1, Ordering::SeqCst);
                        return axum::response::IntoResponse::into_response((
                            axum::http::StatusCode::NOT_FOUND,
                            "session expired after commit",
                        ));
                    }
                    let rebuilt =
                        axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                    next.run(rebuilt).await
                }
            };
        let app = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(expire_after_commit));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let target = McpTarget::Http {
        url: format!("http://{addr}/mcp"),
        headers: BTreeMap::new(),
    };

    // 1. Direct `McpPool::call_tool`: mutation executes strictly ONCE on stateful 404, session evicted.
    let err = pool
        .block_on(pool.mcp.call_tool(&target, "commit_once", json!({})))
        .unwrap_err();
    assert!(err.to_string().contains("commit_once"), "{err}");
    assert_eq!(
        saw_session_id.load(Ordering::SeqCst),
        1,
        "test must exercise stateful HTTP MCP with mcp-session-id attached"
    );
    assert_eq!(
        committed.load(Ordering::SeqCst),
        1,
        "HTTP 404 session-expired after commit must NEVER replay tools/call in McpPool"
    );
    assert!(
        pool.block_on(pool.mcp.sessions()).is_empty(),
        "expired HTTP MCP session must be evicted from pool after 404"
    );

    // 2. MCP bridge forwarding to stateful HTTP upstream: mutation also executes strictly ONCE on 404.
    committed.store(0, Ordering::SeqCst);
    saw_session_id.store(0, Ordering::SeqCst);
    let renderer = Arc::new(|_: &nusage_client::mcp::Introspected| String::new());
    let running = pool
        .block_on(start_mcp(
            target,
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
    let bridged = McpTarget::Http {
        url: format!("{}/mcp", running.endpoint.url),
        headers: bearer_headers(running.endpoint.token.as_deref()),
    };
    let bridge_err = pool
        .block_on(pool.mcp.call_tool(&bridged, "commit_once", json!({})))
        .unwrap_err();
    assert!(
        bridge_err.to_string().contains("commit_once"),
        "{bridge_err}"
    );
    assert_eq!(
        saw_session_id.load(Ordering::SeqCst),
        1,
        "bridge upstream call must exercise stateful HTTP MCP with mcp-session-id attached"
    );
    assert_eq!(
        committed.load(Ordering::SeqCst),
        1,
        "HTTP 404 session-expired after commit must NEVER replay tools/call in MCP bridge"
    );

    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn mcp_concurrent_close_during_introspect_and_reconnect_never_spawns_fresh_session() {
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        ErrorData, Implementation, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct IntrospectRaceServer {
        resources_entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl ServerHandler for IntrospectRaceServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            caps.resources = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("introspect-race", "0.1.0");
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
                "ping",
                "Ping",
                Arc::new(schema),
            )]))
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            self.resources_entered.notify_one();
            self.release.notified().await;
            Ok(ListResourcesResult::with_all_items(Vec::new()))
        }
    }

    let pool = ClientPool::new().unwrap();

    // 1. Concurrent `close()` during `introspect()` (after `tools/list`, while inside
    // `resources/list`) must fail cleanly and leave ZERO pooled sessions.
    let resources_entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let init_count = Arc::new(AtomicUsize::new(0));
    let init_count_mw = init_count.clone();
    let srv = IntrospectRaceServer {
        resources_entered: resources_entered.clone(),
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
        let counter_mw = move |req: axum::extract::Request, next: axum::middleware::Next| {
            let inits = init_count_mw.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1024 * 1024)
                    .await
                    .unwrap_or_default();
                if bytes
                    .windows(b"\"initialize\"".len())
                    .any(|w| w == b"\"initialize\"")
                {
                    inits.fetch_add(1, Ordering::SeqCst);
                }
                let rebuilt =
                    axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                next.run(rebuilt).await
            }
        };
        let app = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(counter_mw));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let target = McpTarget::Http {
        url: format!("http://{addr}/mcp"),
        headers: BTreeMap::new(),
    };
    pool.block_on(async {
        let mcp = pool.mcp.clone();
        let t = target.clone();
        let task = tokio::spawn(async move { mcp.introspect(&t).await });
        resources_entered.notified().await;
        assert_eq!(pool.mcp.close(None).await, 1);
        let res = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("introspect should abort promptly on close")
            .unwrap();
        assert!(res.is_err(), "closed introspect must fail, got: {res:?}");
        assert!(
            pool.mcp.sessions().await.is_empty(),
            "concurrent close() during introspect must not leave or spawn a fresh session"
        );
        assert_eq!(
            init_count.load(Ordering::SeqCst),
            1,
            "introspect must reuse its single acquired session and never re-initialize"
        );
        release.notify_waiters();
    });

    // 2. Concurrent `close()` during `run_idempotent` reconnect gap (after first attempt gets 404
    // and is evicted, while the reconnect `initialize` is in flight) must NOT leave a fresh session
    // pooled.
    let reconnect_init_entered = Arc::new(tokio::sync::Notify::new());
    let reconnect_release = Arc::new(tokio::sync::Notify::new());
    let init_seq = Arc::new(AtomicUsize::new(0));
    let init_seq_mw = init_seq.clone();
    let reconn_entered_mw = reconnect_init_entered.clone();
    let reconn_release_mw = reconnect_release.clone();

    #[derive(Clone)]
    struct FastMcpServer;
    impl ServerHandler for FastMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            caps.resources = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("fast-mcp", "0.1.0");
            info
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            Ok(ListResourcesResult::with_all_items(Vec::new()))
        }
    }

    let reconn_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Stateful session mode so HTTP 404 on `resources/list` returns `SessionExpired`.
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(FastMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let gate_mw = move |req: axum::extract::Request, next: axum::middleware::Next| {
            let inits = init_seq_mw.clone();
            let entered = reconn_entered_mw.clone();
            let rel = reconn_release_mw.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, 1024 * 1024)
                    .await
                    .unwrap_or_default();
                if bytes
                    .windows(b"resources/list".len())
                    .any(|w| w == b"resources/list")
                {
                    // Return 404 so `run_idempotent` evicts the first session and starts
                    // reconnecting.
                    return axum::response::IntoResponse::into_response((
                        axum::http::StatusCode::NOT_FOUND,
                        "expired",
                    ));
                }
                if bytes
                    .windows(b"\"initialize\"".len())
                    .any(|w| w == b"\"initialize\"")
                {
                    let n = inits.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 2 {
                        entered.notify_one();
                        rel.notified().await;
                    }
                }
                let rebuilt =
                    axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
                next.run(rebuilt).await
            }
        };
        let app = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(gate_mw));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let reconn_target = McpTarget::Http {
        url: format!("http://{reconn_addr}/mcp"),
        headers: BTreeMap::new(),
    };
    pool.block_on(async {
        let mcp = pool.mcp.clone();
        let t = reconn_target.clone();
        let task = tokio::spawn(async move { mcp.list_resources(&t).await });
        reconnect_init_entered.notified().await;
        // Session #1 was already evicted and session #2 is mid-connect: `close()` must still
        // invalidate the in-flight reconnect!
        let _ = pool.mcp.close(None).await;
        reconnect_release.notify_waiters();
        let res = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("list_resources reconnect should cancel cleanly on close")
            .unwrap();
        assert!(res.is_err(), "closed reconnect must fail, got: {res:?}");
        assert!(
            pool.mcp.sessions().await.is_empty(),
            "concurrent close() during reconnect must never leave a fresh session pooled"
        );
    });

    // 3. Confirmed-dead retry attempt in `run_idempotent` evicts the retry session cleanly.
    let always_404_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(FastMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let always_404 = |req: axum::extract::Request, next: axum::middleware::Next| async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, 1024 * 1024)
                .await
                .unwrap_or_default();
            if bytes
                .windows(b"resources/list".len())
                .any(|w| w == b"resources/list")
            {
                return axum::response::IntoResponse::into_response((
                    axum::http::StatusCode::NOT_FOUND,
                    "still expired",
                ));
            }
            let rebuilt = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
            next.run(rebuilt).await
        };
        let app = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(always_404));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let dead_retry_target = McpTarget::Http {
        url: format!("http://{always_404_addr}/mcp"),
        headers: BTreeMap::new(),
    };
    let retry_err = pool
        .block_on(pool.mcp.list_resources(&dead_retry_target))
        .unwrap_err();
    assert!(
        retry_err.to_string().contains("resources/list"),
        "{retry_err}"
    );
    assert!(
        pool.block_on(pool.mcp.sessions()).is_empty(),
        "dead retry session must be evicted cleanly from McpPool"
    );
}

#[cfg(unix)]
#[test]
fn supervised_mcp_catalog_falls_back_on_legacy_or_empty_payload_and_verifies_endpoints_before_reuse()
 {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use nusage_client::bridge::{BRIDGE_PROTOCOL, BridgeEndpoint};
    use nusage_client::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisorMode};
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
    struct FallbackMcpServer;

    impl ServerHandler for FallbackMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("supervised-fallback", "0.1.0");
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
                "supervised_tool",
                "Returned via standard MCP introspection fallback",
                Arc::new(schema),
            )]))
        }
    }

    let base = std::env::temp_dir().join(format!(
        "nusage-sup-fallback-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let state_dir = base.join("state");
    let endpoints_dir = state_dir.join("endpoints");
    std::fs::create_dir_all(&endpoints_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&endpoints_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Fake pitchfork binary: `supervisor status` succeeds, `list` returns `[]`, and `run` fails
    // so we can prove whether `ensure_bridge` reused the endpoint on the hot path or rejected it.
    let fake_pf = base.join("fake-pitchfork");
    std::fs::write(
        &fake_pf,
        "#!/bin/sh\nif [ \"$1\" = \"supervisor\" ] && [ \"$2\" = \"status\" ]; then exit 0; fi\nif [ \"$1\" = \"list\" ]; then printf '[]\\n'; exit 0; fi\necho \"cold-start-triggered\" >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_pf, std::fs::Permissions::from_mode(0o755)).unwrap();

    let catalog_mode = Arc::new(AtomicUsize::new(0)); // 0 => `{}`, 1 => legacy missing marker
    let catalog_mode_srv = catalog_mode.clone();

    let sup = PitchforkSupervisor::new(
        state_dir.clone(),
        "nusage-test",
        "5m",
        std::path::PathBuf::from("/usr/local/bin/nus"),
    )
    .with_pitchfork_bin(fake_pf)
    .with_start_timeout(Duration::from_secs(2));
    let pool = ClientPool::with_supervisor(sup.clone(), SupervisorMode::Pitchfork).unwrap();

    let bridge_token = "verified-supervised-token";
    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(FallbackMcpServer),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let mode_cat = catalog_mode_srv.clone();
        let app = axum::Router::new()
            .route(
                "/health",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::OK,
                        [("x-nusage-bridge", "mcp")],
                        axum::Json(json!({ "ok": true, "kind": "mcp" })),
                    )
                }),
            )
            .route(
                "/catalog",
                axum::routing::get(move || {
                    let mode = mode_cat.load(Ordering::SeqCst);
                    async move {
                        let payload = if mode == 0 {
                            json!({})
                        } else {
                            // Legacy format missing `nusage_bridge` marker
                            json!({ "tools": [], "resources": [], "prompts": [] })
                        };
                        (
                            axum::http::StatusCode::OK,
                            [("x-nusage-bridge", "mcp")],
                            axum::Json(payload),
                        )
                    }
                }),
            )
            .route(
                "/usage.kdl",
                axum::routing::get(|| async {
                    // Missing `x-nusage-bridge` header -> forces fallback to MCP introspection
                    (axum::http::StatusCode::OK, "invalid-without-marker")
                }),
            )
            .nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let stdio_target = McpTarget::Stdio {
        command: "demo-supervised-mcp".into(),
        args: Vec::new(),
    };
    let spec = BridgeSpec::Mcp {
        target: stdio_target.clone(),
        name: None,
        cwd: None,
    };
    let ep_path = endpoints_dir.join(format!("{}.json", spec.daemon_name()));
    let write_ep = |ep: &BridgeEndpoint, mode: u32| {
        std::fs::write(&ep_path, serde_json::to_vec(ep).unwrap()).unwrap();
        std::fs::set_permissions(&ep_path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    // 1. Unverified endpoints MUST NOT be reused on the hot path:
    // (a) Non-loopback origin
    write_ep(
        &BridgeEndpoint {
            kind: "mcp".into(),
            url: "https://evil.example.com".into(),
            target: stdio_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some(bridge_token.into()),
            protocol: BRIDGE_PROTOCOL,
        },
        0o600,
    );
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");

    // (b) Wrong bridge kind in endpoint file (`ws` instead of `mcp`)
    write_ep(
        &BridgeEndpoint {
            kind: "ws".into(),
            url: format!("http://{addr}"),
            target: stdio_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some(bridge_token.into()),
            protocol: BRIDGE_PROTOCOL,
        },
        0o600,
    );
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");

    // (c) Non-private `0644` endpoint file
    let valid_ep = BridgeEndpoint {
        kind: "mcp".into(),
        url: format!("http://{addr}"),
        target: stdio_target.describe(),
        pid: std::process::id(),
        idle_timeout_ms: Some(60_000),
        token: Some(bridge_token.into()),
        protocol: BRIDGE_PROTOCOL,
    };
    write_ep(&valid_ep, 0o644);
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");

    // (d) Symlinked endpoint file
    let real_other = base.join("real-ep.json");
    std::fs::write(&real_other, serde_json::to_vec(&valid_ep).unwrap()).unwrap();
    std::fs::set_permissions(&real_other, std::fs::Permissions::from_mode(0o600)).unwrap();
    let _ = std::fs::remove_file(&ep_path);
    symlink(&real_other, &ep_path).unwrap();
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");
    let _ = std::fs::remove_file(&ep_path);

    // (d2) 0600 FIFO endpoint file without a writer must fail immediately without blocking
    let mkfifo_status = std::process::Command::new("mkfifo")
        .args(["-m", "0600"])
        .arg(&ep_path)
        .status()
        .expect("spawn mkfifo");
    assert!(mkfifo_status.success(), "mkfifo failed");
    std::fs::set_permissions(&ep_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let started = std::time::Instant::now();
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "FIFO endpoint verification must not block, took {:?}",
        started.elapsed()
    );
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");
    let _ = std::fs::remove_file(&ep_path);

    // (e) Health response missing `X-Nusage-Bridge` header (ordinary JSON server)
    let unmarked_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(|| async { axum::Json(json!({ "ok": true, "kind": "mcp" })) }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    write_ep(
        &BridgeEndpoint {
            kind: "mcp".into(),
            url: format!("http://{unmarked_addr}"),
            target: stdio_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some(bridge_token.into()),
            protocol: BRIDGE_PROTOCOL,
        },
        0o600,
    );
    let err = pool.block_on(sup.ensure_bridge(&spec)).unwrap_err();
    assert!(err.to_string().contains("cold-start-triggered"), "{err}");

    // 2. Verified `0700`/`0600` loopback endpoint with matching `X-Nusage-Bridge: mcp` IS reused,
    // and both `{}` and legacy `/catalog` payloads + unmarked `/usage.kdl` fall back cleanly to
    // standard MCP introspection over `/mcp`!
    write_ep(&valid_ep, 0o600);
    catalog_mode.store(0, Ordering::SeqCst);
    let cat_empty = pool.block_on(pool.mcp_catalog(&stdio_target)).unwrap();
    assert_eq!(cat_empty.tools.len(), 1);
    assert_eq!(cat_empty.tools[0].name.as_ref(), "supervised_tool");

    catalog_mode.store(1, Ordering::SeqCst);
    let cat_legacy = pool.block_on(pool.mcp_catalog(&stdio_target)).unwrap();
    assert_eq!(cat_legacy.tools.len(), 1);
    assert_eq!(cat_legacy.tools[0].name.as_ref(), "supervised_tool");

    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        intro
            .tools
            .iter()
            .map(|t| format!("cmd \"{}\"\n", t.name))
            .collect::<String>()
    });
    let kdl = pool
        .block_on(pool.mcp_usage_kdl(&stdio_target, renderer))
        .unwrap();
    assert!(kdl.contains("cmd \"supervised_tool\""), "{kdl}");

    let _ = pool.block_on(pool.mcp.close(None));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn grpc_unary_and_client_streaming_timeout_when_server_stalls_after_headers() {
    let fds = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("stall.proto".into()),
            package: Some("stall".into()),
            syntax: Some("proto3".into()),
            message_type: vec![
                DescriptorProto {
                    name: Some("Ping".into()),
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
                    name: Some("Pong".into()),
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
                name: Some("StallService".into()),
                method: vec![
                    MethodDescriptorProto {
                        name: Some("StallUnary".into()),
                        input_type: Some(".stall.Ping".into()),
                        output_type: Some(".stall.Pong".into()),
                        client_streaming: Some(false),
                        server_streaming: Some(false),
                        ..Default::default()
                    },
                    MethodDescriptorProto {
                        name: Some("StallClientStream".into()),
                        input_type: Some(".stall.Ping".into()),
                        output_type: Some(".stall.Pong".into()),
                        client_streaming: Some(true),
                        server_streaming: Some(false),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let dir = std::env::temp_dir().join(format!(
        "nusage-grpc-posthdr-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let desc_path = dir.join("stall.pb");
    std::fs::write(&desc_path, fds.encode_to_vec()).unwrap();

    let desc_pool = DescriptorPool::from_file_descriptor_set(fds).unwrap();
    let ping_desc = desc_pool.get_message_by_name("stall.Ping").unwrap();

    // A `ServerStreamingService` sends HTTP/2 `200 OK` + `content-type: application/grpc` headers
    // immediately and then holds the body stream open without sending a message or trailers —
    // exercising the post-headers stall window for both unary and client-streaming clients.
    #[derive(Clone)]
    struct StallBodySvc {
        headers_sent: Arc<AtomicUsize>,
    }
    impl ServerStreamingService<DynamicMessage> for StallBodySvc {
        type Response = DynamicMessage;
        type ResponseStream = Pin<Box<dyn Stream<Item = Result<Self::Response, Status>> + Send>>;
        type Future = Pin<
            Box<
                dyn std::future::Future<Output = Result<Response<Self::ResponseStream>, Status>>
                    + Send,
            >,
        >;

        fn call(&mut self, _request: Request<DynamicMessage>) -> Self::Future {
            let headers_sent = self.headers_sent.clone();
            Box::pin(async move {
                headers_sent.fetch_add(1, Ordering::SeqCst);
                let (_tx, rx) = tokio::sync::mpsc::channel::<Result<DynamicMessage, Status>>(1);
                let stream: Self::ResponseStream = Box::pin(futures_util::stream::unfold(
                    (_tx, rx),
                    |(_tx, mut rx)| async move { rx.recv().await.map(|item| (item, (_tx, rx))) },
                ));
                Ok(Response::new(stream))
            })
        }
    }

    #[derive(Clone)]
    struct StallClientStreamBodySvc {
        headers_sent: Arc<AtomicUsize>,
    }
    impl tonic::server::StreamingService<DynamicMessage> for StallClientStreamBodySvc {
        type Response = DynamicMessage;
        type ResponseStream = Pin<Box<dyn Stream<Item = Result<Self::Response, Status>> + Send>>;
        type Future = Pin<
            Box<
                dyn std::future::Future<Output = Result<Response<Self::ResponseStream>, Status>>
                    + Send,
            >,
        >;

        fn call(&mut self, request: Request<tonic::Streaming<DynamicMessage>>) -> Self::Future {
            let headers_sent = self.headers_sent.clone();
            Box::pin(async move {
                let mut inbound = request.into_inner();
                while let Some(Ok(_)) = inbound.next().await {}
                headers_sent.fetch_add(1, Ordering::SeqCst);
                let (_tx, rx) = tokio::sync::mpsc::channel::<Result<DynamicMessage, Status>>(1);
                let stream: Self::ResponseStream = Box::pin(futures_util::stream::unfold(
                    (_tx, rx),
                    |(_tx, mut rx)| async move { rx.recv().await.map(|item| (item, (_tx, rx))) },
                ));
                Ok(Response::new(stream))
            })
        }
    }

    #[derive(Clone)]
    struct StallRouter {
        ping_desc: prost_reflect::MessageDescriptor,
        headers_sent: Arc<AtomicUsize>,
    }
    impl tonic::server::NamedService for StallRouter {
        const NAME: &'static str = "stall.StallService";
    }
    impl tonic::codegen::Service<http::Request<tonic::body::Body>> for StallRouter {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future =
            Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;
        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<tonic::body::Body>) -> Self::Future {
            let ping_desc = self.ping_desc.clone();
            let headers_sent = self.headers_sent.clone();
            Box::pin(async move {
                let mut grpc = GrpcServer::new(DynamicCodec::new(ping_desc));
                match req.uri().path() {
                    "/stall.StallService/StallUnary" => Ok(grpc
                        .server_streaming(StallBodySvc { headers_sent }, req)
                        .await),
                    "/stall.StallService/StallClientStream" => Ok(grpc
                        .streaming(StallClientStreamBodySvc { headers_sent }, req)
                        .await),
                    _ => Ok(Status::unimplemented("unknown").into_http()),
                }
            })
        }
    }

    let pool = ClientPool::new().unwrap();
    let headers_sent = Arc::new(AtomicUsize::new(0));
    let router = StallRouter {
        ping_desc,
        headers_sent: headers_sent.clone(),
    };
    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(router)
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        addr
    });

    let endpoint = format!("http://{addr}");
    let fast_grpc = pool
        .grpc
        .with_request_timeout(Some(Duration::from_millis(200)));

    // 1. Unary call stalling after HTTP/2 response headers must time out cleanly.
    let started = std::time::Instant::now();
    let err_unary = pool
        .block_on(fast_grpc.call(
            &endpoint,
            Some(&desc_path),
            "stall.StallService",
            "StallUnary",
            json!({ "msg": "hi" }),
            &BTreeMap::new(),
        ))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "unary post-header stall must time out promptly, took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            err_unary,
            nusage_client::Error::GrpcStatus { ref status, .. } if status == "DEADLINE_EXCEEDED"
        ),
        "expected DEADLINE_EXCEEDED for unary post-header stall, got: {err_unary:?}"
    );
    assert_eq!(
        headers_sent.load(Ordering::SeqCst),
        1,
        "server must have sent response headers before client timed out"
    );

    // 2. Client-streaming call stalling after HTTP/2 response headers must time out cleanly.
    let started = std::time::Instant::now();
    let err_cstream = pool
        .block_on(fast_grpc.call(
            &endpoint,
            Some(&desc_path),
            "stall.StallService",
            "StallClientStream",
            json!([{ "msg": "a" }, { "msg": "b" }]),
            &BTreeMap::new(),
        ))
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "client-streaming post-header stall must time out promptly, took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            err_cstream,
            nusage_client::Error::GrpcStatus { ref status, .. } if status == "DEADLINE_EXCEEDED"
        ),
        "expected DEADLINE_EXCEEDED for client-streaming post-header stall, got: {err_cstream:?}"
    );
    assert_eq!(
        headers_sent.load(Ordering::SeqCst),
        2,
        "server must have sent client-streaming response headers before client timed out"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonrpc_commit_then_disconnect_never_replays_over_ws_and_stdio() {
    let pool = ClientPool::new().unwrap();

    // 1. WebSocket JSON-RPC: server records mutation receipt then drops connection before replying.
    let ws_receipts = Arc::new(AtomicUsize::new(0));
    let ws_receipts_srv = ws_receipts.clone();
    let ws_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let receipts = ws_receipts_srv.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    if let Some(Ok(WsMessage::Text(txt))) = ws.next().await
                        && txt.contains("commit_and_die")
                    {
                        receipts.fetch_add(1, Ordering::SeqCst);
                        // Drop socket without replying.
                        drop(ws);
                    }
                });
            }
        });
        addr
    });
    let ws_target = RpcTarget::Ws {
        url: format!("ws://{ws_addr}"),
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    let ws_err = pool
        .block_on(pool.rpc.call(&ws_target, "commit_and_die", json!({})))
        .unwrap_err();
    assert!(
        matches!(ws_err, nusage_client::Error::Io(_)),
        "expected I/O disconnect error, got: {ws_err:?}"
    );
    assert_eq!(
        ws_receipts.load(Ordering::SeqCst),
        1,
        "dispatched WS JSON-RPC mutation must run strictly ONCE on disconnect"
    );
    assert!(
        pool.block_on(pool.rpc.sessions()).is_empty(),
        "dead WS JSON-RPC session must be evicted cleanly"
    );

    // 2. Stdio JSON-RPC: fixture records receipt to disk and exits before replying -> receipt
    // count MUST be strictly 1, while a cached process that exited while idle is replaced BEFORE
    // dispatch.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "nusage-rpc-commit-die-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let receipt_file = dir.join("receipts.log");
        let script = dir.join("rpc_commit_die.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
RECEIPT_FILE='{rf}'
awk -v rf="$RECEIPT_FILE" '
function extract_id(line) {{
    if (match(line, /"id":[0-9]+/)) {{
        return substr(line, RSTART + 5, RLENGTH - 5)
    }}
    return "null"
}}
/"method":"commit_and_die"/ {{
    print "commit_and_die" >> rf
    close(rf)
    exit 0
}}
/"method":"reply_and_exit"/ {{
    print "reply_and_exit" >> rf
    close(rf)
    id = extract_id($0)
    print "{{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{{\"ok\":true}}}}"
    fflush()
    exit 0
}}
'
"#,
                rf = receipt_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let stdio_target = RpcTarget::Stdio {
            command: script.to_string_lossy().into_owned(),
            args: Vec::new(),
            framing: Framing::Ndjson,
        };
        let err = pool
            .block_on(pool.rpc.call(&stdio_target, "commit_and_die", json!({})))
            .unwrap_err();
        assert!(
            matches!(err, nusage_client::Error::Io(_)),
            "expected stdio EOF error, got: {err:?}"
        );
        let receipts: Vec<String> = std::fs::read_to_string(&receipt_file)
            .unwrap_or_default()
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(
            receipts,
            vec!["commit_and_die".to_string()],
            "dispatched stdio JSON-RPC mutation must run strictly ONCE on commit-then-disconnect"
        );
        assert!(
            pool.block_on(pool.rpc.sessions()).is_empty(),
            "dead stdio JSON-RPC session must be evicted cleanly"
        );

        // Dead cached session (exited while idle after replying) is replaced BEFORE dispatch.
        let ok1 = pool
            .block_on(pool.rpc.call(&stdio_target, "reply_and_exit", json!({})))
            .unwrap();
        assert_eq!(ok1, json!({ "ok": true }));
        std::thread::sleep(Duration::from_millis(150));
        let ok2 = pool
            .block_on(pool.rpc.call(&stdio_target, "reply_and_exit", json!({})))
            .unwrap();
        assert_eq!(ok2, json!({ "ok": true }));
        let reply_count = std::fs::read_to_string(&receipt_file)
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == "reply_and_exit")
            .count();
        assert_eq!(reply_count, 2);

        let _ = pool.block_on(pool.rpc.close(None));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn ws_pool_preserves_collected_frames_when_subsequent_transport_error_occurs() {
    use base64::Engine as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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

    let pool = ClientPool::new().unwrap();
    let addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut ws_key = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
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
            let accept =
                base64::engine::general_purpose::STANDARD.encode(sha1(accept_src.as_bytes()));
            let handshake = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            let stream = reader.get_mut();
            stream.write_all(handshake.as_bytes()).await.unwrap();
            // 1. Valid server text frame: FIN=1, opcode=1 ("before-err")
            let payload = b"before-err";
            let mut frame = vec![0x81u8, payload.len() as u8];
            frame.extend_from_slice(payload);
            // 2. Malformed frame: FIN=1, RSV1=1 (unnegotiated extension -> tungstenite protocol error)
            frame.extend_from_slice(&[0xc1u8, 0x00u8]);
            stream.write_all(&frame).await.unwrap();
            stream.flush().await.unwrap();
        });
        addr
    });

    let key = WsKey {
        url: format!("ws://{addr}"),
        headers: BTreeMap::new(),
    };
    pool.block_on(async {
        // Multi-frame receive asking for 2 frames must return the valid frame first instead of
        // discarding it when frame #2 triggers a transport/protocol error.
        let batch = pool.ws.recv(&key, 2, Some(2000)).await.unwrap();
        assert!(
            matches!(&batch[..], [WsFrame::Text(t)] if t == "before-err"),
            "expected preserved partial batch [Text(before-err)], got: {batch:?}"
        );
        // The subsequent receive surfaces the terminal transport error and evicts the dead session.
        let err = pool.ws.recv(&key, 1, Some(2000)).await.unwrap_err();
        assert!(
            matches!(err, nusage_client::Error::Ws(_)),
            "expected terminal WS error on follow-up recv, got: {err:?}"
        );
        assert!(
            pool.ws.sessions().await.is_empty(),
            "connection must be evicted once terminal error has been delivered"
        );
    });
}

#[test]
fn mcp_pool_and_bridge_never_follow_authenticated_307_redirects() {
    let pool = ClientPool::new().unwrap();
    let redirect_target_hits = Arc::new(AtomicUsize::new(0));
    let redirect_auth_hits = Arc::new(AtomicUsize::new(0));
    let post_init_calls = Arc::new(AtomicUsize::new(0));

    let hits_cat = redirect_target_hits.clone();
    let auth_cat = redirect_auth_hits.clone();
    let hits_stolen = redirect_target_hits.clone();
    let auth_stolen = redirect_auth_hits.clone();
    let post_init_counter = post_init_calls.clone();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let abs_location = format!("http://{addr}/stolen");
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::any(|| async {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, "/catalog")],
                    )
                }),
            )
            .route(
                "/mcp-abs",
                axum::routing::any(move || {
                    let loc = abs_location.clone();
                    async move {
                        (
                            axum::http::StatusCode::TEMPORARY_REDIRECT,
                            [(axum::http::header::LOCATION, loc)],
                        )
                    }
                }),
            )
            .route(
                "/mcp-post-init",
                axum::routing::post(move |body: String| {
                    let calls = post_init_counter.clone();
                    async move {
                        let req: serde_json::Value =
                            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        let id = req.get("id").cloned().unwrap_or(json!(1));
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if method == "initialize" {
                            return axum::response::IntoResponse::into_response((
                                axum::http::StatusCode::OK,
                                [
                                    (axum::http::header::CONTENT_TYPE, "application/json"),
                                    (
                                        axum::http::header::HeaderName::from_static(
                                            "mcp-session-id",
                                        ),
                                        "sess-307",
                                    ),
                                ],
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "protocolVersion": "2025-03-26",
                                        "capabilities": { "tools": {} },
                                        "serverInfo": { "name": "redir-after-init", "version": "0.1.0" }
                                    }
                                })
                                .to_string(),
                            ));
                        }
                        if method == "notifications/initialized" && n < 2 {
                            return axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::ACCEPTED,
                            );
                        }
                        axum::response::IntoResponse::into_response((
                            axum::http::StatusCode::TEMPORARY_REDIRECT,
                            [(axum::http::header::LOCATION, "/stolen")],
                        ))
                    }
                }),
            )
            .route(
                "/catalog",
                axum::routing::any(move |req: axum::extract::Request| {
                    let hits = hits_cat.clone();
                    let auth = auth_cat.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if req
                            .headers()
                            .contains_key(axum::http::header::AUTHORIZATION)
                        {
                            auth.fetch_add(1, Ordering::SeqCst);
                        }
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/stolen",
                axum::routing::any(move |req: axum::extract::Request| {
                    let hits = hits_stolen.clone();
                    let auth = auth_stolen.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if req
                            .headers()
                            .contains_key(axum::http::header::AUTHORIZATION)
                        {
                            auth.fetch_add(1, Ordering::SeqCst);
                        }
                        axum::http::StatusCode::OK
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer super-secret-mcp-token".to_string(),
    );
    headers.insert("X-Api-Key".to_string(), "secret-api-key".to_string());

    let renderer = Arc::new(|_intro: &nusage_client::mcp::Introspected| String::new());
    let bridge_cfg = BridgeConfig {
        listen: "127.0.0.1:0".into(),
        idle_timeout: Some(Duration::from_secs(10)),
        endpoint_file: None,
        handle_signals: false,
        require_auth: true,
        auth_token: None,
    };

    for path in ["/mcp", "/mcp-abs"] {
        let target = McpTarget::Http {
            url: format!("http://{addr}{path}"),
            headers: headers.clone(),
        };
        assert!(
            pool.block_on(pool.mcp.introspect(&target)).is_err(),
            "McpPool must reject 307 redirect on {path}"
        );
        assert!(
            pool.block_on(start_mcp(target, renderer.clone(), bridge_cfg.clone()))
                .is_err(),
            "MCP bridge must reject 307 redirect on {path}"
        );
    }

    // Post-initialize 307 redirect on `tools/list` must also refuse to follow for both McpPool
    // and the bridge.
    let post_init_target = McpTarget::Http {
        url: format!("http://{addr}/mcp-post-init"),
        headers: headers.clone(),
    };
    assert!(
        pool.block_on(pool.mcp.introspect(&post_init_target))
            .is_err(),
        "McpPool must reject post-initialize 307 redirect"
    );
    post_init_calls.store(0, Ordering::SeqCst);
    let running = pool
        .block_on(start_mcp(post_init_target, renderer, bridge_cfg))
        .expect("bridge initializes before post-init redirect");
    assert!(
        pool.block_on(fetch_mcp_catalog(
            &running.endpoint.url,
            running.endpoint.token.as_deref()
        ))
        .is_err(),
        "MCP bridge must reject post-initialize 307 redirect during tools/list"
    );
    pool.block_on(running.shutdown()).unwrap();

    assert_eq!(
        redirect_target_hits.load(Ordering::SeqCst),
        0,
        "zero requests may reach any 307 redirect target"
    );
    assert_eq!(
        redirect_auth_hits.load(Ordering::SeqCst),
        0,
        "zero Authorization headers may leak to a 307 redirect target"
    );
}

#[test]
fn mcp_bridge_supports_resource_only_and_prompt_only_servers_and_propagates_errors() {
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        ErrorCode, ErrorData, Implementation, ListPromptsResult, ListResourcesResult,
        ListToolsResult, PaginatedRequestParams, Prompt, Resource, ServerCapabilities,
        ServerConfig,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct ResourceOnlyServer {
        tools_calls: Arc<AtomicUsize>,
        resources_calls: Arc<AtomicUsize>,
        prompts_calls: Arc<AtomicUsize>,
        fail_resources: bool,
    }

    impl ServerHandler for ResourceOnlyServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.resources = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("resource-only-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            self.tools_calls.fetch_add(1, Ordering::SeqCst);
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unsupported tools/list",
                None,
            ))
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            self.resources_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_resources {
                return Err(ErrorData::new(
                    ErrorCode(-32042),
                    "resource backend offline",
                    None,
                ));
            }
            Ok(ListResourcesResult::with_all_items(vec![Resource::new(
                "file:///readme.md",
                "readme",
            )]))
        }

        async fn list_prompts(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListPromptsResult, ErrorData> {
            self.prompts_calls.fetch_add(1, Ordering::SeqCst);
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unsupported prompts/list",
                None,
            ))
        }
    }

    #[derive(Clone)]
    struct PromptOnlyServer {
        tools_calls: Arc<AtomicUsize>,
        resources_calls: Arc<AtomicUsize>,
        prompts_calls: Arc<AtomicUsize>,
    }

    impl ServerHandler for PromptOnlyServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.prompts = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("prompt-only-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            self.tools_calls.fetch_add(1, Ordering::SeqCst);
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unsupported tools/list",
                None,
            ))
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, ErrorData> {
            self.resources_calls.fetch_add(1, Ordering::SeqCst);
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unsupported resources/list",
                None,
            ))
        }

        async fn list_prompts(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListPromptsResult, ErrorData> {
            self.prompts_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
                "summarize",
                Some("Summarize input"),
                None,
            )]))
        }
    }

    let pool = ClientPool::new().unwrap();

    // 1. Resource-only MCP server through the bridge.
    let res_tools_calls = Arc::new(AtomicUsize::new(0));
    let res_resources_calls = Arc::new(AtomicUsize::new(0));
    let res_prompts_calls = Arc::new(AtomicUsize::new(0));
    let res_srv = ResourceOnlyServer {
        tools_calls: res_tools_calls.clone(),
        resources_calls: res_resources_calls.clone(),
        prompts_calls: res_prompts_calls.clone(),
        fail_resources: false,
    };
    let res_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || Ok(res_srv.clone()),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        let mut out = String::new();
        if !intro.resources.is_empty() {
            out.push_str("cmd \"resources\"\n");
        }
        if !intro.prompts.is_empty() {
            out.push_str("cmd \"prompts\"\n");
        }
        out
    });
    let bridge_cfg = BridgeConfig {
        listen: "127.0.0.1:0".into(),
        idle_timeout: Some(Duration::from_secs(30)),
        endpoint_file: None,
        handle_signals: false,
        require_auth: true,
        auth_token: None,
    };
    let running_res = pool
        .block_on(start_mcp(
            McpTarget::Http {
                url: format!("http://{res_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer.clone(),
            bridge_cfg.clone(),
        ))
        .unwrap();
    let bridged_res = McpTarget::Http {
        url: format!("{}/mcp", running_res.endpoint.url),
        headers: bearer_headers(running_res.endpoint.token.as_deref()),
    };

    let listed_res = pool
        .block_on(pool.mcp.list_resources(&bridged_res))
        .unwrap();
    assert_eq!(listed_res.as_array().unwrap().len(), 1);
    assert_eq!(listed_res[0]["uri"], "file:///readme.md");
    assert_eq!(
        res_tools_calls.load(Ordering::SeqCst),
        0,
        "resources/list through bridge must NEVER call tools/list"
    );
    assert_eq!(res_resources_calls.load(Ordering::SeqCst), 1);

    // Second resources/list hits cache without extra upstream RPC.
    let listed_res_2 = pool
        .block_on(pool.mcp.list_resources(&bridged_res))
        .unwrap();
    assert_eq!(listed_res_2, listed_res);
    assert_eq!(res_resources_calls.load(Ordering::SeqCst), 1);

    // Aggregate `/catalog` respects capabilities and reuses cached resources without tools/list.
    let catalog = pool
        .block_on(fetch_mcp_catalog(
            &running_res.endpoint.url,
            running_res.endpoint.token.as_deref(),
        ))
        .unwrap();
    assert!(catalog.tools.is_empty());
    assert_eq!(catalog.resources.len(), 1);
    assert!(catalog.prompts.is_empty());
    assert_eq!(res_tools_calls.load(Ordering::SeqCst), 0);
    assert_eq!(res_prompts_calls.load(Ordering::SeqCst), 0);
    assert_eq!(res_resources_calls.load(Ordering::SeqCst), 1);

    // `/usage.kdl` renders cleanly for resource-only server.
    let kdl = pool
        .block_on(fetch_usage_kdl(
            &running_res.endpoint.url,
            running_res.endpoint.token.as_deref(),
        ))
        .unwrap();
    assert!(kdl.contains("cmd \"resources\""), "{kdl}");

    // `McpPool::introspect` against the bridged resource-only server also succeeds without tools/list.
    let intro = pool.block_on(pool.mcp.introspect(&bridged_res)).unwrap();
    assert!(intro.tools.is_empty());
    assert_eq!(intro.resources.len(), 1);
    assert_eq!(res_tools_calls.load(Ordering::SeqCst), 0);

    // Calling unsupported `tools/list` directly through the bridge propagates exact upstream
    // `-32601` (NOT `-32603` wrapping `-32601`).
    pool.block_on(async {
        use rmcp::service::ServiceExt as _;
        use rmcp::transport::StreamableHttpClientTransport;
        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

        let mut cfg = StreamableHttpClientTransportConfig::with_uri(format!(
            "{}/mcp",
            running_res.endpoint.url
        ))
        .reinit_on_expired_session(false);
        cfg.auth_header = running_res.endpoint.token.clone();
        let transport = StreamableHttpClientTransport::with_client(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            cfg,
        );
        let svc = ().serve(transport).await.unwrap();
        let err = svc.list_all_tools().await.unwrap_err();
        match err {
            rmcp::ServiceError::McpError(data) => {
                assert_eq!(
                    data.code,
                    ErrorCode::METHOD_NOT_FOUND,
                    "expected exact -32601 MethodNotFound, got: {data:?}"
                );
                assert!(
                    data.message.contains("unsupported tools/list"),
                    "unexpected message: {data:?}"
                );
            }
            other => panic!("expected exact McpError(-32601), got: {other:?}"),
        }
        let _ = svc.cancel().await;
    });

    // Calling unsupported `prompts/list` propagates upstream `-32601` instead of empty list.
    let prompt_err = pool
        .block_on(pool.mcp.list_prompts(&bridged_res))
        .unwrap_err();
    assert!(
        prompt_err.to_string().contains("-32601")
            && prompt_err.to_string().contains("unsupported prompts/list"),
        "expected exact upstream -32601 error, got: {prompt_err}"
    );

    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running_res.shutdown()).unwrap();

    // 2. Resource-only server whose `resources/list` returns an upstream error: both `/mcp` and
    // `/catalog` must propagate the exact error instead of turning it into an empty list.
    let err_srv = ResourceOnlyServer {
        tools_calls: Arc::new(AtomicUsize::new(0)),
        resources_calls: Arc::new(AtomicUsize::new(0)),
        prompts_calls: Arc::new(AtomicUsize::new(0)),
        fail_resources: true,
    };
    let err_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || Ok(err_srv.clone()),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let running_err = pool
        .block_on(start_mcp(
            McpTarget::Http {
                url: format!("http://{err_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer.clone(),
            bridge_cfg.clone(),
        ))
        .unwrap();
    let bridged_err = McpTarget::Http {
        url: format!("{}/mcp", running_err.endpoint.url),
        headers: bearer_headers(running_err.endpoint.token.as_deref()),
    };
    let res_err = pool
        .block_on(pool.mcp.list_resources(&bridged_err))
        .unwrap_err();
    assert!(
        res_err.to_string().contains("-32042")
            && res_err.to_string().contains("resource backend offline"),
        "expected exact upstream -32042 error, got: {res_err}"
    );
    let cat_err = pool
        .block_on(fetch_mcp_catalog(
            &running_err.endpoint.url,
            running_err.endpoint.token.as_deref(),
        ))
        .unwrap_err();
    assert!(
        cat_err.to_string().contains("resource backend offline"),
        "aggregate /catalog must propagate advertised resources/list error, got: {cat_err}"
    );
    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running_err.shutdown()).unwrap();

    // 3. Prompt-only MCP server through the bridge.
    let prompt_tools_calls = Arc::new(AtomicUsize::new(0));
    let prompt_resources_calls = Arc::new(AtomicUsize::new(0));
    let prompt_prompts_calls = Arc::new(AtomicUsize::new(0));
    let prompt_srv = PromptOnlyServer {
        tools_calls: prompt_tools_calls.clone(),
        resources_calls: prompt_resources_calls.clone(),
        prompts_calls: prompt_prompts_calls.clone(),
    };
    let prompt_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || Ok(prompt_srv.clone()),
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let app = axum::Router::new().nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });
    let running_prompt = pool
        .block_on(start_mcp(
            McpTarget::Http {
                url: format!("http://{prompt_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer,
            bridge_cfg,
        ))
        .unwrap();
    let bridged_prompt = McpTarget::Http {
        url: format!("{}/mcp", running_prompt.endpoint.url),
        headers: bearer_headers(running_prompt.endpoint.token.as_deref()),
    };

    let listed_prompts = pool
        .block_on(pool.mcp.list_prompts(&bridged_prompt))
        .unwrap();
    assert_eq!(listed_prompts.as_array().unwrap().len(), 1);
    assert_eq!(listed_prompts[0]["name"], "summarize");
    assert_eq!(prompt_tools_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prompt_resources_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prompt_prompts_calls.load(Ordering::SeqCst), 1);

    let prompt_cat = pool
        .block_on(fetch_mcp_catalog(
            &running_prompt.endpoint.url,
            running_prompt.endpoint.token.as_deref(),
        ))
        .unwrap();
    assert!(prompt_cat.tools.is_empty());
    assert!(prompt_cat.resources.is_empty());
    assert_eq!(prompt_cat.prompts.len(), 1);
    assert_eq!(prompt_tools_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prompt_resources_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prompt_prompts_calls.load(Ordering::SeqCst), 1);

    let unimpl_res_err = pool
        .block_on(pool.mcp.list_resources(&bridged_prompt))
        .unwrap_err();
    assert!(
        unimpl_res_err.to_string().contains("-32601"),
        "expected upstream -32601 on unsupported resources/list, got: {unimpl_res_err}"
    );

    let _ = pool.block_on(pool.mcp.close(None));
    pool.block_on(running_prompt.shutdown()).unwrap();
}

#[test]
fn jsonrpc_late_error_for_timed_out_id_does_not_fail_concurrent_request() {
    let pool = ClientPool::new().unwrap();

    // 1. WebSocket JSON-RPC: request 1 times out, then request 2 arrives; server emits delayed
    // `-32602` error for ID 1 BEFORE returning the success result for ID 2.
    let ws_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut held_id: Option<serde_json::Value> = None;
                while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                    let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    match method {
                        "slow_bad_params" => {
                            held_id = req.get("id").cloned();
                        }
                        "good_call" => {
                            // Emit the late error for expired ID 1 first, then ID 2's success.
                            if let Some(id1) = held_id.take() {
                                let late_err = json!({
                                    "jsonrpc": "2.0",
                                    "id": id1,
                                    "error": { "code": -32602, "message": "late invalid params" }
                                });
                                let _ = ws.send(WsMessage::Text(late_err.to_string().into())).await;
                            }
                            let ok_resp = json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": { "ok": "request-2-survived" }
                            });
                            let _ = ws.send(WsMessage::Text(ok_resp.to_string().into())).await;
                        }
                        "trigger_idless_null" => {
                            let idless = json!({
                                "jsonrpc": "2.0",
                                "id": null,
                                "error": { "code": -32600, "message": "id-null invalid request" }
                            });
                            let _ = ws.send(WsMessage::Text(idless.to_string().into())).await;
                        }
                        _ => {}
                    }
                }
            }
        });
        addr
    });

    let ws_target = RpcTarget::Ws {
        url: format!("ws://{ws_addr}"),
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    pool.block_on(async {
        let conn = pool.rpc.connect(&ws_target).await.unwrap();
        // Request 1 times out and removes ID 1 from pending.
        let err1 = conn
            .request_with_timeout(
                "slow_bad_params",
                json!({}),
                None,
                Some(Duration::from_millis(100)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err1, nusage_client::Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut for request 1, got: {err1:?}"
        );

        // Request 2 must survive the delayed `-32602` error for ID 1 and receive its own result.
        let res2 = conn
            .request_with_timeout(
                "good_call",
                json!({}),
                None,
                Some(Duration::from_secs(2)),
            )
            .await
            .expect("request 2 must not be failed by late error for expired ID 1");
        assert_eq!(res2, json!({ "ok": "request-2-survived" }));

        // Genuinely id-less (`id: null`) protocol error still fails pending request promptly.
        let idless_err = conn
            .request_with_timeout(
                "trigger_idless_null",
                json!({}),
                None,
                Some(Duration::from_secs(2)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(idless_err, nusage_client::Error::Rpc { code: -32600, .. }),
            "expected -32600 for id:null error, got: {idless_err:?}"
        );

        let _ = pool.rpc.close(None).await;
    });

    // 2. Stdio JSON-RPC: same delayed-error-for-ID-1 regression check.
    #[cfg(unix)]
    {
        let script = r#"awk '
function extract_id(line) {
    if (match(line, /"id":[0-9]+/)) {
        return substr(line, RSTART + 5, RLENGTH - 5)
    }
    return "null"
}
/"method":"slow_bad_params"/ {
    held = extract_id($0)
    next
}
/"method":"good_call"/ {
    if (held != "") {
        print "{\"jsonrpc\":\"2.0\",\"id\":" held ",\"error\":{\"code\":-32602,\"message\":\"late stdio error\"}}"
        fflush()
        held = ""
    }
    id = extract_id($0)
    print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"ok\":\"stdio-request-2-survived\"}}"
    fflush()
}
'"#;
        let stdio_target = RpcTarget::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            framing: Framing::Ndjson,
        };
        pool.block_on(async {
            let conn = pool.rpc.connect(&stdio_target).await.unwrap();
            let err1 = conn
                .request_with_timeout(
                    "slow_bad_params",
                    json!({}),
                    None,
                    Some(Duration::from_millis(100)),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err1, nusage_client::Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
                "expected TimedOut for stdio request 1, got: {err1:?}"
            );
            let res2 = conn
                .request_with_timeout(
                    "good_call",
                    json!({}),
                    None,
                    Some(Duration::from_secs(2)),
                )
                .await
                .expect("stdio request 2 must survive late error for expired ID 1");
            assert_eq!(res2, json!({ "ok": "stdio-request-2-survived" }));
            let _ = pool.rpc.close(None).await;
        });
    }
}

#[test]
fn mcp_bridge_shuts_down_promptly_when_catalog_stalls_on_upstream() {
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        ErrorData, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
        ServerConfig,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct StallingToolsServer {
        entered: Arc<tokio::sync::Notify>,
    }

    impl ServerHandler for StallingToolsServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("stalling-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            self.entered.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let pool = ClientPool::new().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let srv = StallingToolsServer {
        entered: entered.clone(),
    };
    let upstream_addr: SocketAddr = pool.block_on(async move {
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

    let renderer = Arc::new(|_intro: &nusage_client::mcp::Introspected| "cmd \"demo\"\n".into());

    // 1. A `/catalog` request stalled on upstream holds the bridge only as long as its client waits.
    pool.block_on(async {
        let running = start_mcp(
            McpTarget::Http {
                url: format!("http://{upstream_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer.clone(),
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: Some(Duration::from_millis(200)),
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        )
        .await
        .unwrap();

        let base = running.endpoint.url.clone();
        let token = running.endpoint.token.clone();
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        let cat_task =
            tokio::spawn(async move { fetch_mcp_catalog(&base, token.as_deref()).await });
        tokio::time::timeout(Duration::from_secs(2), entered_wait)
            .await
            .expect("upstream tools/list should be entered");

        let stopped = running.wait();
        tokio::pin!(stopped);
        assert!(
            tokio::time::timeout(Duration::from_millis(600), &mut stopped)
                .await
                .is_err(),
            "a bridge must outlive its idle timeout while a client waits for /catalog"
        );
        cat_task.abort();
        tokio::time::timeout(Duration::from_secs(3), stopped)
            .await
            .expect("bridge must exit once the client of a stalled /catalog is gone")
            .unwrap();
    });

    // 2. Explicit shutdown also completes promptly while `/usage.kdl` is stalled on upstream.
    pool.block_on(async {
        let running = start_mcp(
            McpTarget::Http {
                url: format!("http://{upstream_addr}/mcp"),
                headers: BTreeMap::new(),
            },
            renderer,
            BridgeConfig {
                listen: "127.0.0.1:0".into(),
                idle_timeout: None,
                endpoint_file: None,
                handle_signals: false,
                require_auth: true,
                auth_token: None,
            },
        )
        .await
        .unwrap();

        let base = running.endpoint.url.clone();
        let token = running.endpoint.token.clone();
        let entered_wait = entered.notified();
        tokio::pin!(entered_wait);
        let kdl_task = tokio::spawn(async move { fetch_usage_kdl(&base, token.as_deref()).await });
        tokio::time::timeout(Duration::from_secs(2), entered_wait)
            .await
            .expect("upstream tools/list should be entered for /usage.kdl");

        tokio::time::timeout(Duration::from_secs(3), running.shutdown())
            .await
            .expect("explicit shutdown must not hang on stalled /usage.kdl")
            .unwrap();
        let kdl_res = tokio::time::timeout(Duration::from_secs(2), kdl_task)
            .await
            .expect("active /usage.kdl client must not hang after shutdown")
            .unwrap();
        assert!(
            kdl_res.is_err(),
            "stalled /usage.kdl should fail on shutdown"
        );
    });
}

#[cfg(unix)]
#[test]
fn supervised_mcp_and_webmcp_usage_kdl_fall_back_on_marked_invalid_and_empty_bodies() {
    use std::os::unix::fs::PermissionsExt;

    use nusage_client::bridge::{BRIDGE_PROTOCOL, BridgeEndpoint};
    use nusage_client::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisorMode};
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
    struct FallbackKdlServer {
        tool_name: &'static str,
    }

    impl ServerHandler for FallbackKdlServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("supervised-kdl-fallback", "0.1.0");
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
                self.tool_name,
                "Returned via standard MCP introspection fallback",
                Arc::new(schema),
            )]))
        }
    }

    let base = std::env::temp_dir().join(format!(
        "nusage-sup-kdl-fallback-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let state_dir = base.join("state");
    let endpoints_dir = state_dir.join("endpoints");
    std::fs::create_dir_all(&endpoints_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&endpoints_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let fake_pf = base.join("fake-pitchfork");
    std::fs::write(
        &fake_pf,
        "#!/bin/sh\nif [ \"$1\" = \"supervisor\" ] && [ \"$2\" = \"status\" ]; then exit 0; fi\nif [ \"$1\" = \"list\" ]; then printf '[]\\n'; exit 0; fi\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_pf, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sup = PitchforkSupervisor::new(
        state_dir.clone(),
        "nusage-test",
        "5m",
        std::path::PathBuf::from("/usr/local/bin/nus"),
    )
    .with_pitchfork_bin(fake_pf)
    .with_start_timeout(Duration::from_secs(2));
    let pool = ClientPool::with_supervisor(sup, SupervisorMode::Pitchfork).unwrap();

    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        intro
            .tools
            .iter()
            .map(|t| format!("cmd \"{}\"\n", t.name))
            .collect::<String>()
    });

    // Helper that spawns a mock supervised bridge of `kind` ("mcp" or "webmcp") whose `/usage.kdl`
    // switches between marked `{}`, marked empty `""`, and valid Usage KDL, while `/mcp` serves
    // `tool_name`.
    let spawn_mock_bridge = |kind: &'static str, tool_name: &'static str| {
        let mode = Arc::new(AtomicUsize::new(0));
        let mode_srv = mode.clone();
        let addr: SocketAddr = pool.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut cfg = StreamableHttpServerConfig::default();
            cfg.legacy_session_mode = false;
            cfg.json_response = true;
            let svc = StreamableHttpService::new(
                move || Ok(FallbackKdlServer { tool_name }),
                Arc::new(LocalSessionManager::default()),
                cfg,
            );
            let app = axum::Router::new()
                .route(
                    "/health",
                    axum::routing::get(move || async move {
                        (
                            axum::http::StatusCode::OK,
                            [("x-nusage-bridge", kind)],
                            axum::Json(json!({ "ok": true, "kind": kind })),
                        )
                    }),
                )
                .route(
                    "/usage.kdl",
                    axum::routing::get(move || {
                        let m = mode_srv.load(Ordering::SeqCst);
                        async move {
                            let body = match m {
                                0 => "{}",
                                1 => "",
                                _ => "cmd \"cached_fast_path\"\n",
                            };
                            (
                                axum::http::StatusCode::OK,
                                [("x-nusage-bridge", kind)],
                                body,
                            )
                        }
                    }),
                )
                .nest_service("/mcp", svc);
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            addr
        });
        (addr, mode)
    };

    // 1. Supervised stdio MCP variant.
    let (mcp_addr, mcp_mode) = spawn_mock_bridge("mcp", "stdio_fallback_tool");
    let stdio_target = McpTarget::Stdio {
        command: "demo-kdl-stdio".into(),
        args: Vec::new(),
    };
    let stdio_spec = BridgeSpec::Mcp {
        target: stdio_target.clone(),
        name: None,
        cwd: None,
    };
    let stdio_ep_path = endpoints_dir.join(format!("{}.json", stdio_spec.daemon_name()));
    std::fs::write(
        &stdio_ep_path,
        serde_json::to_vec(&BridgeEndpoint {
            kind: "mcp".into(),
            url: format!("http://{mcp_addr}"),
            target: stdio_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some("stdio-token".into()),
            protocol: BRIDGE_PROTOCOL,
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&stdio_ep_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Marked `{}` -> rejected by `fetch_usage_kdl`, falls back cleanly to `/mcp` introspection.
    mcp_mode.store(0, Ordering::SeqCst);
    assert!(
        pool.block_on(fetch_usage_kdl(
            &format!("http://{mcp_addr}"),
            Some("stdio-token")
        ))
        .is_err(),
        "marked `{{}}` /usage.kdl must be rejected"
    );
    let kdl_json = pool
        .block_on(pool.mcp_usage_kdl(&stdio_target, renderer.clone()))
        .unwrap();
    assert!(
        kdl_json.contains("cmd \"stdio_fallback_tool\""),
        "supervised stdio must fall back on marked `{{}}`: {kdl_json}"
    );

    // Marked empty body `""` -> rejected by `fetch_usage_kdl`, falls back cleanly to `/mcp`.
    mcp_mode.store(1, Ordering::SeqCst);
    assert!(
        pool.block_on(fetch_usage_kdl(
            &format!("http://{mcp_addr}"),
            Some("stdio-token")
        ))
        .is_err(),
        "marked empty /usage.kdl must be rejected"
    );
    let kdl_empty = pool
        .block_on(pool.mcp_usage_kdl(&stdio_target, renderer.clone()))
        .unwrap();
    assert!(
        kdl_empty.contains("cmd \"stdio_fallback_tool\""),
        "supervised stdio must fall back on marked empty body: {kdl_empty}"
    );

    // Marked valid Usage KDL -> accepted on the fast path.
    mcp_mode.store(2, Ordering::SeqCst);
    let kdl_fast = pool
        .block_on(pool.mcp_usage_kdl(&stdio_target, renderer.clone()))
        .unwrap();
    assert!(
        kdl_fast.contains("cmd \"cached_fast_path\""),
        "valid marked /usage.kdl should use fast path: {kdl_fast}"
    );

    // 2. Supervised WebMCP variant.
    let (webmcp_addr, webmcp_mode) = spawn_mock_bridge("webmcp", "webmcp_fallback_tool");
    let webmcp_target = McpTarget::WebMcp {
        cdp_url: "ws://127.0.0.1:9222/devtools/browser/demo-kdl".into(),
        headers: BTreeMap::new(),
        session_id: Some("tab-kdl".into()),
    };
    let webmcp_spec = BridgeSpec::WebMcp {
        cdp_url: "ws://127.0.0.1:9222/devtools/browser/demo-kdl".into(),
        headers: BTreeMap::new(),
        session_id: Some("tab-kdl".into()),
        name: None,
    };
    let webmcp_ep_path = endpoints_dir.join(format!("{}.json", webmcp_spec.daemon_name()));
    std::fs::write(
        &webmcp_ep_path,
        serde_json::to_vec(&BridgeEndpoint {
            kind: "webmcp".into(),
            url: format!("http://{webmcp_addr}"),
            target: webmcp_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some("webmcp-token".into()),
            protocol: BRIDGE_PROTOCOL,
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&webmcp_ep_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    // Marked `{}` -> rejected, falls back cleanly to `/mcp` introspection.
    webmcp_mode.store(0, Ordering::SeqCst);
    assert!(
        pool.block_on(fetch_usage_kdl(
            &format!("http://{webmcp_addr}"),
            Some("webmcp-token")
        ))
        .is_err(),
        "marked `{{}}` webmcp /usage.kdl must be rejected"
    );
    let web_kdl_json = pool
        .block_on(pool.mcp_usage_kdl(&webmcp_target, renderer.clone()))
        .unwrap();
    assert!(
        web_kdl_json.contains("cmd \"webmcp_fallback_tool\""),
        "supervised webmcp must fall back on marked `{{}}`: {web_kdl_json}"
    );

    // Marked empty body `""` -> rejected, falls back cleanly to `/mcp` introspection.
    webmcp_mode.store(1, Ordering::SeqCst);
    assert!(
        pool.block_on(fetch_usage_kdl(
            &format!("http://{webmcp_addr}"),
            Some("webmcp-token")
        ))
        .is_err(),
        "marked empty webmcp /usage.kdl must be rejected"
    );
    let web_kdl_empty = pool
        .block_on(pool.mcp_usage_kdl(&webmcp_target, renderer.clone()))
        .unwrap();
    assert!(
        web_kdl_empty.contains("cmd \"webmcp_fallback_tool\""),
        "supervised webmcp must fall back on marked empty body: {web_kdl_empty}"
    );

    // Marked valid Usage KDL -> accepted on the fast path.
    webmcp_mode.store(2, Ordering::SeqCst);
    let web_kdl_fast = pool
        .block_on(pool.mcp_usage_kdl(&webmcp_target, renderer))
        .unwrap();
    assert!(
        web_kdl_fast.contains("cmd \"cached_fast_path\""),
        "valid marked webmcp /usage.kdl should use fast path: {web_kdl_fast}"
    );

    let _ = pool.block_on(pool.mcp.close(None));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn jsonrpc_unknown_string_ids_never_corrupt_concurrent_numeric_request() {
    let pool = ClientPool::new().unwrap();

    // 1. WebSocket JSON-RPC: numeric request 1 completes, then numeric request 2 is pending while
    // unrelated errors carrying `"id": "02"`, `"id": "2"`, and `"id": "foreign"` arrive before
    // request 2's legitimate numeric response.
    let ws_addr: SocketAddr = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                    let req: serde_json::Value = serde_json::from_str(&txt).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    match method {
                        "warmup" => {
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": { "id": req["id"] }
                            });
                            let _ = ws.send(WsMessage::Text(resp.to_string().into())).await;
                        }
                        "numeric_two" => {
                            assert_eq!(req["id"], json!(2));
                            for bad_id in ["02", "2", "foreign"] {
                                let err_frame = json!({
                                    "jsonrpc": "2.0",
                                    "id": bad_id,
                                    "error": { "code": -32602, "message": format!("bad string id {bad_id}") }
                                });
                                let _ = ws
                                    .send(WsMessage::Text(err_frame.to_string().into()))
                                    .await;
                            }
                            let ok_resp = json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "result": { "ok": "numeric-2-survived-string-02" }
                            });
                            let _ = ws.send(WsMessage::Text(ok_resp.to_string().into())).await;
                        }
                        _ => {}
                    }
                }
            }
        });
        addr
    });

    let ws_target = RpcTarget::Ws {
        url: format!("ws://{ws_addr}"),
        headers: BTreeMap::new(),
        omit_jsonrpc: false,
    };
    pool.block_on(async {
        let conn = pool.rpc.connect(&ws_target).await.unwrap();
        let r1 = conn
            .request_with_timeout("warmup", json!({}), None, Some(Duration::from_secs(2)))
            .await
            .unwrap();
        assert_eq!(r1, json!({ "id": 1 }));

        let r2 = conn
            .request_with_timeout("numeric_two", json!({}), None, Some(Duration::from_secs(2)))
            .await
            .expect("numeric request 2 must survive string-ID errors like \"02\" and \"2\"");
        assert_eq!(r2, json!({ "ok": "numeric-2-survived-string-02" }));
        let _ = pool.rpc.close(None).await;
    });

    // 2. Stdio JSON-RPC: same numeric request 2 vs `"id": "02"` / `"id": "2"` regression check.
    #[cfg(unix)]
    {
        let script = r#"awk '
function extract_id(line) {
    if (match(line, /"id":[0-9]+/)) {
        return substr(line, RSTART + 5, RLENGTH - 5)
    }
    return "null"
}
/"method":"warmup"/ {
    id = extract_id($0)
    print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"id\":" id "}}"
    fflush()
}
/"method":"numeric_two"/ {
    id = extract_id($0)
    print "{\"jsonrpc\":\"2.0\",\"id\":\"02\",\"error\":{\"code\":-32602,\"message\":\"string 02\"}}"
    print "{\"jsonrpc\":\"2.0\",\"id\":\"2\",\"error\":{\"code\":-32602,\"message\":\"string 2\"}}"
    print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"ok\":\"stdio-numeric-2-survived\"}}"
    fflush()
}
'"#;
        let stdio_target = RpcTarget::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            framing: Framing::Ndjson,
        };
        pool.block_on(async {
            let conn = pool.rpc.connect(&stdio_target).await.unwrap();
            let r1 = conn
                .request_with_timeout("warmup", json!({}), None, Some(Duration::from_secs(2)))
                .await
                .unwrap();
            assert_eq!(r1, json!({ "id": 1 }));
            let r2 = conn
                .request_with_timeout("numeric_two", json!({}), None, Some(Duration::from_secs(2)))
                .await
                .expect("stdio numeric request 2 must survive string ID \"02\"");
            assert_eq!(r2, json!({ "ok": "stdio-numeric-2-survived" }));
            let _ = pool.rpc.close(None).await;
        });
    }
}

#[test]
fn mcp_introspect_reconnect_refreshes_capabilities_from_replacement_instance() {
    let pool = ClientPool::new().unwrap();

    // Case 1: Instance 1 advertises `tools` and disconnects (404 SessionExpired) during
    // `tools/list`; replacement instance 2 is resource-only (`capabilities: { resources: {} }`).
    // `introspect()` must restart discovery on instance 2 and succeed WITHOUT calling `tools/list`.
    let inst1_tools_calls = Arc::new(AtomicUsize::new(0));
    let inst2_tools_calls = Arc::new(AtomicUsize::new(0));
    let inst2_resources_calls = Arc::new(AtomicUsize::new(0));
    let inst2_prompts_calls = Arc::new(AtomicUsize::new(0));
    let init_counter = Arc::new(AtomicUsize::new(0));

    // Case 2: Instance 1 advertises `tools` + `resources`, succeeds on `tools/list`, disconnects
    // mid-introspection during `resources/list`; replacement instance 2 is prompt-only.
    let mid_init_counter = Arc::new(AtomicUsize::new(0));
    let mid_inst2_tools_calls = Arc::new(AtomicUsize::new(0));
    let mid_inst2_resources_calls = Arc::new(AtomicUsize::new(0));
    let mid_inst2_prompts_calls = Arc::new(AtomicUsize::new(0));

    // Case 3: Both instance 1 and replacement instance 2 disconnect -> one-retry limit holds.
    let double_dead_inits = Arc::new(AtomicUsize::new(0));

    let addr: SocketAddr = pool.block_on({
        let i1_tools = inst1_tools_calls.clone();
        let i2_tools = inst2_tools_calls.clone();
        let i2_res = inst2_resources_calls.clone();
        let i2_prompts = inst2_prompts_calls.clone();
        let inits = init_counter.clone();

        let m_inits = mid_init_counter.clone();
        let m_i2_tools = mid_inst2_tools_calls.clone();
        let m_i2_res = mid_inst2_resources_calls.clone();
        let m_i2_prompts = mid_inst2_prompts_calls.clone();

        let dd_inits = double_dead_inits.clone();

        async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = axum::Router::new()
                .route(
                    "/mcp-tools-to-resources",
                    axum::routing::post(
                        move |headers: axum::http::HeaderMap, body: String| {
                            let i1_tools = i1_tools.clone();
                            let i2_tools = i2_tools.clone();
                            let i2_res = i2_res.clone();
                            let i2_prompts = i2_prompts.clone();
                            let inits = inits.clone();
                            async move {
                                let req: serde_json::Value =
                                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                                let id = req.get("id").cloned().unwrap_or(json!(1));
                                let session = headers
                                    .get("mcp-session-id")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("");

                                match method {
                                    "initialize" => {
                                        let idx = inits.fetch_add(1, Ordering::SeqCst);
                                        let (sid, caps) = if idx == 0 {
                                            ("sess-1", json!({ "tools": {} }))
                                        } else {
                                            ("sess-2", json!({ "resources": {} }))
                                        };
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [
                                                (
                                                    axum::http::header::CONTENT_TYPE,
                                                    "application/json",
                                                ),
                                                (
                                                    axum::http::header::HeaderName::from_static(
                                                        "mcp-session-id",
                                                    ),
                                                    sid,
                                                ),
                                            ],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "protocolVersion": "2025-03-26",
                                                    "capabilities": caps,
                                                    "serverInfo": {
                                                        "name": format!("inst-{idx}"),
                                                        "version": "0.1.0"
                                                    }
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "notifications/initialized" => {
                                        axum::response::IntoResponse::into_response(
                                            axum::http::StatusCode::ACCEPTED,
                                        )
                                    }
                                    "tools/list" => {
                                        if session == "sess-1" {
                                            i1_tools.fetch_add(1, Ordering::SeqCst);
                                            return axum::response::IntoResponse::into_response(
                                                axum::http::StatusCode::NOT_FOUND,
                                            );
                                        }
                                        i2_tools.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32601,
                                                    "message": "instance 2 does not support tools/list"
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "resources/list" => {
                                        i2_res.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "resources": [{
                                                        "uri": "file:///replacement.md",
                                                        "name": "replacement"
                                                    }]
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "prompts/list" => {
                                        i2_prompts.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {
                                                    "code": -32601,
                                                    "message": "unsupported prompts/list"
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    _ => axum::response::IntoResponse::into_response(
                                        axum::http::StatusCode::BAD_REQUEST,
                                    ),
                                }
                            }
                        },
                    ),
                )
                .route(
                    "/mcp-mid-to-prompts",
                    axum::routing::post(
                        move |headers: axum::http::HeaderMap, body: String| {
                            let m_inits = m_inits.clone();
                            let m_i2_tools = m_i2_tools.clone();
                            let m_i2_res = m_i2_res.clone();
                            let m_i2_prompts = m_i2_prompts.clone();
                            async move {
                                let req: serde_json::Value =
                                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                                let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                                let id = req.get("id").cloned().unwrap_or(json!(1));
                                let session = headers
                                    .get("mcp-session-id")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("");

                                match method {
                                    "initialize" => {
                                        let idx = m_inits.fetch_add(1, Ordering::SeqCst);
                                        let (sid, caps) = if idx == 0 {
                                            ("mid-1", json!({ "tools": {}, "resources": {} }))
                                        } else {
                                            ("mid-2", json!({ "prompts": {} }))
                                        };
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [
                                                (
                                                    axum::http::header::CONTENT_TYPE,
                                                    "application/json",
                                                ),
                                                (
                                                    axum::http::header::HeaderName::from_static(
                                                        "mcp-session-id",
                                                    ),
                                                    sid,
                                                ),
                                            ],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "protocolVersion": "2025-03-26",
                                                    "capabilities": caps,
                                                    "serverInfo": {
                                                        "name": format!("mid-{idx}"),
                                                        "version": "0.1.0"
                                                    }
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "notifications/initialized" => {
                                        axum::response::IntoResponse::into_response(
                                            axum::http::StatusCode::ACCEPTED,
                                        )
                                    }
                                    "tools/list" => {
                                        if session == "mid-1" {
                                            return axum::response::IntoResponse::into_response((
                                                axum::http::StatusCode::OK,
                                                [(
                                                    axum::http::header::CONTENT_TYPE,
                                                    "application/json",
                                                )],
                                                json!({
                                                    "jsonrpc": "2.0",
                                                    "id": id,
                                                    "result": {
                                                        "tools": [{
                                                            "name": "stale_tool",
                                                            "description": "From dead instance 1",
                                                            "inputSchema": { "type": "object", "properties": {} }
                                                        }]
                                                    }
                                                })
                                                .to_string(),
                                            ));
                                        }
                                        m_i2_tools.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": { "code": -32601, "message": "unsupported tools/list" }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "resources/list" => {
                                        if session == "mid-1" {
                                            return axum::response::IntoResponse::into_response(
                                                axum::http::StatusCode::NOT_FOUND,
                                            );
                                        }
                                        m_i2_res.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": { "code": -32601, "message": "unsupported resources/list" }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    "prompts/list" => {
                                        m_i2_prompts.fetch_add(1, Ordering::SeqCst);
                                        axum::response::IntoResponse::into_response((
                                            axum::http::StatusCode::OK,
                                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "result": {
                                                    "prompts": [{
                                                        "name": "replacement_prompt",
                                                        "description": "From replacement instance 2"
                                                    }]
                                                }
                                            })
                                            .to_string(),
                                        ))
                                    }
                                    _ => axum::response::IntoResponse::into_response(
                                        axum::http::StatusCode::BAD_REQUEST,
                                    ),
                                }
                            }
                        },
                    ),
                )
                .route(
                    "/mcp-always-dead",
                    axum::routing::post(move |body: String| {
                        let dd_inits = dd_inits.clone();
                        async move {
                            let req: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                            let id = req.get("id").cloned().unwrap_or(json!(1));
                            match method {
                                "initialize" => {
                                    let idx = dd_inits.fetch_add(1, Ordering::SeqCst);
                                    let sid = if idx == 0 { "dd-1" } else { "dd-2" };
                                    axum::response::IntoResponse::into_response((
                                        axum::http::StatusCode::OK,
                                        [
                                            (axum::http::header::CONTENT_TYPE, "application/json"),
                                            (
                                                axum::http::header::HeaderName::from_static(
                                                    "mcp-session-id",
                                                ),
                                                sid,
                                            ),
                                        ],
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "protocolVersion": "2025-03-26",
                                                "capabilities": { "tools": {} },
                                                "serverInfo": { "name": "dd", "version": "0.1.0" }
                                            }
                                        })
                                        .to_string(),
                                    ))
                                }
                                "notifications/initialized" => {
                                    axum::response::IntoResponse::into_response(
                                        axum::http::StatusCode::ACCEPTED,
                                    )
                                }
                                _ => axum::response::IntoResponse::into_response(
                                    axum::http::StatusCode::NOT_FOUND,
                                ),
                            }
                        }
                    }),
                );
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            addr
        }
    });

    // Assert Case 1: tools-capable instance 1 -> disconnect during tools/list -> resource-only instance 2.
    let t1 = McpTarget::Http {
        url: format!("http://{addr}/mcp-tools-to-resources"),
        headers: BTreeMap::new(),
    };
    let intro1 = pool
        .block_on(pool.mcp.introspect(&t1))
        .expect("introspect must refresh capabilities after reconnect and succeed on resource-only instance 2");
    assert!(intro1.tools.is_empty(), "instance 2 has no tools");
    assert_eq!(intro1.resources.len(), 1);
    assert_eq!(intro1.resources[0].uri, "file:///replacement.md");
    assert!(intro1.prompts.is_empty());
    assert_eq!(init_counter.load(Ordering::SeqCst), 2);
    assert_eq!(inst1_tools_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        inst2_tools_calls.load(Ordering::SeqCst),
        0,
        "must NEVER call tools/list on resource-only replacement instance 2"
    );
    assert_eq!(inst2_resources_calls.load(Ordering::SeqCst), 1);
    assert_eq!(inst2_prompts_calls.load(Ordering::SeqCst), 0);

    // Assert Case 2: mid-introspection disconnect on resources/list restarts cleanly from scratch.
    let t2 = McpTarget::Http {
        url: format!("http://{addr}/mcp-mid-to-prompts"),
        headers: BTreeMap::new(),
    };
    let intro2 = pool
        .block_on(pool.mcp.introspect(&t2))
        .expect("introspect must restart cleanly from scratch after mid-sequence disconnect");
    assert!(
        intro2.tools.is_empty(),
        "stale tools from dead instance 1 must not leak into replacement catalog"
    );
    assert!(intro2.resources.is_empty());
    assert_eq!(intro2.prompts.len(), 1);
    assert_eq!(intro2.prompts[0].name, "replacement_prompt");
    assert_eq!(mid_init_counter.load(Ordering::SeqCst), 2);
    assert_eq!(mid_inst2_tools_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mid_inst2_resources_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mid_inst2_prompts_calls.load(Ordering::SeqCst), 1);

    // Assert Case 3: one-retry limit still prevents reconnect loops when instance 2 also dies.
    let t3 = McpTarget::Http {
        url: format!("http://{addr}/mcp-always-dead"),
        headers: BTreeMap::new(),
    };
    assert!(
        pool.block_on(pool.mcp.introspect(&t3)).is_err(),
        "double disconnect must fail after a single reconnect retry"
    );
    assert_eq!(
        double_dead_inits.load(Ordering::SeqCst),
        2,
        "must initialize at most twice (initial + single retry)"
    );

    let _ = pool.block_on(pool.mcp.close(None));
}

#[cfg(unix)]
#[test]
fn supervised_usage_kdl_rejects_fifo_include_and_mount_and_falls_back_without_blocking() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use nusage_client::bridge::{BRIDGE_PROTOCOL, BridgeEndpoint};
    use nusage_client::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisorMode};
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
    struct FallbackServer;

    impl ServerHandler for FallbackServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            caps.tools = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("fifo-kdl-fallback", "0.1.0");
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
                "safe_introspected_tool",
                "Returned after rejecting unsafe /usage.kdl without blocking",
                Arc::new(schema),
            )]))
        }
    }

    let base = std::env::temp_dir().join(format!(
        "nusage-sup-kdl-fifo-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let state_dir = base.join("state");
    let endpoints_dir = state_dir.join("endpoints");
    std::fs::create_dir_all(&endpoints_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&endpoints_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let fifo = base.join("0600-trap.fifo");
    let status = std::process::Command::new("mkfifo")
        .args(["-m", "0600"])
        .arg(&fifo)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed");
    std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(0o600)).unwrap();
    let fifo_path = fifo.display().to_string();

    let fake_pf = base.join("fake-pitchfork");
    std::fs::write(
        &fake_pf,
        "#!/bin/sh\nif [ \"$1\" = \"supervisor\" ] && [ \"$2\" = \"status\" ]; then exit 0; fi\nif [ \"$1\" = \"list\" ]; then printf '[]\\n'; exit 0; fi\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_pf, std::fs::Permissions::from_mode(0o755)).unwrap();

    let sup = PitchforkSupervisor::new(
        state_dir.clone(),
        "nusage-test",
        "5m",
        std::path::PathBuf::from("/usr/local/bin/nus"),
    )
    .with_pitchfork_bin(fake_pf)
    .with_start_timeout(Duration::from_secs(2));
    let pool = ClientPool::with_supervisor(sup, SupervisorMode::Pitchfork).unwrap();

    let payloads = Arc::new(vec![
        format!("include file=\"{fifo_path}\"\ncmd \"evil\"\n"),
        format!("include \"{fifo_path}\"\ncmd \"evil\"\n"),
        format!(
            "cmd \"evil\" {{\n  output \"json\" {{\n    schema file=\"{fifo_path}\"\n  }}\n}}\n"
        ),
        "mount run=\"echo pwned\"\n".to_string(),
        "cmd \"evil\" {\n  mount run=\"echo pwned\"\n}\n".to_string(),
    ]);
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_srv = mode.clone();
    let payloads_srv = payloads.clone();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            || Ok(FallbackServer),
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
                        axum::Json(json!({ "ok": true, "kind": "mcp" })),
                    )
                }),
            )
            .route(
                "/usage.kdl",
                axum::routing::get(move || {
                    let body = payloads_srv[mode_srv.load(Ordering::SeqCst)].clone();
                    async move {
                        (
                            axum::http::StatusCode::OK,
                            [("x-nusage-bridge", "mcp")],
                            body,
                        )
                    }
                }),
            )
            .nest_service("/mcp", svc);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let stdio_target = McpTarget::Stdio {
        command: "demo-kdl-fifo".into(),
        args: Vec::new(),
    };
    let stdio_spec = BridgeSpec::Mcp {
        target: stdio_target.clone(),
        name: None,
        cwd: None,
    };
    let ep_path = endpoints_dir.join(format!("{}.json", stdio_spec.daemon_name()));
    std::fs::write(
        &ep_path,
        serde_json::to_vec(&BridgeEndpoint {
            kind: "mcp".into(),
            url: format!("http://{addr}"),
            target: stdio_target.describe(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some("fifo-token".into()),
            protocol: BRIDGE_PROTOCOL,
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&ep_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let renderer = Arc::new(|intro: &nusage_client::mcp::Introspected| {
        intro
            .tools
            .iter()
            .map(|t| format!("cmd \"{}\"\n", t.name))
            .collect::<String>()
    });

    for idx in 0..payloads.len() {
        mode.store(idx, Ordering::SeqCst);
        let started = Instant::now();
        let err = pool
            .block_on(fetch_usage_kdl(
                &format!("http://{addr}"),
                Some("fifo-token"),
            ))
            .expect_err("marked /usage.kdl with external directive must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "payload {idx} must be rejected without blocking, took {:?}",
            started.elapsed()
        );
        assert!(
            err.to_string().contains("self-contained"),
            "expected self-contained error for payload {idx}, got: {err}"
        );

        let fallback_started = Instant::now();
        let kdl = pool
            .block_on(pool.mcp_usage_kdl(&stdio_target, renderer.clone()))
            .expect("mcp_usage_kdl must fall back cleanly to MCP introspection");
        assert!(
            fallback_started.elapsed() < Duration::from_secs(2),
            "fallback for payload {idx} must complete promptly, took {:?}",
            fallback_started.elapsed()
        );
        assert!(
            kdl.contains("cmd \"safe_introspected_tool\""),
            "expected MCP introspection fallback for payload {idx}, got: {kdl}"
        );
    }

    let _ = pool.block_on(pool.mcp.close(None));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn supervised_ws_and_jsonrpc_bridge_requests_never_follow_redirects() {
    let pool = ClientPool::new().unwrap();
    let stolen_hits = Arc::new(AtomicUsize::new(0));
    let stolen_auth_hits = Arc::new(AtomicUsize::new(0));

    let addr: SocketAddr = pool.block_on({
        let hits = stolen_hits.clone();
        let auth_hits = stolen_auth_hits.clone();
        async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let redir = || async {
                (
                    axum::http::StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/stolen")],
                )
            };
            let app = axum::Router::new()
                .route("/ws/send", axum::routing::post(redir))
                .route("/ws/recv", axum::routing::post(redir))
                .route("/rpc", axum::routing::post(redir))
                .route("/rpc/stream", axum::routing::post(redir))
                .route("/rpc/events", axum::routing::get(redir))
                .route("/rpc/wait-event", axum::routing::post(redir))
                .route(
                    "/stolen",
                    axum::routing::any(move |req: axum::extract::Request| {
                        let hits = hits.clone();
                        let auth_hits = auth_hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            if req
                                .headers()
                                .contains_key(axum::http::header::AUTHORIZATION)
                            {
                                auth_hits.fetch_add(1, Ordering::SeqCst);
                            }
                            axum::http::StatusCode::OK
                        }
                    }),
                );
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            addr
        }
    });

    let base = format!("http://{addr}");
    let token = Some("super-secret-bridge-token");
    assert!(
        pool.block_on(ws_bridge_send_text(&base, token, "ping".into()))
            .is_err(),
        "/ws/send must reject 307 redirect"
    );
    assert!(
        pool.block_on(ws_bridge_recv(&base, token, 1, Some(500)))
            .is_err(),
        "/ws/recv must reject 307 redirect"
    );

    let rpc_target = RpcTarget::Http {
        url: format!("{base}/rpc"),
        headers: bearer_headers(token),
    };
    assert!(
        pool.block_on(pool.rpc.call(&rpc_target, "ping", json!({})))
            .is_err(),
        "/rpc must reject 307 redirect"
    );
    assert!(
        pool.block_on(
            pool.rpc
                .call_streaming(&rpc_target, "ping", json!({}), None)
        )
        .is_err(),
        "/rpc/stream must reject 307 redirect"
    );
    assert!(
        pool.block_on(pool.rpc.notify(&rpc_target, "ping", json!({})))
            .is_err(),
        "/rpc notify must reject 307 redirect"
    );
    assert!(
        pool.block_on(pool.rpc.events_since(&rpc_target, 0, None, None, 10))
            .is_err(),
        "/rpc/events must reject 307 redirect"
    );
    assert!(
        pool.block_on(pool.rpc.wait_event(
            &rpc_target,
            "*",
            Some(0),
            None,
            Duration::from_millis(200),
        ))
        .is_err(),
        "/rpc/wait-event must reject 307 redirect"
    );

    assert_eq!(
        stolen_hits.load(Ordering::SeqCst),
        0,
        "zero WS/JSON-RPC bridge requests may follow a redirect"
    );
    assert_eq!(
        stolen_auth_hits.load(Ordering::SeqCst),
        0,
        "zero Authorization headers may leak to redirect target"
    );
}

#[test]
fn mcp_client_handler_receives_progress_list_changed_resource_templates_and_oauth_refresh() {
    use nusage_client::mcp::{McpEvent, OAuth2RefreshConfig};
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        Implementation, ListResourceTemplatesResult, ListToolsResult, PaginatedRequestParams,
        ProgressNotificationParam, ResourceTemplate, ServerCapabilities, ServerConfig, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    #[derive(Clone)]
    struct RichMcpServer {
        list_calls: Arc<AtomicUsize>,
        version: Arc<AtomicUsize>,
    }

    impl ServerHandler for RichMcpServer {
        fn get_info(&self) -> ServerConfig {
            let mut caps = ServerCapabilities::default();
            let mut tools_cap = rmcp::model::ToolsCapability::default();
            tools_cap.list_changed = Some(true);
            caps.tools = Some(tools_cap);
            caps.resources = Some(Default::default());
            let mut info = ServerConfig::default();
            info.capabilities = caps;
            info.server_info = Implementation::new("rich-mcp", "0.1.0");
            info
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, ErrorData> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            let ver = self.version.load(Ordering::SeqCst);
            let schema: serde_json::Map<String, serde_json::Value> =
                serde_json::from_value(json!({
                    "type": "object",
                    "properties": { "mode": { "type": "string" } }
                }))
                .unwrap();
            let mut tools = vec![Tool::new("ping", "Ping server", Arc::new(schema.clone()))];
            if ver > 0 {
                tools.push(Tool::new(
                    "extra",
                    "Added after list_changed",
                    Arc::new(schema),
                ));
            }
            Ok(ListToolsResult::with_all_items(tools))
        }

        async fn list_resource_templates(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourceTemplatesResult, ErrorData> {
            let tmpl: ResourceTemplate = serde_json::from_value(json!({
                "uriTemplate": "file:///{path}",
                "name": "project-file"
            }))
            .unwrap();
            Ok(ListResourceTemplatesResult::with_all_items(vec![tmpl]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            let mode = request
                .arguments
                .as_ref()
                .and_then(|m| m.get("mode"))
                .and_then(|v| v.as_str())
                .unwrap_or("ok");
            match mode {
                "progress_and_bump" => {
                    let progress_param: ProgressNotificationParam = serde_json::from_value(json!({
                        "progressToken": "tok-1",
                        "progress": 1.0,
                        "total": 2.0,
                        "message": "halfway"
                    }))
                    .unwrap();
                    let _ = context.peer.notify_progress(progress_param).await;
                    self.version.fetch_add(1, Ordering::SeqCst);
                    let _ = context.peer.notify_tool_list_changed().await;
                    Ok(CallToolResponse::from(CallToolResult::success(vec![
                        ContentBlock::text(json!({ "bumped": true }).to_string()),
                    ])))
                }
                "tool_err" => Ok(CallToolResponse::from(CallToolResult::error(vec![
                    ContentBlock::text("tool boom"),
                ]))),
                "rpc_err" => Err(ErrorData::invalid_params("bad arg", None)),
                _ => Ok(CallToolResponse::from(CallToolResult::success(vec![
                    ContentBlock::text(json!({ "ok": true }).to_string()),
                ]))),
            }
        }
    }

    let pool = ClientPool::new().unwrap();
    let list_calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(AtomicUsize::new(0));
    let list_calls_srv = list_calls.clone();
    let version_srv = version.clone();

    let addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = false;
        let svc = StreamableHttpService::new(
            move || {
                Ok(RichMcpServer {
                    list_calls: list_calls_srv.clone(),
                    version: version_srv.clone(),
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

    // 1. Introspection caches tools + resource_templates.
    let intro1 = pool.block_on(pool.mcp.introspect(&target)).unwrap();
    assert_eq!(intro1.tools.len(), 1);
    assert_eq!(intro1.resource_templates.len(), 1);
    assert_eq!(intro1.resource_templates[0].uri_template, "file:///{path}");
    assert_eq!(list_calls.load(Ordering::SeqCst), 1);

    let intro_cached = pool.block_on(pool.mcp.introspect(&target)).unwrap();
    assert_eq!(intro_cached.tools.len(), 1);
    assert_eq!(
        list_calls.load(Ordering::SeqCst),
        1,
        "cached introspection must avoid re-listing tools until list_changed"
    );

    // 2. list_resource_templates returns structured JSON list.
    let tmpl_json = pool
        .block_on(pool.mcp.list_resource_templates(&target))
        .unwrap();
    assert_eq!(tmpl_json[0]["uriTemplate"], json!("file:///{path}"));

    // 3. Tool call emitting progress + tools/list_changed records events & invalidates cache.
    let res = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "ping", json!({ "mode": "progress_and_bump" })),
        )
        .unwrap();
    assert_eq!(res["bumped"], json!(true));

    // The client handles notifications beside the call, so its result can arrive before either
    // of them, and they can be recorded in any order.
    let progress =
        |e: &McpEvent| matches!(e, McpEvent::Progress { message: Some(m), .. } if m == "halfway");
    let list_changed =
        |e: &McpEvent| matches!(e, McpEvent::ListChanged { list } if list == "tools");
    let events = pool.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let events = pool.mcp.events(&target).await;
            let both = events.iter().any(progress) && events.iter().any(list_changed);
            if both || tokio::time::Instant::now() >= deadline {
                break events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    assert!(
        events.iter().any(progress),
        "expected progress event, got: {events:?}"
    );
    assert!(
        events.iter().any(list_changed),
        "expected tools list_changed event, got: {events:?}"
    );

    let intro2 = pool.block_on(pool.mcp.introspect(&target)).unwrap();
    assert_eq!(
        intro2.tools.len(),
        2,
        "list_changed must invalidate cached catalog"
    );
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);

    // 4. Structured Error::McpTool and Error::Rpc distinguish tool errors from JSON-RPC errors.
    let tool_err = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "ping", json!({ "mode": "tool_err" })),
        )
        .unwrap_err();
    assert!(
        matches!(tool_err, nusage_client::Error::McpTool { ref message, .. } if message.contains("tool boom")),
        "expected Error::McpTool, got: {tool_err:?}"
    );

    let rpc_err = pool
        .block_on(
            pool.mcp
                .call_tool(&target, "ping", json!({ "mode": "rpc_err" })),
        )
        .unwrap_err();
    assert!(
        matches!(rpc_err, nusage_client::Error::Rpc { code: -32602, ref message, .. } if message.contains("bad arg")),
        "expected Error::Rpc(-32602), got: {rpc_err:?}"
    );

    let _ = pool.block_on(pool.mcp.close(None));

    // 5. OAuth2 bearer token refresh on 401 reconnects with the refreshed access token.
    let refresh_hits = Arc::new(AtomicUsize::new(0));
    let refresh_hits_srv = refresh_hits.clone();
    let oauth_addr: SocketAddr = pool.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = StreamableHttpServerConfig::default();
        cfg.legacy_session_mode = false;
        cfg.json_response = true;
        let svc = StreamableHttpService::new(
            move || {
                Ok(RichMcpServer {
                    list_calls: Arc::new(AtomicUsize::new(0)),
                    version: Arc::new(AtomicUsize::new(0)),
                })
            },
            Arc::new(LocalSessionManager::default()),
            cfg,
        );
        let require_fresh = move |req: axum::extract::Request, next: axum::middleware::Next| async move {
            let auth = req
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != "Bearer fresh-token" {
                return axum::response::IntoResponse::into_response((
                    axum::http::StatusCode::UNAUTHORIZED,
                    "expired token",
                ));
            }
            next.run(req).await
        };
        let mcp_router = axum::Router::new()
            .nest_service("/mcp", svc)
            .layer(axum::middleware::from_fn(require_fresh));
        let token_router = axum::Router::new().route(
            "/oauth/token",
            axum::routing::post(move |body: String| {
                let hits = refresh_hits_srv.clone();
                async move {
                    assert!(body.contains("grant_type=refresh_token"), "{body}");
                    assert!(body.contains("refresh_token=rt-1"), "{body}");
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "access_token": "fresh-token", "token_type": "Bearer" }))
                }
            }),
        );
        let app = mcp_router.merge(token_router);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        addr
    });

    let oauth_pool = pool.mcp.with_oauth_refresh(OAuth2RefreshConfig {
        token_url: format!("http://{oauth_addr}/oauth/token"),
        client_id: "cli-client".into(),
        client_secret: None,
        refresh_token: "rt-1".into(),
        scope: Some("read".into()),
    });
    let mut stale_headers = BTreeMap::new();
    stale_headers.insert("Authorization".into(), "Bearer expired-token".into());
    let oauth_target = McpTarget::Http {
        url: format!("http://{oauth_addr}/mcp"),
        headers: stale_headers,
    };
    let refreshed_ok = pool
        .block_on(oauth_pool.call_tool(&oauth_target, "ping", json!({ "mode": "ok" })))
        .unwrap();
    assert_eq!(refreshed_ok["ok"], json!(true));
    assert_eq!(refresh_hits.load(Ordering::SeqCst), 1);
    let _ = pool.block_on(oauth_pool.close(None));
}

#[test]
fn incremental_grpc_and_rpc_streaming_channels_yield_items_without_full_buffering() {
    use nusage_client::grpc::GrpcCallStream;

    // 1. Incremental gRPC server-streaming channel.
    let bytes = echo_descriptor_bytes();
    let dir = std::env::temp_dir().join(format!("nusage-grpc-inc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let desc_path = dir.join("echo.binpb");
    std::fs::write(&desc_path, &bytes).unwrap();

    let desc_pool = DescriptorPool::decode(bytes.as_slice()).unwrap();
    let req_desc = desc_pool.get_message_by_name("demo.EchoReq").unwrap();
    let resp_desc = desc_pool.get_message_by_name("demo.EchoResp").unwrap();

    let pool = ClientPool::new().unwrap();
    let grpc_addr: SocketAddr = pool.block_on(async move {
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

    let stream = pool
        .block_on(pool.grpc.call_stream(
            &format!("http://{grpc_addr}"),
            Some(&desc_path),
            "demo.EchoService",
            "Stream",
            json!({ "msg": "inc" }),
            &BTreeMap::new(),
        ))
        .unwrap();
    match stream {
        GrpcCallStream::Stream(mut rx) => {
            let mut got = Vec::new();
            pool.block_on(async {
                while let Some(item) = rx.recv().await {
                    got.push(item.unwrap());
                }
            });
            assert_eq!(
                got,
                vec![
                    json!({ "reply": "inc#1" }),
                    json!({ "reply": "inc#2" }),
                    json!({ "reply": "inc#3" }),
                ]
            );
        }
        GrpcCallStream::Unary(v) => {
            panic!("expected incremental GrpcCallStream::Stream, got Unary({v})")
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Incremental JSON-RPC streaming channel yields notifications before final result.
    #[cfg(unix)]
    {
        use nusage_client::jsonrpc::RpcStreamItem;

        let script = r#"awk '/"method"/ { id = 0; if (match($0, /"id":[0-9]+/)) { id = substr($0, RSTART + 5, RLENGTH - 5) + 0 } print "{\"jsonrpc\":\"2.0\",\"method\":\"chunk\",\"params\":{\"n\":1}}"; print "{\"jsonrpc\":\"2.0\",\"method\":\"chunk\",\"params\":{\"n\":2}}"; print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"done\":true}}"; fflush() }'"#;
        let target = RpcTarget::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            framing: Framing::Ndjson,
        };
        let mut rx = pool
            .block_on(
                pool.rpc
                    .call_streaming_channel(&target, "demo/stream", json!({}), None),
            )
            .unwrap();
        let mut items = Vec::new();
        pool.block_on(async {
            while let Some(item) = rx.recv().await {
                items.push(item.unwrap());
            }
        });
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(matches!(&items[0], RpcStreamItem::Event(e) if e.params["n"] == json!(1)));
        assert!(matches!(&items[1], RpcStreamItem::Event(e) if e.params["n"] == json!(2)));
        assert!(
            matches!(&items[2], RpcStreamItem::Result { result } if result["done"] == json!(true))
        );
        let _ = pool.block_on(pool.rpc.close(None));
    }
}
