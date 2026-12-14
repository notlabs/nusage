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
pub mod proto;
pub mod ws;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::runtime::Runtime;

use crate::bridge::{
    KdlRenderer, bearer_headers, fetch_usage_kdl, ws_bridge_recv, ws_bridge_send_binary,
    ws_bridge_send_text,
};
use crate::jsonrpc::{RpcEvent, StreamedCall, Target as RpcTarget};
use crate::mcp::{Introspected, McpTarget};
use crate::pitchfork::{BridgeSpec, PitchforkSupervisor, SupervisedSession, SupervisorMode};
use crate::ws::{WsFrame, WsKey};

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
    #[error("Protobuf error: {0}")]
    Proto(String),
    #[error("gRPC error: {0}")]
    Grpc(String),
    #[error("gRPC status {status}: {message}")]
    GrpcStatus { status: String, message: String },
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
    pitchfork_ready: Arc<OnceLock<bool>>,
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
            pitchfork_ready: Arc::new(OnceLock::new()),
            cwd: None,
        })
    }

    /// Return a lightweight handle sharing the same pools/runtime but scoped to `cwd` for CWD-sensitive stdio bridges (used by `nu_plugin_nus` when the shell changes directories).
    pub fn with_cwd(&self, cwd: PathBuf) -> Self {
        let mut cloned = self.clone();
        cloned.cwd = Some(cwd);
        cloned
    }

    /// Run an async protocol operation on the pool's shared Tokio runtime.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.runtime.block_on(fut)
    }

    /// Whether stateful stdio/WebSocket targets should be delegated to Pitchfork bridges.
    pub fn uses_pitchfork(&self) -> Result<bool, Error> {
        match self.supervisor_mode {
            SupervisorMode::InProcess => Ok(false),
            SupervisorMode::Auto => Ok(*self
                .pitchfork_ready
                .get_or_init(|| self.supervisor.is_available())),
            SupervisorMode::Pitchfork => {
                let ok = *self
                    .pitchfork_ready
                    .get_or_init(|| self.supervisor.is_available());
                if ok {
                    Ok(true)
                } else {
                    Err(Error::Io(std::io::Error::other(
                        "NUSAGE_SUPERVISOR=pitchfork is set, but `pitchfork supervisor status` is not running",
                    )))
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // Supervised JSON-RPC / ACP / CDP operations
    // ------------------------------------------------------------------------

    async fn resolve_rpc_target(&self, target: &RpcTarget) -> Result<RpcTarget, Error> {
        match target {
            RpcTarget::Http { .. } => Ok(target.clone()),
            RpcTarget::Stdio { .. } | RpcTarget::Ws { .. } if self.uses_pitchfork()? => {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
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
            McpTarget::Stdio { .. } if self.uses_pitchfork()? => {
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
            } if self.uses_pitchfork()? => {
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

    /// Fetch self-contained Usage KDL for an MCP server — taking the fast cached `/usage.kdl` path whenever backed by a `nus bridge --kind mcp` or `--kind webmcp`, and falling back to live introspection.
    pub async fn mcp_usage_kdl(
        &self,
        target: &McpTarget,
        renderer: KdlRenderer,
    ) -> Result<String, Error> {
        match target {
            McpTarget::Stdio { .. } if self.uses_pitchfork()? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::Mcp {
                        target: target.clone(),
                        name: None,
                        cwd: self.cwd.clone(),
                    })
                    .await?;
                fetch_usage_kdl(&ep.url, ep.token.as_deref()).await
            }
            McpTarget::WebMcp {
                cdp_url,
                headers,
                session_id,
            } if self.uses_pitchfork()? => {
                let ep = self
                    .supervisor
                    .ensure_bridge(&BridgeSpec::WebMcp {
                        cdp_url: cdp_url.clone(),
                        headers: headers.clone(),
                        session_id: session_id.clone(),
                        name: None,
                    })
                    .await?;
                fetch_usage_kdl(&ep.url, ep.token.as_deref()).await
            }
            McpTarget::Http { url, headers } => {
                if let Some(base) = url.trim_end_matches('/').strip_suffix("/mcp") {
                    let token = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                        .and_then(|(_, v)| v.strip_prefix("Bearer "));
                    if let Ok(kdl) = fetch_usage_kdl(base, token).await {
                        return Ok(kdl);
                    }
                }
                let intro = self.mcp.introspect(target).await?;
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
        if self.uses_pitchfork()? {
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
        if self.uses_pitchfork()? {
            let count = self.supervisor.close(Some("mcp"), filter).await?
                + self.supervisor.close(Some("webmcp"), filter).await?;
            let _ = self.mcp.close(filter).await;
            Ok(count)
        } else {
            Ok(self.mcp.close(filter).await)
        }
    }
}
