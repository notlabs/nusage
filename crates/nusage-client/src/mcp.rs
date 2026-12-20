//! Persistent `rmcp` MCP client pool supporting both stateful stdio child processes and Streamable HTTP servers, plus full server introspection (`tools`, `resources`, `prompts`) and `completion/complete`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, GetPromptRequestParams, JsonObject, Prompt,
    ReadResourceRequestParams, Resource, Tool,
};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{DynamicTransportError, StreamableHttpClientTransport, TokioChildProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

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
    pub tools: Vec<Tool>,
    pub resources: Vec<Resource>,
    pub prompts: Vec<Prompt>,
}

#[derive(Clone)]
struct PooledMcpSession {
    service: Arc<RunningService<RoleClient, ()>>,
    closed_by_pool: Arc<AtomicBool>,
}

impl PooledMcpSession {
    fn new(service: RunningService<RoleClient, ()>) -> Self {
        Self {
            service: Arc::new(service),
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

type McpSessionKey = (McpTarget, Option<PathBuf>);

struct ActiveOp {
    key: McpSessionKey,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct McpPoolState {
    sessions: HashMap<McpSessionKey, PooledMcpSession>,
    key_locks: HashMap<McpSessionKey, Weak<AsyncMutex<()>>>,
    next_op_id: u64,
    active_ops: HashMap<u64, ActiveOp>,
}

struct OpGuard {
    state: Arc<StdMutex<McpPoolState>>,
    id: u64,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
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
    let (target, cwd) = key;
    filter.is_none_or(|f| {
        target.describe().contains(f)
            || cwd
                .as_ref()
                .is_some_and(|p| p.to_string_lossy().contains(f))
    })
}

/// Build a Streamable HTTP MCP transport with redirects disabled so bearer tokens and custom headers are never forwarded outside the configured endpoint path.
pub(crate) fn build_streamable_http_transport(
    url: &str,
    headers: &BTreeMap<String, String>,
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
    cfg.custom_headers = custom;
    let client = reqwest::Client::builder()
        .connect_timeout(crate::default_connect_timeout())
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::Http(format!("build MCP HTTP client: {e}")))?;
    Ok(StreamableHttpClientTransport::with_client(client, cfg))
}

async fn serve_transport(
    target: &McpTarget,
    cwd: Option<&Path>,
) -> Result<RunningService<RoleClient, ()>, Error> {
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
            ().serve(transport)
                .await
                .map_err(|e| Error::Mcp(format!("MCP stdio initialize failed: {e}")))
        }
        McpTarget::Http { url, headers } => {
            let transport = build_streamable_http_transport(url, headers)?;
            ().serve(transport)
                .await
                .map_err(|e| Error::Mcp(format!("MCP HTTP initialize failed: {e}")))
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

        let service = tokio::select! {
            biased;
            _ = op.cancel.cancelled() => {
                return Err(Error::Mcp("MCP session was closed".into()));
            }
            res = serve_transport(target, self.cwd.as_deref()) => res?,
        };

        let entry = PooledMcpSession::new(service);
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
        F: FnMut(Arc<RunningService<RoleClient, ()>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, rmcp::ServiceError>>,
    {
        let key = self.session_key(target);
        let entry = self.connect_live_before_dispatch(target, op).await?;
        match f(entry.service.clone()).await {
            Ok(val) => Ok((val, entry)),
            Err(err) if is_dead_transport_error(&entry.service, &err) => {
                self.evict_if_same(&key, &entry);
                if op.is_closed() || entry.was_closed_by_pool() {
                    return Err(Error::Mcp(format!("{op_name} failed: {err}")));
                }
                let fresh = self.connect_with_op(target, op).await?;
                match f(fresh.service.clone()).await {
                    Ok(val) => Ok((val, fresh)),
                    Err(retry_err) => {
                        if is_dead_transport_error(&fresh.service, &retry_err) {
                            self.evict_if_same(&key, &fresh);
                        }
                        Err(Error::Mcp(format!("{op_name} failed: {retry_err}")))
                    }
                }
            }
            Err(err) => Err(Error::Mcp(format!("{op_name} failed: {err}"))),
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
        F: FnMut(Arc<RunningService<RoleClient, ()>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, rmcp::ServiceError>>,
    {
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let (val, _) = self.run_idempotent_with_op(target, &op, op_name, f).await?;
        Ok(val)
    }

    /// Introspect tools, resources, and prompts on a live MCP server using a single acquired session, respecting advertised server capabilities.
    pub async fn introspect(&self, target: &McpTarget) -> Result<Introspected, Error> {
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let mut entry = self.connect_live_before_dispatch(target, &op).await?;

        let caps = entry.service.peer_info().map(|p| p.capabilities.clone());
        let has_tools = caps.as_ref().is_none_or(|c| c.tools.is_some());
        let has_resources = caps.as_ref().is_none_or(|c| c.resources.is_some());
        let has_prompts = caps.as_ref().is_none_or(|c| c.prompts.is_some());

        let tools = if has_tools {
            match entry.service.list_all_tools().await {
                Ok(items) => items,
                Err(err) if is_dead_transport_error(&entry.service, &err) => {
                    self.evict_if_same(&key, &entry);
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(Error::Mcp(format!("tools/list failed: {err}")));
                    }
                    entry = self.connect_with_op(target, &op).await?;
                    match entry.service.list_all_tools().await {
                        Ok(items) => items,
                        Err(retry_err) => {
                            if is_dead_transport_error(&entry.service, &retry_err) {
                                self.evict_if_same(&key, &entry);
                            }
                            return Err(Error::Mcp(format!("tools/list failed: {retry_err}")));
                        }
                    }
                }
                Err(err) => return Err(Error::Mcp(format!("tools/list failed: {err}"))),
            }
        } else {
            Vec::new()
        };

        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(Error::Mcp("MCP session was closed".into()));
        }

        let resources = if has_resources {
            match entry.service.list_all_resources().await {
                Ok(items) => items,
                Err(err) if !has_tools && is_dead_transport_error(&entry.service, &err) => {
                    self.evict_if_same(&key, &entry);
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(Error::Mcp(format!("resources/list failed: {err}")));
                    }
                    entry = self.connect_with_op(target, &op).await?;
                    match entry.service.list_all_resources().await {
                        Ok(items) => items,
                        Err(retry_err) => {
                            if is_dead_transport_error(&entry.service, &retry_err) {
                                self.evict_if_same(&key, &entry);
                            }
                            return Err(Error::Mcp(format!("resources/list failed: {retry_err}")));
                        }
                    }
                }
                Err(err) => {
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(Error::Mcp(format!("resources/list failed: {err}")));
                    }
                    if is_dead_transport_error(&entry.service, &err) {
                        self.evict_if_same(&key, &entry);
                        return Err(Error::Mcp(format!("resources/list failed: {err}")));
                    }
                    if caps.is_some() {
                        return Err(Error::Mcp(format!("resources/list failed: {err}")));
                    }
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if op.is_closed() || entry.was_closed_by_pool() {
            return Err(Error::Mcp("MCP session was closed".into()));
        }

        let prompts = if has_prompts {
            match entry.service.list_all_prompts().await {
                Ok(items) => items,
                Err(err)
                    if !has_tools
                        && !has_resources
                        && is_dead_transport_error(&entry.service, &err) =>
                {
                    self.evict_if_same(&key, &entry);
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(Error::Mcp(format!("prompts/list failed: {err}")));
                    }
                    entry = self.connect_with_op(target, &op).await?;
                    match entry.service.list_all_prompts().await {
                        Ok(items) => items,
                        Err(retry_err) => {
                            if is_dead_transport_error(&entry.service, &retry_err) {
                                self.evict_if_same(&key, &entry);
                            }
                            return Err(Error::Mcp(format!("prompts/list failed: {retry_err}")));
                        }
                    }
                }
                Err(err) => {
                    if op.is_closed() || entry.was_closed_by_pool() {
                        return Err(Error::Mcp(format!("prompts/list failed: {err}")));
                    }
                    if is_dead_transport_error(&entry.service, &err) {
                        self.evict_if_same(&key, &entry);
                        return Err(Error::Mcp(format!("prompts/list failed: {err}")));
                    }
                    if caps.is_some() {
                        return Err(Error::Mcp(format!("prompts/list failed: {err}")));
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
            prompts,
        })
    }

    /// Call an MCP tool on a warm pooled session and convert the result into structured JSON.
    ///
    /// Replaces a dead cached session before dispatch, but never retries `tools/call` once dispatched because the server may have already committed a non-idempotent mutation before disconnecting.
    /// Dead sessions are evicted cleanly, and a concurrent [`Self::close`] never triggers reconnection.
    pub async fn call_tool(
        &self,
        target: &McpTarget,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, Error> {
        let key = self.session_key(target);
        let op = self.begin_op(&key);
        let entry = self.connect_live_before_dispatch(target, &op).await?;
        let mut params = CallToolRequestParams::new(tool_name.to_owned());
        if let Value::Object(map) = arguments
            && !map.is_empty()
        {
            params.arguments = Some(map);
        }
        let result = match entry.service.call_tool(params).await {
            Ok(res) => res,
            Err(err) => {
                if is_dead_transport_error(&entry.service, &err) {
                    self.evict_if_same(&key, &entry);
                }
                return Err(Error::Mcp(format!(
                    "tools/call `{tool_name}` failed: {err}"
                )));
            }
        };
        tool_result_to_json(result)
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

    /// Read a specific resource URI from the pooled MCP server.
    pub async fn read_resource(&self, target: &McpTarget, uri: &str) -> Result<Value, Error> {
        let uri_owned = uri.to_owned();
        let op_name = format!("resources/read `{uri}`");
        let res = self
            .run_idempotent(target, &op_name, move |svc| {
                let u = uri_owned.clone();
                async move { svc.read_resource(ReadResourceRequestParams::new(u)).await }
            })
            .await?;
        Ok(serde_json::to_value(res)?)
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
        let op_name = format!("prompts/get `{name}`");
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
        let is_resource = ref_kind == "resource";
        let ref_name = ref_name.to_owned();
        let arg_name = arg_name.to_owned();
        let prefix = prefix.to_owned();
        self.run_idempotent(target, "completion/complete", move |svc| {
            let rn = ref_name.clone();
            let an = arg_name.clone();
            let px = prefix.clone();
            async move {
                if is_resource {
                    svc.complete_resource_simple(&rn, &an, &px).await
                } else {
                    svc.complete_prompt_simple(&rn, &an, &px).await
                }
            }
        })
        .await
    }

    /// List currently pooled MCP sessions.
    pub async fn sessions(&self) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = state
            .sessions
            .keys()
            .map(|(target, _)| target.describe())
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

fn is_dead_transport_error(svc: &RunningService<RoleClient, ()>, err: &rmcp::ServiceError) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn introspected_rejects_empty_json_object() {
        assert!(
            serde_json::from_str::<Introspected>("{}").is_err(),
            "empty JSON object must not deserialize as a valid Introspected catalog"
        );
    }
}
