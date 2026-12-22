//! Protocol-client runtime shared by `nus` CLI commands, `nu_plugin_nus`, `nus bridge`, and live schema extractors (`mcp-usage`, `proto-usage`).
//!
//! Stateful stdio/WebSocket targets (MCP stdio, WebMCP over CDP, JSON-RPC/ACP/CDP stdio/WS, WebSocket) are routed through self-expiring [`bridge`] daemons supervised by Pitchfork ([`pitchfork`]) whenever Pitchfork's supervisor is running — so shells, subshells, `usage complete-word` / `mount`, `mise` tasks, and agents all share one supervised session with `pitchfork list`/`logs`/`stop` and clean idle expiration.
//!
//! Stateless CPU codecs (`proto` descriptor caches) and pooled HTTP/2 `tonic` gRPC channels stay fast in-process inside `nu_plugin_nus`, and `NUSAGE_SUPERVISOR=inprocess` (or environments without Pitchfork) falls back cleanly to the in-process pools.

#![forbid(unsafe_code)]

pub mod bridge;
pub mod grpc;
pub mod jsonrpc;
pub mod mcp;
pub mod pitchfork;
pub(crate) mod private_fs;
pub mod proto;
pub mod ws;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::runtime::Runtime;

use crate::bridge::{
    KdlRenderer, bearer_headers, fetch_mcp_catalog, fetch_usage_kdl, ws_bridge_recv,
    ws_bridge_send_binary, ws_bridge_send_text,
};
use crate::jsonrpc::{RpcEvent, RpcStreamItem, StreamedCall, Target as RpcTarget};
use crate::mcp::{Introspected, McpEvent, McpTarget};
use crate::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisedSession, SupervisorMode};
use crate::ws::{WsFrame, WsKey};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PITCHFORK_PROBE_TTL: Duration = Duration::from_secs(5);

static BRIDGE_NO_REDIRECT_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Shared process-wide no-redirect `reqwest::Client` with connection pooling and connect timeout for local bridge endpoints and authenticated HTTP JSON-RPC requests.
///
/// Per-request timeouts should be applied on individual `RequestBuilder`s so tight health probes and long-running streaming/wait-event calls do not interfere with each other.
pub(crate) fn bridge_http_client() -> &'static reqwest::Client {
    BRIDGE_NO_REDIRECT_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(default_connect_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build no-redirect reqwest client")
    })
}

/// Parse a positive duration from an environment variable (`humantime` like `"15s"`, `"500ms"` or plain integer seconds like `"15"`).
pub(crate) fn parse_duration_env(var: &str) -> Option<Duration> {
    let raw = std::env::var(var).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    humantime::parse_duration(trimmed)
        .ok()
        .filter(|d| !d.is_zero())
}

/// Parse an optional duration from an environment variable (`"0"`, `"none"`, `"off"` disable the timeout; unset uses `default`).
pub(crate) fn parse_optional_duration_env(
    var: &str,
    default: Option<Duration>,
) -> Option<Duration> {
    let Ok(raw) = std::env::var(var) else {
        return default;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default;
    }
    if trimmed == "0" || trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off")
    {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    match humantime::parse_duration(trimmed) {
        Ok(d) if d.is_zero() => None,
        Ok(d) => Some(d),
        Err(_) => default,
    }
}

pub(crate) fn default_connect_timeout() -> Duration {
    parse_duration_env("NUSAGE_CONNECT_TIMEOUT").unwrap_or(DEFAULT_CONNECT_TIMEOUT)
}

pub(crate) fn default_request_timeout() -> Option<Duration> {
    parse_optional_duration_env("NUSAGE_REQUEST_TIMEOUT", Some(DEFAULT_REQUEST_TIMEOUT))
}

fn format_grpc_status(status: &str, message: &str, details: &[serde_json::Value]) -> String {
    if details.is_empty() {
        format!("gRPC status {status}: {message}")
    } else {
        let rendered = serde_json::to_string(details).unwrap_or_default();
        format!("gRPC status {status}: {message} (details: {rendered})")
    }
}

/// Errors returned by protocol clients.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("WebSocket error: {0}")]
    Ws(String),
    #[error("JSON-RPC error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<serde_json::Value>,
    },
    #[error("MCP error: {0}")]
    Mcp(String),
    #[error("MCP tool error: {message}")]
    McpTool {
        message: String,
        content: Box<serde_json::Value>,
        structured_content: Option<Box<serde_json::Value>>,
    },
    #[error("Protobuf error: {0}")]
    Proto(String),
    #[error("gRPC error: {0}")]
    Grpc(String),
    #[error("{}", format_grpc_status(status, message, details))]
    GrpcStatus {
        status: String,
        message: String,
        details: Vec<serde_json::Value>,
    },
    #[error("invalid argument: {0}")]
    Invalid(String),
}

/// Shared runtime, Pitchfork bridge supervisor, and in-process pools held for the lifetime of `nu_plugin_nus` (or a single `nus` CLI invocation).
#[derive(Clone)]
pub struct ClientPool {
    runtime: Arc<Runtime>,
    pub rpc: jsonrpc::RpcPool,
    pub ws: ws::WsPool,
    pub mcp: mcp::McpPool,
    pub proto: proto::ProtoCache,
    pub grpc: grpc::GrpcPool,
    pub supervisor: PitchforkSupervisor,
    supervisor_mode: SupervisorMode,
    pitchfork_ready: Arc<Mutex<Option<(Instant, bool)>>>,
    pitchfork_probe_ttl: Duration,
    cwd: Option<PathBuf>,
}

impl ClientPool {
    /// Construct a new client pool using environment-configured supervision (`NUSAGE_SUPERVISOR`).
    pub fn new() -> Result<Self, Error> {
        Self::with_supervisor(PitchforkSupervisor::from_env(), SupervisorMode::from_env())
    }

    /// Construct a client pool with an explicit [`PitchforkSupervisor`] and [`SupervisorMode`].
    pub fn with_supervisor(
        supervisor: PitchforkSupervisor,
        supervisor_mode: SupervisorMode,
    ) -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("nusage-client")
            .build()?;
        let runtime = Arc::new(runtime);
        let proto = proto::ProtoCache::new();
        Ok(Self {
            runtime,
            rpc: jsonrpc::RpcPool::new(),
            ws: ws::WsPool::new(),
            mcp: mcp::McpPool::new(),
            proto: proto.clone(),
            grpc: grpc::GrpcPool::new(proto),
            supervisor,
            supervisor_mode,
            pitchfork_ready: Arc::new(Mutex::new(None)),
            pitchfork_probe_ttl: DEFAULT_PITCHFORK_PROBE_TTL,
            cwd: None,
        })
    }

    /// Override how long Pitchfork supervisor availability probe results are cached before re-checking.
    pub fn with_pitchfork_probe_ttl(mut self, ttl: Duration) -> Self {
        self.pitchfork_probe_ttl = ttl;
        self
    }

    /// Clear the cached Pitchfork supervisor availability probe so the next call re-checks immediately.
    pub fn invalidate_pitchfork_cache(&self) {
        if let Ok(mut guard) = self.pitchfork_ready.lock() {
            *guard = None;
        }
    }

    /// Return a lightweight handle sharing the same pools/runtime but scoped to `cwd` for CWD-sensitive stdio bridges and in-process stdio pools (used by `nu_plugin_nus` when the shell changes directories).
    pub fn with_cwd(&self, cwd: PathBuf) -> Self {
        let mut cloned = self.clone();
        cloned.rpc = self.rpc.with_cwd(Some(cwd.clone()));
        cloned.mcp = self.mcp.with_cwd(Some(cwd.clone()));
        cloned.cwd = Some(cwd);
        cloned
    }

    /// Run an async protocol operation on the pool's shared Tokio runtime.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.runtime.block_on(fut)
    }

    fn cached_pitchfork_ready(&self) -> Option<bool> {
        let guard = self.pitchfork_ready.lock().ok()?;
        let (checked_at, ready) = (*guard)?;
        (checked_at.elapsed() < self.pitchfork_probe_ttl).then_some(ready)
    }

    fn store_pitchfork_ready(&self, ready: bool) {
        if let Ok(mut guard) = self.pitchfork_ready.lock() {
            *guard = Some((Instant::now(), ready));
        }
    }

    fn interpret_pitchfork_ready(&self, ready: bool) -> Result<bool, Error> {
        match self.supervisor_mode {
            SupervisorMode::InProcess => Ok(false),
            SupervisorMode::Auto => Ok(ready),
            SupervisorMode::Pitchfork => {
                if ready {
                    Ok(true)
                } else {
                    Err(Error::Io(std::io::Error::other(
                        "NUSAGE_SUPERVISOR=pitchfork is set, but `pitchfork supervisor status` is not running",
                    )))
                }
            }
        }
    }

    /// Whether stateful stdio/WebSocket targets should be delegated to Pitchfork bridges (re-checked after TTL expiry).
    pub fn uses_pitchfork(&self) -> Result<bool, Error> {
        if matches!(self.supervisor_mode, SupervisorMode::InProcess) {
            return Ok(false);
        }
        let ready = match self.cached_pitchfork_ready() {
            Some(cached) => cached,
            None => {
                let probed = self.supervisor.is_available();
                self.store_pitchfork_ready(probed);
                probed
            }
        };
        self.interpret_pitchfork_ready(ready)
    }

    /// Non-blocking async check of whether Pitchfork bridges should be used (avoids blocking Tokio worker threads).
    pub async fn uses_pitchfork_async(&self) -> Result<bool, Error> {
        if matches!(self.supervisor_mode, SupervisorMode::InProcess) {
            return Ok(false);
        }
        let ready = match self.cached_pitchfork_ready() {
            Some(cached) => cached,
            None => {
                let probed = self.supervisor.is_available_async().await;
                self.store_pitchfork_ready(probed);
                probed
            }
        };
        self.interpret_pitchfork_ready(ready)
    }

    // ------------------------------------------------------------------------
    // Supervised JSON-RPC / ACP / CDP operations
    // ------------------------------------------------------------------------

    async fn resolve_rpc_target(&self, target: &RpcTarget) -> Result<RpcTarget, Error> {
        match target {
            RpcTarget::Http { .. } => Ok(target.clone()),
            RpcTarget::Stdio { .. } | RpcTarget::Ws { .. }
                if self.uses_pitchfork_async().await? =>
            {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::Rpc {
                        target: target.clone(),
                        cwd: self.cwd.clone(),
                    })
                    .await?;
                Ok(RpcTarget::Http {
                    url: format!("{}/rpc", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                })
            }
            other => Ok(other.clone()),
        }
    }

    /// Send a JSON-RPC 2.0 request, routing stateful stdio/WS targets through a Pitchfork bridge when Pitchfork supervision is active.
    pub async fn rpc_call(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        self.rpc_call_with_session(target, method, params, None)
            .await
    }

    /// Send a JSON-RPC 2.0 request with an optional top-level `sessionId` (flat-session CDP).
    pub async fn rpc_call_with_session(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .call_with_session(&effective, method, params, session_id)
            .await
    }

    /// Send a JSON-RPC 2.0 request and return all server-pushed notifications observed while it runs alongside its final result (ACP `session/prompt`, CDP commands).
    pub async fn rpc_call_streaming(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<StreamedCall, Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .call_streaming(&effective, method, params, session_id)
            .await
    }

    /// Send a JSON-RPC 2.0 request and stream server-pushed notifications plus the final result incrementally over a bounded channel.
    pub async fn rpc_call_streaming_channel(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<RpcStreamItem, Error>>, Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .call_streaming_channel(&effective, method, params, session_id)
            .await
    }

    /// Send a JSON-RPC 2.0 notification, routing stateful stdio/WS targets through Pitchfork.
    pub async fn rpc_notify(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
    ) -> Result<(), Error> {
        self.rpc_notify_with_session(target, method, params, None)
            .await
    }

    /// Send a JSON-RPC 2.0 notification with an optional top-level `sessionId`.
    pub async fn rpc_notify_with_session(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<(), Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .notify_with_session(&effective, method, params, session_id)
            .await
    }

    /// Read buffered server-pushed events from a persistent JSON-RPC/CDP/ACP session.
    pub async fn rpc_events(
        &self,
        target: &RpcTarget,
        after_seq: u64,
        method_prefix: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RpcEvent>, Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .events_since(&effective, after_seq, method_prefix, session_id, limit)
            .await
    }

    /// Wait for the next matching server-pushed event from a persistent JSON-RPC/CDP/ACP session.
    pub async fn rpc_wait_event(
        &self,
        target: &RpcTarget,
        method: &str,
        after_seq: Option<u64>,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<RpcEvent, Error> {
        let effective = self.resolve_rpc_target(target).await?;
        self.rpc
            .wait_event(&effective, method, after_seq, session_id, timeout)
            .await
    }

    /// List active JSON-RPC sessions (Pitchfork-supervised bridges when active, else in-process).
    pub async fn rpc_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            self.supervisor.sessions(Some("rpc")).await
        } else {
            Ok(self
                .rpc
                .sessions()
                .await
                .into_iter()
                .map(|target| SupervisedSession {
                    id: target.clone(),
                    kind: "rpc".into(),
                    status: "in-process".into(),
                    pid: Some(std::process::id()),
                    url: None,
                    target: Some(target),
                    idle_ms: None,
                    idle_timeout_ms: None,
                })
                .collect())
        }
    }

    /// Close JSON-RPC sessions (Pitchfork-supervised bridges + any local handles).
    pub async fn rpc_close(&self, filter: Option<&str>) -> Result<usize, Error> {
        let local = self.rpc.close(filter).await;
        if self.uses_pitchfork_async().await? {
            Ok(self.supervisor.close(Some("rpc"), filter).await? + local)
        } else {
            Ok(local)
        }
    }

    // ------------------------------------------------------------------------
    // Supervised WebSocket operations
    // ------------------------------------------------------------------------

    /// Send a text frame on a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_send_text(&self, key: &WsKey, text: String) -> Result<(), Error> {
        if self.uses_pitchfork_async().await? {
            let ep = self
                .supervisor
                .ensure_bridge(&BridgeSpec::Ws { key: key.clone() })
                .await?;
            ws_bridge_send_text(&ep.url, ep.token.as_deref(), text).await
        } else {
            self.ws.send_text(key, text).await
        }
    }

    /// Send a binary frame on a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_send_binary(&self, key: &WsKey, bytes: Vec<u8>) -> Result<(), Error> {
        if self.uses_pitchfork_async().await? {
            let ep = self
                .supervisor
                .ensure_bridge(&BridgeSpec::Ws { key: key.clone() })
                .await?;
            ws_bridge_send_binary(&ep.url, ep.token.as_deref(), bytes).await
        } else {
            self.ws.send_binary(key, bytes).await
        }
    }

    /// Receive frames from a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_recv(
        &self,
        key: &WsKey,
        count: usize,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<WsFrame>, Error> {
        if self.uses_pitchfork_async().await? {
            let ep = self
                .supervisor
                .ensure_bridge(&BridgeSpec::Ws { key: key.clone() })
                .await?;
            ws_bridge_recv(&ep.url, ep.token.as_deref(), count, timeout_ms).await
        } else {
            self.ws.recv(key, count, timeout_ms).await
        }
    }

    /// List active WebSocket sessions.
    pub async fn ws_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            self.supervisor.sessions(Some("ws")).await
        } else {
            Ok(self
                .ws
                .sessions()
                .await
                .into_iter()
                .map(|url| SupervisedSession {
                    id: url.clone(),
                    kind: "ws".into(),
                    status: "in-process".into(),
                    pid: Some(std::process::id()),
                    url: Some(url.clone()),
                    target: Some(url),
                    idle_ms: None,
                    idle_timeout_ms: None,
                })
                .collect())
        }
    }

    /// Close WebSocket sessions.
    pub async fn ws_close(&self, filter: Option<&str>) -> Result<usize, Error> {
        let local = self.ws.close(filter).await;
        if self.uses_pitchfork_async().await? {
            Ok(self.supervisor.close(Some("ws"), filter).await? + local)
        } else {
            Ok(local)
        }
    }

    // ------------------------------------------------------------------------
    // Supervised MCP operations
    // ------------------------------------------------------------------------

    async fn resolve_mcp_target(&self, target: &McpTarget) -> Result<McpTarget, Error> {
        match target {
            McpTarget::Http { .. } => Ok(target.clone()),
            McpTarget::Stdio { .. } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::Mcp {
                        target: target.clone(),
                        name: None,
                        cwd: self.cwd.clone(),
                    })
                    .await?;
                Ok(McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                })
            }
            McpTarget::WebMcp {
                cdp_url,
                headers,
                session_id,
            } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::WebMcp {
                        cdp_url: cdp_url.clone(),
                        headers: headers.clone(),
                        session_id: session_id.clone(),
                        name: None,
                    })
                    .await?;
                Ok(McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                })
            }
            other => Ok(other.clone()),
        }
    }

    pub async fn mcp_introspect(&self, target: &McpTarget) -> Result<Introspected, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.introspect(&eff).await
    }

    /// Fetch the MCP server catalog (`tools`, `resources`, `prompts`), taking the fast cached bridge `GET /catalog` path only for verified Pitchfork-supervised bridges and falling back cleanly to standard MCP introspection (`McpPool::introspect`) otherwise or when `/catalog` is invalid/legacy.
    pub async fn mcp_catalog(&self, target: &McpTarget) -> Result<Introspected, Error> {
        match target {
            McpTarget::Stdio { .. } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::Mcp {
                        target: target.clone(),
                        name: None,
                        cwd: self.cwd.clone(),
                    })
                    .await?;
                if let Ok(cat) = fetch_mcp_catalog(&ep.url, ep.token.as_deref()).await {
                    return Ok(cat);
                }
                let eff = McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                };
                self.mcp.introspect(&eff).await
            }
            McpTarget::WebMcp {
                cdp_url,
                headers,
                session_id,
            } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::WebMcp {
                        cdp_url: cdp_url.clone(),
                        headers: headers.clone(),
                        session_id: session_id.clone(),
                        name: None,
                    })
                    .await?;
                if let Ok(cat) = fetch_mcp_catalog(&ep.url, ep.token.as_deref()).await {
                    return Ok(cat);
                }
                let eff = McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                };
                self.mcp.introspect(&eff).await
            }
            other => self.mcp.introspect(other).await,
        }
    }

    pub async fn mcp_call_tool(
        &self,
        target: &McpTarget,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.call_tool(&eff, tool_name, arguments).await
    }

    pub async fn mcp_list_resources(&self, target: &McpTarget) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.list_resources(&eff).await
    }

    pub async fn mcp_list_resource_templates(&self, target: &McpTarget) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.list_resource_templates(&eff).await
    }

    /// Read buffered MCP client notifications (`progress`, `log`, `list_changed`, `resource_updated`) observed on an active in-process MCP session.
    pub async fn mcp_events(&self, target: &McpTarget) -> Result<Vec<McpEvent>, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        Ok(self.mcp.events(&eff).await)
    }

    pub async fn mcp_read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.read_resource(&eff, uri).await
    }

    pub async fn mcp_list_prompts(&self, target: &McpTarget) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.list_prompts(&eff).await
    }

    pub async fn mcp_get_prompt(
        &self,
        target: &McpTarget,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp.get_prompt(&eff, name, arguments).await
    }

    pub async fn mcp_complete(
        &self,
        target: &McpTarget,
        ref_kind: &str,
        ref_name: &str,
        arg_name: &str,
        prefix: &str,
    ) -> Result<Vec<String>, Error> {
        let eff = self.resolve_mcp_target(target).await?;
        self.mcp
            .complete(&eff, ref_kind, ref_name, arg_name, prefix)
            .await
    }

    /// Fetch self-contained Usage KDL for an MCP server — taking the fast cached `/usage.kdl` path only for verified Pitchfork-supervised bridges and falling back cleanly to live MCP introspection otherwise or when `/usage.kdl` is unavailable.
    pub async fn mcp_usage_kdl(
        &self,
        target: &McpTarget,
        renderer: KdlRenderer,
    ) -> Result<String, Error> {
        match target {
            McpTarget::Stdio { .. } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::Mcp {
                        target: target.clone(),
                        name: None,
                        cwd: self.cwd.clone(),
                    })
                    .await?;
                if let Ok(kdl) = fetch_usage_kdl(&ep.url, ep.token.as_deref()).await {
                    return Ok(kdl);
                }
                let eff = McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                };
                let intro = self.mcp.introspect(&eff).await?;
                Ok(renderer(&intro))
            }
            McpTarget::WebMcp {
                cdp_url,
                headers,
                session_id,
            } if self.uses_pitchfork_async().await? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::WebMcp {
                        cdp_url: cdp_url.clone(),
                        headers: headers.clone(),
                        session_id: session_id.clone(),
                        name: None,
                    })
                    .await?;
                if let Ok(kdl) = fetch_usage_kdl(&ep.url, ep.token.as_deref()).await {
                    return Ok(kdl);
                }
                let eff = McpTarget::Http {
                    url: format!("{}/mcp", ep.url.trim_end_matches('/')),
                    headers: bearer_headers(ep.token.as_deref()),
                };
                let intro = self.mcp.introspect(&eff).await?;
                Ok(renderer(&intro))
            }
            other => {
                let intro = self.mcp.introspect(other).await?;
                Ok(renderer(&intro))
            }
        }
    }

    /// List active MCP (and WebMCP) sessions.
    pub async fn mcp_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            let mut list = self.supervisor.sessions(Some("mcp")).await?;
            list.extend(self.supervisor.sessions(Some("webmcp")).await?);
            list.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(list)
        } else {
            Ok(self
                .mcp
                .sessions()
                .await
                .into_iter()
                .map(|target| SupervisedSession {
                    id: target.clone(),
                    kind: "mcp".into(),
                    status: "in-process".into(),
                    pid: Some(std::process::id()),
                    url: None,
                    target: Some(target),
                    idle_ms: None,
                    idle_timeout_ms: None,
                })
                .collect())
        }
    }

    /// Close MCP (and WebMCP) sessions.
    pub async fn mcp_close(&self, filter: Option<&str>) -> Result<usize, Error> {
        if self.uses_pitchfork_async().await? {
            let count = self.supervisor.close(Some("mcp"), filter).await?
                + self.supervisor.close(Some("webmcp"), filter).await?;
            let _ = self.mcp.close(filter).await;
            Ok(count)
        } else {
            Ok(self.mcp.close(filter).await)
        }
    }
}
