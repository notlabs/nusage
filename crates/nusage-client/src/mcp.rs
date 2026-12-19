//! Persistent `rmcp` MCP client pool supporting stateful stdio child processes and Streamable HTTP servers, full server introspection (`tools`, `resources`, `resource_templates`, `prompts`), `completion/complete`, server notifications (`progress`, `logging`, `list_changed`, `resource_updated`), elicitation handling, and OAuth2 bearer refresh.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::client::ClientHandler;
#[allow(deprecated)]
use rmcp::model::LoggingMessageNotificationParam;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ElicitRequestParams,
    ElicitResult, ElicitationAction, ElicitationCapability, ErrorData as McpErrorData,
    FormElicitationCapability, GetPromptRequestParams, Implementation, JsonObject,
    ProgressNotificationParam, Prompt, ReadResourceRequestParams, Resource, ResourceTemplate,
    ResourceUpdatedNotificationParam, Tool, UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::{Error, shared_http_client};

const MAX_BUFFERED_MCP_EVENTS: usize = 512;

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
    pub resource_templates: Vec<ResourceTemplate>,
    #[serde(default)]
    pub prompts: Vec<Prompt>,
}

/// Server-pushed MCP notifications captured by [`McpClientHandler`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpEvent {
    Progress {
        progress_token: Value,
        progress: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Log {
        level: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        logger: Option<String>,
        data: Value,
    },
    ListChanged {
        list: String,
    },
    ResourceUpdated {
        uri: String,
    },
}

/// Callback invoked when an MCP server issues an `elicitation/create` request.
pub type ElicitationHandler =
    Arc<dyn Fn(ElicitRequestParams) -> Result<ElicitResult, McpErrorData> + Send + Sync>;

/// OAuth2 `refresh_token` configuration for refreshing HTTP MCP bearer tokens on 401 responses.
#[derive(Debug, Clone)]
pub struct OAuth2RefreshConfig {
    pub token_url: String,
    pub refresh_token: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
}

#[derive(Default)]
struct HandlerState {
    cached_catalog: RwLock<Option<Introspected>>,
    events: Mutex<VecDeque<McpEvent>>,
}

/// [`ClientHandler`] for pooled `rmcp` sessions: captures progress, log, and list-change notifications, invalidates cached server catalogs on `list_changed`, and dispatches elicitation requests to an optional host callback.
#[derive(Clone)]
pub struct McpClientHandler {
    state: Arc<HandlerState>,
    event_tx: broadcast::Sender<McpEvent>,
    elicitation: Option<ElicitationHandler>,
}

impl McpClientHandler {
    fn new(elicitation: Option<ElicitationHandler>) -> Self {
        let (event_tx, _) = broadcast::channel(256);
        Self {
            state: Arc::new(HandlerState::default()),
            event_tx,
            elicitation,
        }
    }

    async fn push_event(&self, event: McpEvent) {
        {
            let mut guard = self.state.events.lock().await;
            if guard.len() >= MAX_BUFFERED_MCP_EVENTS {
                guard.pop_front();
            }
            guard.push_back(event.clone());
        }
        let _ = self.event_tx.send(event);
    }

    async fn invalidate_catalog(&self, list: &str) {
        *self.state.cached_catalog.write().await = None;
        self.push_event(McpEvent::ListChanged {
            list: list.to_string(),
        })
        .await;
    }

    async fn cached_catalog(&self) -> Option<Introspected> {
        self.state.cached_catalog.read().await.clone()
    }

    async fn store_catalog(&self, catalog: Introspected) {
        *self.state.cached_catalog.write().await = Some(catalog);
    }

    async fn events(&self) -> Vec<McpEvent> {
        self.state.events.lock().await.iter().cloned().collect()
    }

    fn subscribe(&self) -> broadcast::Receiver<McpEvent> {
        self.event_tx.subscribe()
    }
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info = Implementation::new("nusage-client", env!("CARGO_PKG_VERSION"));
        if self.elicitation.is_some() {
            let mut caps = ClientCapabilities::default();
            caps.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::default())
                    .with_url(UrlElicitationCapability::default()),
            );
            info.capabilities = caps;
        }
        info
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let token = serde_json::to_value(&params.progress_token).unwrap_or(Value::Null);
        self.push_event(McpEvent::Progress {
            progress_token: token,
            progress: params.progress,
            total: params.total,
            message: params.message,
        })
        .await;
    }

    #[allow(deprecated)]
    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let level = serde_json::to_value(params.level)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| format!("{:?}", params.level));
        self.push_event(McpEvent::Log {
            level,
            logger: params.logger,
            data: params.data,
        })
        .await;
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.push_event(McpEvent::ResourceUpdated { uri: params.uri })
            .await;
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.invalidate_catalog("tools").await;
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.invalidate_catalog("resources").await;
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.invalidate_catalog("prompts").await;
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpErrorData> {
        if let Some(handler) = &self.elicitation {
            handler(request)
        } else {
            Ok(ElicitResult::new(ElicitationAction::Decline))
        }
    }
}

struct McpSession {
    service: Arc<RunningService<RoleClient, McpClientHandler>>,
    handler: McpClientHandler,
}

type McpSessionKey = (McpTarget, Option<PathBuf>);
type McpServiceMap = Arc<Mutex<HashMap<McpSessionKey, McpSession>>>;
type BearerOverrideMap = Arc<Mutex<HashMap<String, String>>>;

/// Persistent pool of active `rmcp` client sessions.
#[derive(Clone, Default)]
pub struct McpPool {
    sessions: McpServiceMap,
    bearer_overrides: BearerOverrideMap,
    cwd: Option<PathBuf>,
    elicitation: Option<ElicitationHandler>,
    oauth_refresh: Option<OAuth2RefreshConfig>,
}

impl McpPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a lightweight handle sharing the same underlying session map, scoped to `cwd` for stdio spawns.
    pub fn with_cwd(&self, cwd: Option<PathBuf>) -> Self {
        Self {
            sessions: self.sessions.clone(),
            bearer_overrides: self.bearer_overrides.clone(),
            cwd,
            elicitation: self.elicitation.clone(),
            oauth_refresh: self.oauth_refresh.clone(),
        }
    }

    /// Return a handle configured with an interactive/programmatic elicitation callback.
    pub fn with_elicitation_handler(&self, handler: ElicitationHandler) -> Self {
        let mut cloned = self.clone();
        cloned.elicitation = Some(handler);
        cloned
    }

    /// Return a handle configured with OAuth2 refresh-token credentials for HTTP MCP targets.
    pub fn with_oauth_refresh(&self, config: OAuth2RefreshConfig) -> Self {
        let mut cloned = self.clone();
        cloned.oauth_refresh = Some(config);
        cloned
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

    async fn connect_session(
        &self,
        target: &McpTarget,
    ) -> Result<
        (
            Arc<RunningService<RoleClient, McpClientHandler>>,
            McpClientHandler,
        ),
        Error,
    > {
        let key = self.session_key(target);
        let mut map = self.sessions.lock().await;
        if let Some(existing) = map.get(&key)
            && !existing.service.is_closed()
            && !existing.service.is_transport_closed()
        {
            return Ok((existing.service.clone(), existing.handler.clone()));
        }
        if let Some(stale) = map.remove(&key) {
            stale.service.cancellation_token().cancel();
        }
        let handler = McpClientHandler::new(self.elicitation.clone());
        let service = match target {
            McpTarget::Stdio { command, args } => {
                let mut cmd = Command::new(command);
                cmd.args(args);
                if let Some(dir) = &self.cwd {
                    cmd.current_dir(dir);
                }
                let transport = TokioChildProcess::new(cmd)
                    .map_err(|e| Error::Mcp(format!("spawn `{command}`: {e}")))?;
                handler
                    .clone()
                    .serve(transport)
                    .await
                    .map_err(|e| Error::Mcp(format!("MCP stdio initialize failed: {e}")))?
            }
            McpTarget::Http { url, headers } => {
                let override_token = self.bearer_overrides.lock().await.get(url).cloned();
                let cfg = build_http_transport_config(url, headers, override_token.as_deref())?;
                let transport = StreamableHttpClientTransport::from_config(cfg);
                match handler.clone().serve(transport).await {
                    Ok(svc) => svc,
                    Err(err)
                        if self.oauth_refresh.is_some()
                            && is_unauthorized_init_error(&err.to_string()) =>
                    {
                        if let Some(fresh_token) = self.refresh_oauth_token(url).await? {
                            let fresh_cfg =
                                build_http_transport_config(url, headers, Some(&fresh_token))?;
                            let fresh_transport =
                                StreamableHttpClientTransport::from_config(fresh_cfg);
                            handler.clone().serve(fresh_transport).await.map_err(|e| {
                                Error::Mcp(format!("MCP HTTP initialize failed: {e}"))
                            })?
                        } else {
                            return Err(Error::Mcp(format!("MCP HTTP initialize failed: {err}")));
                        }
                    }
                    Err(err) => {
                        return Err(Error::Mcp(format!("MCP HTTP initialize failed: {err}")));
                    }
                }
            }
            McpTarget::WebMcp { .. } => {
                return Err(Error::Mcp(
                    "WebMCP targets require a WebMCP bridge (start Pitchfork or `nus bridge --kind webmcp`)"
                        .into(),
                ));
            }
        };
        let arc = Arc::new(service);
        map.insert(
            key,
            McpSession {
                service: arc.clone(),
                handler: handler.clone(),
            },
        );
        Ok((arc, handler))
    }

    async fn connect(
        &self,
        target: &McpTarget,
    ) -> Result<Arc<RunningService<RoleClient, McpClientHandler>>, Error> {
        Ok(self.connect_session(target).await?.0)
    }

    async fn refresh_oauth_token(&self, url: &str) -> Result<Option<String>, Error> {
        let Some(cfg) = &self.oauth_refresh else {
            return Ok(None);
        };
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", cfg.refresh_token.clone()),
            ("client_id", cfg.client_id.clone()),
        ];
        if let Some(secret) = &cfg.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        if let Some(scope) = &cfg.scope {
            form.push(("scope", scope.clone()));
        }
        let resp = shared_http_client()
            .post(&cfg.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encode_form_urlencoded(&form))
            .send()
            .await
            .map_err(|e| Error::Http(format!("OAuth2 refresh `{}`: {e}", cfg.token_url)))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| Error::Http(format!("OAuth2 refresh body: {e}")))?;
        if !status.is_success() {
            return Err(Error::Http(format!(
                "OAuth2 refresh `{}` answered {status}: {body}",
                cfg.token_url
            )));
        }
        let json: Value = serde_json::from_str(&body)?;
        let token = json
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Mcp("OAuth2 refresh response missing `access_token`".into()))?
            .to_string();
        self.bearer_overrides
            .lock()
            .await
            .insert(url.to_string(), token.clone());
        Ok(Some(token))
    }

    async fn evict_session(
        &self,
        target: &McpTarget,
        svc: &Arc<RunningService<RoleClient, McpClientHandler>>,
    ) {
        let key = self.session_key(target);
        {
            let mut map = self.sessions.lock().await;
            if map
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(&cur.service, svc))
            {
                map.remove(&key);
            }
        }
        svc.cancellation_token().cancel();
    }

    /// Introspect tools, resources, resource templates, and prompts on a live MCP server.
    ///
    /// Cached per active session and automatically invalidated when the server sends a `list_changed` notification.
    pub async fn introspect(&self, target: &McpTarget) -> Result<Introspected, Error> {
        let (svc, handler) = self.connect_session(target).await?;
        if let Some(cached) = handler.cached_catalog().await {
            return Ok(cached);
        }
        let peer = svc.peer_info();
        let has_resources = peer
            .as_ref()
            .is_none_or(|p| p.capabilities.resources.is_some());
        let has_prompts = peer
            .as_ref()
            .is_none_or(|p| p.capabilities.prompts.is_some());
        let tools = svc
            .list_all_tools()
            .await
            .map_err(|e| map_mcp_service_error("tools/list", e))?;
        let resources = if has_resources {
            svc.list_all_resources().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let resource_templates = if has_resources {
            svc.list_all_resource_templates().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let prompts = if has_prompts {
            svc.list_all_prompts().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let catalog = Introspected {
            tools,
            resources,
            resource_templates,
            prompts,
        };
        handler.store_catalog(catalog.clone()).await;
        Ok(catalog)
    }

    /// Call an MCP tool on a warm pooled session and convert the result into structured JSON.
    ///
    /// Retries once **only** when the underlying session transport is dead/closed — or when an HTTP target receives an authorization challenge and OAuth2 refresh is configured — never on MCP protocol/application errors, tool errors, cancellations, or timeouts.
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
                self.evict_session(target, &svc).await;
                let fresh = self.connect(target).await?;
                fresh
                    .call_tool(params)
                    .await
                    .map_err(|e| map_mcp_service_error(&format!("tools/call `{tool_name}`"), e))?
            }
            Err(err)
                if (err.is_authorization_required()
                    || err.auth_challenge().is_some()
                    || is_unauthorized_init_error(&err.to_string()))
                    && self.oauth_refresh.is_some() =>
            {
                if let McpTarget::Http { url, .. } = target
                    && self.refresh_oauth_token(url).await?.is_some()
                {
                    self.evict_session(target, &svc).await;
                    let fresh = self.connect(target).await?;
                    fresh.call_tool(params).await.map_err(|e| {
                        map_mcp_service_error(&format!("tools/call `{tool_name}`"), e)
                    })?
                } else {
                    return Err(map_mcp_service_error(
                        &format!("tools/call `{tool_name}`"),
                        err,
                    ));
                }
            }
            Err(err) => {
                return Err(map_mcp_service_error(
                    &format!("tools/call `{tool_name}`"),
                    err,
                ));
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
            .map_err(|e| map_mcp_service_error("resources/list", e))?;
        Ok(serde_json::to_value(resources)?)
    }

    /// List resource templates from the pooled MCP server (`resources/templates/list`).
    pub async fn list_resource_templates(&self, target: &McpTarget) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let templates = svc
            .list_all_resource_templates()
            .await
            .map_err(|e| map_mcp_service_error("resources/templates/list", e))?;
        Ok(serde_json::to_value(templates)?)
    }

    /// Read a specific resource URI from the pooled MCP server.
    pub async fn read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let res = svc
            .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
            .await
            .map_err(|e| map_mcp_service_error(&format!("resources/read `{uri}`"), e))?;
        Ok(serde_json::to_value(res)?)
    }

    /// List prompts from the pooled MCP server.
    pub async fn list_prompts(&self, target: &McpTarget) -> Result<Value, Error> {
        let svc = self.connect(target).await?;
        let prompts = svc
            .list_all_prompts()
            .await
            .map_err(|e| map_mcp_service_error("prompts/list", e))?;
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
            .map_err(|e| map_mcp_service_error(&format!("prompts/get `{name}`"), e))?;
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
                .map_err(|e| map_mcp_service_error("completion/complete", e))?,
            _ => svc
                .complete_prompt_simple(ref_name, arg_name, prefix)
                .await
                .map_err(|e| map_mcp_service_error("completion/complete", e))?,
        };
        Ok(values)
    }

    /// Return buffered notifications (`progress`, `log`, `list_changed`, `resource_updated`) observed on the pooled session for `target`.
    pub async fn events(&self, target: &McpTarget) -> Vec<McpEvent> {
        let key = self.session_key(target);
        let handler = {
            let map = self.sessions.lock().await;
            map.get(&key).map(|s| s.handler.clone())
        };
        match handler {
            Some(h) => h.events().await,
            None => Vec::new(),
        }
    }

    /// Subscribe to live MCP notifications on the active session for `target`.
    pub async fn subscribe(&self, target: &McpTarget) -> Option<broadcast::Receiver<McpEvent>> {
        let key = self.session_key(target);
        let map = self.sessions.lock().await;
        map.get(&key).map(|s| s.handler.subscribe())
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
        let removed: Vec<Arc<RunningService<RoleClient, McpClientHandler>>> = {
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
                if let Some(session) = map.remove(&k) {
                    removed.push(session.service);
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

fn map_mcp_service_error(op: &str, err: rmcp::ServiceError) -> Error {
    match err {
        rmcp::ServiceError::McpError(data) => Error::Rpc {
            code: i64::from(data.code.0),
            message: data.message.into_owned(),
            data: data.data,
        },
        other => Error::Mcp(format!("{op} failed: {other}")),
    }
}

fn is_dead_transport_error(
    svc: &RunningService<RoleClient, McpClientHandler>,
    err: &rmcp::ServiceError,
) -> bool {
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
/// 1. If `is_error == Some(true)`, return an [`Error::McpTool`] carrying the message, content, and optional `structured_content`.
/// 2. Prefer `structured_content` when the server provides it.
/// 3. If the tool returned a single text block that is valid JSON, return that parsed JSON.
/// 4. Otherwise return the full serialized result object.
fn tool_result_to_json(result: CallToolResult) -> Result<Value, Error> {
    let raw = serde_json::to_value(&result)?;
    if result.is_error == Some(true) {
        let message = raw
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
        let content = raw.get("content").cloned().unwrap_or(Value::Array(vec![]));
        return Err(Error::McpTool {
            message,
            content: Box::new(content),
            structured_content: result.structured_content.map(Box::new),
        });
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

fn build_http_transport_config(
    url: &str,
    headers: &BTreeMap<String, String>,
    override_token: Option<&str>,
) -> Result<StreamableHttpClientTransportConfig, Error> {
    let mut cfg = StreamableHttpClientTransportConfig::with_uri(url);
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
    if let Some(fresh) = override_token {
        cfg.auth_header = Some(fresh.to_string());
    }
    cfg.custom_headers = custom;
    Ok(cfg)
}

fn is_unauthorized_init_error(msg: &str) -> bool {
    msg.contains("401")
        || msg.contains("Unauthorized")
        || msg.contains("AuthRequired")
        || msg.contains("authorization required")
}

fn encode_form_urlencoded(pairs: &[(&str, String)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        percent_encode_form(k, &mut out);
        out.push('=');
        percent_encode_form(v, &mut out);
    }
    out
}

fn percent_encode_form(input: &str, out: &mut String) {
    use std::fmt::Write as _;
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
}
