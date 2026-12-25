//! Self-expiring local HTTP bridge daemon for stateful protocol sessions.
//!
//! Supervised by Pitchfork (or run standalone for testing), a single `nus bridge` process owns one persistent upstream session and exposes it over loopback HTTP so shells, subshells, `usage complete-word` / `mount run=`, `mise` tasks, and agents all share it:
//!
//! - **MCP (`--kind mcp`)**: standard Streamable HTTP MCP at `/mcp` (via `rmcp`'s native `StreamableHttpService`), cached Usage KDL at `GET /usage.kdl` (invalidated automatically when the upstream emits `notifications/{tools,resources,prompts}/list_changed`), and `GET /catalog`.
//! - **WebMCP (`--kind webmcp`)**: connects to a Chromium CDP WebSocket endpoint, enables `WebMCP`, translates `WebMCP.toolsAdded`/`toolsRemoved` and `WebMCP.invokeTool`/`toolResponded` into the exact same Streamable HTTP `/mcp` + auto-invalidated `GET /usage.kdl` surface.
//! - **JSON-RPC / ACP / CDP (`--kind rpc`)**: standard JSON-RPC 2.0 over HTTP at `POST /rpc` (supporting top-level `sessionId` multiplexing), `POST /rpc/stream` (captures server notifications during a request), `GET /rpc/events` (buffered ring log), and `POST /rpc/wait-event`.
//! - **WebSocket (`--kind ws`)**: keeps one persistent WebSocket upstream open and exposes `POST /ws/send` and `POST /ws/recv`.
//!
//! Hardening:
//!
//! - Validates loopback `Host` headers to block DNS-rebinding attacks.
//! - Generates a per-bridge random bearer token by default (`require_auth = true`), written atomically to `--endpoint-file` with `0600` permissions on Unix.
//! - Reports `503 Service Unavailable` on `GET /health` and initiates clean shutdown if the upstream process or socket terminates, preventing zombie bridges.
//! - Shuts down cleanly (`exit 0`) after `idle_timeout` without activity.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use reqwest::Method;
use rmcp::handler::client::ClientHandler;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, CompleteRequestParams,
    CompleteResult, ContentBlock, ErrorCode, ErrorData, GetPromptRequestParams, GetPromptResponse,
    Implementation, JsonObject, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, Prompt,
    ReadResourceRequestParams, ReadResourceResponse, Resource, ResourceTemplate,
    ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{
    NotificationContext, RequestContext, RoleClient, RoleServer, RunningService, ServiceExt,
};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::Error;
use crate::exchange::{BridgePeer, Failure, Reply, bears_marker, exchange};
use crate::jsonrpc::{RpcConnection, RpcPool, Target as RpcTarget};
use crate::mcp::{Introspected, McpTarget};
use crate::ws::{WsFrame, WsKey, WsPool};

/// Callback projecting an introspected MCP catalog into self-contained Usage KDL for `/usage.kdl`.
pub type KdlRenderer = Arc<dyn Fn(&Introspected) -> String + Send + Sync>;

/// The version of what a bridge promises to clients that send it requests without asking for its health first.
///
/// A bridge of version 1 marks every answer as its own, and says so when it did not run a request.
/// Raise it when clients come to rely on something that bridges which are already running do not do.
pub const BRIDGE_PROTOCOL: u32 = 1;

/// Metadata written to `--endpoint-file` and stdout once a bridge is bound and ready.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeEndpoint {
    pub kind: String,
    pub url: String,
    pub target: String,
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The [`BRIDGE_PROTOCOL`] of the bridge, or 0 for one that is too old to say.
    #[serde(default)]
    pub protocol: u32,
}

/// Configuration common to every bridge mode.
#[derive(Clone)]
pub struct BridgeConfig {
    /// Address to listen on (e.g. `127.0.0.1:0` or `127.0.0.1:9126`).
    pub listen: String,
    /// Shutdown cleanly after this long without HTTP activity (`None` disables idle expiry).
    pub idle_timeout: Option<Duration>,
    /// Optional path where [`BridgeEndpoint`] JSON is written atomically (`0600` on Unix).
    pub endpoint_file: Option<PathBuf>,
    /// Whether to install OS signal handlers (`SIGINT` / `SIGTERM`) for graceful shutdown.
    pub handle_signals: bool,
    /// Require a bearer token on all bridge HTTP requests (default `true`).
    pub require_auth: bool,
    /// Optional explicit bearer token; when `None` and `require_auth` is true, a random UUID token is generated automatically.
    pub auth_token: Option<String>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:0".to_string(),
            idle_timeout: Some(Duration::from_secs(600)),
            endpoint_file: None,
            handle_signals: true,
            require_auth: true,
            auth_token: None,
        }
    }
}

impl BridgeConfig {
    fn resolve_token(&self) -> Option<String> {
        if !self.require_auth {
            return None;
        }
        Some(
            self.auth_token
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| {
                    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
                }),
        )
    }
}

/// Handle to a running in-process bridge (useful for embedding and tests).
pub struct RunningBridge {
    pub endpoint: BridgeEndpoint,
    pub addr: SocketAddr,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<Result<(), Error>>,
}

impl RunningBridge {
    /// Request graceful shutdown and wait for the bridge task to exit.
    pub async fn shutdown(self) -> Result<(), Error> {
        self.cancel.cancel();
        self.join
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?
    }

    /// Wait until the bridge stops on its own (e.g. idle timeout, upstream crash, or signal).
    pub async fn wait(self) -> Result<(), Error> {
        self.join
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?
    }
}

/// Tracks last request activity for idle timeout expiry.
#[derive(Clone)]
struct ActivityTracker {
    activity: Arc<std::sync::Mutex<Activity>>,
    idle_timeout: Option<Duration>,
    cancel: CancellationToken,
}

struct Activity {
    active: usize,
    last_finished: Instant,
}

impl Activity {
    fn idle(&self) -> Duration {
        if self.active == 0 {
            self.last_finished.elapsed()
        } else {
            Duration::ZERO
        }
    }
}

struct ActiveRequest(Arc<std::sync::Mutex<Activity>>);

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        let mut activity = self.0.lock().unwrap();
        activity.last_finished = Instant::now();
        activity.active -= 1;
    }
}

impl ActivityTracker {
    fn new(idle_timeout: Option<Duration>, cancel: CancellationToken) -> Self {
        Self {
            activity: Arc::new(std::sync::Mutex::new(Activity {
                active: 0,
                last_finished: Instant::now(),
            })),
            idle_timeout,
            cancel,
        }
    }

    fn begin(&self) -> ActiveRequest {
        self.activity.lock().unwrap().active += 1;
        ActiveRequest(self.activity.clone())
    }

    fn idle_ms(&self) -> u64 {
        self.activity.lock().unwrap().idle().as_millis() as u64
    }

    fn spawn_watchdog(&self) {
        let Some(limit) = self.idle_timeout else {
            return;
        };
        if limit.is_zero() {
            return;
        }
        let tracker = self.clone();
        let tick = (limit / 4).clamp(Duration::from_millis(25), Duration::from_secs(1));
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tick);
            loop {
                tokio::select! {
                    _ = tracker.cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let activity = tracker.activity.lock().unwrap();
                        if activity.idle() >= limit {
                            tracker.cancel.cancel();
                            break;
                        }
                    }
                }
            }
        });
    }
}

// ============================================================================
// Security middleware: loopback Host validation + constant-time Bearer auth
// ============================================================================

pub(crate) const BRIDGE_MARKER_HEADER: &str = "x-nusage-bridge";
/// Marks an answer to a request that the bridge turned away without running it.
pub(crate) const BRIDGE_REFUSED_HEADER: &str = "x-nusage-bridge-refused";
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct AuthGuard {
    token: Option<Arc<String>>,
    kind: &'static str,
}

async fn guard_middleware(State(guard): State<AuthGuard>, req: Request, next: Next) -> Response {
    if let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "bridge accepts loopback Host headers only" })),
        )
            .into_response();
    }

    let mut resp = if let Some(expected) = &guard.token {
        let presented = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !presented.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes())) {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing or invalid bridge bearer token" })),
            )
                .into_response()
        } else {
            next.run(req).await
        }
    } else {
        next.run(req).await
    };

    resp.headers_mut().insert(
        header::HeaderName::from_static(BRIDGE_MARKER_HEADER),
        HeaderValue::from_static(guard.kind),
    );
    resp
}

/// What every kind of bridge knows about the upstream it holds open.
trait BridgeState: Clone + Send + Sync + 'static {
    fn tracker(&self) -> &ActivityTracker;

    /// Whether the upstream can still serve a request, `GET /health` included.
    fn upstream_alive(&self) -> impl Future<Output = bool> + Send;
}

/// Turn a request away before it runs when the upstream is gone or the bridge is shutting down.
///
/// Clients send requests to a bridge they know without asking `GET /health` first. [`BRIDGE_REFUSED_HEADER`] tells them that this one did not run, so that even a request that changes something can go to the bridge that replaces this one.
async fn refuse_without_upstream<S: BridgeState>(
    State(state): State<S>,
    req: Request,
    next: Next,
) -> Response {
    let active = state.tracker().begin();
    let cancel = &state.tracker().cancel;
    if !cancel.is_cancelled() && state.upstream_alive().await {
        let response = next.run(req).await;
        // rmcp can start an SSE response before the handler finishes.
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ty| ty.starts_with("text/event-stream"))
        {
            use futures_util::StreamExt;
            return response.map(|body| {
                axum::body::Body::from_stream(body.into_data_stream().inspect(move |_| {
                    let _keep_alive = &active;
                }))
            });
        }
        return response;
    }
    cancel.cancel();
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(BRIDGE_REFUSED_HEADER, "true")],
        Json(json!({ "error": "bridge is shutting down or its upstream has closed" })),
    )
        .into_response()
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    let lower = host_only.to_ascii_lowercase();
    lower == "127.0.0.1" || lower == "::1" || lower == "localhost" || lower.ends_with(".localhost")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn spawn_signal_handler(cancel: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = tokio::signal::ctrl_c() => { cancel.cancel(); }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => { cancel.cancel(); }
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = tokio::signal::ctrl_c() => { cancel.cancel(); }
            }
        }
    });
}

fn write_endpoint_file(path: &Path, endpoint: &BridgeEndpoint) -> Result<(), Error> {
    let bytes = serde_json::to_vec_pretty(endpoint)?;
    crate::private_fs::write_private_file_atomic(path, &bytes)
}

/// Verify that a `--headers-file` is a private regular file (not a symlink, owned by current user with no group/other permissions on Unix), read its contents, and immediately unlink it.
pub fn read_and_unlink_headers_file(path: &Path) -> Result<String, Error> {
    crate::private_fs::read_and_unlink_private_file(path)
}

async fn bind_listener(listen: &str) -> Result<(TcpListener, SocketAddr), Error> {
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|e| Error::Io(std::io::Error::new(e.kind(), format!("bind {listen}: {e}"))))?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

// ============================================================================
// MCP Bridge: Streamable HTTP (/mcp) + cached /usage.kdl + /catalog + /health
// ============================================================================

#[derive(Default)]
struct McpCache {
    tools: Option<Vec<Tool>>,
    resources: Option<Vec<Resource>>,
    resource_templates: Option<Vec<ResourceTemplate>>,
    prompts: Option<Vec<Prompt>>,
    usage_kdl: Option<String>,
    tools_gen: u64,
    resources_gen: u64,
    prompts_gen: u64,
    kdl_gen: u64,
}

#[derive(Clone)]
struct BridgeClientHandler {
    cache: Arc<RwLock<McpCache>>,
}

impl ClientHandler for BridgeClientHandler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info = Implementation::new("nusage-bridge", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let mut guard = self.cache.write().await;
        guard.tools = None;
        guard.usage_kdl = None;
        guard.tools_gen = guard.tools_gen.wrapping_add(1);
        guard.kdl_gen = guard.kdl_gen.wrapping_add(1);
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let mut guard = self.cache.write().await;
        guard.resources = None;
        guard.resource_templates = None;
        guard.usage_kdl = None;
        guard.resources_gen = guard.resources_gen.wrapping_add(1);
        guard.kdl_gen = guard.kdl_gen.wrapping_add(1);
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let mut guard = self.cache.write().await;
        guard.prompts = None;
        guard.usage_kdl = None;
        guard.prompts_gen = guard.prompts_gen.wrapping_add(1);
        guard.kdl_gen = guard.kdl_gen.wrapping_add(1);
    }
}

#[derive(Clone)]
struct McpBridgeState {
    target: Arc<McpTarget>,
    upstream: Arc<RunningService<RoleClient, BridgeClientHandler>>,
    cache: Arc<RwLock<McpCache>>,
    renderer: KdlRenderer,
    tracker: ActivityTracker,
    endpoint: BridgeEndpoint,
}

impl BridgeState for McpBridgeState {
    fn tracker(&self) -> &ActivityTracker {
        &self.tracker
    }

    async fn upstream_alive(&self) -> bool {
        !self.upstream.is_closed() && !self.upstream.is_transport_closed()
    }
}

impl McpBridgeState {
    async fn run_list<T>(
        &self,
        request: impl Future<Output = Result<T, rmcp::ServiceError>>,
    ) -> Result<T, ErrorData> {
        self.target
            .discovery("list", self.run_upstream(request))
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?
    }

    async fn run_upstream<T, F>(&self, fut: F) -> Result<T, ErrorData>
    where
        F: std::future::Future<Output = Result<T, rmcp::ServiceError>>,
    {
        tokio::select! {
            biased;
            _ = self.tracker.cancel.cancelled() => Err(ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                "MCP bridge shutting down",
                None,
            )),
            res = fut => res.map_err(service_err_to_mcp),
        }
    }

    async fn list_tools_cached(&self) -> Result<Vec<Tool>, ErrorData> {
        let generation = {
            let guard = self.cache.read().await;
            if let Some(tools) = guard.tools.clone() {
                return Ok(tools);
            }
            guard.tools_gen
        };
        let tools = self.run_list(self.upstream.list_all_tools()).await?;
        let mut guard = self.cache.write().await;
        if guard.tools_gen == generation {
            guard.tools = Some(tools.clone());
        }
        Ok(tools)
    }

    async fn list_resources_cached(&self) -> Result<Vec<Resource>, ErrorData> {
        let generation = {
            let guard = self.cache.read().await;
            if let Some(resources) = guard.resources.clone() {
                return Ok(resources);
            }
            guard.resources_gen
        };
        let resources = self.run_list(self.upstream.list_all_resources()).await?;
        let mut guard = self.cache.write().await;
        if guard.resources_gen == generation {
            guard.resources = Some(resources.clone());
        }
        Ok(resources)
    }

    async fn list_resource_templates_cached(&self) -> Result<Vec<ResourceTemplate>, ErrorData> {
        let generation = {
            let guard = self.cache.read().await;
            if let Some(templates) = guard.resource_templates.clone() {
                return Ok(templates);
            }
            guard.resources_gen
        };
        let templates = self
            .run_list(self.upstream.list_all_resource_templates())
            .await?;
        let mut guard = self.cache.write().await;
        if guard.resources_gen == generation {
            guard.resource_templates = Some(templates.clone());
        }
        Ok(templates)
    }

    async fn list_prompts_cached(&self) -> Result<Vec<Prompt>, ErrorData> {
        let generation = {
            let guard = self.cache.read().await;
            if let Some(prompts) = guard.prompts.clone() {
                return Ok(prompts);
            }
            guard.prompts_gen
        };
        let prompts = self.run_list(self.upstream.list_all_prompts()).await?;
        let mut guard = self.cache.write().await;
        if guard.prompts_gen == generation {
            guard.prompts = Some(prompts.clone());
        }
        Ok(prompts)
    }

    async fn introspected(&self) -> Result<Introspected, Error> {
        let caps = self.upstream.peer_info().map(|p| p.capabilities.clone());
        let fetch_tools = caps.as_ref().is_none_or(|c| c.tools.is_some());
        let fetch_resources = caps.as_ref().is_none_or(|c| c.resources.is_some());
        let fetch_prompts = caps.as_ref().is_none_or(|c| c.prompts.is_some());

        let tools = if fetch_tools {
            self.list_tools_cached()
                .await
                .map_err(|e| Error::Mcp(format!("tools/list failed: {e}")))?
        } else {
            Vec::new()
        };
        let resources = if fetch_resources {
            match self.list_resources_cached().await {
                Ok(items) => items,
                Err(e) if caps.is_none() && e.code == ErrorCode::METHOD_NOT_FOUND => Vec::new(),
                Err(e) => return Err(Error::Mcp(format!("resources/list failed: {e}"))),
            }
        } else {
            Vec::new()
        };
        let resource_templates = if fetch_resources {
            match self.list_resource_templates_cached().await {
                Ok(items) => items,
                Err(e) if self.tracker.cancel.is_cancelled() => {
                    return Err(Error::Mcp(format!("resources/templates/list failed: {e}")));
                }
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let prompts = if fetch_prompts {
            match self.list_prompts_cached().await {
                Ok(items) => items,
                Err(e) if caps.is_none() && e.code == ErrorCode::METHOD_NOT_FOUND => Vec::new(),
                Err(e) => return Err(Error::Mcp(format!("prompts/list failed: {e}"))),
            }
        } else {
            Vec::new()
        };
        Ok(Introspected {
            tools,
            resources,
            resource_templates,
            prompts,
        })
    }

    async fn usage_kdl(&self) -> Result<String, Error> {
        let generation = {
            let guard = self.cache.read().await;
            if let Some(kdl) = guard.usage_kdl.clone() {
                return Ok(kdl);
            }
            guard.kdl_gen
        };
        let cat = self.introspected().await?;
        let kdl = (self.renderer)(&cat);
        let mut guard = self.cache.write().await;
        if guard.kdl_gen == generation {
            guard.usage_kdl = Some(kdl.clone());
        }
        Ok(kdl)
    }
}

fn service_err_to_mcp(err: rmcp::ServiceError) -> ErrorData {
    match err {
        rmcp::ServiceError::McpError(data) => data,
        other => ErrorData::new(
            ErrorCode::INTERNAL_ERROR,
            crate::mcp::service_message(other),
            None,
        ),
    }
}

#[derive(Clone)]
struct McpProxyHandler {
    state: McpBridgeState,
}

impl ServerHandler for McpProxyHandler {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        if let Some(peer) = self.state.upstream.peer_info() {
            info.capabilities = peer.capabilities.clone();
            if let Some(si) = &peer.server_info {
                info.server_info = si.clone();
            }
            info.instructions = peer.instructions.clone();
        } else {
            info.capabilities.tools = Some(Default::default());
            info.server_info = Implementation::new("nusage-mcp-bridge", env!("CARGO_PKG_VERSION"));
        }
        info
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.as_ref().and_then(|p| p.cursor.as_ref()).is_none() {
            let tools = self.state.list_tools_cached().await?;
            return Ok(ListToolsResult::with_all_items(tools));
        }
        self.state
            .run_list(self.state.upstream.list_tools(request))
            .await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.state
            .run_upstream(self.state.upstream.call_tool_once(request))
            .await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        if request.as_ref().and_then(|p| p.cursor.as_ref()).is_none() {
            let resources = self.state.list_resources_cached().await?;
            return Ok(ListResourcesResult::with_all_items(resources));
        }
        self.state
            .run_list(self.state.upstream.list_resources(request))
            .await
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        self.state
            .run_list(self.state.upstream.list_resource_templates(request))
            .await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.state
            .run_upstream(self.state.upstream.read_resource_once(request))
            .await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        if request.as_ref().and_then(|p| p.cursor.as_ref()).is_none() {
            let prompts = self.state.list_prompts_cached().await?;
            return Ok(ListPromptsResult::with_all_items(prompts));
        }
        self.state
            .run_list(self.state.upstream.list_prompts(request))
            .await
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let res = self
            .state
            .run_upstream(self.state.upstream.get_prompt(request))
            .await?;
        Ok(GetPromptResponse::Complete(res))
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        self.state
            .run_upstream(self.state.upstream.complete(request))
            .await
    }
}

async fn connect_mcp_upstream(
    target: &McpTarget,
    handler: BridgeClientHandler,
) -> Result<RunningService<RoleClient, BridgeClientHandler>, Error> {
    match target {
        McpTarget::Stdio { command, args } => {
            let mut cmd = Command::new(command);
            cmd.args(args);
            cmd.kill_on_drop(true);
            let transport = TokioChildProcess::new(cmd)
                .map_err(|e| Error::Mcp(format!("spawn `{command}`: {e}")))?;
            handler
                .serve(transport)
                .await
                .map_err(|e| Error::Mcp(format!("MCP stdio initialize failed: {e}")))
        }
        McpTarget::Http { url, headers } => {
            let transport = crate::mcp::build_streamable_http_transport(url, headers)?;
            handler
                .serve(transport)
                .await
                .map_err(crate::mcp::http_init_error)
        }
        McpTarget::WebMcp { .. } => Err(Error::Invalid(
            "use `start_webmcp` (`--kind webmcp`) for WebMCP targets".into(),
        )),
    }
}

async fn mcp_health(State(state): State<McpBridgeState>) -> Response {
    if !state.upstream_alive().await {
        state.tracker.cancel.cancel();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "kind": "mcp",
                "error": "upstream MCP server closed",
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "kind": "mcp",
        "target": state.endpoint.target,
        "url": state.endpoint.url,
        "mcp_url": format!("{}/mcp", state.endpoint.url),
        "usage_kdl_url": format!("{}/usage.kdl", state.endpoint.url),
        "pid": state.endpoint.pid,
        "idle_ms": state.tracker.idle_ms(),
        "idle_timeout_ms": state.endpoint.idle_timeout_ms,
    }))
    .into_response()
}

async fn mcp_usage_kdl(State(state): State<McpBridgeState>) -> Response {
    let res = tokio::select! {
        biased;
        _ = state.tracker.cancel.cancelled() => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "MCP bridge shutting down" })),
            )
                .into_response();
        }
        res = state.usage_kdl() => res,
    };
    match res {
        Ok(kdl) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            kdl,
        )
            .into_response(),
        Err(err) if state.tracker.cancel.is_cancelled() => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BridgeCatalogPayload {
    nusage_bridge: String,
    tools: Vec<Tool>,
    resources: Vec<Resource>,
    #[serde(default)]
    resource_templates: Vec<ResourceTemplate>,
    prompts: Vec<Prompt>,
}

async fn mcp_catalog(State(state): State<McpBridgeState>) -> Response {
    let res = tokio::select! {
        biased;
        _ = state.tracker.cancel.cancelled() => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "MCP bridge shutting down" })),
            )
                .into_response();
        }
        res = state.introspected() => res,
    };
    match res {
        Ok(cat) => Json(BridgeCatalogPayload {
            nusage_bridge: "mcp".to_string(),
            tools: cat.tools,
            resources: cat.resources,
            resource_templates: cat.resource_templates,
            prompts: cat.prompts,
        })
        .into_response(),
        Err(err) if state.tracker.cancel.is_cancelled() => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Start an MCP Streamable HTTP + cached `/usage.kdl` bridge bound to `config.listen`.
pub async fn start_mcp(
    target: McpTarget,
    renderer: KdlRenderer,
    config: BridgeConfig,
) -> Result<RunningBridge, Error> {
    let cache = Arc::new(RwLock::new(McpCache::default()));
    let handler = BridgeClientHandler {
        cache: cache.clone(),
    };
    let upstream = Arc::new(
        target
            .discovery("initialize", connect_mcp_upstream(&target, handler))
            .await??,
    );

    let (listener, addr) = bind_listener(&config.listen).await?;
    let cancel = CancellationToken::new();
    let tracker = ActivityTracker::new(config.idle_timeout, cancel.clone());
    tracker.spawn_watchdog();
    if config.handle_signals {
        spawn_signal_handler(cancel.clone());
    }

    // Monitor upstream health so a crashed child exits the bridge promptly.
    let health_monitor = {
        let up = upstream.clone();
        let ct = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = interval.tick() => {
                        if up.is_closed() || up.is_transport_closed() {
                            ct.cancel();
                            break;
                        }
                    }
                }
            }
        })
    };

    let token = config.resolve_token();
    let endpoint = BridgeEndpoint {
        kind: "mcp".to_string(),
        url: format!("http://{addr}"),
        target: target.describe(),
        pid: std::process::id(),
        idle_timeout_ms: config.idle_timeout.map(|d| d.as_millis() as u64),
        token: token.clone(),
        protocol: BRIDGE_PROTOCOL,
    };
    if let Some(ref path) = config.endpoint_file {
        write_endpoint_file(path, &endpoint)?;
    }

    let state = McpBridgeState {
        target: Arc::new(target),
        upstream: upstream.clone(),
        cache,
        renderer,
        tracker,
        endpoint: endpoint.clone(),
    };

    let mut http_cfg = StreamableHttpServerConfig::default();
    http_cfg.legacy_session_mode = false;
    http_cfg.json_response = true;
    http_cfg.cancellation_token = cancel.child_token();
    let proxy_state = state.clone();
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(McpProxyHandler {
                state: proxy_state.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let guard = AuthGuard {
        token: token.map(Arc::new),
        kind: "mcp",
    };
    let app = Router::new()
        .route("/usage.kdl", get(mcp_usage_kdl))
        .route("/catalog", get(mcp_catalog))
        .nest_service("/mcp", mcp_service)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_without_upstream::<McpBridgeState>,
        ))
        .route("/health", get(mcp_health))
        .with_state(state)
        .layer(middleware::from_fn_with_state(guard, guard_middleware));

    let endpoint_file = config.endpoint_file.clone();
    let shutdown_cancel = cancel.clone();
    let wait_cancel = cancel.clone();
    let join = tokio::spawn(async move {
        let res = {
            let upstream_on_shutdown = upstream.clone();
            let mut server_fut = Box::pin(
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        shutdown_cancel.cancelled().await;
                        upstream_on_shutdown.cancellation_token().cancel();
                    })
                    .into_future(),
            );
            tokio::select! {
                res = &mut server_fut => res.map_err(Error::Io),
                _ = wait_cancel.cancelled() => {
                    upstream.cancellation_token().cancel();
                    match tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, &mut server_fut).await {
                        Ok(res) => res.map_err(Error::Io),
                        Err(_) => Ok(()),
                    }
                }
            }
        };
        let _ = health_monitor.await;
        // Always cancel the upstream service even if another Arc clone still lingers, then
        // await full graceful teardown when we hold the sole remaining reference.
        upstream.cancellation_token().cancel();
        if let Ok(owned) = Arc::try_unwrap(upstream) {
            let _ = tokio::time::timeout(Duration::from_secs(2), owned.cancel()).await;
        }
        if let Some(path) = endpoint_file {
            let _ = std::fs::remove_file(path);
        }
        res
    });

    Ok(RunningBridge {
        endpoint,
        addr,
        cancel,
        join,
    })
}

// ============================================================================
// WebMCP -> MCP Bridge: CDP WebMCP domain exposed as standard Streamable HTTP /mcp + /usage.kdl
// ============================================================================

const MAX_EARLY_INVOCATION_RESPONSES: usize = 256;

#[derive(Clone)]
struct WebMcpEntry {
    tool_id: String,
    has_explicit_tool_id: bool,
    frame_id: String,
    seq: u64,
    mcp_tool: Tool,
}

#[derive(Default)]
struct InvocationBook {
    waiters: HashMap<String, oneshot::Sender<Value>>,
    early: HashMap<String, Value>,
    early_order: VecDeque<String>,
}

impl InvocationBook {
    fn deliver(&mut self, invocation_id: &str, payload: Value) {
        if let Some(tx) = self.waiters.remove(invocation_id) {
            let _ = tx.send(payload);
            return;
        }
        if !self.early.contains_key(invocation_id) {
            self.early_order.push_back(invocation_id.to_string());
        }
        self.early.insert(invocation_id.to_string(), payload);
        while self.early.len() > MAX_EARLY_INVOCATION_RESPONSES {
            if let Some(oldest) = self.early_order.pop_front() {
                self.early.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn take_or_register(
        &mut self,
        invocation_id: String,
    ) -> Result<Value, oneshot::Receiver<Value>> {
        if let Some(payload) = self.early.remove(&invocation_id) {
            return Ok(payload);
        }
        let (tx, rx) = oneshot::channel();
        self.waiters.insert(invocation_id, tx);
        Err(rx)
    }

    fn cancel(&mut self, invocation_id: &str) {
        self.waiters.remove(invocation_id);
        self.early.remove(invocation_id);
    }
}

#[derive(Clone)]
struct WebMcpState {
    conn: RpcConnection,
    session_id: Option<String>,
    /// Keyed by CDP `toolId` so removing an older registration never clobbers a newly registered tool with the same `name`.
    tools: Arc<RwLock<BTreeMap<String, WebMcpEntry>>>,
    usage_kdl: Arc<RwLock<Option<String>>>,
    invocations: Arc<Mutex<InvocationBook>>,
    renderer: KdlRenderer,
    tracker: ActivityTracker,
    endpoint: BridgeEndpoint,
}

impl BridgeState for WebMcpState {
    fn tracker(&self) -> &ActivityTracker {
        &self.tracker
    }

    async fn upstream_alive(&self) -> bool {
        self.conn.is_alive()
    }
}

impl WebMcpState {
    async fn active_tools(&self) -> Vec<Tool> {
        let guard = self.tools.read().await;
        // Deduplicate by MCP tool name, keeping the latest registration by `seq`.
        let mut by_name: BTreeMap<&str, &WebMcpEntry> = BTreeMap::new();
        for entry in guard.values() {
            let name = entry.mcp_tool.name.as_ref();
            let replace = by_name.get(name).is_none_or(|prev| entry.seq >= prev.seq);
            if replace {
                by_name.insert(name, entry);
            }
        }
        by_name.into_values().map(|e| e.mcp_tool.clone()).collect()
    }

    async fn lookup_tool(&self, name: &str) -> Option<WebMcpEntry> {
        let guard = self.tools.read().await;
        guard
            .values()
            .filter(|e| e.mcp_tool.name.as_ref() == name)
            .max_by_key(|e| e.seq)
            .cloned()
    }

    async fn introspected(&self) -> Introspected {
        Introspected {
            tools: self.active_tools().await,
            resources: Vec::new(),
            resource_templates: Vec::new(),
            prompts: Vec::new(),
        }
    }

    async fn usage_kdl(&self) -> String {
        if let Some(cached) = self.usage_kdl.read().await.clone() {
            return cached;
        }
        let intro = self.introspected().await;
        let kdl = (self.renderer)(&intro);
        *self.usage_kdl.write().await = Some(kdl.clone());
        kdl
    }
}

fn cdp_tool_to_entry(val: &Value, seq: u64) -> Option<WebMcpEntry> {
    let name = val.get("name").and_then(Value::as_str)?.to_string();
    let desc = val
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let frame_id = val
        .get("frameId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (tool_id, has_explicit_tool_id) = match val.get("toolId").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => (id.to_string(), true),
        _ => (format!("{frame_id}:{name}"), false),
    };

    let schema_val = val
        .get("inputSchema")
        .or_else(|| val.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    let schema_obj: JsonObject = match schema_val {
        Value::Object(map) => map,
        _ => {
            let mut m = JsonObject::new();
            m.insert("type".into(), Value::String("object".into()));
            m
        }
    };

    let mut tool = Tool::new(name, desc, Arc::new(schema_obj));
    if let Some(Value::Object(out_map)) = val.get("outputSchema") {
        tool.output_schema = Some(Arc::new(out_map.clone()));
    }
    if let Some(Value::Object(ann_obj)) = val.get("annotations") {
        let read_only = ann_obj.get("readOnly").and_then(Value::as_bool);
        let consequential = ann_obj.get("consequential").and_then(Value::as_bool);
        if read_only.is_some() || consequential.is_some() {
            let mut ann = ToolAnnotations::new();
            ann.read_only_hint = read_only;
            ann.destructive_hint = consequential;
            tool.annotations = Some(ann);
        }
    }

    Some(WebMcpEntry {
        tool_id,
        has_explicit_tool_id,
        frame_id,
        seq,
        mcp_tool: tool,
    })
}

fn webmcp_error_message(payload: &Value) -> Option<String> {
    let status = payload.get("status").and_then(Value::as_str);
    let error_text = payload
        .get("errorText")
        .and_then(Value::as_str)
        .or_else(|| payload.get("error").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let exception = payload.get("exception").filter(|v| !v.is_null());
    let failed_status = matches!(status, Some("Error") | Some("Canceled"));

    if !failed_status && error_text.is_none() && exception.is_none() {
        return None;
    }
    if let Some(msg) = error_text {
        return Some(msg.to_string());
    }
    if let Some(ex) = exception {
        if let Some(desc) = ex
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(desc.to_string());
        }
        if let Some(val) = ex.get("value") {
            return Some(match val {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            });
        }
        return Some(ex.to_string());
    }
    Some(format!(
        "WebMCP tool invocation {}",
        status.unwrap_or("Error")
    ))
}

#[derive(Clone)]
struct WebMcpProxyHandler {
    state: WebMcpState,
}

impl ServerHandler for WebMcpProxyHandler {
    fn get_info(&self) -> ServerConfig {
        let mut caps = ServerCapabilities::default();
        caps.tools = Some(Default::default());
        let mut info = ServerConfig::default();
        info.capabilities = caps;
        info.server_info = Implementation::new("nusage-webmcp-bridge", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.state.active_tools().await;
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(entry) = self.state.lookup_tool(request.name.as_ref()).await else {
            return Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                format!("unknown WebMCP tool `{}`", request.name),
                None,
            ));
        };

        let input = Value::Object(request.arguments.unwrap_or_default());
        // Upstream CDP `WebMCP.invokeTool` requires `{ frameId, toolId | toolName, input }`
        // with strictly one of `toolId` or `toolName`.
        let params = if entry.has_explicit_tool_id {
            json!({
                "frameId": entry.frame_id,
                "toolId": entry.tool_id,
                "input": input,
            })
        } else {
            json!({
                "frameId": entry.frame_id,
                "toolName": entry.mcp_tool.name.as_ref(),
                "input": input,
            })
        };

        let invoke_resp = self
            .state
            .conn
            .request(
                "WebMCP.invokeTool",
                params,
                self.state.session_id.as_deref(),
            )
            .await
            .map_err(|err| {
                ErrorData::new(
                    ErrorCode::INTERNAL_ERROR,
                    format!("WebMCP.invokeTool failed: {err}"),
                    None,
                )
            })?;

        let Some(invocation_id) = invoke_resp
            .get("invocationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            return Err(ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                format!("WebMCP.invokeTool returned no invocationId: {invoke_resp}"),
                None,
            ));
        };

        let wait = self
            .state
            .invocations
            .lock()
            .await
            .take_or_register(invocation_id.clone());

        let payload = match wait {
            Ok(early_payload) => early_payload,
            Err(rx) => match tokio::time::timeout(Duration::from_secs(60), rx).await {
                Ok(Ok(val)) => val,
                Ok(Err(_)) => {
                    return Err(ErrorData::new(
                        ErrorCode::INTERNAL_ERROR,
                        "WebMCP response channel closed",
                        None,
                    ));
                }
                Err(_) => {
                    self.state.invocations.lock().await.cancel(&invocation_id);
                    // Best-effort cancel upstream invocation so browser execution doesn't linger.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        self.state.conn.request(
                            "WebMCP.cancelInvocation",
                            json!({ "invocationId": invocation_id }),
                            self.state.session_id.as_deref(),
                        ),
                    )
                    .await;
                    return Err(ErrorData::new(
                        ErrorCode::INTERNAL_ERROR,
                        format!(
                            "timed out waiting for WebMCP.toolResponded (invocationId={invocation_id})"
                        ),
                        None,
                    ));
                }
            },
        };

        if let Some(err_msg) = webmcp_error_message(&payload) {
            return Ok(CallToolResponse::from(CallToolResult::error(vec![
                ContentBlock::text(err_msg),
            ])));
        }
        let output = payload.get("output");
        let text = match output {
            Some(Value::String(s)) => s.clone(),
            Some(other) => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
            None => String::new(),
        };
        let mut res = CallToolResult::success(vec![ContentBlock::text(text)]);
        if let Some(val @ Value::Object(_)) = output {
            res.structured_content = Some(val.clone());
        }
        Ok(CallToolResponse::from(res))
    }
}

async fn webmcp_health(State(state): State<WebMcpState>) -> Response {
    if !state.upstream_alive().await {
        state.tracker.cancel.cancel();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "kind": "webmcp",
                "error": "upstream CDP WebSocket closed",
            })),
        )
            .into_response();
    }
    let tool_count = state.active_tools().await.len();
    Json(json!({
        "ok": true,
        "kind": "webmcp",
        "target": state.endpoint.target,
        "url": state.endpoint.url,
        "mcp_url": format!("{}/mcp", state.endpoint.url),
        "usage_kdl_url": format!("{}/usage.kdl", state.endpoint.url),
        "tool_count": tool_count,
        "pid": state.endpoint.pid,
        "idle_ms": state.tracker.idle_ms(),
        "idle_timeout_ms": state.endpoint.idle_timeout_ms,
    }))
    .into_response()
}

async fn webmcp_usage_kdl(State(state): State<WebMcpState>) -> Response {
    let kdl = state.usage_kdl().await;
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        kdl,
    )
        .into_response()
}

async fn webmcp_catalog(State(state): State<WebMcpState>) -> Response {
    let cat = state.introspected().await;
    Json(BridgeCatalogPayload {
        nusage_bridge: "webmcp".to_string(),
        tools: cat.tools,
        resources: cat.resources,
        resource_templates: cat.resource_templates,
        prompts: cat.prompts,
    })
    .into_response()
}

/// Start a WebMCP-over-CDP → MCP Streamable HTTP bridge bound to `config.listen`.
pub async fn start_webmcp(
    cdp_ws_url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    renderer: KdlRenderer,
    config: BridgeConfig,
) -> Result<RunningBridge, Error> {
    let pool = RpcPool::new();
    let cdp_target = RpcTarget::Ws {
        url: cdp_ws_url.clone(),
        headers,
        // Chrome CDP strictly rejects `"jsonrpc": "2.0"` in outbound request frames.
        omit_jsonrpc: true,
    };
    let conn = pool.connect(&cdp_target).await?;

    let tools = Arc::new(RwLock::new(BTreeMap::<String, WebMcpEntry>::new()));
    let tool_seq = Arc::new(AtomicU64::new(1));
    let usage_kdl = Arc::new(RwLock::new(None::<String>));
    let invocations = Arc::new(Mutex::new(InvocationBook::default()));

    // Subscribe BEFORE enabling WebMCP so initial `WebMCP.toolsAdded` events are never missed.
    let mut rx = conn.subscribe();
    let cancel = CancellationToken::new();

    {
        let tools_bg = tools.clone();
        let seq_bg = tool_seq.clone();
        let kdl_bg = usage_kdl.clone();
        let invocations_bg = invocations.clone();
        let sid_filter = session_id.clone();
        let ct = cancel.clone();
        let conn_bg = conn.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    ev = rx.recv() => {
                        let Ok(event) = ev else {
                            if !conn_bg.is_alive() {
                                ct.cancel();
                                break;
                            }
                            continue;
                        };
                        if let Some(ref wanted_sid) = sid_filter
                            && event.session_id.as_deref() != Some(wanted_sid.as_str())
                        {
                            continue;
                        }
                        match event.method.as_str() {
                            "WebMCP.toolsAdded" => {
                                if let Some(arr) = event.params.get("tools").and_then(Value::as_array) {
                                    let mut map = tools_bg.write().await;
                                    for item in arr {
                                        let seq = seq_bg.fetch_add(1, Ordering::Relaxed);
                                        if let Some(entry) = cdp_tool_to_entry(item, seq) {
                                            map.insert(entry.tool_id.clone(), entry);
                                        }
                                    }
                                    *kdl_bg.write().await = None;
                                }
                            }
                            "WebMCP.toolsRemoved" => {
                                if let Some(arr) = event
                                    .params
                                    .get("tools")
                                    .or_else(|| event.params.get("toolNames"))
                                    .and_then(Value::as_array)
                                {
                                    let mut map = tools_bg.write().await;
                                    for item in arr {
                                        if let Some(tid) = item
                                            .get("toolId")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                        {
                                            map.remove(tid);
                                        } else if let Some(name) = item
                                            .as_str()
                                            .or_else(|| item.get("name").and_then(Value::as_str))
                                        {
                                            let frame = item.get("frameId").and_then(Value::as_str);
                                            map.retain(|_, entry| {
                                                let name_matches =
                                                    entry.mcp_tool.name.as_ref() == name;
                                                let frame_matches = frame
                                                    .is_none_or(|f| entry.frame_id == f);
                                                !(name_matches && frame_matches)
                                            });
                                        }
                                    }
                                    *kdl_bg.write().await = None;
                                }
                            }
                            "WebMCP.toolResponded" => {
                                if let Some(inv_id) = event
                                    .params
                                    .get("invocationId")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned)
                                {
                                    invocations_bg.lock().await.deliver(&inv_id, event.params);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
    }

    // Enable the CDP WebMCP domain (ignore if an upstream test server doesn't return fields).
    let _ = conn
        .request("WebMCP.enable", json!({}), session_id.as_deref())
        .await?;

    let (listener, addr) = bind_listener(&config.listen).await?;
    let tracker = ActivityTracker::new(config.idle_timeout, cancel.clone());
    tracker.spawn_watchdog();
    if config.handle_signals {
        spawn_signal_handler(cancel.clone());
    }

    // Monitor upstream CDP socket health.
    {
        let c = conn.clone();
        let ct = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = interval.tick() => {
                        if !c.is_alive() {
                            ct.cancel();
                            break;
                        }
                    }
                }
            }
        });
    }

    let token = config.resolve_token();
    let endpoint = BridgeEndpoint {
        kind: "webmcp".to_string(),
        url: format!("http://{addr}"),
        target: format!("cdp:{cdp_ws_url}"),
        pid: std::process::id(),
        idle_timeout_ms: config.idle_timeout.map(|d| d.as_millis() as u64),
        token: token.clone(),
        protocol: BRIDGE_PROTOCOL,
    };
    if let Some(ref path) = config.endpoint_file {
        write_endpoint_file(path, &endpoint)?;
    }

    let state = WebMcpState {
        conn: conn.clone(),
        session_id,
        tools,
        usage_kdl,
        invocations,
        renderer,
        tracker,
        endpoint: endpoint.clone(),
    };

    let mut http_cfg = StreamableHttpServerConfig::default();
    http_cfg.legacy_session_mode = false;
    http_cfg.json_response = true;
    http_cfg.cancellation_token = cancel.child_token();
    let proxy_state = state.clone();
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(WebMcpProxyHandler {
                state: proxy_state.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let guard = AuthGuard {
        token: token.map(Arc::new),
        kind: "webmcp",
    };
    let app = Router::new()
        .route("/usage.kdl", get(webmcp_usage_kdl))
        .route("/catalog", get(webmcp_catalog))
        .nest_service("/mcp", mcp_service)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_without_upstream::<WebMcpState>,
        ))
        .route("/health", get(webmcp_health))
        .with_state(state)
        .layer(middleware::from_fn_with_state(guard, guard_middleware));

    let endpoint_file = config.endpoint_file.clone();
    let shutdown_cancel = cancel.clone();
    let wait_cancel = cancel.clone();
    let join = tokio::spawn(async move {
        let res = {
            let mut server_fut = Box::pin(
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move { shutdown_cancel.cancelled().await })
                    .into_future(),
            );
            tokio::select! {
                res = &mut server_fut => res.map_err(Error::Io),
                _ = wait_cancel.cancelled() => {
                    conn.close().await;
                    match tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, &mut server_fut).await {
                        Ok(res) => res.map_err(Error::Io),
                        Err(_) => Ok(()),
                    }
                }
            }
        };
        conn.close().await;
        if let Some(path) = endpoint_file {
            let _ = std::fs::remove_file(path);
        }
        res
    });

    Ok(RunningBridge {
        endpoint,
        addr,
        cancel,
        join,
    })
}

// ============================================================================
// JSON-RPC / ACP / CDP Bridge:
//   POST /rpc, POST /rpc/stream, GET /rpc/events, POST /rpc/wait-event, GET /health
// ============================================================================

#[derive(Clone)]
struct RpcBridgeState {
    pool: RpcPool,
    target: RpcTarget,
    tracker: ActivityTracker,
    endpoint: BridgeEndpoint,
}

impl BridgeState for RpcBridgeState {
    fn tracker(&self) -> &ActivityTracker {
        &self.tracker
    }

    async fn upstream_alive(&self) -> bool {
        matches!(self.target, RpcTarget::Http { .. })
            || self.pool.is_connected_alive(&self.target).await
    }
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    method: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default = "default_events_limit")]
    limit: usize,
}

fn default_events_limit() -> usize {
    200
}

#[derive(Debug, Deserialize)]
struct WaitEventBody {
    method: String,
    #[serde(default)]
    after: Option<u64>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default = "default_wait_timeout_ms")]
    timeout_ms: u64,
}

fn default_wait_timeout_ms() -> u64 {
    30_000
}

async fn rpc_health(State(state): State<RpcBridgeState>) -> Response {
    if !state.upstream_alive().await {
        state.tracker.cancel.cancel();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "kind": "rpc",
                "error": "upstream JSON-RPC connection closed",
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "kind": "rpc",
        "target": state.endpoint.target,
        "url": state.endpoint.url,
        "rpc_url": format!("{}/rpc", state.endpoint.url),
        "pid": state.endpoint.pid,
        "idle_ms": state.tracker.idle_ms(),
        "idle_timeout_ms": state.endpoint.idle_timeout_ms,
    }))
    .into_response()
}

async fn rpc_dispatch(State(state): State<RpcBridgeState>, Json(body): Json<Value>) -> Response {
    let Some(method) = body.get("method").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "error": { "code": -32600, "message": "missing JSON-RPC `method`" }
            })),
        )
            .into_response();
    };
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let session_id = body.get("sessionId").and_then(Value::as_str);
    let id = body.get("id").cloned();

    match id {
        None => match state
            .pool
            .notify_with_session(&state.target, method, params, session_id)
            .await
        {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32000, "message": err.to_string() }
                })),
            )
                .into_response(),
        },
        Some(req_id) => match state
            .pool
            .call_with_session(&state.target, method, params, session_id)
            .await
        {
            Ok(result) => Json(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result,
            }))
            .into_response(),
            Err(Error::Rpc {
                code,
                message,
                data,
            }) => {
                let mut err_obj = json!({ "code": code, "message": message });
                if let Some(d) = data {
                    err_obj["data"] = d;
                }
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": err_obj,
                }))
                .into_response()
            }
            Err(err) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32000, "message": err.to_string() }
                })),
            )
                .into_response(),
        },
    }
}

async fn rpc_stream(State(state): State<RpcBridgeState>, Json(body): Json<Value>) -> Response {
    let Some(method) = body.get("method").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "jsonrpc": "2.0",
                "id": body.get("id").cloned().unwrap_or(Value::Null),
                "error": { "code": -32600, "message": "missing JSON-RPC `method`" }
            })),
        )
            .into_response();
    };
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let session_id = body.get("sessionId").and_then(Value::as_str);
    let req_id = body.get("id").cloned().unwrap_or(Value::Null);

    match state
        .pool
        .call_streaming(&state.target, method, params, session_id)
        .await
    {
        Ok(streamed) => Json(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "events": streamed.events,
            "result": streamed.result,
        }))
        .into_response(),
        Err(Error::Rpc {
            code,
            message,
            data,
        }) => {
            let mut err_obj = json!({ "code": code, "message": message });
            if let Some(d) = data {
                err_obj["data"] = d;
            }
            Json(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": err_obj,
            }))
            .into_response()
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32000, "message": err.to_string() }
            })),
        )
            .into_response(),
    }
}

async fn rpc_events(State(state): State<RpcBridgeState>, Query(q): Query<EventsQuery>) -> Response {
    match state
        .pool
        .events_since(
            &state.target,
            q.after,
            q.method.as_deref(),
            q.session_id.as_deref(),
            q.limit,
        )
        .await
    {
        Ok(events) => Json(events).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

async fn rpc_wait_event(
    State(state): State<RpcBridgeState>,
    Json(req): Json<WaitEventBody>,
) -> Response {
    let wait_res = tokio::select! {
        res = state.pool.wait_event(
            &state.target,
            &req.method,
            req.after,
            req.session_id.as_deref(),
            Duration::from_millis(req.timeout_ms),
        ) => res,
        _ = state.tracker.cancel.cancelled() => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "JSON-RPC bridge shutting down" })),
            )
                .into_response();
        }
    };
    match wait_res {
        Ok(ev) => Json(ev).into_response(),
        Err(Error::Io(io)) if io.kind() == std::io::ErrorKind::TimedOut => (
            StatusCode::REQUEST_TIMEOUT,
            Json(json!({ "error": io.to_string() })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

/// Start a JSON-RPC 2.0 HTTP bridge forwarding `POST /rpc`, `/rpc/stream`, `/rpc/events`, and `/rpc/wait-event` to a persistent stdio/WS target.
pub async fn start_rpc(target: RpcTarget, config: BridgeConfig) -> Result<RunningBridge, Error> {
    // Each caller sets its own HTTP deadline, even when reusing an older bridge.
    let pool = RpcPool::new().with_request_timeout(None);
    // Connect eagerly for persistent transports so readiness guarantees a live upstream and
    // server-pushed events begin buffering immediately.
    if !matches!(target, RpcTarget::Http { .. }) {
        let _ = pool.connect(&target).await?;
    }

    let (listener, addr) = bind_listener(&config.listen).await?;
    let cancel = CancellationToken::new();
    let tracker = ActivityTracker::new(config.idle_timeout, cancel.clone());
    tracker.spawn_watchdog();
    if config.handle_signals {
        spawn_signal_handler(cancel.clone());
    }

    if !matches!(target, RpcTarget::Http { .. }) {
        let p = pool.clone();
        let t = target.clone();
        let ct = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = interval.tick() => {
                        if !p.is_connected_alive(&t).await {
                            ct.cancel();
                            break;
                        }
                    }
                }
            }
        });
    }

    let token = config.resolve_token();
    let endpoint = BridgeEndpoint {
        kind: "rpc".to_string(),
        url: format!("http://{addr}"),
        target: target.describe(),
        pid: std::process::id(),
        idle_timeout_ms: config.idle_timeout.map(|d| d.as_millis() as u64),
        token: token.clone(),
        protocol: BRIDGE_PROTOCOL,
    };
    if let Some(ref path) = config.endpoint_file {
        write_endpoint_file(path, &endpoint)?;
    }

    let state = RpcBridgeState {
        pool: pool.clone(),
        target,
        tracker,
        endpoint: endpoint.clone(),
    };
    let guard = AuthGuard {
        token: token.map(Arc::new),
        kind: "rpc",
    };
    let app = Router::new()
        .route("/rpc", post(rpc_dispatch))
        .route("/rpc/stream", post(rpc_stream))
        .route("/rpc/events", get(rpc_events))
        .route("/rpc/wait-event", post(rpc_wait_event))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_without_upstream::<RpcBridgeState>,
        ))
        .route("/health", get(rpc_health))
        .with_state(state)
        .layer(middleware::from_fn_with_state(guard, guard_middleware));

    let endpoint_file = config.endpoint_file.clone();
    let shutdown_cancel = cancel.clone();
    let join = tokio::spawn(async move {
        let server = axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown_cancel.cancelled().await });
        let res = server.await.map_err(Error::Io);
        let _ = pool.close(None).await;
        if let Some(path) = endpoint_file {
            let _ = std::fs::remove_file(path);
        }
        res
    });

    Ok(RunningBridge {
        endpoint,
        addr,
        cancel,
        join,
    })
}

// ============================================================================
// WebSocket Bridge: POST /ws/send + POST /ws/recv + GET /health
// ============================================================================

#[derive(Clone)]
struct WsBridgeState {
    pool: WsPool,
    key: WsKey,
    alive: Arc<AtomicBool>,
    tracker: ActivityTracker,
    endpoint: BridgeEndpoint,
}

impl BridgeState for WsBridgeState {
    fn tracker(&self) -> &ActivityTracker {
        &self.tracker
    }

    /// A closed socket still counts while it has buffered frames to hand out.
    async fn upstream_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && self.pool.is_connected_or_draining(&self.key).await
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WsSendRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_base64: Option<String>,
}

impl WsSendRequest {
    pub(crate) fn text(text: String) -> Self {
        Self {
            text: Some(text),
            binary_base64: None,
        }
    }

    pub(crate) fn binary(bytes: &[u8]) -> Self {
        Self {
            text: None,
            binary_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WsRecvRequest {
    #[serde(default = "default_recv_count")]
    pub count: usize,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn default_recv_count() -> usize {
    1
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WsBridgeFrame {
    Text { data: String },
    Binary { data_base64: String },
    Closed,
}

async fn ws_health(State(state): State<WsBridgeState>) -> Response {
    if !state.upstream_alive().await {
        state.alive.store(false, Ordering::SeqCst);
        state.tracker.cancel.cancel();
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "kind": "ws",
                "error": "upstream WebSocket closed",
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "kind": "ws",
        "target": state.endpoint.target,
        "url": state.endpoint.url,
        "pid": state.endpoint.pid,
        "idle_ms": state.tracker.idle_ms(),
        "idle_timeout_ms": state.endpoint.idle_timeout_ms,
    }))
    .into_response()
}

async fn ws_send(State(state): State<WsBridgeState>, Json(req): Json<WsSendRequest>) -> Response {
    let res = if let Some(text) = req.text {
        tokio::select! {
            res = state.pool.send_text(&state.key, text) => res,
            _ = state.tracker.cancel.cancelled() => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": "WebSocket bridge shutting down" })),
                )
                    .into_response();
            }
        }
    } else if let Some(b64) = req.binary_base64 {
        match base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) {
            Ok(bytes) => {
                tokio::select! {
                    res = state.pool.send_binary(&state.key, bytes) => res,
                    _ = state.tracker.cancel.cancelled() => {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "WebSocket bridge shutting down" })),
                        )
                            .into_response();
                    }
                }
            }
            Err(e) => Err(Error::Invalid(format!("invalid binary_base64: {e}"))),
        }
    } else {
        Err(Error::Invalid(
            "expected `text` or `binary_base64` in /ws/send body".into(),
        ))
    };
    match res {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(Error::Invalid(msg)) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
        }
        Err(err) => {
            if !state.pool.is_connected_or_draining(&state.key).await {
                state.alive.store(false, Ordering::SeqCst);
                state.tracker.cancel.cancel();
            }
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

async fn ws_recv(State(state): State<WsBridgeState>, Json(req): Json<WsRecvRequest>) -> Response {
    let recv_res = tokio::select! {
        res = state.pool.recv(&state.key, req.count.max(1), req.timeout_ms) => res,
        _ = state.tracker.cancel.cancelled() => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "WebSocket bridge shutting down" })),
            )
                .into_response();
        }
    };
    match recv_res {
        Ok(frames) => {
            if frames.iter().any(|f| matches!(f, WsFrame::Closed)) {
                state.alive.store(false, Ordering::SeqCst);
                state.tracker.cancel.cancel();
            }
            let encoded: Vec<WsBridgeFrame> = frames
                .into_iter()
                .map(|f| match f {
                    WsFrame::Text(data) => WsBridgeFrame::Text { data },
                    WsFrame::Binary(bytes) => WsBridgeFrame::Binary {
                        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                    },
                    WsFrame::Closed => WsBridgeFrame::Closed,
                })
                .collect();
            Json(encoded).into_response()
        }
        Err(err) => {
            if !state.pool.is_connected_or_draining(&state.key).await {
                state.alive.store(false, Ordering::SeqCst);
                state.tracker.cancel.cancel();
            }
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

/// Start a WebSocket HTTP bridge keeping one persistent upstream WebSocket open.
pub async fn start_ws(key: WsKey, config: BridgeConfig) -> Result<RunningBridge, Error> {
    let pool = WsPool::new();
    pool.connect(&key).await?;

    let (listener, addr) = bind_listener(&config.listen).await?;
    let cancel = CancellationToken::new();
    let alive = Arc::new(AtomicBool::new(true));
    let tracker = ActivityTracker::new(config.idle_timeout, cancel.clone());
    tracker.spawn_watchdog();
    if config.handle_signals {
        spawn_signal_handler(cancel.clone());
    }

    // Monitor upstream WebSocket health so an upstream disconnect exits the bridge promptly once
    // any buffered inbound frames have been drained.
    {
        let p = pool.clone();
        let k = key.clone();
        let alive_bg = alive.clone();
        let ct = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = interval.tick() => {
                        if !p.is_connected_or_draining(&k).await {
                            alive_bg.store(false, Ordering::SeqCst);
                            ct.cancel();
                            break;
                        }
                    }
                }
            }
        });
    }

    let token = config.resolve_token();
    let endpoint = BridgeEndpoint {
        kind: "ws".to_string(),
        url: format!("http://{addr}"),
        target: key.url.clone(),
        pid: std::process::id(),
        idle_timeout_ms: config.idle_timeout.map(|d| d.as_millis() as u64),
        token: token.clone(),
        protocol: BRIDGE_PROTOCOL,
    };
    if let Some(ref path) = config.endpoint_file {
        write_endpoint_file(path, &endpoint)?;
    }

    let state = WsBridgeState {
        pool: pool.clone(),
        key,
        alive,
        tracker,
        endpoint: endpoint.clone(),
    };
    let guard = AuthGuard {
        token: token.map(Arc::new),
        kind: "ws",
    };
    let app = Router::new()
        .route("/ws/send", post(ws_send))
        .route("/ws/recv", post(ws_recv))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_without_upstream::<WsBridgeState>,
        ))
        .route("/health", get(ws_health))
        .with_state(state)
        .layer(middleware::from_fn_with_state(guard, guard_middleware));

    let endpoint_file = config.endpoint_file.clone();
    let shutdown_cancel = cancel.clone();
    let join = tokio::spawn(async move {
        let server = axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown_cancel.cancelled().await });
        let res = server.await.map_err(Error::Io);
        let _ = pool.close(None).await;
        if let Some(path) = endpoint_file {
            let _ = std::fs::remove_file(path);
        }
        res
    });

    Ok(RunningBridge {
        endpoint,
        addr,
        cancel,
        join,
    })
}

// ============================================================================
// Client helpers for talking to a bridge (with optional Bearer auth)
// ============================================================================

fn with_request_timeout(
    req: reqwest::RequestBuilder,
    timeout: Option<Duration>,
) -> reqwest::RequestBuilder {
    match timeout {
        Some(dur) => req.timeout(dur),
        None => req,
    }
}

/// Send a text frame through a running WebSocket bridge (`POST <url>/ws/send`).
pub async fn ws_bridge_send_text(
    bridge_url: &str,
    token: Option<&str>,
    text: String,
) -> Result<(), Error> {
    let peer = BridgePeer::confirmed(bridge_url, token);
    Ok(ws_send_through(&peer, &WsSendRequest::text(text)).await?)
}

/// Send a binary frame through a running WebSocket bridge (`POST <url>/ws/send`).
pub async fn ws_bridge_send_binary(
    bridge_url: &str,
    token: Option<&str>,
    bytes: Vec<u8>,
) -> Result<(), Error> {
    let peer = BridgePeer::confirmed(bridge_url, token);
    Ok(ws_send_through(&peer, &WsSendRequest::binary(&bytes)).await?)
}

pub(crate) async fn ws_send_through(
    peer: &BridgePeer<'_>,
    frame: &WsSendRequest,
) -> Result<(), Failure> {
    let request = with_request_timeout(
        peer.request(Method::POST, "/ws/send").json(frame),
        crate::default_request_timeout(),
    );
    let reply = exchange(request, peer.kind, |e| {
        Error::Ws(format!("bridge /ws/send failed: {e}"))
    })
    .await?;
    if !reply.status.is_success() {
        return Err(reply.failure(Error::Ws(format!(
            "bridge /ws/send HTTP {}: {}",
            reply.status,
            reply.text()
        ))));
    }
    Ok(())
}

const WS_BRIDGE_RECV_HTTP_OVERHEAD: Duration = Duration::from_secs(5);
const MAX_WS_BRIDGE_HTTP_TIMEOUT: Duration = Duration::from_secs(86_400 * 365);

fn ws_bridge_recv_http_timeout(count: usize, timeout_ms: Option<u64>) -> Option<Duration> {
    let ms = timeout_ms?;
    let effective_count = u64::try_from(count.max(1)).ok()?;
    let total_ms = ms.checked_mul(effective_count)?;
    let total = Duration::from_millis(total_ms).checked_add(WS_BRIDGE_RECV_HTTP_OVERHEAD)?;
    (total <= MAX_WS_BRIDGE_HTTP_TIMEOUT).then_some(total)
}

/// Receive frames through a running WebSocket bridge (`POST <url>/ws/recv`).
pub async fn ws_bridge_recv(
    bridge_url: &str,
    token: Option<&str>,
    count: usize,
    timeout_ms: Option<u64>,
) -> Result<Vec<WsFrame>, Error> {
    let peer = BridgePeer::confirmed(bridge_url, token);
    Ok(ws_recv_through(&peer, count, timeout_ms).await?)
}

pub(crate) async fn ws_recv_through(
    peer: &BridgePeer<'_>,
    count: usize,
    timeout_ms: Option<u64>,
) -> Result<Vec<WsFrame>, Failure> {
    let request = with_request_timeout(
        peer.request(Method::POST, "/ws/recv")
            .json(&WsRecvRequest { count, timeout_ms }),
        ws_bridge_recv_http_timeout(count, timeout_ms),
    );
    let reply = exchange(request, peer.kind, |e| {
        Error::Ws(format!("bridge /ws/recv failed: {e}"))
    })
    .await?;
    if !reply.status.is_success() {
        return Err(reply.failure(Error::Ws(format!(
            "bridge /ws/recv HTTP {}: {}",
            reply.status,
            reply.text()
        ))));
    }
    let frames: Vec<WsBridgeFrame> = serde_json::from_slice(&reply.body)
        .map_err(|e| Failure::received(Error::Ws(format!("invalid /ws/recv JSON: {e}"))))?;
    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        match frame {
            WsBridgeFrame::Text { data } => out.push(WsFrame::Text(data)),
            WsBridgeFrame::Binary { data_base64 } => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data_base64.as_bytes())
                    .map_err(|e| {
                        Failure::received(Error::Ws(format!("invalid frame base64: {e}")))
                    })?;
                out.push(WsFrame::Binary(bytes));
            }
            WsBridgeFrame::Closed => out.push(WsFrame::Closed),
        }
    }
    Ok(out)
}

/// `GET` one of the cached MCP documents of an MCP or WebMCP bridge.
async fn fetch_mcp_document(peer: &BridgePeer<'_>, path: &str) -> Result<Reply, Failure> {
    let request = with_request_timeout(
        peer.request(Method::GET, path),
        crate::default_request_timeout(),
    );
    let reply = exchange(request, peer.kind, |e| {
        Error::Http(format!("bridge {path} failed: {e}"))
    })
    .await?;
    if !reply.status.is_success() {
        return Err(reply.failure(Error::Http(format!(
            "bridge {path} HTTP {}: {}",
            reply.status,
            reply.text()
        ))));
    }
    if !["mcp", "webmcp"]
        .iter()
        .any(|kind| bears_marker(&reply.headers, kind))
    {
        return Err(Failure::received(Error::Http(format!(
            "bridge {path} response missing nusage bridge marker header"
        ))));
    }
    Ok(reply)
}

/// Return `true` only when `url` is a plain-HTTP loopback origin (`http://127.0.0.1:<port>`, `http://[::1]:<port>`, or `http://localhost:<port>`) with no credentials, subpath, query, or fragment.
pub(crate) fn is_loopback_http_origin(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    if parsed.path() != "" && parsed.path() != "/" {
        return false;
    }
    is_loopback(&parsed)
}

/// Whether the host of `url` is this machine.
pub(crate) fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn looks_like_inline_json_schema(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    matches!(
        serde_json::from_str::<serde_json::Value>(trimmed),
        Ok(serde_json::Value::Object(_) | serde_json::Value::Bool(_))
    )
}

fn reject_external_usage_kdl_nodes(doc: &usage::kdl::KdlDocument) -> Result<(), Error> {
    for node in doc.nodes() {
        match node.name().value() {
            "include" => {
                return Err(Error::Http(
                    "bridge /usage.kdl must be self-contained (`include` directives are not allowed)"
                        .into(),
                ));
            }
            "mount" => {
                return Err(Error::Http(
                    "bridge /usage.kdl must be self-contained (`mount` directives are not allowed)"
                        .into(),
                ));
            }
            "schema" => {
                let has_any_prop = node.entries().iter().any(|entry| entry.name().is_some());
                let has_non_inline_arg = node.entries().iter().any(|entry| {
                    entry.name().is_none()
                        && entry
                            .value()
                            .as_string()
                            .is_none_or(|s| !looks_like_inline_json_schema(s))
                });
                if has_any_prop || has_non_inline_arg {
                    return Err(Error::Http(
                        "bridge /usage.kdl must be self-contained (external `schema` references are not allowed)"
                            .into(),
                    ));
                }
            }
            _ => {}
        }
        if let Some(children) = node.children() {
            reject_external_usage_kdl_nodes(children)?;
        }
    }
    Ok(())
}

fn validate_usage_kdl(body: &str) -> Result<(), Error> {
    if body.trim().is_empty() {
        return Err(Error::Http(
            "bridge /usage.kdl returned an empty body".into(),
        ));
    }
    // Parse purely in-memory first using `usage`'s own KDL parser and reject any external or
    // file-loading directives BEFORE `usage::Spec::parse` can ever touch the filesystem.
    let doc: usage::kdl::KdlDocument = body
        .parse()
        .map_err(|e| Error::Http(format!("bridge /usage.kdl is not valid KDL: {e}")))?;
    reject_external_usage_kdl_nodes(&doc)?;
    let spec: usage::Spec = body
        .parse()
        .map_err(|e| Error::Http(format!("bridge /usage.kdl is not valid Usage KDL: {e}")))?;
    if spec.is_empty() {
        return Err(Error::Http(
            "bridge /usage.kdl parsed as an empty Usage spec".into(),
        ));
    }
    Ok(())
}

/// Fetch cached self-contained Usage KDL from a running MCP/WebMCP bridge (`GET <url>/usage.kdl`).
pub async fn fetch_usage_kdl(bridge_url: &str, token: Option<&str>) -> Result<String, Error> {
    Ok(fetch_usage_kdl_through(&BridgePeer::confirmed(bridge_url, token)).await?)
}

pub(crate) async fn fetch_usage_kdl_through(peer: &BridgePeer<'_>) -> Result<String, Failure> {
    let reply = fetch_mcp_document(peer, "/usage.kdl").await?;
    let body = reply.text().into_owned();
    validate_usage_kdl(&body).map_err(Failure::received)?;
    Ok(body)
}

/// Fetch cached MCP catalog (`tools`, `resources`, `prompts`) from a running MCP/WebMCP bridge (`GET <url>/catalog`).
pub async fn fetch_mcp_catalog(
    bridge_url: &str,
    token: Option<&str>,
) -> Result<Introspected, Error> {
    Ok(fetch_mcp_catalog_through(&BridgePeer::confirmed(bridge_url, token)).await?)
}

pub(crate) async fn fetch_mcp_catalog_through(
    peer: &BridgePeer<'_>,
) -> Result<Introspected, Failure> {
    let reply = fetch_mcp_document(peer, "/catalog").await?;
    let payload: BridgeCatalogPayload = serde_json::from_slice(&reply.body)
        .map_err(|e| Failure::received(Error::Http(format!("invalid /catalog JSON: {e}"))))?;
    if payload.nusage_bridge != "mcp" && payload.nusage_bridge != "webmcp" {
        return Err(Failure::received(Error::Http(format!(
            "unexpected /catalog bridge marker `{}`",
            payload.nusage_bridge
        ))));
    }
    Ok(Introspected {
        tools: payload.tools,
        resources: payload.resources,
        resource_templates: payload.resource_templates,
        prompts: payload.prompts,
    })
}

/// Build an `Authorization: Bearer <token>` header map for talking to an authenticated bridge.
pub fn bearer_headers(token: Option<&str>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(t) = token
        && !t.is_empty()
    {
        headers.insert("Authorization".to_string(), format!("Bearer {t}"));
    }
    headers
}

/// Parse a human-readable idle duration (`10m`, `30s`, `0s` / `none` / `off` for disabled).
pub fn parse_idle_duration(raw: &str) -> Result<Option<Duration>, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed == "0"
    {
        return Ok(None);
    }
    let dur = humantime::parse_duration(trimmed)
        .map_err(|e| Error::Invalid(format!("invalid idle duration `{trimmed}`: {e}")))?;
    if dur.is_zero() {
        Ok(None)
    } else {
        Ok(Some(dur))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_bridge_recv_http_timeout_budgets_per_frame_times_count() {
        assert_eq!(ws_bridge_recv_http_timeout(3, None), None);
        assert_eq!(
            ws_bridge_recv_http_timeout(1, Some(10_000)),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            ws_bridge_recv_http_timeout(0, Some(10_000)),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            ws_bridge_recv_http_timeout(3, Some(10_000)),
            Some(Duration::from_secs(35))
        );
        assert_eq!(
            ws_bridge_recv_http_timeout(usize::MAX, Some(u64::MAX)),
            None
        );
    }

    #[test]
    fn loopback_http_origin_matcher_rejects_remote_https_and_subpaths() {
        assert!(is_loopback_http_origin("http://127.0.0.1:9126"));
        assert!(is_loopback_http_origin("http://127.0.0.1:9126/"));
        assert!(is_loopback_http_origin("http://[::1]:9126"));
        assert!(is_loopback_http_origin("http://localhost:9126"));
        assert!(!is_loopback_http_origin("https://api.example.com"));
        assert!(!is_loopback_http_origin("http://api.example.com"));
        assert!(!is_loopback_http_origin("http://10.0.0.5:8080"));
        assert!(!is_loopback_http_origin("https://127.0.0.1:9126"));
        assert!(!is_loopback_http_origin("http://127.0.0.1:9126/v1"));
        assert!(!is_loopback_http_origin("http://127.0.0.1:9126?foo=bar"));
        assert!(!is_loopback_http_origin("http://user:pass@127.0.0.1:9126"));
    }

    #[test]
    fn validate_usage_kdl_rejects_empty_json_and_non_usage_kdl() {
        assert!(validate_usage_kdl("").is_err());
        assert!(validate_usage_kdl("   \n\t  ").is_err());
        assert!(validate_usage_kdl("{}").is_err());
        assert!(validate_usage_kdl("// comment only\n").is_err());
        assert!(validate_usage_kdl("unknown_node \"foo\"\n").is_err());
        assert!(validate_usage_kdl("cmd \"greet_user\"\n").is_ok());
        assert!(
            validate_usage_kdl(
                "cmd \"greet_user\" {\n  output \"json\" {\n    schema \"{\\\"type\\\":\\\"object\\\"}\"\n  }\n}\n"
            )
            .is_ok(),
            "inline JSON schema on output should still be accepted"
        );
    }

    #[test]
    fn validate_usage_kdl_rejects_external_include_mount_and_schema_directives() {
        for forbidden in [
            "include file=\"/etc/passwd\"\ncmd \"a\"\n",
            "include \"/etc/passwd\"\ncmd \"a\"\n",
            "cmd \"a\" {\n  include file=\"/etc/passwd\"\n}\n",
            "mount run=\"echo pwned\"\n",
            "cmd \"a\" {\n  mount run=\"echo pwned\"\n}\n",
            "cmd \"a\" {\n  output \"json\" {\n    schema file=\"/etc/passwd\"\n  }\n}\n",
            "cmd \"a\" {\n  output \"json\" {\n    schema path=\"/etc/passwd\"\n  }\n}\n",
            "cmd \"a\" {\n  output \"json\" {\n    schema \"/etc/passwd\"\n  }\n}\n",
        ] {
            let err = validate_usage_kdl(forbidden)
                .expect_err(&format!("must reject external directive: {forbidden}"));
            assert!(
                err.to_string().contains("self-contained"),
                "expected self-contained rejection for {forbidden:?}, got: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_usage_kdl_rejects_fifo_include_and_schema_file_immediately_without_blocking() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "nusage-kdl-fifo-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("block.fifo");
        let status = std::process::Command::new("mkfifo")
            .args(["-m", "0600"])
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(0o600)).unwrap();

        let fifo_str = fifo.display().to_string();
        for payload in [
            format!("include file=\"{fifo_str}\"\ncmd \"ok\"\n"),
            format!("include \"{fifo_str}\"\ncmd \"ok\"\n"),
            format!(
                "cmd \"ok\" {{\n  output \"json\" {{\n    schema file=\"{fifo_str}\"\n  }}\n}}\n"
            ),
        ] {
            let started = Instant::now();
            let err = validate_usage_kdl(&payload).unwrap_err();
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "FIFO directive must be rejected without blocking, took {:?}",
                started.elapsed()
            );
            assert!(
                err.to_string().contains("self-contained"),
                "expected self-contained rejection, got: {err}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Clone)]
    struct Upstream {
        tracker: ActivityTracker,
        alive: Arc<AtomicBool>,
        ran: Arc<AtomicU64>,
    }

    impl BridgeState for Upstream {
        fn tracker(&self) -> &ActivityTracker {
            &self.tracker
        }

        async fn upstream_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
    }

    /// Serve one operation that counts how often it ran, as a bridge serves its own.
    async fn serve_upstream() -> (Upstream, String) {
        let state = Upstream {
            tracker: ActivityTracker::new(None, CancellationToken::new()),
            alive: Arc::new(AtomicBool::new(true)),
            ran: Arc::default(),
        };
        let run = |State(state): State<Upstream>| async move {
            state.ran.fetch_add(1, Ordering::SeqCst);
            [(BRIDGE_MARKER_HEADER, "mcp")]
        };
        let app = Router::new()
            .route("/run", post(run))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                refuse_without_upstream::<Upstream>,
            ))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (state, url)
    }

    async fn run_once(url: &str) -> Reply {
        let peer = BridgePeer::confirmed(url, None);
        let request = peer.request(Method::POST, "/run");
        exchange(request, None, Error::Http).await.unwrap()
    }

    #[tokio::test]
    async fn a_request_is_refused_before_it_runs_when_the_upstream_is_gone() {
        let (state, url) = serve_upstream().await;
        assert!(run_once(&url).await.status.is_success());

        state.alive.store(false, Ordering::SeqCst);
        let refused = run_once(&url).await;
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(refused.headers.contains_key(BRIDGE_REFUSED_HEADER));
        assert_eq!(state.ran.load(Ordering::SeqCst), 1);
        assert!(state.tracker.cancel.is_cancelled(), "the bridge shuts down");
    }

    #[tokio::test]
    async fn a_request_is_refused_before_it_runs_while_the_bridge_shuts_down() {
        let (state, url) = serve_upstream().await;
        state.tracker.cancel.cancel();
        assert!(
            run_once(&url)
                .await
                .headers
                .contains_key(BRIDGE_REFUSED_HEADER)
        );
        assert_eq!(state.ran.load(Ordering::SeqCst), 0);
    }
}
