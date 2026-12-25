//! Protocol-client runtime shared by `nus` CLI commands, `nu_plugin_nus`, `nus bridge`, and live schema extractors (`mcp-usage`, `proto-usage`).
//!
//! Stateful stdio/WebSocket targets (MCP stdio, WebMCP over CDP, JSON-RPC/ACP/CDP stdio/WS, WebSocket) are routed through self-expiring [`bridge`] daemons.
//! A bridge that is already running gets requests directly, and Pitchfork ([`pitchfork`]) starts the others whenever its supervisor is running — so shells, subshells, `usage complete-word` / `mount`, `mise` tasks, and agents all share one supervised session with `pitchfork list`/`logs`/`stop` and clean idle expiration.
//!
//! Stateless CPU codecs (`proto` descriptor caches) and pooled HTTP/2 `tonic` gRPC channels stay fast in-process inside `nu_plugin_nus`, and `NUSAGE_SUPERVISOR=inprocess` (or environments without Pitchfork) falls back cleanly to the in-process pools.

#![forbid(unsafe_code)]

pub mod bridge;
mod exchange;
pub mod grpc;
pub mod jsonrpc;
pub mod mcp;
mod mcp_bridge;
pub mod pitchfork;
pub(crate) mod private_fs;
pub mod proto;
pub mod ws;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use rmcp::model::{CallToolResult, CompleteResult};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::runtime::{Builder, Runtime};

use crate::bridge::{
    BridgeEndpoint, KdlRenderer, WsSendRequest, fetch_mcp_catalog_through, fetch_usage_kdl_through,
    ws_recv_through, ws_send_through,
};
use crate::exchange::{BridgePeer, Failure, Fate, Replay, while_responsive};
use crate::jsonrpc::{HttpPeer, RpcEvent, RpcStreamItem, StreamedCall, Target as RpcTarget};
use crate::mcp::{
    Introspected, McpEvent, McpTarget, call_tool_params, complete_params, get_prompt_params,
    tool_result_to_json,
};
use crate::pitchfork::{
    BridgeSpec, PitchforkSupervisor, SupervisedSession, SupervisorMode, takes_requests_directly,
};
use crate::ws::{WsFrame, WsKey};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The limit for bridges, unless `NUSAGE_CONNECT_TIMEOUT` sets another.
/// This machine accepts or refuses a connection at once.
/// WSL2 may do neither for a port nobody listens on, so the wait for a bridge that is gone is kept short.
const LOOPBACK_CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PITCHFORK_PROBE_TTL: Duration = Duration::from_secs(5);

/// Show the same parts of a service URL as `nus shown-url`, even when the URL is malformed.
/// A password can contain a slash or another `@`, so a parsed host alone cannot tell us where the login ends.
fn shown_url(url: &str) -> String {
    let mut shown = String::new();
    let rest = if let Some((login, rest)) = url.rsplit_once('@') {
        if let Some((scheme, _)) = login.split_once("://")
            && scheme.chars().all(|c| c.is_alphanumeric() || c == '_')
        {
            shown.push_str(scheme);
            shown.push_str("://");
        }
        shown.push_str("***");
        if login.contains(['?', '#']) {
            return shown;
        }
        shown.push('@');
        rest
    } else {
        url
    };
    let rest = rest.split_once('#').map_or(rest, |(base, _)| base);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    shown.push_str(path);
    if !query.is_empty() {
        for (index, field) in query.split('&').enumerate() {
            shown.push(if index == 0 { '?' } else { '&' });
            if let Some((name, _)) = field.split_once('=')
                && !name.is_empty()
                && !name.contains(['/', '?'])
            {
                shown.push_str(name);
                shown.push('=');
            }
            shown.push_str("***");
        }
    }
    shown
}

/// What every HTTP client here has in common: a limit on connecting, and no redirects, so that credentials stay with the server they are for.
///
/// Limit the time of a whole request on the request itself, since health checks and long streams share a client.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(default_connect_timeout())
        .redirect(reqwest::redirect::Policy::none())
}

/// The client for servers that the user names.
/// Building it takes milliseconds, since it loads the certificates of the system.
pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        http_client_builder()
            .build()
            .expect("the HTTP client is valid")
    })
}

/// The client for bridges.
/// They speak plain HTTP on this machine, so it loads no certificates and uses no proxy.
pub(crate) fn loopback_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        http_client_builder()
            .connect_timeout(connect_timeout_or(LOOPBACK_CONNECT_TIMEOUT))
            .no_proxy()
            .tls_certs_only([])
            .build()
            .expect("the bridge HTTP client is valid")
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
    connect_timeout_or(DEFAULT_CONNECT_TIMEOUT)
}

fn connect_timeout_or(default: Duration) -> Duration {
    parse_duration_env("NUSAGE_CONNECT_TIMEOUT").unwrap_or(default)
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
    /// The bridges that last answered, by daemon name.
    bridges: Arc<Mutex<HashMap<String, Arc<BridgeEndpoint>>>>,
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
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("nusage-client")
            .build()?;
        Ok(Self::on_runtime(runtime, supervisor, supervisor_mode))
    }

    /// Construct a pool for a process that makes one call and exits, configured like [`Self::new`].
    ///
    /// It starts no threads: everything runs on the calling thread, inside [`Self::block_on`].
    /// A pool that outlives a call needs [`Self::new`], whose threads keep its sessions going between calls.
    pub fn one_shot() -> Result<Self, Error> {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        Ok(Self::on_runtime(
            runtime,
            PitchforkSupervisor::from_env(),
            SupervisorMode::from_env(),
        ))
    }

    fn on_runtime(
        runtime: Runtime,
        supervisor: PitchforkSupervisor,
        supervisor_mode: SupervisorMode,
    ) -> Self {
        // Both ring and aws-lc can be enabled. Keep any provider already installed by the host.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let proto = proto::ProtoCache::new();
        Self {
            runtime: Arc::new(runtime),
            rpc: jsonrpc::RpcPool::new(),
            ws: ws::WsPool::new(),
            mcp: mcp::McpPool::new(),
            proto: proto.clone(),
            grpc: grpc::GrpcPool::new(proto),
            supervisor,
            supervisor_mode: supervisor_mode.given(private_fs::SUPPORTED),
            pitchfork_ready: Arc::new(Mutex::new(None)),
            pitchfork_probe_ttl: DEFAULT_PITCHFORK_PROBE_TTL,
            bridges: Arc::default(),
            cwd: None,
        }
    }

    /// End the sessions this process holds itself, before it exits. Bridges stay up for the next one.
    pub async fn close_in_process(&self) {
        self.rpc.close(None).await;
        self.ws.close(None).await;
        self.mcp.close(None).await;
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
    // Requests to bridges
    // ------------------------------------------------------------------------

    fn bridges(&self) -> MutexGuard<'_, HashMap<String, Arc<BridgeEndpoint>>> {
        self.bridges.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A bridge that was there last time and whose process still is: one this pool has used, or else one that another process left an endpoint file for.
    ///
    /// The request itself would tell that the process has ended, but only after waiting for a connection where the port does not refuse one.
    fn known_bridge(&self, name: &str, kind: &str) -> Option<Arc<BridgeEndpoint>> {
        let used = self.bridges().get(name).cloned();
        if let Some(endpoint) = used.filter(|endpoint| takes_requests_directly(endpoint)) {
            return Some(endpoint);
        }
        let endpoint = Arc::new(self.supervisor.running_endpoint(name, kind)?);
        self.bridges().insert(name.to_owned(), endpoint.clone());
        Some(endpoint)
    }

    /// Send to `endpoint`, and forget it if it turns out not to be there.
    async fn send_to_bridge<T>(
        &self,
        name: &str,
        endpoint: &BridgeEndpoint,
        kind: Option<&str>,
        send: &impl AsyncFn(&BridgePeer<'_>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let peer = BridgePeer {
            url: &endpoint.url,
            token: endpoint.token.as_deref(),
            kind,
        };
        let sent = match kind {
            Some(_) => while_responsive(&peer, send(&peer)).await,
            None => send(&peer).await,
        };
        if let Err(failure) = &sent
            && failure.fate != Fate::Received
        {
            self.bridges().remove(name);
        }
        sent
    }

    /// Run a request on the bridge for `spec`, starting it if needed.
    /// `None` means that the caller has to run it in this process.
    ///
    /// A bridge that is already known gets the request at once, without a check of Pitchfork or of the bridge, since the answer tells as much.
    /// If the bridge is gone, the request goes once more to the one that takes its place, as far as `replay` allows.
    async fn on_bridge<T>(
        &self,
        spec: Option<BridgeSpec>,
        replay: Replay,
        send: impl AsyncFn(&BridgePeer<'_>) -> Result<T, Failure>,
    ) -> Result<Option<T>, Error> {
        let Some(spec) = spec else { return Ok(None) };
        if self.supervisor_mode == SupervisorMode::InProcess {
            return Ok(None);
        }
        let (name, kind) = (spec.daemon_name(), spec.kind());
        if let Some(endpoint) = self.known_bridge(&name, kind) {
            match self
                .send_to_bridge(&name, &endpoint, Some(kind), &send)
                .await
            {
                Ok(result) => return Ok(Some(result)),
                Err(failure) if !replay.allows(failure.fate) => {
                    if failure.fate != Fate::Received {
                        self.supervisor
                            .retire_unless_healthy(&name, &endpoint)
                            .await;
                    }
                    return Err(failure.error);
                }
                Err(_) => {}
            }
        }
        if !self.uses_pitchfork_async().await? {
            return Ok(None);
        }
        let endpoint = Arc::new(self.supervisor.ensure_bridge(&spec).await?);
        self.bridges().insert(name.clone(), endpoint.clone());
        Ok(Some(
            self.send_to_bridge(&name, &endpoint, None, &send).await?,
        ))
    }

    /// List `own` sessions along with the bridges that requests go to while Pitchfork does not run.
    async fn with_unsupervised(
        &self,
        mut own: Vec<SupervisedSession>,
        kinds: &[&str],
    ) -> Vec<SupervisedSession> {
        if self.supervisor_mode != SupervisorMode::InProcess {
            for kind in kinds {
                own.extend(self.supervisor.unsupervised(kind).await);
            }
        }
        own
    }

    /// Close the bridges that [`Self::with_unsupervised`] lists.
    async fn close_unsupervised(&self, kinds: &[&str], filter: Option<&str>) -> usize {
        let mut closed = 0;
        if self.supervisor_mode != SupervisorMode::InProcess {
            for kind in kinds {
                closed += self.supervisor.close_unsupervised(kind, filter).await;
            }
        }
        closed
    }

    // ------------------------------------------------------------------------
    // Supervised JSON-RPC / ACP / CDP operations
    // ------------------------------------------------------------------------

    /// The bridge for `target`, which an HTTP server does not need.
    fn rpc_bridge(&self, target: &RpcTarget) -> Option<BridgeSpec> {
        match target {
            RpcTarget::Http { .. } => None,
            RpcTarget::Stdio { .. } | RpcTarget::Ws { .. } => Some(BridgeSpec::Rpc {
                target: target.clone(),
                cwd: self.cwd.clone(),
            }),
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
        let answer = self
            .on_bridge(self.rpc_bridge(target), Replay::Never, async |peer| {
                self.rpc
                    .http_call(&HttpPeer::Bridge(*peer), method, &params, session_id)
                    .await
            })
            .await?;
        match answer {
            Some(result) => Ok(result),
            None => {
                self.rpc
                    .call_with_session(target, method, params, session_id)
                    .await
            }
        }
    }

    async fn rpc_stream_on_bridge(
        &self,
        target: &RpcTarget,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Result<Option<StreamedCall>, Error> {
        self.on_bridge(self.rpc_bridge(target), Replay::Never, async |peer| {
            self.rpc
                .http_call_streaming(&HttpPeer::Bridge(*peer), method, params, session_id)
                .await
        })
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
        match self
            .rpc_stream_on_bridge(target, method, &params, session_id)
            .await?
        {
            Some(streamed) => Ok(streamed),
            None => {
                self.rpc
                    .call_streaming(target, method, params, session_id)
                    .await
            }
        }
    }

    /// Send a JSON-RPC 2.0 request and stream server-pushed notifications plus the final result incrementally over a bounded channel.
    pub async fn rpc_call_streaming_channel(
        &self,
        target: &RpcTarget,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<RpcStreamItem, Error>>, Error> {
        match self
            .rpc_stream_on_bridge(target, method, &params, session_id)
            .await?
        {
            Some(streamed) => Ok(streamed.into_channel()),
            None => {
                self.rpc
                    .call_streaming_channel(target, method, params, session_id)
                    .await
            }
        }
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
        let sent = self
            .on_bridge(self.rpc_bridge(target), Replay::Never, async |peer| {
                self.rpc
                    .http_notify(&HttpPeer::Bridge(*peer), method, &params, session_id)
                    .await
            })
            .await?;
        match sent {
            Some(()) => Ok(()),
            None => {
                self.rpc
                    .notify_with_session(target, method, params, session_id)
                    .await
            }
        }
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
        let events = self
            .on_bridge(self.rpc_bridge(target), Replay::Safe, async |peer| {
                self.rpc
                    .http_events_since(
                        &HttpPeer::Bridge(*peer),
                        after_seq,
                        method_prefix,
                        session_id,
                        limit,
                    )
                    .await
            })
            .await?;
        match events {
            Some(events) => Ok(events),
            None => {
                self.rpc
                    .events_since(target, after_seq, method_prefix, session_id, limit)
                    .await
            }
        }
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
        // A bridge that goes away takes the session along whose event this waits for, so waiting again on a new one would only hide that.
        let event = self
            .on_bridge(self.rpc_bridge(target), Replay::Never, async |peer| {
                self.rpc
                    .http_wait_event(
                        &HttpPeer::Bridge(*peer),
                        method,
                        after_seq,
                        session_id,
                        timeout,
                    )
                    .await
            })
            .await?;
        match event {
            Some(event) => Ok(event),
            None => {
                self.rpc
                    .wait_event(target, method, after_seq, session_id, timeout)
                    .await
            }
        }
    }

    /// List active JSON-RPC sessions (Pitchfork-supervised bridges when active, else in-process).
    pub async fn rpc_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            self.supervisor.sessions(Some("rpc")).await
        } else {
            let own = self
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
                .collect();
            Ok(self.with_unsupervised(own, &["rpc"]).await)
        }
    }

    /// Close JSON-RPC sessions (Pitchfork-supervised bridges + any local handles).
    pub async fn rpc_close(&self, filter: Option<&str>) -> Result<usize, Error> {
        let local = self.rpc.close(filter).await;
        if self.uses_pitchfork_async().await? {
            Ok(self.supervisor.close(Some("rpc"), filter).await? + local)
        } else {
            Ok(self.close_unsupervised(&["rpc"], filter).await + local)
        }
    }

    // ------------------------------------------------------------------------
    // Supervised WebSocket operations
    // ------------------------------------------------------------------------

    async fn ws_send_on_bridge(
        &self,
        key: &WsKey,
        frame: impl Fn() -> WsSendRequest,
    ) -> Result<Option<()>, Error> {
        let spec = BridgeSpec::Ws { key: key.clone() };
        self.on_bridge(Some(spec), Replay::Never, async |peer| {
            ws_send_through(peer, &frame()).await
        })
        .await
    }

    /// Send a text frame on a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_send_text(&self, key: &WsKey, text: String) -> Result<(), Error> {
        match self
            .ws_send_on_bridge(key, || WsSendRequest::text(text.clone()))
            .await?
        {
            Some(()) => Ok(()),
            None => self.ws.send_text(key, text).await,
        }
    }

    /// Send a binary frame on a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_send_binary(&self, key: &WsKey, bytes: Vec<u8>) -> Result<(), Error> {
        match self
            .ws_send_on_bridge(key, || WsSendRequest::binary(&bytes))
            .await?
        {
            Some(()) => Ok(()),
            None => self.ws.send_binary(key, bytes).await,
        }
    }

    /// Receive frames from a persistent WebSocket (Pitchfork-supervised bridge when active).
    pub async fn ws_recv(
        &self,
        key: &WsKey,
        count: usize,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<WsFrame>, Error> {
        // Receiving takes the frames out of the bridge, so doing it twice could lose some.
        let spec = BridgeSpec::Ws { key: key.clone() };
        let frames = self
            .on_bridge(Some(spec), Replay::Never, async |peer| {
                ws_recv_through(peer, count, timeout_ms).await
            })
            .await?;
        match frames {
            Some(frames) => Ok(frames),
            None => self.ws.recv(key, count, timeout_ms).await,
        }
    }

    /// List active WebSocket sessions.
    pub async fn ws_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            self.supervisor.sessions(Some("ws")).await
        } else {
            let own = self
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
                .collect();
            Ok(self.with_unsupervised(own, &["ws"]).await)
        }
    }

    /// Close WebSocket sessions.
    pub async fn ws_close(&self, filter: Option<&str>) -> Result<usize, Error> {
        let local = self.ws.close(filter).await;
        if self.uses_pitchfork_async().await? {
            Ok(self.supervisor.close(Some("ws"), filter).await? + local)
        } else {
            Ok(self.close_unsupervised(&["ws"], filter).await + local)
        }
    }

    // ------------------------------------------------------------------------
    // Supervised MCP operations
    // ------------------------------------------------------------------------

    /// The bridge for `target`, which an HTTP server does not need.
    fn mcp_bridge(&self, target: &McpTarget) -> Option<BridgeSpec> {
        match target {
            McpTarget::Http { .. } => None,
            McpTarget::Stdio { .. } => Some(BridgeSpec::Mcp {
                target: target.clone(),
                name: None,
                cwd: self.cwd.clone(),
            }),
            McpTarget::WebMcp {
                cdp_url,
                headers,
                session_id,
            } => Some(BridgeSpec::WebMcp {
                cdp_url: cdp_url.clone(),
                headers: headers.clone(),
                session_id: session_id.clone(),
                name: None,
            }),
        }
    }

    /// Fetch a document that a bridge has cached, or make it from a new introspection when the bridge does not have it.
    async fn mcp_document<T>(
        &self,
        target: &McpTarget,
        fetch: impl AsyncFn(&BridgePeer<'_>) -> Result<T, Failure>,
        make: impl Fn(Introspected) -> T,
    ) -> Result<T, Error> {
        let document = self
            .on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
                let document = async {
                    match fetch(peer).await {
                        // A bridge known only from last time may be gone: `on_bridge` looks into that first.
                        Err(failure) if failure.fate != Fate::Received && peer.kind.is_some() => {
                            Err(failure)
                        }
                        Err(_) => mcp_bridge::introspect(peer).await.map(&make),
                        fetched => fetched,
                    }
                };
                let answer = target.discovery("catalog", document).await;
                answer.map_err(Failure::unanswered)?
            })
            .await?;
        match document {
            Some(document) => Ok(document),
            None => Ok(make(self.mcp.introspect(target).await?)),
        }
    }

    /// Fetch the MCP server catalog (`tools`, `resources`, `prompts`), taking the fast cached bridge `GET /catalog` path only for verified Pitchfork-supervised bridges and falling back cleanly to standard MCP introspection (`McpPool::introspect`) otherwise or when `/catalog` is invalid/legacy.
    pub async fn mcp_catalog(&self, target: &McpTarget) -> Result<Introspected, Error> {
        self.mcp_document(target, fetch_mcp_catalog_through, |catalog| catalog)
            .await
    }

    pub async fn mcp_call_tool(
        &self,
        target: &McpTarget,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let params = call_tool_params(tool_name, arguments);
        let result: Option<CallToolResult> = self
            .on_bridge(self.mcp_bridge(target), Replay::Never, async |peer| {
                let label = format!("tools/call `{tool_name}`");
                mcp_bridge::request(peer, "tools/call", &label, &params).await
            })
            .await?;
        tool_result_to_json(match result {
            Some(result) => result,
            None => self.mcp.call_tool_with(target, params).await?,
        })
    }

    async fn mcp_list_on_bridge(
        &self,
        target: &McpTarget,
        method: &str,
        field: &str,
    ) -> Result<Option<Value>, Error> {
        self.on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
            let list = mcp_bridge::list_all(peer, method, field);
            let answer = target.discovery(method, list).await;
            answer.map_err(Failure::unanswered)?
        })
        .await
    }

    pub async fn mcp_list_resources(&self, target: &McpTarget) -> Result<Value, Error> {
        match self
            .mcp_list_on_bridge(target, "resources/list", "resources")
            .await?
        {
            Some(resources) => Ok(resources),
            None => self.mcp.list_resources(target).await,
        }
    }

    pub async fn mcp_list_resource_templates(&self, target: &McpTarget) -> Result<Value, Error> {
        match self
            .mcp_list_on_bridge(target, "resources/templates/list", "resourceTemplates")
            .await?
        {
            Some(templates) => Ok(templates),
            None => self.mcp.list_resource_templates(target).await,
        }
    }

    /// Read buffered MCP client notifications (`progress`, `log`, `list_changed`, `resource_updated`) observed on an active in-process MCP session.
    /// A bridge keeps those of its session to itself.
    pub async fn mcp_events(&self, target: &McpTarget) -> Result<Vec<McpEvent>, Error> {
        if self.mcp_bridge(target).is_some() && self.uses_pitchfork_async().await? {
            return Ok(Vec::new());
        }
        Ok(self.mcp.events(target).await)
    }

    pub async fn mcp_read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        let resource = self
            .on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
                mcp_bridge::read_resource(peer, uri).await
            })
            .await?;
        match resource {
            Some(resource) => Ok(resource),
            None => self.mcp.read_resource(target, uri).await,
        }
    }

    /// Read a resource as compact JSON text.
    /// A bridge's answer is passed on as it came, however large, instead of being taken apart and written out again.
    pub async fn mcp_read_resource_raw(
        &self,
        target: &McpTarget,
        uri: &str,
    ) -> Result<String, Error> {
        let resource: Option<Box<RawValue>> = self
            .on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
                mcp_bridge::read_resource(peer, uri).await
            })
            .await?;
        match resource {
            Some(resource) => Ok(Box::<str>::from(resource).into_string()),
            None => self.mcp.read_resource_raw(target, uri).await,
        }
    }

    pub async fn mcp_list_prompts(&self, target: &McpTarget) -> Result<Value, Error> {
        match self
            .mcp_list_on_bridge(target, "prompts/list", "prompts")
            .await?
        {
            Some(prompts) => Ok(prompts),
            None => self.mcp.list_prompts(target).await,
        }
    }

    pub async fn mcp_get_prompt(
        &self,
        target: &McpTarget,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let params = get_prompt_params(name, arguments);
        let prompt = self
            .on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
                let label = format!("prompts/get `{name}`");
                mcp_bridge::request(peer, "prompts/get", &label, &params).await
            })
            .await?;
        match prompt {
            Some(prompt) => Ok(prompt),
            None => self.mcp.get_prompt_with(target, params).await,
        }
    }

    pub async fn mcp_complete(
        &self,
        target: &McpTarget,
        ref_kind: &str,
        ref_name: &str,
        arg_name: &str,
        prefix: &str,
    ) -> Result<Vec<String>, Error> {
        let params = complete_params(ref_kind, ref_name, arg_name, prefix);
        let result: Option<CompleteResult> = self
            .on_bridge(self.mcp_bridge(target), Replay::Safe, async |peer| {
                let method = "completion/complete";
                mcp_bridge::request(peer, method, method, &params).await
            })
            .await?;
        match result {
            Some(result) => Ok(result.completion.values),
            None => self.mcp.complete_with(target, params).await,
        }
    }

    /// Fetch self-contained Usage KDL for an MCP server — taking the fast cached `/usage.kdl` path only for verified Pitchfork-supervised bridges and falling back cleanly to live MCP introspection otherwise or when `/usage.kdl` is unavailable.
    pub async fn mcp_usage_kdl(
        &self,
        target: &McpTarget,
        renderer: KdlRenderer,
    ) -> Result<String, Error> {
        self.mcp_document(target, fetch_usage_kdl_through, |catalog| {
            renderer(&catalog)
        })
        .await
    }

    /// List active MCP (and WebMCP) sessions.
    pub async fn mcp_sessions(&self) -> Result<Vec<SupervisedSession>, Error> {
        if self.uses_pitchfork_async().await? {
            let mut list = self.supervisor.sessions(Some("mcp")).await?;
            list.extend(self.supervisor.sessions(Some("webmcp")).await?);
            list.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(list)
        } else {
            let own = self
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
                .collect();
            Ok(self.with_unsupervised(own, &["mcp", "webmcp"]).await)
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
            let local = self.mcp.close(filter).await;
            Ok(self.close_unsupervised(&["mcp", "webmcp"], filter).await + local)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_urls_hide_credentials_even_in_invalid_endpoints() {
        for (url, shown) in [
            ("https://host/path", "https://host/path"),
            ("http://login:s3cret@host/rpc", "http://***@host/rpc"),
            ("http://login:s3/cret@host", "http://***@host"),
            ("http://login:s3@cret@host", "http://***@host"),
            ("http://login:s3?cret@host", "http://***"),
            ("http://login:s3#cret@host", "http://***"),
            ("login:s3cret@host:bad", "***@host:bad"),
            (
                "ws://[::1]:8000/?key=s3cret#s3cret",
                "ws://[::1]:8000/?key=***",
            ),
            ("https://host/path#s3cret", "https://host/path"),
            (
                "http://host/?key=s3cret&empty=&s3cret&key=x=y",
                "http://host/?key=***&empty=***&***&key=***",
            ),
            ("http://host/?s3cret/path?key=s3cret", "http://host/?***"),
            ("http://host/?key=s3cret@host", "http://***"),
            ("host?s3cret@host", "***"),
        ] {
            assert_eq!(shown_url(url), shown, "{url}");
        }
    }
}
