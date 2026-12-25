//! Persistent `rmcp` MCP client pool supporting stateful stdio child processes and Streamable HTTP servers, full server introspection (`tools`, `resources`, `resource_templates`, `prompts`), `completion/complete`, server notifications (`progress`, `logging`, `list_changed`, `resource_updated`), elicitation handling, and OAuth2 bearer refresh.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use rmcp::handler::client::ClientHandler;
#[allow(deprecated)]
use rmcp::model::LoggingMessageNotificationParam;
pub use rmcp::model::Tool;
use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig,
    CompleteRequestParams, ElicitRequestParams, ElicitResult, ElicitationAction,
    ElicitationCapability, ErrorData as McpErrorData, FormElicitationCapability,
    GetPromptRequestParams, Implementation, JsonObject, ProgressNotificationParam, Prompt,
    ReadResourceRequestParams, ReadResourceResult, Reference, Resource, ResourceTemplate,
    ResourceUpdatedNotificationParam, UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{DynamicTransportError, StreamableHttpClientTransport, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, RwLock, broadcast};
use tokio_util::sync::CancellationToken;

use crate::Error;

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
    pub(crate) async fn discovery<T>(
        &self,
        operation: &str,
        request: impl Future<Output = T>,
    ) -> Result<T, Error> {
        let Some(limit) = crate::default_request_timeout() else {
            return Ok(request.await);
        };
        tokio::time::timeout(limit, request).await.map_err(|_| {
            let server = match self {
                Self::Stdio { command, .. } => command.clone(),
                Self::Http { url, .. } => crate::shown_url(url),
                Self::WebMcp { cdp_url, .. } => crate::shown_url(cdp_url),
            };
            Error::Mcp(format!(
                "{operation} on `{server}` timed out after {limit:?} (NUSAGE_REQUEST_TIMEOUT)"
            ))
        })
    }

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
    pub tools: Vec<Tool>,
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub resource_templates: Vec<ResourceTemplate>,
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
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    events: AsyncMutex<VecDeque<McpEvent>>,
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

#[derive(Clone)]
struct PooledMcpSession {
    service: Arc<RunningService<RoleClient, McpClientHandler>>,
    handler: McpClientHandler,
    closed_by_pool: Arc<AtomicBool>,
}

impl PooledMcpSession {
    fn new(
        service: RunningService<RoleClient, McpClientHandler>,
        handler: McpClientHandler,
    ) -> Self {
        Self {
            service: Arc::new(service),
            handler,
            closed_by_pool: Arc::new(AtomicBool::new(false)),
        }
    }

    fn is_dead(&self) -> bool {
        self.service.is_closed() || self.service.is_transport_closed()
    }

    fn was_closed_by_pool(&self) -> bool {
        self.closed_by_pool.load(Ordering::SeqCst)
    }
}

type McpSessionKey = (McpTarget, Option<PathBuf>, Option<OAuth2RefreshConfig>);

struct ActiveOp {
    key: McpSessionKey,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct McpPoolState {
    sessions: HashMap<McpSessionKey, PooledMcpSession>,
    key_locks: HashMap<McpSessionKey, Weak<AsyncMutex<()>>>,
    bearer_overrides: HashMap<McpSessionKey, String>,
    next_op_id: u64,
    active_ops: HashMap<u64, ActiveOp>,
}

struct OpGuard {
    state: Arc<StdMutex<McpPoolState>>,
    id: u64,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
}

enum IntrospectAttemptError {
    DeadTransport {
        op_name: &'static str,
        err: rmcp::ServiceError,
    },
    Fatal(Error),
}

impl OpGuard {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active_ops.remove(&self.id);
    }
}

fn key_matches_filter(key: &McpSessionKey, filter: Option<&str>) -> bool {
    let (target, cwd, _) = key;
    filter.is_none_or(|f| {
        target.describe().contains(f)
            || cwd
                .as_ref()
                .is_some_and(|p| p.to_string_lossy().contains(f))
    })
}

/// The HTTP client for the MCP server at `url`, shared by every session with that kind of server.
///
/// Connections to a server on this machine stay open between requests.
/// One to a server elsewhere is not kept, since something on the way may drop it without saying so, and a tool call lost that way must not be sent again.
/// A local server that closes an idle connection just as a tool call goes out fails that call too, but there the close is noticed at once, so only a call already on its way is lost.
fn mcp_http_client(url: &str) -> &'static reqwest::Client {
    static REMOTE: OnceLock<reqwest::Client> = OnceLock::new();
    if reqwest::Url::parse(url).is_ok_and(|url| crate::bridge::is_loopback(&url)) {
        crate::http_client()
    } else {
        REMOTE.get_or_init(|| {
            crate::http_client_builder()
                .pool_max_idle_per_host(0)
                .build()
                .expect("the MCP HTTP client is valid")
        })
    }
}

/// Build a Streamable HTTP MCP transport with redirects disabled so bearer tokens and custom headers are never forwarded outside the configured endpoint path.
pub(crate) fn build_streamable_http_transport(
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, Error> {
    build_streamable_http_transport_with_override(url, headers, None)
}

fn build_streamable_http_transport_with_override(
    url: &str,
    headers: &BTreeMap<String, String>,
    override_token: Option<&str>,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, Error> {
    let mut cfg =
        StreamableHttpClientTransportConfig::with_uri(url).reinit_on_expired_session(false);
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
    Ok(StreamableHttpClientTransport::with_client(
        mcp_http_client(url).clone(),
        cfg,
    ))
}

async fn serve_transport(
    target: &McpTarget,
    cwd: Option<&Path>,
    handler: McpClientHandler,
    override_token: Option<&str>,
) -> Result<RunningService<RoleClient, McpClientHandler>, Error> {
    match target {
        McpTarget::Stdio { command, args } => {
            let mut cmd = Command::new(command);
            cmd.args(args);
            cmd.kill_on_drop(true);
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            let transport = TokioChildProcess::new(cmd)
                .map_err(|e| Error::Mcp(format!("spawn `{command}`: {e}")))?;
            handler
                .serve(transport)
                .await
                .map_err(|e| Error::Mcp(format!("MCP stdio initialize failed: {e}")))
        }
        McpTarget::Http { url, headers } => {
            let transport =
                build_streamable_http_transport_with_override(url, headers, override_token)?;
            handler
                .serve(transport)
                .await
                .map_err(http_init_error)
        }
        McpTarget::WebMcp { .. } => Err(Error::Mcp(
            "WebMCP targets require a WebMCP bridge (start Pitchfork or `nus bridge --kind webmcp`)"
                .into(),
        )),
    }
}

/// Persistent pool of active `rmcp` client sessions.
#[derive(Clone, Default)]
pub struct McpPool {
    state: Arc<StdMutex<McpPoolState>>,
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
            state: self.state.clone(),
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
        let oauth_id = match target {
            McpTarget::Http { .. } => self.oauth_refresh.clone(),
            McpTarget::Stdio { .. } | McpTarget::WebMcp { .. } => None,
        };
        (target.clone(), cwd, oauth_id)
    }

    fn begin_op(&self, key: &McpSessionKey) -> OpGuard {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = state.next_op_id;
        state.next_op_id = state.next_op_id.wrapping_add(1);
        let closed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        state.active_ops.insert(
            id,
            ActiveOp {
                key: key.clone(),
                closed: closed.clone(),
                cancel: cancel.clone(),
            },
        );
        OpGuard {
            state: self.state.clone(),
            id,
            closed,
            cancel,
        }
    }

    fn key_lock(&self, key: &McpSessionKey) -> Arc<AsyncMutex<()>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lock) = state.key_locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        state.key_locks.insert(key.clone(), Arc::downgrade(&lock));
        lock
    }

    async fn refresh_oauth_token(&self, key: &McpSessionKey) -> Result<Option<String>, Error> {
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
        let resp = crate::http_client()
            .post(&cfg.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encode_form_urlencoded(&form))
            .send()
            .await
            .map_err(|e| {
                Error::Http(format!(
                    "OAuth2 refresh `{}`: {}",
                    crate::shown_url(&cfg.token_url),
                    e.without_url()
                ))
            })?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| Error::Http(format!("OAuth2 refresh body: {}", e.without_url())))?;
        if !status.is_success() {
            return Err(Error::Http(format!(
                "OAuth2 refresh `{}` answered {status}: {body}",
                crate::shown_url(&cfg.token_url)
            )));
        }
        let json: Value = serde_json::from_str(&body)?;
        let token = json
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Mcp("OAuth2 refresh response missing `access_token`".into()))?
            .to_string();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bearer_overrides.insert(key.clone(), token.clone());
        }
        Ok(Some(token))
    }

    async fn serve_with_oauth_retry(
        &self,
        key: &McpSessionKey,
        target: &McpTarget,
        handler: McpClientHandler,
    ) -> Result<RunningService<RoleClient, McpClientHandler>, Error> {
        match target {
            McpTarget::Http { url, headers } => {
                let override_token = {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.bearer_overrides.get(key).cloned()
                };
                let transport = build_streamable_http_transport_with_override(
                    url,
                    headers,
                    override_token.as_deref(),
                )?;
                match handler.clone().serve(transport).await {
                    Ok(svc) => Ok(svc),
                    Err(err)
                        if self.oauth_refresh.is_some()
                            && is_structured_init_auth_challenge(&err) =>
                    {
                        if let Some(fresh_token) = self.refresh_oauth_token(key).await? {
                            let fresh_transport = build_streamable_http_transport_with_override(
                                url,
                                headers,
                                Some(&fresh_token),
                            )?;
                            handler
                                .serve(fresh_transport)
                                .await
                                .map_err(http_init_error)
                        } else {
                            Err(http_init_error(err))
                        }
                    }
                    Err(err) => Err(http_init_error(err)),
                }
            }
            _ => serve_transport(target, self.cwd.as_deref(), handler, None).await,
        }
    }

    async fn connect_with_op(
        &self,
        target: &McpTarget,
        op: &OpGuard,
    ) -> Result<PooledMcpSession, Error> {
        if op.is_closed() {
            return Err(Error::Mcp("MCP session was closed".into()));
        }
        let key = self.session_key(target);
        let lock = self.key_lock(&key);
        let _connect_guard = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => {
                return Err(Error::Mcp("MCP session was closed".into()));
            }
            guard = lock.lock() => guard,
        };

        let stale = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if op.is_closed() {
                return Err(Error::Mcp("MCP session was closed".into()));
            }
            if let Some(existing) = state.sessions.get(&key)
                && !existing.is_dead()
                && !existing.was_closed_by_pool()
            {
                return Ok(existing.clone());
            }
            state.sessions.remove(&key)
        };
        if let Some(stale) = stale {
            stale.service.cancellation_token().cancel();
        }

        let handler = McpClientHandler::new(self.elicitation.clone());
        let service = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => {
                return Err(Error::Mcp("MCP session was closed".into()));
            }
            res = target.discovery("initialize", self.serve_with_oauth_retry(&key, target, handler.clone())) => res??,
        };

        let entry = PooledMcpSession::new(service, handler);
        let closed_while_connecting = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if op.is_closed() {
                true
            } else {
                state.sessions.insert(key, entry.clone());
                false
            }
        };
        if closed_while_connecting {
            entry.closed_by_pool.store(true, Ordering::SeqCst);
            entry.service.cancellation_token().cancel();
            if let Ok(owned) = Arc::try_unwrap(entry.service) {
                let _ = tokio::time::timeout(Duration::from_secs(1), owned.cancel()).await;
            }
            return Err(Error::Mcp("MCP session was closed".into()));
        }
        Ok(entry)
    }

    fn evict_if_same(&self, key: &McpSessionKey, entry: &PooledMcpSession) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .sessions
                .get(key)
                .is_some_and(|cur| Arc::ptr_eq(&cur.service, &entry.service))
            {
                state.sessions.remove(key);
            }
        }
        entry.service.cancellation_token().cancel();
    }

    /// Ensure a pooled session is still alive before dispatching a request.
    ///
    /// Replaces a cached session that died externally before any request bytes are sent, without reconnecting when a concurrent [`Self::close`] explicitly closed it.
    async fn connect_live_before_dispatch(
        &self,
        target: &McpTarget,
        op: &OpGuard,
    ) -> Result<PooledMcpSession, Error> {
        let key = self.session_key(target);
        let entry = self.connect_with_op(target, op).await?;
        if entry.is_dead() {
            self.evict_if_same(&key, &entry);
            if op.is_closed() || entry.was_closed_by_pool() {
                return Err(Error::Mcp("MCP session was closed".into()));
            }
            return self.connect_with_op(target, op).await;
        }
        Ok(entry)
    }

    /// Run an explicitly idempotent read-only MCP operation under an active operation guard, retrying once on a dead transport unless closed via [`Self::close`].
    async fn run_idempotent_with_op<T, F, Fut>(
        &self,
        target: &McpTarget,
        op: &OpGuard,
        op_name: &str,
        mut f: F,
    ) -> Result<(T, PooledMcpSession), Error>
    where
        F: FnMut(Arc<RunningService<RoleClient, McpClientHandler>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, rmcp::ServiceError>>,
    {
        let key = self.session_key(target);
        let entry = self.connect_live_before_dispatch(target, op).await?;
        let run = |request: Fut| async move {
            if op_name.ends_with("/list") {
                target.discovery(op_name, request).await
            } else {
                Ok(request.await)
            }
        };
        match run(f(entry.service.clone())).await? {
            Ok(val) => Ok((val, entry)),
            Err(err) if is_dead_transport_error(&entry.service, &err) => {
                self.evict_if_same(&key, &entry);
                if op.is_closed() || entry.was_closed_by_pool() {
                    return Err(map_mcp_service_error(op_name, err));
                }
                let fresh = self.connect_with_op(target, op).await?;
                match run(f(fresh.service.clone())).await? {
                    Ok(val) => Ok((val, fresh)),
                    Err(retry_err) => {
                        if is_dead_transport_error(&fresh.service, &retry_err) {
                            self.evict_if_same(&key, &fresh);
                        }
                        Err(map_mcp_service_error(op_name, retry_err))
                    }
                }
            }
            Err(err) => Err(map_mcp_service_error(op_name, err)),
        }
    }

    /// Run an explicitly idempotent read-only MCP operation, retrying once on a dead transport unless the session was explicitly closed via [`Self::close`].
    async fn run_idempotent<T, F, Fut>(
        &self,
        target: &McpTarget,
        op_name: &str,
        f: F,
    ) -> Result<T, Error>
    where
        F: FnMut(Arc<RunningService<RoleClient, McpClientHandler>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, rmcp::ServiceError>>,
    {
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let (val, _) = self.run_idempotent_with_op(target, &op, op_name, f).await?;
        Ok(val)
    }

    /// Run one complete capability-aware introspection pass on `entry`, reporting dead-transport disconnects separately so [`Self::introspect`] can reconnect and restart capability discovery from scratch.
    async fn introspect_on_session(
        entry: &PooledMcpSession,
        op: &OpGuard,
    ) -> Result<Introspected, IntrospectAttemptError> {
        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(IntrospectAttemptError::Fatal(Error::Mcp(
                "MCP session was closed".into(),
            )));
        }

        let caps = entry.service.peer_info().map(|p| p.capabilities.clone());
        let has_tools = caps.as_ref().is_none_or(|c| c.tools.is_some());
        let has_resources = caps.as_ref().is_none_or(|c| c.resources.is_some());
        let has_prompts = caps.as_ref().is_none_or(|c| c.prompts.is_some());

        let tools = if has_tools {
            match entry.service.list_all_tools().await {
                Ok(items) => items,
                Err(err) if is_dead_transport_error(&entry.service, &err) => {
                    return Err(IntrospectAttemptError::DeadTransport {
                        op_name: "tools/list",
                        err,
                    });
                }
                Err(err) => {
                    return Err(IntrospectAttemptError::Fatal(map_mcp_service_error(
                        "tools/list",
                        err,
                    )));
                }
            }
        } else {
            Vec::new()
        };

        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(IntrospectAttemptError::Fatal(Error::Mcp(
                "MCP session was closed".into(),
            )));
        }

        let resources = if has_resources {
            match entry.service.list_all_resources().await {
                Ok(items) => items,
                Err(err) if is_dead_transport_error(&entry.service, &err) => {
                    return Err(IntrospectAttemptError::DeadTransport {
                        op_name: "resources/list",
                        err,
                    });
                }
                Err(err) => {
                    if op.is_closed() || entry.was_closed_by_pool() || caps.is_some() {
                        return Err(IntrospectAttemptError::Fatal(map_mcp_service_error(
                            "resources/list",
                            err,
                        )));
                    }
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(IntrospectAttemptError::Fatal(Error::Mcp(
                "MCP session was closed".into(),
            )));
        }

        let resource_templates = if has_resources {
            match entry.service.list_all_resource_templates().await {
                Ok(items) => items,
                Err(err) if is_dead_transport_error(&entry.service, &err) => {
                    return Err(IntrospectAttemptError::DeadTransport {
                        op_name: "resources/templates/list",
                        err,
                    });
                }
                Err(err) => {
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(IntrospectAttemptError::Fatal(map_mcp_service_error(
                            "resources/templates/list",
                            err,
                        )));
                    }
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(IntrospectAttemptError::Fatal(Error::Mcp(
                "MCP session was closed".into(),
            )));
        }

        let prompts = if has_prompts {
            match entry.service.list_all_prompts().await {
                Ok(items) => items,
                Err(err) if is_dead_transport_error(&entry.service, &err) => {
                    return Err(IntrospectAttemptError::DeadTransport {
                        op_name: "prompts/list",
                        err,
                    });
                }
                Err(err) => {
                    if op.is_closed() || entry.was_closed_by_pool() || caps.is_some() {
                        return Err(IntrospectAttemptError::Fatal(map_mcp_service_error(
                            "prompts/list",
                            err,
                        )));
                    }
                    Vec::new()
                }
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

    /// Introspect tools, resources, resource templates, and prompts on a live MCP server using a single acquired session, respecting advertised server capabilities.
    ///
    /// Cached per active session and automatically invalidated when the server sends a `list_changed` notification.
    /// On a mid-introspection transport disconnect, reconnects at most once (unless closed via [`Self::close`]) and restarts capability discovery and the full introspection sequence on the replacement session from scratch.
    pub async fn introspect(&self, target: &McpTarget) -> Result<Introspected, Error> {
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let mut entry = self.connect_live_before_dispatch(target, &op).await?;
        if let Some(cached) = entry.handler.cached_catalog().await {
            return Ok(cached);
        }
        let mut retried = false;

        loop {
            match target
                .discovery("catalog", Self::introspect_on_session(&entry, &op))
                .await?
            {
                Ok(catalog) => {
                    entry.handler.store_catalog(catalog.clone()).await;
                    return Ok(catalog);
                }
                Err(IntrospectAttemptError::DeadTransport { op_name, err }) => {
                    self.evict_if_same(&key, &entry);
                    if retried || op.is_closed() || entry.was_closed_by_pool() {
                        return Err(map_mcp_service_error(op_name, err));
                    }
                    retried = true;
                    entry = self.connect_with_op(target, &op).await?;
                }
                Err(IntrospectAttemptError::Fatal(err)) => return Err(err),
            }
        }
    }

    /// Call an MCP tool on a warm pooled session and convert the result into structured JSON.
    ///
    /// Replaces a dead cached session before dispatch, but never retries `tools/call` on a dead transport once dispatched because the server may have already committed a non-idempotent mutation before disconnecting.
    /// When an HTTP target receives an authorization challenge and OAuth2 refresh is configured, refreshes the bearer token and retries once.
    pub async fn call_tool(
        &self,
        target: &McpTarget,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        tool_result_to_json(
            self.call_tool_with(target, call_tool_params(tool_name, arguments))
                .await?,
        )
    }

    pub(crate) async fn call_tool_with(
        &self,
        target: &McpTarget,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, Error> {
        let op_name = format!("tools/call `{}`", params.name);
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let entry = self.connect_live_before_dispatch(target, &op).await?;
        match entry.service.call_tool(params.clone()).await {
            Ok(result) => Ok(result),
            Err(err)
                if is_structured_service_auth_challenge(&err) && self.oauth_refresh.is_some() =>
            {
                if matches!(target, McpTarget::Http { .. })
                    && self.refresh_oauth_token(&key).await?.is_some()
                {
                    self.evict_if_same(&key, &entry);
                    let fresh = self.connect_with_op(target, &op).await?;
                    fresh
                        .service
                        .call_tool(params)
                        .await
                        .map_err(|e| map_mcp_service_error(&op_name, e))
                } else {
                    Err(map_mcp_service_error(&op_name, err))
                }
            }
            Err(err) => {
                if is_dead_transport_error(&entry.service, &err) {
                    self.evict_if_same(&key, &entry);
                }
                Err(map_mcp_service_error(&op_name, err))
            }
        }
    }

    /// List resources from the pooled MCP server.
    pub async fn list_resources(&self, target: &McpTarget) -> Result<Value, Error> {
        let resources = self
            .run_idempotent(target, "resources/list", |svc| async move {
                svc.list_all_resources().await
            })
            .await?;
        Ok(serde_json::to_value(resources)?)
    }

    /// List resource templates from the pooled MCP server (`resources/templates/list`).
    pub async fn list_resource_templates(&self, target: &McpTarget) -> Result<Value, Error> {
        let templates = self
            .run_idempotent(target, "resources/templates/list", |svc| async move {
                svc.list_all_resource_templates().await
            })
            .await?;
        Ok(serde_json::to_value(templates)?)
    }

    /// Read a specific resource URI from the pooled MCP server.
    pub async fn read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        Ok(serde_json::to_value(
            self.read_resource_result(target, uri).await?,
        )?)
    }

    /// Read a specific resource URI and return the result as compact JSON text.
    pub async fn read_resource_raw(&self, target: &McpTarget, uri: &str) -> Result<String, Error> {
        Ok(serde_json::to_string(
            &self.read_resource_result(target, uri).await?,
        )?)
    }

    async fn read_resource_result(
        &self,
        target: &McpTarget,
        uri: &str,
    ) -> Result<ReadResourceResult, Error> {
        let uri_owned = uri.to_owned();
        let op_name = format!("resources/read `{uri}`");
        self.run_idempotent(target, &op_name, move |svc| {
            let u = uri_owned.clone();
            async move { svc.read_resource(ReadResourceRequestParams::new(u)).await }
        })
        .await
    }

    /// List prompts from the pooled MCP server.
    pub async fn list_prompts(&self, target: &McpTarget) -> Result<Value, Error> {
        let prompts = self
            .run_idempotent(target, "prompts/list", |svc| async move {
                svc.list_all_prompts().await
            })
            .await?;
        Ok(serde_json::to_value(prompts)?)
    }

    /// Render/get a named prompt with arguments from the pooled MCP server.
    pub async fn get_prompt(
        &self,
        target: &McpTarget,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        self.get_prompt_with(target, get_prompt_params(name, arguments))
            .await
    }

    pub(crate) async fn get_prompt_with(
        &self,
        target: &McpTarget,
        params: GetPromptRequestParams,
    ) -> Result<Value, Error> {
        let op_name = format!("prompts/get `{}`", params.name);
        let res = self
            .run_idempotent(target, &op_name, move |svc| {
                let p = params.clone();
                async move { svc.get_prompt(p).await }
            })
            .await?;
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
        self.complete_with(
            target,
            complete_params(ref_kind, ref_name, arg_name, prefix),
        )
        .await
    }

    pub(crate) async fn complete_with(
        &self,
        target: &McpTarget,
        params: CompleteRequestParams,
    ) -> Result<Vec<String>, Error> {
        let result = self
            .run_idempotent(target, "completion/complete", move |svc| {
                let p = params.clone();
                async move { svc.complete(p).await }
            })
            .await?;
        Ok(result.completion.values)
    }

    /// Return buffered notifications (`progress`, `log`, `list_changed`, `resource_updated`) observed on the pooled session for `target`.
    pub async fn events(&self, target: &McpTarget) -> Vec<McpEvent> {
        let key = self.session_key(target);
        let handler = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.sessions.get(&key).map(|s| s.handler.clone())
        };
        match handler {
            Some(h) => h.events().await,
            None => Vec::new(),
        }
    }

    /// Subscribe to live MCP notifications on the active session for `target`.
    pub async fn subscribe(&self, target: &McpTarget) -> Option<broadcast::Receiver<McpEvent>> {
        let key = self.session_key(target);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sessions.get(&key).map(|s| s.handler.subscribe())
    }

    /// List currently pooled MCP sessions.
    pub async fn sessions(&self) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = state
            .sessions
            .keys()
            .map(|(target, _, _)| target.describe())
            .collect();
        out.sort();
        out
    }

    /// Close pooled MCP sessions matching an optional substring filter.
    pub async fn close(&self, filter: Option<&str>) -> usize {
        let (removed, ops_to_cancel): (Vec<PooledMcpSession>, Vec<CancellationToken>) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<McpSessionKey> = state
                .sessions
                .keys()
                .filter(|k| key_matches_filter(k, filter))
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(entry) = state.sessions.remove(&k) {
                    entry.closed_by_pool.store(true, Ordering::SeqCst);
                    removed.push(entry);
                }
            }
            state
                .bearer_overrides
                .retain(|k, _| !key_matches_filter(k, filter));
            let mut ops_to_cancel = Vec::new();
            for op in state.active_ops.values() {
                if key_matches_filter(&op.key, filter) {
                    op.closed.store(true, Ordering::SeqCst);
                    ops_to_cancel.push(op.cancel.clone());
                }
            }
            state.key_locks.retain(|_, lock| lock.strong_count() > 0);
            (removed, ops_to_cancel)
        };
        for cancel in ops_to_cancel {
            cancel.cancel();
        }
        let count = removed.len();
        for entry in removed {
            // Always trigger cancellation even when another Arc clone is still alive; then
            // await graceful cleanup when we hold the last reference.
            entry.service.cancellation_token().cancel();
            if let Ok(owned) = Arc::try_unwrap(entry.service) {
                let _ = tokio::time::timeout(Duration::from_secs(2), owned.cancel()).await;
            }
        }
        count
    }
}

pub(crate) fn call_tool_params(tool_name: &str, arguments: Value) -> CallToolRequestParams {
    let mut params = CallToolRequestParams::new(tool_name.to_owned());
    if let Value::Object(map) = arguments
        && !map.is_empty()
    {
        params.arguments = Some(map);
    }
    params
}

/// Prompt arguments are strings in MCP, so other values are sent as their JSON text.
pub(crate) fn get_prompt_params(name: &str, arguments: Value) -> GetPromptRequestParams {
    let mut params = GetPromptRequestParams::new(name.to_owned());
    if let Value::Object(map) = arguments
        && !map.is_empty()
    {
        let arguments: JsonObject = map
            .into_iter()
            .map(|(key, value)| match value {
                Value::String(_) => (key, value),
                other => (key, Value::String(other.to_string())),
            })
            .collect();
        params.arguments = Some(arguments);
    }
    params
}

/// `ref_kind` is `resource` for a resource URI template; anything else names a prompt.
pub(crate) fn complete_params(
    ref_kind: &str,
    ref_name: &str,
    arg_name: &str,
    prefix: &str,
) -> CompleteRequestParams {
    let reference = if ref_kind == "resource" {
        Reference::for_resource(ref_name)
    } else {
        Reference::for_prompt(ref_name)
    };
    CompleteRequestParams::new(reference, ArgumentInfo::new(arg_name, prefix))
}

// rmcp wraps the reqwest error in both initialization and later calls.
// Wait until after the OAuth and retry decisions, which need the original error.
fn transport_message(error: DynamicTransportError) -> String {
    let http = match error
        .error
        .downcast::<StreamableHttpError<reqwest::Error>>()
    {
        Ok(http) => *http,
        Err(other) => return other.to_string(),
    };
    match http {
        StreamableHttpError::Client(request) => {
            let url = request.url().map(|url| crate::shown_url(url.as_str()));
            let reason = request.without_url();
            match url {
                Some(url) => format!("{url}: {reason}"),
                None => reason.to_string(),
            }
        }
        other => other.to_string(),
    }
}

pub(crate) fn http_init_error(err: rmcp::service::ClientInitializeError) -> Error {
    let reason = match err {
        rmcp::service::ClientInitializeError::TransportError { error, context } => {
            format!("{} when {context}", transport_message(error))
        }
        other => other.to_string(),
    };
    Error::Mcp(format!("MCP HTTP initialize failed: {reason}"))
}

pub(crate) fn service_message(err: rmcp::ServiceError) -> String {
    match err {
        rmcp::ServiceError::TransportSend(error)
            if error.error.is::<StreamableHttpError<reqwest::Error>>() =>
        {
            transport_message(error)
        }
        other => other.to_string(),
    }
}

pub(crate) fn map_mcp_service_error(op: &str, err: rmcp::ServiceError) -> Error {
    match err {
        rmcp::ServiceError::McpError(data) => Error::Rpc {
            code: i64::from(data.code.0),
            message: format!("{op}: {}", data.message),
            data: data.data,
        },
        other => Error::Mcp(format!("{op} failed: {}", service_message(other))),
    }
}

fn is_session_expired_error(err: &DynamicTransportError) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err.error.as_ref());
    while let Some(e) = cur {
        if matches!(
            e.downcast_ref::<StreamableHttpError<reqwest::Error>>(),
            Some(StreamableHttpError::SessionExpired)
        ) {
            return true;
        }
        cur = e.source();
    }
    false
}

fn is_dead_transport_error(
    svc: &RunningService<RoleClient, McpClientHandler>,
    err: &rmcp::ServiceError,
) -> bool {
    match err {
        rmcp::ServiceError::TransportClosed => true,
        rmcp::ServiceError::TransportSend(dyn_err) => {
            !err.is_authorization_required()
                && err.auth_challenge().is_none()
                && (svc.is_closed()
                    || svc.is_transport_closed()
                    || is_session_expired_error(dyn_err))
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
pub(crate) fn tool_result_to_json(result: CallToolResult) -> Result<Value, Error> {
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

fn is_structured_http_401(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(http_err) = e.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            match http_err {
                StreamableHttpError::AuthRequired(_) => return true,
                StreamableHttpError::HttpStatus(status_err) if status_err.status == 401 => {
                    return true;
                }
                StreamableHttpError::UnexpectedServerResponse(msg)
                    if msg.starts_with("HTTP 401") =>
                {
                    return true;
                }
                StreamableHttpError::Client(req_err)
                    if req_err.status() == Some(reqwest::StatusCode::UNAUTHORIZED) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        if let Some(req_err) = e.downcast_ref::<reqwest::Error>()
            && req_err.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
        {
            return true;
        }
        cur = e.source();
    }
    false
}

fn is_structured_service_auth_challenge(err: &rmcp::ServiceError) -> bool {
    if err.is_authorization_required() || err.auth_challenge().is_some() {
        return true;
    }
    match err {
        rmcp::ServiceError::TransportSend(dyn_err) => {
            is_structured_http_401(dyn_err.error.as_ref())
        }
        _ => false,
    }
}

fn is_structured_init_auth_challenge(err: &rmcp::service::ClientInitializeError) -> bool {
    if err.is_authorization_required() || err.auth_challenge().is_some() {
        return true;
    }
    match err {
        rmcp::service::ClientInitializeError::TransportError { error, .. } => {
            is_structured_http_401(error.error.as_ref())
        }
        rmcp::service::ClientInitializeError::LegacyFallbackFailed { discover, fallback } => {
            is_structured_init_auth_challenge(discover)
                || is_structured_init_auth_challenge(fallback)
        }
        _ => false,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::streamable_http_client::{AuthRequiredError, HttpStatusError};

    #[tokio::test]
    async fn mcp_transport_errors_hide_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target = McpTarget::Http {
            url: format!("http://{addr}/mcp?key=s3cret"),
            headers: BTreeMap::new(),
        };
        tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
        let error = McpPool::new().introspect(&target).await.err().unwrap();
        let message = error.to_string();
        assert!(
            message.contains(&format!("http://{addr}/mcp?key=***")),
            "{message}"
        );
        assert!(!message.contains("s3cret"), "{message}");
    }

    #[test]
    fn introspected_rejects_empty_json_object() {
        assert!(
            serde_json::from_str::<Introspected>("{}").is_err(),
            "empty JSON object must not deserialize as a valid Introspected catalog"
        );
    }

    #[test]
    fn bearer_overrides_are_scoped_per_identity_and_cleared_on_close() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let base_pool = McpPool::new();
        let oauth_a = OAuth2RefreshConfig {
            token_url: "https://auth.example.com/token".into(),
            refresh_token: "rt-account-a".into(),
            client_id: "client-a".into(),
            client_secret: None,
            scope: None,
        };
        let oauth_b = OAuth2RefreshConfig {
            token_url: "https://auth.example.com/token".into(),
            refresh_token: "rt-account-b".into(),
            client_id: "client-b".into(),
            client_secret: None,
            scope: None,
        };
        let pool_a = base_pool.with_oauth_refresh(oauth_a);
        let pool_b = base_pool.with_oauth_refresh(oauth_b);

        let url = "https://mcp.example.com/mcp".to_string();
        let target_same = McpTarget::Http {
            url: url.clone(),
            headers: BTreeMap::new(),
        };
        let mut headers_b = BTreeMap::new();
        headers_b.insert("Authorization".into(), "Bearer initial-b".into());
        let target_b_headers = McpTarget::Http {
            url,
            headers: headers_b,
        };

        let key_a = pool_a.session_key(&target_same);
        let key_b_same_target = pool_b.session_key(&target_same);
        let key_b_diff_headers = pool_a.session_key(&target_b_headers);
        let key_unauth = base_pool.session_key(&target_same);

        assert_ne!(key_a, key_b_same_target);
        assert_ne!(key_a, key_b_diff_headers);
        assert_ne!(key_a, key_unauth);

        {
            let mut state = base_pool.state.lock().unwrap();
            state
                .bearer_overrides
                .insert(key_a.clone(), "fresh-token-a".into());
        }
        {
            let state = base_pool.state.lock().unwrap();
            assert_eq!(
                state.bearer_overrides.get(&key_a).map(String::as_str),
                Some("fresh-token-a")
            );
            assert!(!state.bearer_overrides.contains_key(&key_b_same_target));
            assert!(!state.bearer_overrides.contains_key(&key_b_diff_headers));
            assert!(!state.bearer_overrides.contains_key(&key_unauth));
        }

        rt.block_on(base_pool.close(Some("mcp.example.com")));
        assert!(base_pool.state.lock().unwrap().bearer_overrides.is_empty());
    }

    #[test]
    fn oauth_retry_ignores_jsonrpc_text_and_requires_structured_auth_challenge() {
        // Application / JSON-RPC errors mentioning "401" or "Unauthorized" must NEVER trigger retry.
        let rpc_401 = rmcp::ServiceError::McpError(McpErrorData::internal_error("order 401", None));
        assert!(!is_structured_service_auth_challenge(&rpc_401));

        let rpc_unauth = rmcp::ServiceError::McpError(McpErrorData::invalid_params(
            "Unauthorized action on record",
            None,
        ));
        assert!(!is_structured_service_auth_challenge(&rpc_unauth));

        // Structured HTTP 401 / AuthRequired transport challenges MUST match.
        let auth_required = rmcp::ServiceError::TransportSend(DynamicTransportError::new::<
            StreamableHttpClientTransport<reqwest::Client>,
            _,
        >(StreamableHttpError::<
            reqwest::Error,
        >::AuthRequired(
            AuthRequiredError::new("Bearer realm=\"mcp\"".into()),
        )));
        assert!(is_structured_service_auth_challenge(&auth_required));

        let http_401 =
            rmcp::ServiceError::TransportSend(DynamicTransportError::new::<
                StreamableHttpClientTransport<reqwest::Client>,
                _,
            >(
                StreamableHttpError::<reqwest::Error>::HttpStatus(HttpStatusError::new(401, None)),
            ));
        assert!(is_structured_service_auth_challenge(&http_401));

        let unexpected_401 = rmcp::ServiceError::TransportSend(DynamicTransportError::new::<
            StreamableHttpClientTransport<reqwest::Client>,
            _,
        >(StreamableHttpError::<
            reqwest::Error,
        >::UnexpectedServerResponse(
            std::borrow::Cow::Borrowed("HTTP 401 Unauthorized: expired token"),
        )));
        assert!(is_structured_service_auth_challenge(&unexpected_401));

        let http_500 =
            rmcp::ServiceError::TransportSend(DynamicTransportError::new::<
                StreamableHttpClientTransport<reqwest::Client>,
                _,
            >(
                StreamableHttpError::<reqwest::Error>::HttpStatus(HttpStatusError::new(500, None)),
            ));
        assert!(!is_structured_service_auth_challenge(&http_500));
    }
}
