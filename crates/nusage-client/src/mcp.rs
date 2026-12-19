//! Persistent `rmcp` MCP client pool supporting both stateful stdio child processes and Streamable HTTP servers, plus full server introspection (`tools`, `resources`, `prompts`) and `completion/complete`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, GetPromptRequestParams, JsonObject, Prompt,
    ReadResourceRequestParams, Resource, Tool,
};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::Error;

/// Identifies a pooled MCP client session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpTarget {
    Stdio {
        command: String,
        args: Vec<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// Browser-hosted WebMCP over Chrome DevTools Protocol WebSocket (`--kind webmcp` bridge).
    WebMcp {
        cdp_url: String,
        headers: BTreeMap<String, String>,
        session_id: Option<String>,
    },
}

impl McpTarget {
    pub fn describe(&self) -> String {
        match self {
            McpTarget::Stdio { command, args } => {
                if args.is_empty() {
                    format!("stdio:{command}")
                } else {
                    format!("stdio:{command} {}", args.join(" "))
                }
            }
            McpTarget::Http { url, .. } => format!("http:{url}"),
            McpTarget::WebMcp { cdp_url, .. } => format!("webmcp:{cdp_url}"),
        }
    }
}

/// Complete introspected catalog of an MCP server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Introspected {
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub prompts: Vec<Prompt>,
}

type McpSessionKey = (McpTarget, Option<PathBuf>);
type McpServiceMap = Arc<Mutex<HashMap<McpSessionKey, Arc<RunningService<RoleClient, ()>>>>>;

/// Persistent pool of active `rmcp` client sessions.
#[derive(Clone, Default)]
pub struct McpPool {
    sessions: McpServiceMap,
    cwd: Option<PathBuf>,
}

impl McpPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a lightweight handle sharing the same underlying session map, scoped to `cwd` for stdio spawns.
    pub fn with_cwd(&self, cwd: Option<PathBuf>) -> Self {
        Self {
            sessions: self.sessions.clone(),
            cwd,
        }
    }

    fn session_key(&self, target: &McpTarget) -> McpSessionKey {
        let cwd = match target {
            McpTarget::Stdio { .. } => self
                .cwd
                .as_ref()
                .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())),
            McpTarget::Http { .. } | McpTarget::WebMcp { .. } => None,
        };
        (target.clone(), cwd)
    }

    async fn connect(
        &self,
        target: &McpTarget,
    ) -> Result<Arc<RunningService<RoleClient, ()>>, Error> {
        let key = self.session_key(target);
        let mut map = self.sessions.lock().await;
        if let Some(existing) = map.get(&key)
            && !existing.is_closed()
            && !existing.is_transport_closed()
        {
            return Ok(existing.clone());
        }
        if let Some(stale) = map.remove(&key) {
            stale.cancellation_token().cancel();
        }
        let service = match target {
            McpTarget::Stdio { command, args } => {
                let mut cmd = Command::new(command);
                cmd.args(args);
                if let Some(dir) = &self.cwd {
                    cmd.current_dir(dir);
                }
                let transport = TokioChildProcess::new(cmd)
                    .map_err(|e| Error::Mcp(format!("spawn `{command}`: {e}")))?;
                ().serve(transport)
                    .await
                    .map_err(|e| Error::Mcp(format!("MCP stdio initialize failed: {e}")))?
            }
            McpTarget::Http { url, headers } => {
                let mut cfg = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                let mut custom = HashMap::new();
                for (k, v) in headers {
                    if k.eq_ignore_ascii_case("authorization")
                        && let Some(token) = v
                            .strip_prefix("Bearer ")
                            .or_else(|| v.strip_prefix("bearer "))
                    {
                        cfg.auth_header = Some(token.to_string());
                    } else {
                        let name = http::header::HeaderName::from_bytes(k.as_bytes())
                            .map_err(|e| Error::Invalid(e.to_string()))?;
                        let val = http::header::HeaderValue::from_str(v)
                            .map_err(|e| Error::Invalid(e.to_string()))?;
                        custom.insert(name, val);
                    }
                }
                cfg.custom_headers = custom;
                let transport = StreamableHttpClientTransport::from_config(cfg);
                ().serve(transport)
                    .await
                    .map_err(|e| Error::Mcp(format!("MCP HTTP initialize failed: {e}")))?
            }
            McpTarget::WebMcp { .. } => {
                return Err(Error::Mcp(
                    "WebMCP targets require a WebMCP bridge (start Pitchfork or `nus bridge --kind webmcp`)"
                        .into(),
                ));
            }
        };
        let arc = Arc::new(service);
        map.insert(key, arc.clone());
        Ok(arc)
    }

    /// Introspect tools, resources, and prompts on a live MCP server.
    pub async fn introspect(&self, target: &McpTarget) -> Result<Introspected, Error> {
        let svc = self.connect(target).await?;
        let tools = svc
            .list_all_tools()
            .await
            .map_err(|e| Error::Mcp(format!("tools/list failed: {e}")))?;
        let resources = svc.list_all_resources().await.unwrap_or_default();
        let prompts = svc.list_all_prompts().await.unwrap_or_default();
        Ok(Introspected {
            tools,
            resources,
            prompts,
        })
    }

    /// Call an MCP tool on a warm pooled session and convert the result into structured JSON.
    ///
    /// Retries once **only** when the underlying session transport is dead/closed — never on
    /// MCP protocol/application errors, authorization errors, cancellations, or timeouts.
    pub async fn call_tool(
        &self,
        target: &McpTarget,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let mut params = CallToolRequestParams::new(tool_name.to_owned());
        if let Value::Object(map) = arguments
            && !map.is_empty()
        {
            params.arguments = Some(map);
        }
        let result = match svc.call_tool(params.clone()).await {
            Ok(res) => res,
            Err(err) if is_dead_transport_error(&svc, &err) => {
                // Retry once only after evicting a confirmed dead/closed transport session.
                let key = self.session_key(target);
                {
                    let mut map = self.sessions.lock().await;
                    if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &svc)) {
                        map.remove(&key);
                    }
                }
                svc.cancellation_token().cancel();
                let fresh = self.connect(target).await?;
                fresh
                    .call_tool(params)
                    .await
                    .map_err(|e| Error::Mcp(format!("tools/call `{tool_name}` failed: {e}")))?
            }
            Err(err) => {
                return Err(Error::Mcp(format!(
                    "tools/call `{tool_name}` failed: {err}"
                )));
            }
        };
        tool_result_to_json(result)
    }

    /// List resources from the pooled MCP server.
    pub async fn list_resources(&self, target: &McpTarget) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let resources = svc
            .list_all_resources()
            .await
            .map_err(|e| Error::Mcp(format!("resources/list failed: {e}")))?;
        Ok(serde_json::to_value(resources)?)
    }

    /// Read a specific resource URI from the pooled MCP server.
    pub async fn read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let res = svc
            .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
            .await
            .map_err(|e| Error::Mcp(format!("resources/read `{uri}` failed: {e}")))?;
        Ok(serde_json::to_value(res)?)
    }

    /// List prompts from the pooled MCP server.
    pub async fn list_prompts(&self, target: &McpTarget) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let prompts = svc
            .list_all_prompts()
            .await
            .map_err(|e| Error::Mcp(format!("prompts/list failed: {e}")))?;
        Ok(serde_json::to_value(prompts)?)
    }

    /// Render/get a named prompt with arguments from the pooled MCP server.
    pub async fn get_prompt(
        &self,
        target: &McpTarget,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let mut params = GetPromptRequestParams::new(name.to_owned());
        if let Value::Object(map) = arguments
            && !map.is_empty()
        {
            let mut str_args: JsonObject = JsonObject::new();
            for (k, v) in map {
                let s = match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                str_args.insert(k, Value::String(s));
            }
            params.arguments = Some(str_args);
        }
        let res = svc
            .get_prompt(params)
            .await
            .map_err(|e| Error::Mcp(format!("prompts/get `{name}` failed: {e}")))?;
        Ok(serde_json::to_value(res)?)
    }

    /// Request argument completion candidates from an MCP server (`completion/complete`).
    pub async fn complete(
        &self,
        target: &McpTarget,
        ref_kind: &str,
        ref_name: &str,
        arg_name: &str,
        prefix: &str,
    ) -> Result<Vec<String>, Error> {
        let svc = self.connect(target).await?;
        let values = match ref_kind {
            "resource" => svc
                .complete_resource_simple(ref_name, arg_name, prefix)
                .await
                .map_err(|e| Error::Mcp(format!("completion/complete failed: {e}")))?,
            _ => svc
                .complete_prompt_simple(ref_name, arg_name, prefix)
                .await
                .map_err(|e| Error::Mcp(format!("completion/complete failed: {e}")))?,
        };
        Ok(values)
    }

    /// List currently pooled MCP sessions.
    pub async fn sessions(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .sessions
            .lock()
            .await
            .keys()
            .map(|(target, _)| target.describe())
            .collect();
        out.sort();
        out
    }

    /// Close pooled MCP sessions matching an optional substring filter.
    pub async fn close(&self, filter: Option<&str>) -> usize {
        let removed: Vec<Arc<RunningService<RoleClient, ()>>> = {
            let mut map = self.sessions.lock().await;
            let keys: Vec<McpSessionKey> = map
                .keys()
                .filter(|(target, cwd)| {
                    filter.is_none_or(|f| {
                        target.describe().contains(f)
                            || cwd
                                .as_ref()
                                .is_some_and(|p| p.to_string_lossy().contains(f))
                    })
                })
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(svc) = map.remove(&k) {
                    removed.push(svc);
                }
            }
            removed
        };
        let count = removed.len();
        for svc in removed {
            // Always trigger cancellation even when another Arc clone is still alive; then
            // await graceful cleanup when we hold the last reference.
            svc.cancellation_token().cancel();
            if let Ok(owned) = Arc::try_unwrap(svc) {
                let _ = tokio::time::timeout(Duration::from_secs(2), owned.cancel()).await;
            }
        }
        count
    }
}

fn is_dead_transport_error(svc: &RunningService<RoleClient, ()>, err: &rmcp::ServiceError) -> bool {
    match err {
        rmcp::ServiceError::TransportClosed => true,
        rmcp::ServiceError::TransportSend(_) => {
            !err.is_authorization_required()
                && err.auth_challenge().is_none()
                && (svc.is_closed() || svc.is_transport_closed())
        }
        _ => false,
    }
}

/// Convert an MCP `CallToolResult` into clean structured JSON:
///
/// 1. If `is_error == Some(true)`, return an `Error::Mcp`.
/// 2. Prefer `structured_content` when the server provides it.
/// 3. If the tool returned a single text block that is valid JSON, return that parsed JSON.
/// 4. Otherwise return the full serialized result object.
fn tool_result_to_json(result: CallToolResult) -> Result<Value, Error> {
    let raw = serde_json::to_value(&result)?;
    if result.is_error == Some(true) {
        let text = raw
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|c| c.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.to_string());
        return Err(Error::Mcp(text));
    }
    if let Some(structured) = result.structured_content {
        return Ok(structured);
    }
    if let Some(items) = raw.get("content").and_then(Value::as_array)
        && items.len() == 1
        && items[0].get("type").and_then(Value::as_str) == Some("text")
        && let Some(text) = items[0].get("text").and_then(Value::as_str)
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            return Ok(parsed);
        }
        return Ok(json!({ "text": text }));
    }
    Ok(raw)
}
