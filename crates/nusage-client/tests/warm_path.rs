//! Requests to a bridge that was there last time: what they cost while it still is, and what becomes of them when it is not.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use nusage_client::bridge::{BRIDGE_PROTOCOL, BridgeConfig, BridgeEndpoint, start_mcp};
use nusage_client::jsonrpc::{Framing, Target as RpcTarget};
use nusage_client::mcp::{Introspected, McpTarget};
use nusage_client::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisorMode};
use nusage_client::ws::WsKey;
use nusage_client::{ClientPool, Error};
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    CompletionInfo, ContentBlock, ErrorData, GetPromptRequestParams, GetPromptResponse,
    GetPromptResult, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, Prompt, PromptMessage, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Role,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};
use tokio::net::TcpListener;

const TOKEN: &str = "token-of-this-test";

/// The requests a server got: the connection each came on, and what it asked for.
type Seen = Arc<Mutex<Vec<(SocketAddr, String)>>>;

// ============================================================================
// A stage with bridges that do what a test needs
// ============================================================================

/// What a bridge does with the requests it gets.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Conduct {
    Serves,
    /// Turns requests away before running them, since its upstream is gone.
    Refuses,
    /// Asks for another token, as a later bridge on the same port would.
    AsksForAnotherToken,
    /// Answers without the marker of a bridge, as another program on the port would, or a bridge of nusage 0.2.0.
    IsUnmarked,
    /// Runs a request and gives up on it.
    GivesUp,
    /// Answers that the request was wrong.
    Objects,
    /// Runs a request for longer than a client waits before it checks on the bridge.
    TakesLong,
    /// Accepts requests and never answers, not even about its health.
    Hangs,
}

#[derive(Clone)]
struct Bridge {
    kind: &'static str,
    conduct: Arc<Mutex<Conduct>>,
    /// Each request but health checks.
    seen: Seen,
    url: String,
}

impl Bridge {
    fn start(pool: &ClientPool, kind: &'static str, conduct: Conduct) -> Self {
        pool.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bridge = Self {
                kind,
                conduct: Arc::new(Mutex::new(conduct)),
                seen: Arc::default(),
                url: format!("http://{}", listener.local_addr().unwrap()),
            };
            let app = axum::Router::new()
                .fallback(answer)
                .with_state(bridge.clone())
                .into_make_service_with_connect_info::<SocketAddr>();
            tokio::spawn(async move { axum::serve(listener, app).await });
            bridge
        })
    }

    fn conduct(&self) -> Conduct {
        *self.conduct.lock().unwrap()
    }

    fn requests(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|(_, asked)| asked.clone()).collect()
    }

    fn connections(&self) -> usize {
        let seen = self.seen.lock().unwrap();
        let connections: std::collections::BTreeSet<_> =
            seen.iter().map(|(peer, _)| peer).collect();
        connections.len()
    }

    /// How many requests it may have run.
    fn ran(&self) -> usize {
        match self.conduct() {
            Conduct::Refuses | Conduct::AsksForAnotherToken => 0,
            _ => self.requests().len(),
        }
    }
}

async fn answer(
    State(bridge): State<Bridge>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let path = request.uri().path().to_owned();
    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    let conduct = bridge.conduct();
    if path != "/health" {
        let asked = match body["method"].as_str() {
            Some(method) => format!("{path} {method}"),
            None => path.clone(),
        };
        bridge.seen.lock().unwrap().push((peer, asked));
    } else if [
        Conduct::Refuses,
        Conduct::AsksForAnotherToken,
        Conduct::GivesUp,
    ]
    .contains(&conduct)
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut response = match conduct {
        Conduct::Serves => success(&path, &body, bridge.kind),
        Conduct::Refuses => (
            StatusCode::SERVICE_UNAVAILABLE,
            [("x-nusage-bridge-refused", "true")],
        )
            .into_response(),
        Conduct::AsksForAnotherToken => StatusCode::UNAUTHORIZED.into_response(),
        Conduct::IsUnmarked => return success(&path, &body, bridge.kind),
        Conduct::GivesUp => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Conduct::Objects if path == "/health" => success(&path, &body, bridge.kind),
        Conduct::Objects => (StatusCode::BAD_REQUEST, "that is wrong").into_response(),
        Conduct::TakesLong => {
            if path != "/health" {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
            }
            success(&path, &body, bridge.kind)
        }
        Conduct::Hangs => std::future::pending().await,
    };
    response
        .headers_mut()
        .insert("x-nusage-bridge", bridge.kind.parse().unwrap());
    response
}

fn success(path: &str, body: &Value, kind: &str) -> Response {
    let event = json!({ "seq": 1, "method": "tick", "params": null });
    let result = match (path, body["method"].as_str()) {
        ("/health", _) => return axum::Json(json!({ "ok": true, "kind": kind })).into_response(),
        ("/usage.kdl", _) => return "cmd \"greet\"\n".into_response(),
        ("/catalog", _) => {
            let catalog =
                json!({ "nusage_bridge": "mcp", "tools": [], "resources": [], "prompts": [] });
            return axum::Json(catalog).into_response();
        }
        ("/rpc/events", _) => return axum::Json(json!([event])).into_response(),
        ("/rpc/wait-event", _) => return axum::Json(event).into_response(),
        ("/ws/send", _) => return axum::Json(json!({ "ok": true })).into_response(),
        ("/ws/recv", _) => {
            return axum::Json(json!([{ "type": "text", "data": "hi" }])).into_response();
        }
        (_, Some("tools/call")) => json!({ "content": [{ "type": "text", "text": "called" }] }),
        (_, Some("resources/read")) => json!({ "contents": [{ "uri": "a://b", "text": "read" }] }),
        (_, Some("resources/list")) => json!({ "resources": [] }),
        (_, Some("resources/templates/list")) => json!({ "resourceTemplates": [] }),
        (_, Some("prompts/list")) => json!({ "prompts": [] }),
        (_, Some("prompts/get")) => json!({ "messages": [] }),
        (_, Some("completion/complete")) => json!({ "completion": { "values": ["done"] } }),
        _ => json!({ "served": body["params"] }),
    };
    axum::Json(json!({ "jsonrpc": "2.0", "id": body["id"], "events": [], "result": result }))
        .into_response()
}

/// A state directory of its own, with a `pitchfork` that notes what it is asked to do.
struct Stage {
    dir: PathBuf,
    pool: ClientPool,
}

impl Stage {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nusage-warm-{}", uuid::Uuid::new_v4()));
        let endpoints = dir.join("state/endpoints");
        std::fs::create_dir_all(&endpoints).unwrap();
        for private in [dir.join("state"), endpoints] {
            std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        // A link to the script, because a program cannot run while another thread that starts one still holds it open for writing.
        let pitchfork = dir.join("pitchfork");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/warm_path/pitchfork.sh");
        std::os::unix::fs::symlink(script, &pitchfork).unwrap();
        let supervisor =
            PitchforkSupervisor::new(dir.join("state"), "warm", "5m", PathBuf::from("nus"))
                .with_pitchfork_bin(pitchfork)
                .with_start_timeout(Duration::from_secs(10));
        let pool = ClientPool::with_supervisor(supervisor, SupervisorMode::Pitchfork).unwrap();
        Self { dir, pool }
    }

    fn write_endpoint(&self, path: &Path, url: &str, kind: &str, pid: u32, protocol: u32) {
        let endpoint = BridgeEndpoint {
            kind: kind.into(),
            url: url.into(),
            target: "test".into(),
            pid,
            idle_timeout_ms: None,
            token: Some(TOKEN.into()),
            protocol,
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&endpoint).unwrap())
            .unwrap();
    }

    fn endpoint_file(&self, spec: &BridgeSpec) -> PathBuf {
        let name = format!("state/endpoints/{}.json", spec.daemon_name());
        self.dir.join(name)
    }

    /// Leave the endpoint file of a bridge for `spec`, as an earlier process would.
    fn leave_endpoint(&self, spec: &BridgeSpec, url: &str, pid: u32) {
        let file = self.endpoint_file(spec);
        self.write_endpoint(&file, url, spec.kind(), pid, BRIDGE_PROTOCOL);
    }

    /// Have `pitchfork run` start a bridge that serves.
    fn prepare_replacement(&self, kind: &'static str) -> Bridge {
        let bridge = Bridge::start(&self.pool, kind, Conduct::Serves);
        let next = self.dir.join("next.json");
        let pid = std::process::id();
        self.write_endpoint(&next, &bridge.url, kind, pid, BRIDGE_PROTOCOL);
        bridge
    }

    /// What `pitchfork` was asked to do.
    fn supervised(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ============================================================================
// Every operation that a bridge can run
// ============================================================================

struct Operation {
    name: &'static str,
    spec: BridgeSpec,
    /// Whether it may run twice, since it only reads.
    repeatable: bool,
    run: fn(&ClientPool) -> Result<String, Error>,
}

fn mcp_target() -> McpTarget {
    McpTarget::Stdio {
        command: "warm-mcp".into(),
        args: Vec::new(),
    }
}

fn rpc_target() -> RpcTarget {
    RpcTarget::Stdio {
        command: "warm-rpc".into(),
        args: Vec::new(),
        framing: Framing::Ndjson,
    }
}

fn ws_key() -> WsKey {
    WsKey {
        url: "ws://warm.test/".into(),
        headers: BTreeMap::new(),
    }
}

fn operations() -> Vec<Operation> {
    let mcp = |name, repeatable, run| Operation {
        name,
        spec: BridgeSpec::Mcp {
            target: mcp_target(),
            name: None,
            cwd: None,
        },
        repeatable,
        run,
    };
    let rpc = |name, repeatable, run| Operation {
        name,
        spec: BridgeSpec::Rpc {
            target: rpc_target(),
            cwd: None,
        },
        repeatable,
        run,
    };
    let ws = |name, run| Operation {
        name,
        spec: BridgeSpec::Ws { key: ws_key() },
        repeatable: false,
        run,
    };
    vec![
        mcp("mcp read-resource", true, |pool| {
            let read = pool.block_on(pool.mcp_read_resource(&mcp_target(), "a://b"));
            Ok(read?.to_string())
        }),
        mcp("mcp read-resource --raw", true, |pool| {
            pool.block_on(pool.mcp_read_resource_raw(&mcp_target(), "a://b"))
        }),
        mcp("mcp resources", true, |pool| {
            let listed = pool.block_on(pool.mcp_list_resources(&mcp_target()));
            Ok(listed?.to_string())
        }),
        mcp("mcp resource-templates", true, |pool| {
            let listed = pool.block_on(pool.mcp_list_resource_templates(&mcp_target()));
            Ok(listed?.to_string())
        }),
        mcp("mcp prompts", true, |pool| {
            let listed = pool.block_on(pool.mcp_list_prompts(&mcp_target()));
            Ok(listed?.to_string())
        }),
        mcp("mcp prompt", true, |pool| {
            let prompt = pool.block_on(pool.mcp_get_prompt(&mcp_target(), "greet", Value::Null));
            Ok(prompt?.to_string())
        }),
        mcp("mcp complete", true, |pool| {
            let target = mcp_target();
            let values = pool.block_on(pool.mcp_complete(&target, "prompt", "greet", "who", ""));
            Ok(values?.join(" "))
        }),
        mcp("mcp spec", true, |pool| {
            let renderer = Arc::new(|_: &Introspected| "introspected".to_owned());
            pool.block_on(pool.mcp_usage_kdl(&mcp_target(), renderer))
        }),
        mcp("mcp catalog", true, |pool| {
            let catalog = pool.block_on(pool.mcp_catalog(&mcp_target()))?;
            Ok(catalog.tools.len().to_string())
        }),
        mcp("mcp call", false, |pool| {
            let called = pool.block_on(pool.mcp_call_tool(&mcp_target(), "greet", json!({})));
            Ok(called?.to_string())
        }),
        rpc("rpc call", false, |pool| {
            let called = pool.block_on(pool.rpc_call(&rpc_target(), "greet", json!({})));
            Ok(called?.to_string())
        }),
        rpc("rpc stream", false, |pool| {
            let target = rpc_target();
            let called = pool.block_on(pool.rpc_call_streaming(&target, "greet", json!({}), None));
            Ok(called?.result.to_string())
        }),
        rpc("rpc stream --jsonl", false, |pool| {
            pool.block_on(async {
                let mut items = pool
                    .rpc_call_streaming_channel(&rpc_target(), "greet", json!({}), None)
                    .await?;
                let mut lines = Vec::new();
                while let Some(item) = items.recv().await {
                    lines.push(serde_json::to_string(&item?)?);
                }
                Ok(lines.join("\n"))
            })
        }),
        rpc("rpc notify", false, |pool| {
            pool.block_on(pool.rpc_notify(&rpc_target(), "greet", json!({})))?;
            Ok("sent".into())
        }),
        rpc("rpc events", true, |pool| {
            let events = pool.block_on(pool.rpc_events(&rpc_target(), 0, None, None, 10))?;
            Ok(events.len().to_string())
        }),
        rpc("rpc wait-event", false, |pool| {
            let target = rpc_target();
            let second = Duration::from_secs(1);
            let event = pool.block_on(pool.rpc_wait_event(&target, "tick", None, None, second));
            Ok(event?.method)
        }),
        ws("ws send", |pool| {
            pool.block_on(pool.ws_send_text(&ws_key(), "hi".into()))?;
            Ok("sent".into())
        }),
        ws("ws send --binary", |pool| {
            pool.block_on(pool.ws_send_binary(&ws_key(), b"hi".to_vec()))?;
            Ok("sent".into())
        }),
        ws("ws recv", |pool| {
            let frames = pool.block_on(pool.ws_recv(&ws_key(), 1, Some(1_000)))?;
            Ok(format!("{frames:?}"))
        }),
    ]
}

fn operation(name: &str) -> Operation {
    let mut operations = operations();
    operations.retain(|operation| operation.name == name);
    operations.pop().unwrap()
}

/// The id of a process that has ended.
fn ended_process() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

// ============================================================================
// While the bridge is there
// ============================================================================

#[test]
fn a_known_bridge_gets_each_request_at_once_and_keeps_its_connections() {
    for operation in operations() {
        let name = operation.name;
        let stage = Stage::new();
        let bridge = Bridge::start(&stage.pool, operation.spec.kind(), Conduct::Serves);
        stage.leave_endpoint(&operation.spec, &bridge.url, std::process::id());
        for _ in 0..10 {
            (operation.run)(&stage.pool).unwrap_or_else(|err| panic!("{name}: {err}"));
        }
        // A handshake or a health check on the way would be a request too many.
        let requests = bridge.requests();
        assert_eq!(requests.len(), 10, "{name}: {requests:?}");
        // A connection is given back in the background, so a request may just miss it.
        assert!(bridge.connections() < 10, "{name}");
        assert_eq!(stage.supervised(), Vec::<String>::new(), "{name}");
    }
}

#[test]
fn an_endpoint_file_is_read_once() {
    let stage = Stage::new();
    let read = operation("mcp read-resource");
    let bridge = Bridge::start(&stage.pool, "mcp", Conduct::Serves);
    stage.leave_endpoint(&read.spec, &bridge.url, std::process::id());
    (read.run)(&stage.pool).unwrap();
    std::fs::remove_dir_all(stage.dir.join("state")).unwrap();
    (read.run)(&stage.pool).unwrap();
    assert_eq!(bridge.requests().len(), 2);
}

#[test]
fn a_bridge_that_objects_keeps_the_request_and_its_place() {
    for operation in operations() {
        let name = operation.name;
        // These two make the document themselves when the bridge does not have it.
        if ["mcp spec", "mcp catalog"].contains(&name) {
            continue;
        }
        let stage = Stage::new();
        let replacement = stage.prepare_replacement(operation.spec.kind());
        let bridge = Bridge::start(&stage.pool, operation.spec.kind(), Conduct::Objects);
        stage.leave_endpoint(&operation.spec, &bridge.url, std::process::id());
        let err = (operation.run)(&stage.pool).expect_err(name).to_string();
        assert!(err.contains("that is wrong"), "{name}: {err}");
        assert_eq!(bridge.requests().len(), 1, "{name}");
        assert_eq!(replacement.requests().len(), 0, "{name}");
        assert_eq!(stage.supervised(), Vec::<String>::new(), "{name}");
    }
}

// ============================================================================
// When it is not
// ============================================================================

/// Check that a request that the known bridge did not run is run by its replacement, once.
fn check_replaced(operation: &Operation, stage: &Stage, gone: Option<&Bridge>) {
    let name = operation.name;
    let conduct = gone.map(Bridge::conduct);
    let replacement = stage.prepare_replacement(operation.spec.kind());
    (operation.run)(&stage.pool).unwrap_or_else(|err| panic!("{name}, {conduct:?}: {err}"));
    assert_eq!(replacement.ran(), 1, "{name}, {conduct:?}");
    let runs = stage
        .supervised()
        .iter()
        .filter(|call| call.starts_with("run"))
        .count();
    assert_eq!(runs, 1, "{name}, {conduct:?}");

    // The replacement is the known bridge from here on.
    let before = stage.supervised().len();
    (operation.run)(&stage.pool).unwrap_or_else(|err| panic!("{name}, {conduct:?}: {err}"));
    assert_eq!(replacement.ran(), 2, "{name}, {conduct:?}");
    assert_eq!(stage.supervised().len(), before, "{name}, {conduct:?}");
    if let Some(gone) = gone {
        assert_eq!(gone.requests().len(), 1, "{name}, {conduct:?}");
    }
}

#[test]
fn a_request_that_did_not_run_goes_to_the_replacement() {
    for operation in operations() {
        for conduct in [Conduct::Refuses, Conduct::AsksForAnotherToken] {
            let stage = Stage::new();
            let gone = Bridge::start(&stage.pool, operation.spec.kind(), conduct);
            stage.leave_endpoint(&operation.spec, &gone.url, std::process::id());
            check_replaced(&operation, &stage, Some(&gone));
        }
    }
}

#[test]
fn an_endpoint_file_outlives_its_process() {
    let pid = ended_process();
    for operation in operations() {
        let stage = Stage::new();
        // Something else has the port, which must not matter, since the process is gone.
        let other = Bridge::start(&stage.pool, operation.spec.kind(), Conduct::IsUnmarked);
        stage.leave_endpoint(&operation.spec, &other.url, pid);
        check_replaced(&operation, &stage, None);
        assert_eq!(other.requests(), Vec::<String>::new(), "{}", operation.name);
    }
}

#[test]
fn a_port_that_nobody_listens_on_is_given_up_quickly() {
    for name in ["mcp read-resource", "mcp call"] {
        let stage = Stage::new();
        // Bound but not listening, so that it refuses connections and no other test gets it.
        let port = tokio::net::TcpSocket::new_v4().unwrap();
        port.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let url = format!("http://{}", port.local_addr().unwrap());
        let operation = operation(name);
        stage.leave_endpoint(&operation.spec, &url, std::process::id());
        check_replaced(&operation, &stage, None);
    }
}

#[test]
fn a_bridge_that_ends_between_two_calls_is_replaced() {
    let stage = Stage::new();
    let call = operation("mcp call");
    let bridge = Bridge::start(&stage.pool, "mcp", Conduct::Serves);
    let mut process = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    stage.leave_endpoint(&call.spec, &bridge.url, process.id());
    (call.run)(&stage.pool).unwrap();
    process.kill().unwrap();
    process.wait().unwrap();
    *bridge.conduct.lock().unwrap() = Conduct::IsUnmarked;
    check_replaced(&call, &stage, None);
    assert_eq!(bridge.requests().len(), 1);
}

/// Check that a request that the known bridge may have run is not sent again, and that the next one goes to a replacement.
fn check_reported(operation: &Operation, stage: &Stage, gone: &Bridge, reason: &str) {
    let name = operation.name;
    let replacement = stage.prepare_replacement(operation.spec.kind());
    let err = (operation.run)(&stage.pool).expect_err(name).to_string();
    assert!(err.contains(reason), "{name}: {err}");
    assert_eq!((gone.ran(), replacement.ran()), (1, 0), "{name}");
    (operation.run)(&stage.pool).unwrap_or_else(|err| panic!("{name}: {err}"));
    assert_eq!((gone.ran(), replacement.ran()), (1, 1), "{name}");
}

#[test]
fn a_request_that_may_have_run_is_repeated_only_if_it_reads() {
    for operation in operations() {
        for (conduct, reason) in [
            (Conduct::GivesUp, "503"),
            (Conduct::IsUnmarked, "something other than"),
        ] {
            let stage = Stage::new();
            let gone = Bridge::start(&stage.pool, operation.spec.kind(), conduct);
            stage.leave_endpoint(&operation.spec, &gone.url, std::process::id());
            if operation.repeatable {
                check_replaced(&operation, &stage, Some(&gone));
            } else {
                check_reported(&operation, &stage, &gone, reason);
            }
        }
    }
}

#[test]
fn an_older_bridge_is_replaced_before_it_gets_a_request() {
    for operation in operations() {
        let name = operation.name;
        let stage = Stage::new();
        let older = Bridge::start(&stage.pool, operation.spec.kind(), Conduct::IsUnmarked);
        // Its endpoint file says nothing about a protocol, and it would run a request without a sign that it did.
        let file = stage.endpoint_file(&operation.spec);
        let pid = std::process::id();
        stage.write_endpoint(&file, &older.url, operation.spec.kind(), pid, 0);
        let mut endpoint: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        endpoint
            .as_object_mut()
            .unwrap()
            .remove("protocol")
            .unwrap();
        std::fs::write(&file, endpoint.to_string()).unwrap();
        let replacement = stage.prepare_replacement(operation.spec.kind());
        (operation.run)(&stage.pool).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(older.requests(), Vec::<String>::new(), "{name}");
        assert_eq!(replacement.ran(), 1, "{name}");
    }
}

#[test]
fn a_bridge_that_takes_long_keeps_the_request() {
    let stage = Stage::new();
    let call = operation("mcp call");
    let bridge = Bridge::start(&stage.pool, "mcp", Conduct::TakesLong);
    stage.leave_endpoint(&call.spec, &bridge.url, std::process::id());
    (call.run)(&stage.pool).unwrap();
    assert_eq!(bridge.ran(), 1);
    assert_eq!(stage.supervised(), Vec::<String>::new());
}

#[test]
fn a_read_from_a_bridge_that_hangs_goes_to_the_replacement() {
    let stage = Stage::new();
    let read = operation("mcp read-resource");
    let hung = Bridge::start(&stage.pool, "mcp", Conduct::Hangs);
    stage.leave_endpoint(&read.spec, &hung.url, std::process::id());
    check_replaced(&read, &stage, Some(&hung));
}

#[test]
fn a_call_to_a_bridge_that_hangs_is_reported() {
    let stage = Stage::new();
    let call = operation("mcp call");
    let hung = Bridge::start(&stage.pool, "mcp", Conduct::Hangs);
    stage.leave_endpoint(&call.spec, &hung.url, std::process::id());
    check_reported(&call, &stage, &hung, "stopped responding");
}

#[test]
fn a_connection_that_breaks_after_the_request_counts_as_one_that_may_have_run_it() {
    for (name, repeatable) in [("mcp read-resource", true), ("mcp call", false)] {
        let stage = Stage::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let taken = Arc::new(Mutex::new(Vec::new()));
        std::thread::spawn({
            let taken = taken.clone();
            move || {
                for stream in listener.incoming() {
                    let mut request = [0; 1024];
                    let read = stream.unwrap().read(&mut request).unwrap_or_default();
                    let request = String::from_utf8_lossy(&request[..read]).into_owned();
                    taken.lock().unwrap().push(request);
                }
            }
        });
        let operation = operation(name);
        stage.leave_endpoint(&operation.spec, &url, std::process::id());
        let replacement = stage.prepare_replacement("mcp");
        let outcome = (operation.run)(&stage.pool);
        assert_eq!(outcome.is_ok(), repeatable, "{name}: {outcome:?}");
        assert_eq!(replacement.ran(), usize::from(repeatable), "{name}");
        let taken = taken.lock().unwrap();
        let sent = taken
            .iter()
            .filter(|request| request.starts_with("POST /mcp"));
        assert_eq!(sent.count(), 1, "{name}: {taken:?}");
    }
}

#[test]
fn a_replacement_that_fails_too_is_not_replaced_again() {
    let stage = Stage::new();
    let read = operation("mcp read-resource");
    let gone = Bridge::start(&stage.pool, "mcp", Conduct::GivesUp);
    stage.leave_endpoint(&read.spec, &gone.url, std::process::id());
    // Without a prepared replacement, `pitchfork run` fails.
    let err = (read.run)(&stage.pool).unwrap_err().to_string();
    assert!(err.contains("nothing to run"), "{err}");
    let runs = stage
        .supervised()
        .iter()
        .filter(|call| call.starts_with("run"))
        .count();
    assert_eq!(runs, 1);
}

// ============================================================================
// A real bridge, next to a session of our own
// ============================================================================

/// An MCP server with something for each operation, whose lists come in pages of one.
#[derive(Clone)]
struct Library;

/// The `n`th page of `items`, and the cursor of the next.
fn page<T>(items: Vec<T>, request: Option<PaginatedRequestParams>) -> (Vec<T>, Option<String>) {
    let at: usize = request
        .and_then(|request| request.cursor)
        .map_or(0, |cursor| cursor.parse().unwrap());
    let next = (at + 1 < items.len()).then(|| (at + 1).to_string());
    (items.into_iter().skip(at).take(1).collect(), next)
}

/// Text whose JSON form has escapes of every kind, and an answer worth not taking apart.
fn shelf() -> String {
    "{\"title\": \"Ērgļi\\n\", \"tab\": \"\t\", \"nul\": \"\u{0}\", \"emoji\": \"📚\"}"
        .repeat(20_000)
}

impl ServerHandler for Library {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        capabilities.resources = Some(Default::default());
        capabilities.prompts = Some(Default::default());
        capabilities.completions = Some(Default::default());
        let mut info = ServerConfig::default();
        info.capabilities = capabilities;
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = serde_json::from_value(json!({ "type": "object" })).unwrap();
        let tool = Tool::new("lend", "Lend a book", Arc::new(schema));
        Ok(ListToolsResult::with_all_items(vec![tool]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let text = vec![ContentBlock::text(arguments.to_string())];
        match request.name.as_ref() {
            "lend" => Ok(CallToolResult::success(text).into()),
            "lose" => Ok(CallToolResult::error(text).into()),
            _ => Err(ErrorData::invalid_params("no such tool", Some(arguments))),
        }
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let books = ["book://a", "book://b", "book://c"].map(|uri| Resource::new(uri, uri));
        let (books, next) = page(books.into(), request);
        let mut result = ListResourcesResult::with_all_items(books);
        result.next_cursor = next;
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let shelves = ["book://{id}", "shelf://{id}"].map(|uri| ResourceTemplate::new(uri, uri));
        let (shelves, next) = page(shelves.into(), request);
        let mut result = ListResourceTemplatesResult::with_all_items(shelves);
        result.next_cursor = next;
        Ok(result)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != "book://a" {
            let data = Some(json!({ "uri": request.uri }));
            return Err(ErrorData::resource_not_found("no such book", data));
        }
        let contents = vec![ResourceContents::text(shelf(), request.uri)];
        Ok(ReadResourceResult::new(contents).into())
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let prompts = ["ask", "tell"].map(|name| Prompt::new(name, Some("A prompt"), None));
        let (prompts, next) = page(prompts.into(), request);
        let mut result = ListPromptsResult::with_all_items(prompts);
        result.next_cursor = next;
        Ok(result)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let message = PromptMessage::new_text(Role::User, arguments.to_string());
        Ok(GetPromptResult::new(vec![message]).into())
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let values = vec![
            format!("{:?}", request.r#ref),
            request.argument.name,
            request.argument.value,
        ];
        Ok(CompleteResult::new(CompletionInfo::new(values).unwrap()))
    }
}

/// Serve [`Library`] over HTTP, and note the connection of each request.
fn serve_library(pool: &ClientPool) -> (McpTarget, Seen) {
    let seen: Seen = Arc::default();
    let url = pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = StreamableHttpServerConfig::default();
        config.legacy_session_mode = false;
        config.json_response = true;
        let sessions = Arc::new(LocalSessionManager::default());
        let service = StreamableHttpService::new(|| Ok(Library), sessions, config);
        let noted = seen.clone();
        let app = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(axum::middleware::from_fn(
                move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                      request: Request,
                      next: axum::middleware::Next| {
                    let method = request.method().to_string();
                    noted.lock().unwrap().push((peer, method));
                    next.run(request)
                },
            ))
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await });
        format!("http://{addr}/mcp")
    });
    let target = McpTarget::Http {
        url,
        headers: BTreeMap::new(),
    };
    (target, seen)
}

#[test]
fn a_bridge_and_a_session_give_the_same_results() {
    let stage = Stage::new();
    let pool = &stage.pool;
    let (server, _) = serve_library(pool);
    let renderer = Arc::new(|catalog: &Introspected| {
        let tools = catalog.tools.iter();
        tools
            .map(|tool| format!("cmd \"{}\"\n", tool.name))
            .collect()
    });
    let config = BridgeConfig {
        listen: "127.0.0.1:0".into(),
        idle_timeout: None,
        endpoint_file: None,
        handle_signals: false,
        require_auth: true,
        auth_token: Some(TOKEN.into()),
    };
    let running = pool
        .block_on(start_mcp(server.clone(), renderer.clone(), config))
        .unwrap();
    let bridged = mcp_target();
    let spec = operation("mcp call").spec;
    stage.leave_endpoint(&spec, &running.endpoint.url, std::process::id());

    // Errors too: an unknown book, tool, and a tool that fails.
    let same = |what: &str, run: &dyn Fn(&McpTarget) -> Result<String, Error>| {
        let ours = run(&server).map_err(|err| format!("{err:?}"));
        let theirs = run(&bridged).map_err(|err| format!("{err:?}"));
        assert!(ours == theirs, "{what}: {:.300?} != {:.300?}", ours, theirs);
        theirs
    };
    let text = |value: Result<Value, Error>| Ok(value?.to_string());
    let listed = same("resources", &|on| {
        text(pool.block_on(pool.mcp_list_resources(on)))
    });
    assert!(listed.unwrap().contains("book://c"));
    let listed = same("resource templates", &|on| {
        text(pool.block_on(pool.mcp_list_resource_templates(on)))
    });
    assert!(listed.unwrap().contains("shelf://{id}"));
    let listed = same("prompts", &|on| {
        text(pool.block_on(pool.mcp_list_prompts(on)))
    });
    assert!(listed.unwrap().contains("tell"));
    same("prompt", &|on| {
        let arguments = json!({ "who": "Anna", "times": 2 });
        text(pool.block_on(pool.mcp_get_prompt(on, "ask", arguments)))
    })
    .unwrap();
    for ref_kind in ["prompt", "resource"] {
        same(ref_kind, &|on| {
            let values = pool.block_on(pool.mcp_complete(on, ref_kind, "book://{id}", "id", "a"));
            Ok(values?.join("\n"))
        })
        .unwrap();
    }
    for (tool, works) in [("lend", true), ("lose", false), ("burn", false)] {
        let called = same(tool, &|on| {
            text(pool.block_on(pool.mcp_call_tool(on, tool, json!({ "to": "Jānis", "n": 1.0 }))))
        });
        assert_eq!(called.is_ok(), works, "{tool}: {called:?}");
    }
    same("catalog", &|on| {
        Ok(serde_json::to_string(
            &pool.block_on(pool.mcp_catalog(on))?,
        )?)
    })
    .unwrap();
    same("spec", &|on| {
        pool.block_on(pool.mcp_usage_kdl(on, renderer.clone()))
    })
    .unwrap();

    let raw = |on: &McpTarget| pool.block_on(pool.mcp_read_resource_raw(on, "book://a"));
    let read = same("read", &|on| {
        text(pool.block_on(pool.mcp_read_resource(on, "book://a")))
    });
    assert_eq!(same("read --raw", &raw), read, "`--raw` is the same JSON");
    let read: Value = serde_json::from_str(&read.unwrap()).unwrap();
    assert_eq!(read["contents"][0]["text"], shelf());
    let missing = same("missing --raw", &|on| {
        pool.block_on(pool.mcp_read_resource_raw(on, "book://z"))
    });
    assert!(missing.unwrap_err().contains("no such book"));

    assert_eq!(stage.supervised(), Vec::<String>::new());
    pool.block_on(running.shutdown()).unwrap();
}

#[test]
fn a_session_with_a_server_on_this_machine_keeps_its_connection() {
    let stage = Stage::new();
    let pool = &stage.pool;
    let (server, seen) = serve_library(pool);
    for _ in 0..10 {
        pool.block_on(pool.mcp.read_resource(&server, "book://a"))
            .unwrap();
    }
    let seen = seen.lock().unwrap();
    let reads = seen
        .iter()
        .rev()
        .filter(|(_, method)| method == "POST")
        .take(10);
    let connections: std::collections::BTreeSet<_> = reads.map(|(peer, _)| peer).collect();
    assert!(connections.len() < 10, "{seen:?}");
}

#[test]
fn a_one_shot_pool_serves_sessions_of_its_own() {
    let dir = Stage::new();
    let script = r#"while read -r line; do printf '%s\n' "$line" >> "$0"; case "$line" in *'"id"'*) printf '{"jsonrpc":"2.0","id":1,"result":"answered"}\n';; esac; done"#;
    let log = dir.dir.join("received");
    let target = RpcTarget::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into(), log.display().to_string()],
        framing: Framing::Ndjson,
    };
    let pool = ClientPool::one_shot().unwrap();
    pool.block_on(pool.rpc.notify(&target, "first", Value::Null))
        .unwrap();
    let answer = pool.block_on(pool.rpc.call(&target, "second", Value::Null));
    assert_eq!(answer.unwrap(), "answered");
    pool.block_on(pool.close_in_process());
    assert_eq!(pool.block_on(pool.rpc.sessions()), Vec::<String>::new());
    let received = std::fs::read_to_string(log).unwrap();
    let methods: Vec<_> = received
        .lines()
        .map(|line| line.contains("first"))
        .collect();
    assert_eq!(methods, [true, false], "{received}");
}

#[test]
fn a_token_does_not_follow_a_redirect() {
    let stage = Stage::new();
    let elsewhere = Bridge::start(&stage.pool, "mcp", Conduct::Serves);
    let location = format!("{}/mcp", elsewhere.url);
    let url = stage.pool.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(move || {
            let location = location.clone();
            async move { (StatusCode::TEMPORARY_REDIRECT, [("location", location)]) }
        });
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    });
    let read = operation("mcp read-resource");
    stage.leave_endpoint(&read.spec, &url, std::process::id());
    check_replaced(&read, &stage, None);
    assert_eq!(elsewhere.requests(), Vec::<String>::new());
}
