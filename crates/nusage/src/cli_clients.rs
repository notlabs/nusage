//! CLI subcommands for protocol clients and the Pitchfork-supervised bridge daemon: `nus bridge`, `nus rpc`, `nus ws`, `nus mcp`, `nus proto`, and `nus grpc`.
//!
//! Declared here via `usage-rs` so that `Nusage::to_kdl()` exposes them once, and `nu_plugin_nus` serves the exact same signatures inside Nushell.
//!
//! Stateful stdio/WebSocket targets (`mcp`, `rpc`, `ws`) delegate supervision and session lifecycle to self-expiring `nus bridge` daemons managed by Pitchfork when Pitchfork's supervisor is running — keeping `nu_plugin_nus` free of long-lived child processes while sharing sessions across shells, subshells, `usage complete-word`, `mise` tasks, and agents.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nusage_client::ClientPool;
use nusage_client::bridge::{
    BridgeConfig, KdlRenderer, parse_idle_duration, start_mcp, start_rpc, start_webmcp, start_ws,
};
use nusage_client::grpc::GrpcOutput;
use nusage_client::jsonrpc::{Framing, Target as RpcTarget, is_cdp_ws_url};
use nusage_client::mcp::{Introspected, McpTarget};
use nusage_client::ws::{WsFrame, WsKey};
use serde_json::{Map, Value};
use usage::parse::{ParseOutput, ParseValue, Parser};
use usage_rs::{Args, Run, Subcommands};

fn parse_args_json(raw: Option<&str>) -> Result<Vec<String>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid --args-json: {e}")),
        None => Ok(Vec::new()),
    }
}

fn parse_headers_json(raw: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid --headers-json: {e}")),
        None => Ok(BTreeMap::new()),
    }
}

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

fn build_rpc_target(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    framing: Option<&str>,
    headers_json: Option<&str>,
    no_jsonrpc: bool,
) -> Result<RpcTarget, String> {
    let args = parse_args_json(args_json)?;
    let headers = parse_headers_json(headers_json)?;
    match transport {
        "http" => Ok(RpcTarget::Http {
            url: target.to_string(),
            headers,
        }),
        "stdio" => Ok(RpcTarget::Stdio {
            command: target.to_string(),
            args,
            framing: Framing::parse(framing.unwrap_or("ndjson")).map_err(|e| e.to_string())?,
        }),
        "ws" | "websocket" => Ok(RpcTarget::Ws {
            omit_jsonrpc: no_jsonrpc || is_cdp_ws_url(target),
            url: target.to_string(),
            headers,
        }),
        other => Err(format!(
            "unsupported RPC transport `{other}` (expected http, stdio, or ws)"
        )),
    }
}

fn build_mcp_target(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    headers_json: Option<&str>,
    session_id: Option<&str>,
) -> Result<McpTarget, String> {
    let args = parse_args_json(args_json)?;
    let headers = parse_headers_json(headers_json)?;
    match transport {
        "stdio" => Ok(McpTarget::Stdio {
            command: target.to_string(),
            args,
        }),
        "http" | "streamable-http" => Ok(McpTarget::Http {
            url: target.to_string(),
            headers,
        }),
        "webmcp" | "cdp" => Ok(McpTarget::WebMcp {
            cdp_url: target.to_string(),
            headers,
            session_id: session_id.map(ToOwned::to_owned),
        }),
        other => Err(format!(
            "unsupported MCP transport `{other}` (expected stdio, http, or webmcp)"
        )),
    }
}

/// Build the callback that projects an introspected MCP catalog into self-contained `mount` KDL.
pub(crate) fn mcp_mount_renderer(name: Option<String>) -> KdlRenderer {
    Arc::new(move |intro: &Introspected| {
        let catalog = mcp_usage::Catalog {
            tools: intro.tools.clone(),
            resources: intro.resources.clone(),
            prompts: intro.prompts.clone(),
        };
        let options = mcp_usage::Options {
            name: name.clone(),
            mount: true,
            ..Default::default()
        };
        mcp_usage::transform(&catalog, &options)
            .map(|t| t.spec)
            .unwrap_or_default()
    })
}

/// Dynamically dispatch an MCP tool/resource/prompt invocation parsed against the server's live mounted Usage spec.
/// Used by `nus mcp exec` (both CLI and `nu_plugin_nus`).
pub(crate) fn mcp_exec_dispatch(
    pool: &ClientPool,
    target: &McpTarget,
    argv: &[String],
) -> Result<Value, String> {
    let Some(first) = argv.first() else {
        return Err("missing MCP tool or subcommand name (e.g. `-- <tool> [flags...]`)".into());
    };
    if first == "resources" {
        return match argv.get(1).map(String::as_str) {
            Some("list") | None => pool
                .block_on(pool.mcp_list_resources(target))
                .map_err(|e| e.to_string()),
            Some("read") => {
                let uri = argv
                    .get(2)
                    .ok_or_else(|| "missing resource URI for `resources read <uri>`".to_string())?;
                pool.block_on(pool.mcp_read_resource(target, uri))
                    .map_err(|e| e.to_string())
            }
            Some(other) => Err(format!(
                "unknown resources subcommand `{other}` (expected `list` or `read`)"
            )),
        };
    }

    let intro = pool
        .block_on(pool.mcp_introspect(target))
        .map_err(|e| e.to_string())?;

    if first == "prompts" {
        return match argv.get(1).map(String::as_str) {
            Some("list") | None => pool
                .block_on(pool.mcp_list_prompts(target))
                .map_err(|e| e.to_string()),
            Some(prompt_cli) => {
                let prompt = intro
                    .prompts
                    .iter()
                    .find(|p| {
                        p.name == *prompt_cli || mcp_usage::kebab_case(&p.name) == *prompt_cli
                    })
                    .ok_or_else(|| format!("unknown MCP prompt `{prompt_cli}`"))?;
                let catalog = mcp_usage::Catalog {
                    prompts: vec![prompt.clone()],
                    ..Default::default()
                };
                let kdl = mcp_usage::transform(
                    &catalog,
                    &mcp_usage::Options {
                        mount: true,
                        ..Default::default()
                    },
                )
                .map_err(|e| e.to_string())?
                .spec;
                let parsed = parse_mounted_argv(&kdl, argv)?;
                let mut args_obj = Map::new();
                for arg in prompt.arguments.as_deref().unwrap_or_default() {
                    let flag_name = mcp_usage::kebab_case(&arg.name);
                    if let Some(val) = find_parsed_flag(&parsed, &flag_name) {
                        args_obj.insert(arg.name.clone(), parse_value_to_string_json(val));
                    }
                }
                pool.block_on(pool.mcp_get_prompt(target, &prompt.name, Value::Object(args_obj)))
                    .map_err(|e| e.to_string())
            }
        };
    }

    let tool = intro
        .tools
        .iter()
        .find(|t| {
            t.name.as_ref() == first.as_str() || mcp_usage::kebab_case(t.name.as_ref()) == *first
        })
        .ok_or_else(|| {
            let names: Vec<String> = intro
                .tools
                .iter()
                .map(|t| mcp_usage::kebab_case(t.name.as_ref()))
                .collect();
            format!(
                "unknown MCP tool `{first}` (available: {})",
                names.join(", ")
            )
        })?;

    let catalog = mcp_usage::Catalog {
        tools: vec![tool.clone()],
        ..Default::default()
    };
    let kdl = mcp_usage::transform(
        &catalog,
        &mcp_usage::Options {
            mount: true,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?
    .spec;

    let mut normalized_argv = argv.to_vec();
    normalized_argv[0] = mcp_usage::kebab_case(tool.name.as_ref());
    let parsed = parse_mounted_argv(&kdl, &normalized_argv)?;

    let mut args_obj = Map::new();
    if let Some(props) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    {
        for (prop_name, prop_schema) in props {
            let flag_name = mcp_usage::kebab_case(prop_name);
            if let Some(val) = find_parsed_flag(&parsed, &flag_name) {
                args_obj.insert(prop_name.clone(), coerce_parse_value(val, prop_schema)?);
            }
        }
    }

    pool.block_on(pool.mcp_call_tool(target, tool.name.as_ref(), Value::Object(args_obj)))
        .map_err(|e| e.to_string())
}

fn parse_mounted_argv(mount_kdl: &str, argv: &[String]) -> Result<ParseOutput, String> {
    let spec_text = format!("bin \"mcp\"\n{mount_kdl}");
    let spec: usage::Spec = spec_text
        .parse()
        .map_err(|e| format!("invalid mounted MCP spec: {e}"))?;
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push("mcp".to_string());
    full.extend(argv.iter().cloned());
    Parser::new(&spec)
        .without_running_commands()
        .parse(&full)
        .map_err(|e| e.to_string())
}

fn find_parsed_flag<'a>(parsed: &'a ParseOutput, flag_name: &str) -> Option<&'a ParseValue> {
    parsed
        .flags
        .iter()
        .find(|(f, _)| f.name == flag_name || f.long.iter().any(|l| l == flag_name))
        .map(|(_, v)| v)
}

fn parse_value_to_string_json(val: &ParseValue) -> Value {
    match val {
        ParseValue::String(s) => Value::String(s.clone()),
        ParseValue::MultiString(v) => Value::String(v.join(",")),
        ParseValue::Bool(b) => Value::String(b.to_string()),
        ParseValue::MultiBool(v) => Value::String(v.len().to_string()),
    }
}

fn coerce_parse_value(val: &ParseValue, schema: &Value) -> Result<Value, String> {
    let ty = schema.get("type").and_then(Value::as_str);
    match val {
        ParseValue::Bool(b) => Ok(Value::Bool(*b)),
        ParseValue::MultiBool(v) => Ok(Value::from(v.len() as i64)),
        ParseValue::MultiString(items) => {
            let item_schema = schema.get("items").unwrap_or(&Value::Null);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(coerce_scalar(item, item_schema)?);
            }
            Ok(Value::Array(out))
        }
        ParseValue::String(text) => match ty {
            Some("array") => {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text) {
                    Ok(Value::Array(arr))
                } else {
                    let item_schema = schema.get("items").unwrap_or(&Value::Null);
                    Ok(Value::Array(vec![coerce_scalar(text, item_schema)?]))
                }
            }
            Some("object") => serde_json::from_str(text)
                .map_err(|e| format!("expected JSON object, got `{text}`: {e}")),
            _ => coerce_scalar(text, schema),
        },
    }
}

fn coerce_scalar(text: &str, schema: &Value) -> Result<Value, String> {
    match schema.get("type").and_then(Value::as_str) {
        Some("integer") => text
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("expected integer, got `{text}`")),
        Some("number") => text
            .parse::<f64>()
            .map(Value::from)
            .map_err(|_| format!("expected number, got `{text}`")),
        Some("boolean") => text
            .parse::<bool>()
            .map(Value::Bool)
            .map_err(|_| format!("expected boolean, got `{text}`")),
        _ => Ok(Value::String(text.to_string())),
    }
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
    /// JSON object of extra HTTP/WS headers
    #[usage(long)]
    headers_json: Option<String>,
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
                let target = build_mcp_target(
                    &self.transport,
                    &self.target,
                    self.args_json.as_deref(),
                    self.headers_json.as_deref(),
                    self.session_id.as_deref(),
                )?;
                let renderer = mcp_mount_renderer(self.name);
                pool.block_on(start_mcp(target, renderer, config))
                    .map_err(|e| e.to_string())?
            }
            "webmcp" => {
                let headers = parse_headers_json(self.headers_json.as_deref())?;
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
                let target = build_rpc_target(
                    &self.transport,
                    &self.target,
                    self.args_json.as_deref(),
                    self.framing.as_deref(),
                    self.headers_json.as_deref(),
                    self.no_jsonrpc,
                )?;
                pool.block_on(start_rpc(target, config))
                    .map_err(|e| e.to_string())?
            }
            "ws" | "websocket" => {
                let headers = parse_headers_json(self.headers_json.as_deref())?;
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

/// Invoke JSON-RPC 2.0 / OpenRPC / ACP / CDP endpoints over HTTP, stdio, or WebSocket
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
        let value = match outcome {
            Ok(result) if self.envelope => serde_json::json!({ "ok": true, "result": result }),
            Ok(result) => result,
            Err(nusage_client::Error::Rpc {
                code,
                message,
                data,
            }) if self.envelope => serde_json::json!({
                "ok": false,
                "error": { "code": code, "message": message, "data": data },
            }),
            Err(err) => return Err(err.to_string()),
        };
        println!(
            "{}",
            serde_json::to_string(&value).map_err(|e| e.to_string())?
        );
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
        println!(
            "{}",
            serde_json::to_string(&streamed).map_err(|e| e.to_string())?
        );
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
        let after = self.after.unwrap_or(0).max(0) as u64;
        let limit = self.limit.unwrap_or(200).clamp(1, 2048) as usize;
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
        let after = self.after.map(|n| n.max(0) as u64);
        let timeout = Duration::from_millis(self.timeout_ms.unwrap_or(30_000).max(1) as u64);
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

/// Send and receive frames on persistent WebSocket connections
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

/// Send a text or JSON message on a WebSocket connection
#[derive(Args)]
pub struct WsSend {
    /// WebSocket URL (`ws://...` or `wss://...`)
    #[usage(long)]
    url: String,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
    /// Message text to send (reads stdin when omitted)
    message: Option<String>,
}

impl Run for WsSend {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let headers = parse_headers_json(self.headers_json.as_deref())?;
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
        let key = WsKey {
            url: self.url,
            headers,
        };
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        pool.block_on(pool.ws_send_text(&key, text))
            .map_err(|e| e.to_string())?;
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
        let headers = parse_headers_json(self.headers_json.as_deref())?;
        let key = WsKey {
            url: self.url,
            headers,
        };
        let max_frames = self.count.unwrap_or(1).max(1) as usize;
        let timeout = self.timeout_ms.map(|ms| ms.max(0) as u64);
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

/// Invoke MCP servers (stdio or Streamable HTTP) via Pitchfork-supervised `rmcp` bridges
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
        let res = pool
            .block_on(pool.mcp_call_tool(&target, &self.tool, args))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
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
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = mcp_exec_dispatch(&pool, &target, &self.args)?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// List resources exposed by an MCP server
#[derive(Args)]
pub struct McpResourcesCmd {
    /// Transport: `stdio` or `http`
    #[usage(long)]
    transport: String,
    /// Stdio executable or Streamable HTTP URL
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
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
            None,
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_list_resources(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Read an MCP resource by URI
#[derive(Args)]
pub struct McpReadResourceCmd {
    /// Transport: `stdio` or `http`
    #[usage(long)]
    transport: String,
    /// Stdio executable or Streamable HTTP URL
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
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
            None,
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_read_resource(&target, &self.uri))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// List prompts exposed by an MCP server
#[derive(Args)]
pub struct McpPromptsCmd {
    /// Transport: `stdio` or `http`
    #[usage(long)]
    transport: String,
    /// Stdio executable or Streamable HTTP URL
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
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
            None,
        )?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_list_prompts(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Render a named prompt from an MCP server (reading arguments JSON from stdin)
#[derive(Args)]
pub struct McpPromptCmd {
    /// Transport: `stdio` or `http`
    #[usage(long)]
    transport: String,
    /// Stdio executable or Streamable HTTP URL
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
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
            None,
        )?;
        let args = read_stdin_json()?;
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let res = pool
            .block_on(pool.mcp_get_prompt(&target, &self.name, args))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        println!(
            "{}",
            serde_json::to_string(&res).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Fetch completion candidates from an MCP server (`completion/complete`)
#[derive(Args)]
pub struct McpCompleteCmd {
    /// Transport: `stdio` or `http`
    #[usage(long)]
    transport: String,
    /// Stdio executable or Streamable HTTP URL
    #[usage(long)]
    target: String,
    /// JSON array of arguments passed to a `stdio` server
    #[usage(long)]
    args_json: Option<String>,
    /// JSON object of extra HTTP headers
    #[usage(long)]
    headers_json: Option<String>,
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
}

impl Run for McpCompleteCmd {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let target = build_mcp_target(
            &self.transport,
            &self.target,
            self.args_json.as_deref(),
            self.headers_json.as_deref(),
            None,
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
        for v in vals {
            println!("{v}");
        }
        Ok(())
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

/// Encode and decode Protobuf binary payloads dynamically using a FileDescriptorSet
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

/// Dynamically invoke gRPC services using compiled descriptors or live Server Reflection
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
        let outcome = pool.block_on(pool.grpc.call(
            &self.endpoint,
            desc,
            &self.service,
            &self.method,
            payload,
            &headers,
        ));
        if self.envelope {
            let val = match outcome {
                Ok(GrpcOutput::Unary(v)) => serde_json::json!({ "ok": true, "result": v }),
                Ok(GrpcOutput::Stream(items)) => {
                    serde_json::json!({ "ok": true, "result": items })
                }
                Err(nusage_client::Error::GrpcStatus { status, message }) => {
                    serde_json::json!({
                        "ok": false,
                        "error": { "status": status, "message": message },
                    })
                }
                Err(err) => return Err(err.to_string()),
            };
            println!(
                "{}",
                serde_json::to_string(&val).map_err(|e| e.to_string())?
            );
            return Ok(());
        }
        let out = outcome.map_err(|e| e.to_string())?;
        match out {
            GrpcOutput::Unary(v) => {
                println!("{}", serde_json::to_string(&v).map_err(|e| e.to_string())?);
            }
            GrpcOutput::Stream(items) => {
                for item in items {
                    println!(
                        "{}",
                        serde_json::to_string(&item).map_err(|e| e.to_string())?
                    );
                }
            }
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
