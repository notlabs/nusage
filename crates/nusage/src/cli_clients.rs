//! CLI subcommands for protocol clients and the Pitchfork-supervised bridge daemon: `nus bridge`, `nus rpc`, `nus ws`, `nus mcp`, `nus proto`, and `nus grpc`.
//!
//! Declared here via `usage-rs` so that `Nusage::to_kdl()` exposes them once, and `nu_plugin_nus` serves the exact same signatures inside Nushell.
//!
//! Stateful stdio/WebSocket targets (`mcp`, `rpc`, `ws`) delegate supervision and session lifecycle to self-expiring `nus bridge` daemons managed by Pitchfork when Pitchfork's supervisor is running — keeping `nu_plugin_nus` free of long-lived child processes while sharing sessions across shells, subshells, `usage complete-word`, `mise` tasks, and agents.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use nusage_client::ClientPool;
use nusage_client::bridge::{
    BridgeConfig, parse_idle_duration, start_mcp, start_rpc, start_webmcp, start_ws,
};
use nusage_client::grpc::GrpcCallStream;
use nusage_client::ws::{WsFrame, WsKey};
use serde_json::Value;
use usage_rs::{Args, Run, Subcommands};

use crate::client_common::{
    build_mcp_target, build_mcp_target_with_headers, build_rpc_target,
    build_rpc_target_with_headers, build_ws_key, clamp_events_after, clamp_events_limit,
    clamp_wait_after, clamp_wait_timeout, clamp_ws_count, clamp_ws_timeout, format_cli_grpc_output,
    format_cli_json, grpc_call_envelope, load_bridge_headers, mcp_call_value, mcp_exec_dispatch,
    mcp_mount_renderer, parse_headers_json, rpc_call_value,
};

fn read_stdin_json() -> Result<Value, String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| format!("read stdin: {e}"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Ok(Value::Null)
    } else {
        serde_json::from_str(trimmed).map_err(|e| format!("stdin is not valid JSON: {e}"))
    }
}

fn read_stdin_bytes() -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    std::io::stdin()
        .read_to_end(&mut buf)
        .map_err(|e| format!("read stdin: {e}"))?;
    Ok(buf)
}

// ============================================================================
// nus bridge (Self-expiring local HTTP bridge daemon supervised by Pitchfork)
// ============================================================================

/// Run a self-expiring local HTTP bridge daemon for a stateful MCP, WebMCP, JSON-RPC/ACP/CDP, or WebSocket target
#[derive(Args)]
pub struct Bridge {
    /// Bridge protocol kind: `mcp`, `webmcp`, `rpc`, or `ws`
    #[usage(long)]
    kind: String,
    /// Upstream transport: `stdio`, `http`, or `ws`
    #[usage(long)]
    transport: String,
    /// Upstream executable (for `stdio`) or URL (for `http`/`ws`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP/WS headers (prefer `--headers-file` for sensitive tokens)
    #[usage(long)]
    headers_json: Option<String>,
    /// Path to a `0600` JSON file of extra HTTP/WS headers (read once at startup and unlinked)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    headers_file: Option<PathBuf>,
    /// Stdio JSON-RPC framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// Optional CDP flat-session `sessionId` (used by `--kind webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Display/spec name used for MCP/WebMCP `/usage.kdl`
    #[usage(long)]
    name: Option<String>,
    /// Loopback listen address (defaults to `127.0.0.1:$PORT` when `$PORT` is set, else `127.0.0.1:0`)
    #[usage(long)]
    listen: Option<String>,
    /// Idle timeout before graceful exit (`10m` default; `0` or `off` to never expire)
    #[usage(long)]
    idle: Option<String>,
    /// Atomic JSON file written with bound endpoint metadata while the bridge is alive
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    endpoint_file: Option<PathBuf>,
    /// Disable random bearer token authentication (only for explicit local proxy daemons)
    #[usage(long)]
    no_auth: bool,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
}

impl Run for Bridge {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let headers =
            load_bridge_headers(self.headers_file.as_deref(), self.headers_json.as_deref())?;
        let listen = self.listen.unwrap_or_else(|| match std::env::var("PORT") {
            Ok(port) if !port.trim().is_empty() => format!("127.0.0.1:{}", port.trim()),
            _ => "127.0.0.1:0".to_string(),
        });
        let idle_timeout = parse_idle_duration(self.idle.as_deref().unwrap_or("10m"))
            .map_err(|e| e.to_string())?;
        let config = BridgeConfig {
            listen,
            idle_timeout,
            endpoint_file: self.endpoint_file,
            handle_signals: true,
            require_auth: !self.no_auth,
            auth_token: None,
        };
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let running = match self.kind.as_str() {
            "mcp" => {
                let target = build_mcp_target_with_headers(
                    &self.transport,
                    &self.target,
                    self.args_json.as_deref(),
                    headers,
                    self.session_id.as_deref(),
                )?;
                let renderer = mcp_mount_renderer(self.name);
                pool.block_on(start_mcp(target, renderer, config))
                    .map_err(|e| e.to_string())?
            }
            "webmcp" => {
                let renderer = mcp_mount_renderer(self.name);
                pool.block_on(start_webmcp(
                    self.target,
                    headers,
                    self.session_id,
                    renderer,
                    config,
                ))
                .map_err(|e| e.to_string())?
            }
            "rpc" => {
                let target = build_rpc_target_with_headers(
                    &self.transport,
                    &self.target,
                    self.args_json.as_deref(),
                    self.framing.as_deref(),
                    headers,
                    self.no_jsonrpc,
                )?;
                pool.block_on(start_rpc(target, config))
                    .map_err(|e| e.to_string())?
            }
            "ws" | "websocket" => {
                let key = WsKey {
                    url: self.target,
                    headers,
                };
                pool.block_on(start_ws(key, config))
                    .map_err(|e| e.to_string())?
            }
            other => {
                return Err(format!(
                    "unsupported bridge kind `{other}` (expected mcp, webmcp, rpc, or ws)"
                ));
            }
        };

        println!(
            "{}",
            serde_json::to_string(&running.endpoint).map_err(|e| e.to_string())?
        );
        let _ = std::io::stdout().flush();

        pool.block_on(running.wait()).map_err(|e| e.to_string())
    }
}

// ============================================================================
// nus rpc (JSON-RPC 2.0 / OpenRPC / ACP / CDP over HTTP, stdio, WebSocket)
// ============================================================================

/// Call a JSON-RPC service, such as OpenRPC, ACP or CDP, over HTTP, stdio or WebSocket
#[derive(Args)]
pub struct Rpc {
    #[usage(subcommand)]
    pub command: RpcCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum RpcCommands {
    Call(RpcCall),
    Stream(RpcStream),
    Notify(RpcNotify),
    Events(RpcEvents),
    WaitEvent(RpcWaitEvent),
    Sessions(RpcSessions),
    Close(RpcClose),
}

impl Run for Rpc {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Send a JSON-RPC 2.0 request and print its result (reading params JSON from stdin)
#[derive(Args)]
pub struct RpcCall {
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: String,
    /// Endpoint URL (for `http`/`ws`) or executable path (for `stdio`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// Stdio framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional top-level `sessionId` for multiplexed protocols (flat-session CDP)
    #[usage(long)]
    session_id: Option<String>,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
    /// JSON-RPC method name
    #[usage(long)]
    method: String,
    /// Emit raw compact JSON text (used by generated modules before `nus decoded`)
    #[usage(long)]
    raw: bool,
    /// Return a structured `{ok, result}` / `{ok, error}` envelope for JSON-RPC errors instead of failing
    #[usage(long)]
    envelope: bool,
}

impl Run for RpcCall {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_rpc_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.framing.as_deref(),
            self.headers_json.as_deref(),
            self.no_jsonrpc,
        )?;
        let params = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let outcome = pool.block_on(pool.rpc_call_with_session(
            &target,
            &self.method,
            params,
            self.session_id.as_deref(),
        ));
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.rpc.close(None));
        }
        let value = rpc_call_value(outcome, self.envelope)?;
        println!("{}", format_cli_json(&value, self.raw)?);
        Ok(())
    }
}

/// Send a JSON-RPC 2.0 request and return server-pushed notifications observed alongside its result
#[derive(Args)]
pub struct RpcStream {
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: String,
    /// Endpoint URL (for `http`/`ws`) or executable path (for `stdio`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// Stdio framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional top-level `sessionId` for multiplexed protocols (flat-session CDP)
    #[usage(long)]
    session_id: Option<String>,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
    /// JSON-RPC method name
    #[usage(long)]
    method: String,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
    /// Stream each observed notification and the final result incrementally as JSONL lines
    #[usage(long)]
    jsonl: bool,
}

impl Run for RpcStream {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_rpc_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.framing.as_deref(),
            self.headers_json.as_deref(),
            self.no_jsonrpc,
        )?;
        let params = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        if self.jsonl {
            let mut rx = pool
                .block_on(pool.rpc_call_streaming_channel(
                    &target,
                    &self.method,
                    params,
                    self.session_id.as_deref(),
                ))
                .map_err(|e| e.to_string())?;
            let mut stdout = std::io::stdout().lock();
            pool.block_on(async {
                while let Some(item) = rx.recv().await {
                    let item = item.map_err(|e| e.to_string())?;
                    let line = serde_json::to_string(&item).map_err(|e| e.to_string())?;
                    writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
                    stdout.flush().map_err(|e| e.to_string())?;
                }
                Ok::<(), String>(())
            })?;
            if !pool.uses_pitchfork().unwrap_or(false) {
                let _ = pool.block_on(pool.rpc.close(None));
            }
            return Ok(());
        }
        let streamed = pool
            .block_on(pool.rpc_call_streaming(
                &target,
                &self.method,
                params,
                self.session_id.as_deref(),
            ))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.rpc.close(None));
        }
        println!("{}", format_cli_json(&streamed, self.raw)?);
        Ok(())
    }
}

/// Send a JSON-RPC 2.0 notification (no response expected)
#[derive(Args)]
pub struct RpcNotify {
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: String,
    /// Endpoint URL (for `http`/`ws`) or executable path (for `stdio`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// Stdio framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional top-level `sessionId` for multiplexed protocols (flat-session CDP)
    #[usage(long)]
    session_id: Option<String>,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
    /// JSON-RPC notification method name
    #[usage(long)]
    method: String,
}

impl Run for RpcNotify {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_rpc_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.framing.as_deref(),
            self.headers_json.as_deref(),
            self.no_jsonrpc,
        )?;
        let params = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        pool.block_on(pool.rpc_notify_with_session(
            &target,
            &self.method,
            params,
            self.session_id.as_deref(),
        ))
        .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.rpc.close(None));
        }
        Ok(())
    }
}

/// Read buffered server-pushed events from a persistent JSON-RPC/CDP/ACP session
#[derive(Args)]
pub struct RpcEvents {
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: String,
    /// Endpoint URL (for `http`/`ws`) or executable path (for `stdio`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// Stdio framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Filter events to a specific `sessionId`
    #[usage(long)]
    session_id: Option<String>,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
    /// Only return events with sequence number strictly greater than this cursor
    #[usage(long)]
    after: Option<i64>,
    /// Filter events whose `method` starts with this prefix (e.g. `Page.` or `session/update`)
    #[usage(long)]
    method: Option<String>,
    /// Maximum number of events to return (default: 200)
    #[usage(long)]
    limit: Option<i64>,
}

impl Run for RpcEvents {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_rpc_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.framing.as_deref(),
            self.headers_json.as_deref(),
            self.no_jsonrpc,
        )?;
        let after = clamp_events_after(self.after);
        let limit = clamp_events_limit(self.limit);
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let events = pool
            .block_on(pool.rpc_events(
                &target,
                after,
                self.method.as_deref(),
                self.session_id.as_deref(),
                limit,
            ))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.rpc.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&events).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Wait for the next matching server-pushed event from a persistent JSON-RPC/CDP/ACP session
#[derive(Args)]
pub struct RpcWaitEvent {
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: String,
    /// Endpoint URL (for `http`/`ws`) or executable path (for `stdio`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` command
    #[usage(long)]
    args_json: Option<String>,
    /// Stdio framing: `ndjson` (default) or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Filter events to a specific `sessionId`
    #[usage(long)]
    session_id: Option<String>,
    /// Omit `"jsonrpc": "2.0"` from WebSocket frames (Chrome CDP wire format; auto-enabled for `/devtools/` URLs)
    #[usage(long)]
    no_jsonrpc: bool,
    /// Event method name or prefix (e.g. `Page.loadEventFired` or `WebMCP.toolsAdded`)
    #[usage(long)]
    method: String,
    /// Optional sequence cursor; matches buffered events with `seq > after` before waiting live
    #[usage(long)]
    after: Option<i64>,
    /// Timeout in milliseconds (default: 30000)
    #[usage(long)]
    timeout_ms: Option<i64>,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for RpcWaitEvent {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_rpc_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.framing.as_deref(),
            self.headers_json.as_deref(),
            self.no_jsonrpc,
        )?;
        let after = clamp_wait_after(self.after);
        let timeout = clamp_wait_timeout(self.timeout_ms);
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let event = pool
            .block_on(pool.rpc_wait_event(
                &target,
                &self.method,
                after,
                self.session_id.as_deref(),
                timeout,
            ))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.rpc.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&event).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// List Pitchfork-supervised JSON-RPC bridge sessions
#[derive(Args)]
pub struct RpcSessions;

impl Run for RpcSessions {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let sessions = pool
            .block_on(pool.rpc_sessions())
            .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string(&sessions).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Stop and clean Pitchfork-supervised JSON-RPC bridge sessions
#[derive(Args)]
pub struct RpcClose {
    /// Optional substring filter matching session targets or IDs to close
    #[usage(long)]
    filter: Option<String>,
}

impl Run for RpcClose {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let closed = pool
            .block_on(pool.rpc_close(self.filter.as_deref()))
            .map_err(|e| e.to_string())?;
        println!("{closed}");
        Ok(())
    }
}

// ============================================================================
// nus ws (Persistent WebSocket client supervised via Pitchfork bridges)
// ============================================================================

/// Send and receive WebSocket frames on a connection that stays open
#[derive(Args)]
pub struct Ws {
    #[usage(subcommand)]
    pub command: WsCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum WsCommands {
    Send(WsSend),
    Recv(WsRecv),
    Sessions(WsSessions),
    Close(WsClose),
}

impl Run for Ws {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Send a text, JSON, or binary message on a WebSocket connection
#[derive(Args)]
pub struct WsSend {
    /// WebSocket URL (`ws://...` or `wss://...`)
    #[usage(long)]
    url: String,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Send a WebSocket binary frame instead of text (reads raw bytes from stdin when message is omitted)
    #[usage(long)]
    binary: bool,
    /// Message text to send (reads stdin when omitted)
    message: Option<String>,
}

impl Run for WsSend {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let key = build_ws_key(self.url, self.headers_json.as_deref())?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        if self.binary {
            let bytes = match self.message {
                Some(m) => m.into_bytes(),
                None => read_stdin_bytes()?,
            };
            pool.block_on(pool.ws_send_binary(&key, bytes))
                .map_err(|e| e.to_string())?;
        } else {
            let text = match self.message {
                Some(m) => m,
                None => {
                    let mut s = String::new();
                    std::io::stdin()
                        .read_to_string(&mut s)
                        .map_err(|e| e.to_string())?;
                    s
                }
            };
            pool.block_on(pool.ws_send_text(&key, text))
                .map_err(|e| e.to_string())?;
        }
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.ws.close(None));
        }
        Ok(())
    }
}

/// Receive one or more frames from a WebSocket connection
#[derive(Args)]
pub struct WsRecv {
    /// WebSocket URL (`ws://...` or `wss://...`)
    #[usage(long)]
    url: String,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Maximum number of frames to read (default: 1)
    #[usage(long)]
    count: Option<i64>,
    /// Per-frame receive timeout in milliseconds
    #[usage(long)]
    timeout_ms: Option<i64>,
}

impl Run for WsRecv {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let key = build_ws_key(self.url, self.headers_json.as_deref())?;
        let max_frames = clamp_ws_count(self.count);
        let timeout = clamp_ws_timeout(self.timeout_ms);
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let frames = pool
            .block_on(pool.ws_recv(&key, max_frames, timeout))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.ws.close(None));
        }
        for frame in frames {
            match frame {
                WsFrame::Text(t) => println!("{t}"),
                WsFrame::Binary(b) => {
                    std::io::stdout().write_all(&b).map_err(|e| e.to_string())?;
                }
                WsFrame::Closed => break,
            }
        }
        Ok(())
    }
}

/// List Pitchfork-supervised WebSocket bridge sessions
#[derive(Args)]
pub struct WsSessions;

impl Run for WsSessions {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let sessions = pool
            .block_on(pool.ws_sessions())
            .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string(&sessions).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Stop and clean Pitchfork-supervised WebSocket bridge sessions
#[derive(Args)]
pub struct WsClose {
    /// Optional substring filter matching URLs or IDs to close
    #[usage(long)]
    filter: Option<String>,
}

impl Run for WsClose {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let closed = pool
            .block_on(pool.ws_close(self.filter.as_deref()))
            .map_err(|e| e.to_string())?;
        println!("{closed}");
        Ok(())
    }
}

// ============================================================================
// nus mcp (Pitchfork-supervised rmcp MCP client + opt-in dynamic mount exec)
// ============================================================================

/// Call an MCP server's tools, and read its resources and prompts
///
/// Over stdio or Streamable HTTP, through `rmcp` bridges that Pitchfork supervises.
#[derive(Args)]
pub struct Mcp {
    #[usage(subcommand)]
    pub command: McpCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum McpCommands {
    Call(McpCallCmd),
    Spec(McpSpecCmd),
    Exec(McpExecCmd),
    Resources(McpResourcesCmd),
    ResourceTemplates(McpResourceTemplatesCmd),
    ReadResource(McpReadResourceCmd),
    Prompts(McpPromptsCmd),
    Prompt(McpPromptCmd),
    Complete(McpCompleteCmd),
    Sessions(McpSessionsCmd),
    Close(McpCloseCmd),
}

impl Run for Mcp {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Call an MCP tool on a server (reading arguments JSON object from stdin)
#[derive(Args)]
pub struct McpCallCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Tool name on the MCP server
    #[usage(long)]
    tool: String,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
    /// Return a structured `{ok, result}` / `{ok, error}` envelope for MCP tool and JSON-RPC errors instead of failing
    #[usage(long)]
    envelope: bool,
}

impl Run for McpCallCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let args = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let outcome = pool.block_on(pool.mcp_call_tool(&target, &self.tool, args));
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        let res = mcp_call_value(outcome, self.envelope)?;
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// Print self-contained Usage KDL for `mount run=` (served from the bridge's cached `/usage.kdl`)
#[derive(Args)]
pub struct McpSpecCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Optional spec name
    #[usage(long)]
    name: Option<String>,
}

impl Run for McpSpecCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let renderer = mcp_mount_renderer(self.name);
        let kdl = pool
            .block_on(pool.mcp_usage_kdl(&target, renderer))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        print!("{kdl}");
        Ok(())
    }
}

/// Dynamically parse CLI arguments against a live MCP server's mounted spec and invoke the tool
#[derive(Args)]
pub struct McpExecCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
    /// Tool name and flags (pass after `--`, e.g. `-- get-secret --name API_KEY`)
    args: Vec<String>,
}

impl Run for McpExecCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let stdin_body = if std::io::stdin().is_terminal() {
            Value::Null
        } else {
            read_stdin_json()?
        };
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = mcp_exec_dispatch(&pool, &target, &self.args, stdin_body)?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// List resources exposed by an MCP server
#[derive(Args)]
pub struct McpResourcesCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for McpResourcesCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_list_resources(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// List resource templates exposed by an MCP server
#[derive(Args)]
pub struct McpResourceTemplatesCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for McpResourceTemplatesCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_list_resource_templates(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// Read an MCP resource by URI
#[derive(Args)]
pub struct McpReadResourceCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Resource URI to read
    #[usage(long)]
    uri: String,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for McpReadResourceCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_read_resource(&target, &self.uri))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// List prompts exposed by an MCP server
#[derive(Args)]
pub struct McpPromptsCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for McpPromptsCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_list_prompts(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// Render a named prompt from an MCP server (reading arguments JSON from stdin)
#[derive(Args)]
pub struct McpPromptCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Prompt name on the MCP server
    #[usage(long)]
    name: String,
    /// Emit raw compact JSON text
    #[usage(long)]
    raw: bool,
}

impl Run for McpPromptCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            self.session_id.as_deref(),
        )?;
        let args = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_get_prompt(&target, &self.name, args))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!("{}", format_cli_json(&res, self.raw)?);
        Ok(())
    }
}

/// Fetch completion candidates from an MCP server (`completion/complete`)
#[derive(Args)]
pub struct McpCompleteCmd {
    /// Transport: `stdio`, `http`, or `webmcp`
    #[usage(long)]
    transport: String,
    /// Stdio executable, Streamable HTTP URL, or CDP WebSocket URL (for `webmcp`)
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Optional CDP flat-session `sessionId` (for `--transport webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Reference kind: `prompt` or `resource`
    #[usage(long)]
    ref_kind: String,
    /// Prompt name or resource URI template
    #[usage(long)]
    ref_name: String,
    /// Argument name being completed
    #[usage(long)]
    arg_name: String,
    /// Current prefix text
    #[usage(long)]
    prefix: Option<String>,
    /// Exit 0 with no output if completion fails (for shell completers)
    #[usage(long)]
    quiet: bool,
}

impl Run for McpCompleteCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let quiet = self.quiet;
        let run_inner = || -> Result<Vec<String>, String> {
            let target = build_mcp_target(
                &self.transport,
                &self.target,
                self.args_json.as_deref(),
                self.headers_json.as_deref(),
                self.session_id.as_deref(),
            )?;
            let pool = ClientPool::new().map_err(|e| e.to_string())?;
            let vals = pool
                .block_on(pool.mcp_complete(
                    &target,
                    &self.ref_kind,
                    &self.ref_name,
                    &self.arg_name,
                    self.prefix.as_deref().unwrap_or(""),
                ))
                .map_err(|e| e.to_string())?;
            if !pool.uses_pitchfork().unwrap_or(false) {
                let _ = pool.block_on(pool.mcp.close(None));
            }
            Ok(vals)
        };
        match run_inner() {
            Ok(vals) => {
                for v in vals {
                    println!("{v}");
                }
                Ok(())
            }
            Err(_) if quiet => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// List Pitchfork-supervised MCP bridge sessions
#[derive(Args)]
pub struct McpSessionsCmd;

impl Run for McpSessionsCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let sessions = pool
            .block_on(pool.mcp_sessions())
            .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string(&sessions).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Stop and clean Pitchfork-supervised MCP bridge sessions
#[derive(Args)]
pub struct McpCloseCmd {
    /// Optional substring filter matching targets or IDs to close
    #[usage(long)]
    filter: Option<String>,
}

impl Run for McpCloseCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let closed = pool
            .block_on(pool.mcp_close(self.filter.as_deref()))
            .map_err(|e| e.to_string())?;
        println!("{closed}");
        Ok(())
    }
}

// ============================================================================
// nus proto (Dynamic Protobuf wire codec via prost-reflect)
// ============================================================================

/// Encode and decode Protobuf payloads by a descriptor set, without calling anything
#[derive(Args)]
pub struct Proto {
    #[usage(subcommand)]
    pub command: ProtoCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum ProtoCommands {
    Encode(ProtoEncode),
    Decode(ProtoDecode),
}

impl Run for Proto {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Encode a JSON/Nu record into Protobuf wire bytes
#[derive(Args)]
pub struct ProtoEncode {
    /// Compiled Protobuf FileDescriptorSet (`.binpb` / `.pb`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    descriptor: PathBuf,
    /// Fully qualified Protobuf message name (e.g. `opentelemetry.proto.collector.trace.v1.ExportTraceServiceRequest`)
    #[usage(long)]
    message: String,
}

impl Run for ProtoEncode {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let json = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let bytes = pool
            .proto
            .encode_json(&self.descriptor, &self.message, &json)
            .map_err(|e| e.to_string())?;
        std::io::stdout()
            .write_all(&bytes)
            .map_err(|e| e.to_string())
    }
}

/// Decode Protobuf wire bytes into JSON / a Nu record
#[derive(Args)]
pub struct ProtoDecode {
    /// Compiled Protobuf FileDescriptorSet (`.binpb` / `.pb`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    descriptor: PathBuf,
    /// Fully qualified Protobuf message name
    #[usage(long)]
    message: String,
}

impl Run for ProtoDecode {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let bytes = read_stdin_bytes()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let val = pool
            .proto
            .decode_bytes(&self.descriptor, &self.message, &bytes)
            .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string(&val).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

// ============================================================================
// nus grpc (Dynamic gRPC client via tonic + prost-reflect)
// ============================================================================

/// Call a gRPC service by its descriptors or its server reflection
#[derive(Args)]
pub struct Grpc {
    #[usage(subcommand)]
    pub command: GrpcCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum GrpcCommands {
    Call(GrpcCallCmd),
    Services(GrpcServicesCmd),
}

impl Run for Grpc {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Invoke a gRPC RPC (unary or streaming; reads request JSON from stdin)
#[derive(Args)]
pub struct GrpcCallCmd {
    /// gRPC server endpoint URL (e.g. `http://127.0.0.1:4317`)
    #[usage(long)]
    endpoint: String,
    /// Path to compiled Protobuf FileDescriptorSet (`.binpb`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    descriptor: Option<PathBuf>,
    /// Discover descriptors dynamically via gRPC Server Reflection
    #[usage(long)]
    reflect: bool,
    /// Full gRPC service name (e.g. `demo.EchoService`)
    #[usage(long)]
    service: String,
    /// RPC method name (e.g. `Say`)
    #[usage(long)]
    method: String,
    /// JSON object of gRPC metadata headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Emit raw compact JSON / JSONL text
    #[usage(long)]
    raw: bool,
    /// Return a structured `{ok, result}` / `{ok, error}` envelope for gRPC status errors instead of failing
    #[usage(long)]
    envelope: bool,
}

impl Run for GrpcCallCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let headers = parse_headers_json(self.headers_json.as_deref())?;
        let payload = read_stdin_json()?;
        let desc = if self.reflect {
            None
        } else {
            self.descriptor.as_deref()
        };
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        if !self.envelope && self.raw {
            let stream = pool
                .block_on(pool.grpc.call_stream(
                    &self.endpoint,
                    desc,
                    &self.service,
                    &self.method,
                    payload,
                    &headers,
                ))
                .map_err(|e| e.to_string())?;
            match stream {
                GrpcCallStream::Unary(v) => {
                    println!("{}", serde_json::to_string(&v).map_err(|e| e.to_string())?);
                }
                GrpcCallStream::Stream(mut rx) => {
                    let mut stdout = std::io::stdout().lock();
                    pool.block_on(async {
                        while let Some(item) = rx.recv().await {
                            let val = item.map_err(|e| e.to_string())?;
                            let line = serde_json::to_string(&val).map_err(|e| e.to_string())?;
                            writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
                            stdout.flush().map_err(|e| e.to_string())?;
                        }
                        Ok::<(), String>(())
                    })?;
                }
            }
            return Ok(());
        }
        let outcome = pool.block_on(pool.grpc.call(
            &self.endpoint,
            desc,
            &self.service,
            &self.method,
            payload,
            &headers,
        ));
        if self.envelope {
            let val = grpc_call_envelope(outcome)?;
            println!("{}", format_cli_json(&val, self.raw)?);
            return Ok(());
        }
        let out = outcome.map_err(|e| e.to_string())?;
        let formatted = format_cli_grpc_output(&out, self.raw)?;
        if !formatted.is_empty() {
            println!("{formatted}");
        }
        Ok(())
    }
}

/// List gRPC services declared in a descriptor file or via live Server Reflection
#[derive(Args)]
pub struct GrpcServicesCmd {
    /// gRPC server endpoint URL for live Server Reflection
    #[usage(long)]
    endpoint: Option<String>,
    /// Path to compiled Protobuf FileDescriptorSet (`.binpb`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    descriptor: Option<PathBuf>,
    /// JSON object of gRPC metadata headers
    #[usage(long)]
    headers_json: Option<String>,
}

impl Run for GrpcServicesCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let headers = parse_headers_json(self.headers_json.as_deref())?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let services = pool
            .block_on(pool.grpc.list_services(
                self.endpoint.as_deref(),
                self.descriptor.as_deref(),
                &headers,
            ))
            .map_err(|e| e.to_string())?;
        for s in services {
            println!("{s}");
        }
        Ok(())
    }
}
