//! Pitchfork-supervised lifecycle for dynamic, self-expiring [`crate::bridge`] daemons.
//!
//! Uses `pitchfork run <namespace>/<id>` directly via CLI — **no generated `pitchfork.toml` files and no `pitchfork config add` registrations**.
//!
//! Hardening:
//!
//! - **CWD-scoped stdio keys**: `Stdio` targets hash their canonical working directory alongside command/args so cwd-sensitive servers (`fnox mcp`, `likec4 mcp`, `agy acp`) never collide across different projects.
//! - **Concurrent cold-start lock**: acquires a per-daemon advisory file lock (`File::lock()`) before double-checking `/health` and invoking `pitchfork run`, preventing parallel callers from killing each other's startup.
//! - **Cross-platform readiness**: starts with `--delay 0` and polls the `0600` endpoint file + authenticated `GET /health` directly from Rust (no POSIX-only `test -s` shell command).
//! - **Ghost cleanup**: sweeps exited non-running entries in `<namespace>/*` via `pitchfork clean --daemon`.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command as AsyncCommand;
use tokio::time::Instant as TokioInstant;
use uuid::Uuid;

use crate::Error;
use crate::bridge::{
    BRIDGE_MARKER_HEADER, BRIDGE_PROTOCOL, BridgeEndpoint, is_loopback_http_origin,
};
use crate::exchange::BridgePeer;
use crate::jsonrpc::{Framing, Target as RpcTarget};
use crate::mcp::McpTarget;
use crate::private_fs::{
    self, TempFileGuard, create_private_file_in_subdir, ensure_private_dir,
    is_verified_non_symlink_dir, read_verified_private_file_in_subdir, unique_json_name,
};
use crate::ws::WsKey;

const DEFAULT_BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Supervision mode controlled by `NUSAGE_SUPERVISOR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorMode {
    /// Use a bridge that is already running, or have Pitchfork start one.
    /// Fall back to the in-process pool when there is no bridge and the supervisor is not running, or where bridges can't run.
    Auto,
    /// Like [`Self::Auto`], but fail instead of falling back.
    /// Starting, listing and closing bridges needs the supervisor to run.
    Pitchfork,
    /// Bypass Pitchfork and keep sessions in-process.
    InProcess,
}

impl SupervisorMode {
    pub fn from_env() -> Self {
        match std::env::var("NUSAGE_SUPERVISOR")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "inprocess" | "in-process" | "none" | "off" | "local" => Self::InProcess,
            "pitchfork" | "always" | "require" => Self::Pitchfork,
            _ => Self::Auto,
        }
    }

    /// The mode to go by, given whether private files can be made here, which every bridge needs.
    /// Without them, [`Self::Auto`] keeps sessions in-process, and [`Self::Pitchfork`] is left to fail, as it was asked for.
    pub(crate) fn given(self, private_files: bool) -> Self {
        match self {
            Self::Auto if !private_files => Self::InProcess,
            mode => mode,
        }
    }
}

/// What kind of upstream protocol a supervised bridge wraps.
#[derive(Debug, Clone)]
pub enum BridgeSpec {
    Mcp {
        target: McpTarget,
        name: Option<String>,
        cwd: Option<PathBuf>,
    },
    WebMcp {
        cdp_url: String,
        headers: BTreeMap<String, String>,
        session_id: Option<String>,
        name: Option<String>,
    },
    Rpc {
        target: RpcTarget,
        cwd: Option<PathBuf>,
    },
    Ws {
        key: WsKey,
    },
}

impl BridgeSpec {
    pub fn kind(&self) -> &'static str {
        match self {
            BridgeSpec::Mcp { .. } => "mcp",
            BridgeSpec::WebMcp { .. } => "webmcp",
            BridgeSpec::Rpc { .. } => "rpc",
            BridgeSpec::Ws { .. } => "ws",
        }
    }

    pub fn describe(&self) -> String {
        match self {
            BridgeSpec::Mcp { target, .. } => target.describe(),
            BridgeSpec::WebMcp { cdp_url, .. } => format!("cdp:{cdp_url}"),
            BridgeSpec::Rpc { target, .. } => target.describe(),
            BridgeSpec::Ws { key } => key.url.clone(),
        }
    }

    /// Deterministic Pitchfork daemon name (`<kind>-<slug>-<hash8>`).
    pub fn daemon_name(&self) -> String {
        let slug_src = match self {
            BridgeSpec::Mcp { target, name, .. } => name.as_deref().unwrap_or(match target {
                McpTarget::Stdio { command, .. } => command.as_str(),
                McpTarget::Http { url, .. } => url.as_str(),
                McpTarget::WebMcp { cdp_url, .. } => cdp_url.as_str(),
            }),
            BridgeSpec::WebMcp { name, cdp_url, .. } => name.as_deref().unwrap_or(cdp_url.as_str()),
            BridgeSpec::Rpc { target, .. } => match target {
                RpcTarget::Stdio { command, .. } => command.as_str(),
                RpcTarget::Http { url, .. } | RpcTarget::Ws { url, .. } => url.as_str(),
            },
            BridgeSpec::Ws { key } => key.url.as_str(),
        };
        let base = Path::new(slug_src)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(slug_src);
        let slug: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .chars()
            .take(20)
            .collect();
        let slug = if slug.is_empty() {
            "srv".to_string()
        } else {
            slug
        };
        let hash = fnv1a_hex(&self.canonical_key());
        format!("{}-{}-{}", self.kind(), slug, hash)
    }

    fn effective_stdio_cwd(&self) -> Option<PathBuf> {
        let is_stdio = matches!(
            self,
            BridgeSpec::Mcp {
                target: McpTarget::Stdio { .. },
                ..
            } | BridgeSpec::Rpc {
                target: RpcTarget::Stdio { .. },
                ..
            }
        );
        if !is_stdio {
            return None;
        }
        let explicit = match self {
            BridgeSpec::Mcp { cwd, .. } | BridgeSpec::Rpc { cwd, .. } => cwd.clone(),
            _ => None,
        };
        let raw = explicit.or_else(|| std::env::current_dir().ok())?;
        Some(std::fs::canonicalize(&raw).unwrap_or(raw))
    }

    fn headers(&self) -> Option<&BTreeMap<String, String>> {
        let headers = match self {
            BridgeSpec::Mcp { target, .. } => match target {
                McpTarget::Stdio { .. } => return None,
                McpTarget::Http { headers, .. } | McpTarget::WebMcp { headers, .. } => headers,
            },
            BridgeSpec::WebMcp { headers, .. } => headers,
            BridgeSpec::Rpc { target, .. } => match target {
                RpcTarget::Stdio { .. } => return None,
                RpcTarget::Ws { headers, .. } | RpcTarget::Http { headers, .. } => headers,
            },
            BridgeSpec::Ws { key } => &key.headers,
        };
        (!headers.is_empty()).then_some(headers)
    }

    fn canonical_key(&self) -> String {
        let cwd = self
            .effective_stdio_cwd()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        match self {
            BridgeSpec::Mcp { target, name, .. } => format!("mcp|{cwd}|{name:?}|{target:?}"),
            BridgeSpec::WebMcp {
                cdp_url,
                headers,
                session_id,
                name,
            } => format!("webmcp|{cdp_url}|{headers:?}|{session_id:?}|{name:?}"),
            BridgeSpec::Rpc { target, .. } => format!("rpc|{cwd}|{target:?}"),
            BridgeSpec::Ws { key } => format!("ws|{key:?}"),
        }
    }
}

/// Summary of a Pitchfork-supervised bridge session returned by `nus {mcp,rpc,ws} sessions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisedSession {
    pub id: String,
    pub kind: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct PitchforkListEntry {
    id: String,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    status: String,
}

/// Manages dynamic `nus bridge` daemons directly via `pitchfork run` (no config files).
#[derive(Debug, Clone)]
pub struct PitchforkSupervisor {
    state_dir: PathBuf,
    namespace: String,
    idle: String,
    nus_bin: PathBuf,
    pitchfork_bin: PathBuf,
    start_timeout: Duration,
}

impl PitchforkSupervisor {
    /// Construct from environment overrides or standard XDG state paths.
    pub fn from_env() -> Self {
        let state_dir = std::env::var_os("NUSAGE_BRIDGE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_state_dir);
        let namespace = std::env::var("NUSAGE_BRIDGE_NAMESPACE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "nusage-pool".to_string());
        let idle = std::env::var("NUSAGE_BRIDGE_IDLE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "10m".to_string());
        let nus_bin = resolve_nus_bin();
        let start_timeout = default_bridge_start_timeout();
        Self {
            state_dir,
            namespace,
            idle,
            nus_bin,
            pitchfork_bin: PathBuf::from("pitchfork"),
            start_timeout,
        }
    }

    /// Construct with explicit paths (useful for isolated tests).
    pub fn new(
        state_dir: PathBuf,
        namespace: impl Into<String>,
        idle: impl Into<String>,
        nus_bin: PathBuf,
    ) -> Self {
        Self {
            state_dir,
            namespace: namespace.into(),
            idle: idle.into(),
            nus_bin,
            pitchfork_bin: PathBuf::from("pitchfork"),
            start_timeout: default_bridge_start_timeout(),
        }
    }

    /// Override the `pitchfork` executable path (useful for isolated tests).
    pub fn with_pitchfork_bin(mut self, pitchfork_bin: PathBuf) -> Self {
        self.pitchfork_bin = pitchfork_bin;
        self
    }

    /// Override the cold-start readiness timeout (defaults to `NUSAGE_BRIDGE_START_TIMEOUT` or 10s).
    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    pub fn start_timeout(&self) -> Duration {
        self.start_timeout
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn endpoints_dir(&self) -> PathBuf {
        self.state_dir.join("endpoints")
    }

    fn locks_dir(&self) -> PathBuf {
        self.state_dir.join("locks")
    }

    fn headers_dir(&self) -> PathBuf {
        self.state_dir.join("headers")
    }

    fn endpoint_file(&self, daemon_name: &str) -> PathBuf {
        self.endpoints_dir().join(format!("{daemon_name}.json"))
    }

    fn lock_file(&self, daemon_name: &str) -> PathBuf {
        self.locks_dir().join(format!("{daemon_name}.lock"))
    }

    /// Check whether `pitchfork` is installed and its supervisor is currently running.
    pub fn is_available(&self) -> bool {
        Command::new(&self.pitchfork_bin)
            .args(["supervisor", "status"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Non-blocking async check for whether `pitchfork` is installed and its supervisor is running.
    pub async fn is_available_async(&self) -> bool {
        AsyncCommand::new(&self.pitchfork_bin)
            .args(["supervisor", "status"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    }

    /// Resolve whether Pitchfork supervision should be used under `mode`.
    pub fn should_use(&self, mode: SupervisorMode) -> Result<bool, Error> {
        match mode.given(private_fs::SUPPORTED) {
            SupervisorMode::InProcess => Ok(false),
            SupervisorMode::Auto => Ok(self.is_available()),
            SupervisorMode::Pitchfork => {
                if self.is_available() {
                    Ok(true)
                } else {
                    Err(Error::Io(std::io::Error::other(
                        "NUSAGE_SUPERVISOR=pitchfork is set, but `pitchfork supervisor status` is not running",
                    )))
                }
            }
        }
    }

    fn read_verified_endpoint(
        &self,
        daemon_name: &str,
        expected_kind: Option<&str>,
    ) -> Option<BridgeEndpoint> {
        let file_name = format!("{daemon_name}.json");
        let bytes = read_verified_private_file_in_subdir(&self.state_dir, "endpoints", &file_name)
            .ok()
            .flatten()?;
        let ep: BridgeEndpoint = serde_json::from_slice(&bytes).ok()?;
        if !is_loopback_http_origin(&ep.url) {
            return None;
        }
        if expected_kind.is_some_and(|kind| ep.kind != kind) {
            return None;
        }
        Some(ep)
    }

    /// The bridge an endpoint file names, if it [takes requests directly](takes_requests_directly).
    ///
    /// This costs a file read, where [`Self::ensure_bridge`] asks the bridge for its health.
    /// The process id may have gone to another program since, so check that the bridge answers with its marker.
    pub(crate) fn running_endpoint(&self, daemon_name: &str, kind: &str) -> Option<BridgeEndpoint> {
        self.read_verified_endpoint(daemon_name, Some(kind))
            .filter(takes_requests_directly)
    }

    /// Take back the endpoint file of a bridge that left a request unanswered, unless the bridge is well after all.
    ///
    /// The next request then gets a replacement, instead of the same bridge again.
    pub(crate) async fn retire_unless_healthy(&self, daemon_name: &str, endpoint: &BridgeEndpoint) {
        const LOCK_TIMEOUT: Duration = Duration::from_secs(1);
        let (token, kind) = (endpoint.token.as_deref(), Some(endpoint.kind.as_str()));
        if probe_health(&endpoint.url, token, kind).await
            || ensure_private_dir(&self.locks_dir()).is_err()
        {
            return;
        }
        // Whoever holds the lock is replacing the bridge already.
        let deadline = TokioInstant::now() + LOCK_TIMEOUT;
        let lock = acquire_lock_before(&self.lock_file(daemon_name), deadline, LOCK_TIMEOUT).await;
        let same = |now: BridgeEndpoint| now.pid == endpoint.pid && now.url == endpoint.url;
        if lock.is_ok()
            && self
                .read_verified_endpoint(daemon_name, kind)
                .is_some_and(same)
        {
            let _ = std::fs::remove_file(self.endpoint_file(daemon_name));
        }
    }

    /// The bridges of `kind` that requests go to although Pitchfork does not run, found by their endpoint files.
    pub(crate) async fn unsupervised(&self, kind: &str) -> Vec<SupervisedSession> {
        let mut found = Vec::new();
        let files = std::fs::read_dir(self.endpoints_dir());
        for file in files.into_iter().flatten().flatten() {
            let file = file.file_name();
            let Some(name) = file.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            let Some(endpoint) = self.running_endpoint(name, kind) else {
                continue;
            };
            let token = endpoint.token.as_deref();
            let Some(health) = fetch_health(&endpoint.url, token, Some(kind)).await else {
                continue;
            };
            let millis = |field: &str| health.get(field).and_then(|value| value.as_u64());
            found.push(SupervisedSession {
                id: format!("{}/{name}", self.namespace),
                kind: kind.to_owned(),
                status: "unsupervised".into(),
                pid: Some(endpoint.pid),
                idle_ms: millis("idle_ms"),
                idle_timeout_ms: millis("idle_timeout_ms").or(endpoint.idle_timeout_ms),
                url: Some(endpoint.url),
                target: Some(endpoint.target),
            });
        }
        found.sort_by(|a, b| a.id.cmp(&b.id));
        found
    }

    /// Tell the matching bridges that [`Self::unsupervised`] finds to end, since Pitchfork cannot.
    pub(crate) async fn close_unsupervised(&self, kind: &str, filter: Option<&str>) -> usize {
        let mut closed = 0;
        for bridge in self.unsupervised(kind).await {
            let named = |text: &Option<String>, filter| {
                text.as_ref()
                    .is_some_and(|text: &String| text.contains(filter))
            };
            let wanted = filter.is_none_or(|filter: &str| {
                bridge.id.contains(filter)
                    || named(&bridge.url, filter)
                    || named(&bridge.target, filter)
            });
            // It has just answered with its marker and accepted its token, so the process is the bridge.
            if wanted && bridge.pid.is_some_and(terminate) {
                closed += 1;
            }
        }
        closed
    }

    /// Ensure a dynamic Pitchfork-supervised bridge daemon is running via `pitchfork run`.
    pub async fn ensure_bridge(&self, spec: &BridgeSpec) -> Result<BridgeEndpoint, Error> {
        let name = spec.daemon_name();
        let expected_kind = spec.kind();
        let ep_file = self.endpoint_file(&name);

        // Lock-free hot path: verified private endpoint file exists, points to a loopback origin
        // of the expected bridge kind, and authenticated `/health` returns 200 OK with matching
        // `X-Nusage-Bridge` marker and JSON kind.
        if let Some(ep) = self.read_verified_endpoint(&name, Some(expected_kind))
            && probe_health(&ep.url, ep.token.as_deref(), Some(expected_kind)).await
        {
            return Ok(ep);
        }

        let qualified = format!("{}/{name}", self.namespace);
        let timed_out = |stage: &str| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out {stage} for Pitchfork bridge `{qualified}` after {:?}",
                    self.start_timeout
                ),
            ))
        };

        // Cold path: start the startup deadline BEFORE acquiring the advisory lock so a stalled
        // lock holder cannot exceed the configured startup timeout budget.
        let deadline = TokioInstant::now() + self.start_timeout;
        ensure_private_dir(&self.state_dir)?;
        ensure_private_dir(&self.endpoints_dir())?;
        ensure_private_dir(&self.locks_dir())?;
        let lock_path = self.lock_file(&name);
        let _lock_guard = acquire_lock_before(&lock_path, deadline, self.start_timeout).await?;

        if TokioInstant::now() >= deadline {
            return Err(timed_out("after acquiring cold-start lock"));
        }

        // Re-check after acquiring lock in case a concurrent caller just finished starting it.
        // Distinguish deadline expiry from an actually unhealthy endpoint so an expired budget
        // never deletes a healthy endpoint file or forces a replacement daemon.
        if let Some(ep) = self.read_verified_endpoint(&name, Some(expected_kind)) {
            match tokio::time::timeout_at(
                deadline,
                probe_health(&ep.url, ep.token.as_deref(), Some(expected_kind)),
            )
            .await
            {
                Ok(true) => return Ok(ep),
                Ok(false) => {}
                Err(_) => return Err(timed_out("while verifying existing bridge health")),
            }
        }

        if TokioInstant::now() >= deadline {
            return Err(timed_out("before replacing stale bridge endpoint"));
        }

        let _ = std::fs::remove_file(&ep_file);

        if tokio::time::timeout_at(deadline, self.sweep_stopped())
            .await
            .is_err()
            || TokioInstant::now() >= deadline
        {
            return Err(timed_out("while sweeping stopped bridges"));
        }

        let (bridge_argv, headers_guard) = self.prepare_bridge_argv(spec, &name, &ep_file)?;

        if TokioInstant::now() >= deadline {
            return Err(timed_out("before spawning `pitchfork run`"));
        }

        let mut cmd = AsyncCommand::new(&self.pitchfork_bin);
        cmd.kill_on_drop(true);
        if let Some(cwd) = spec.effective_stdio_cwd() {
            cmd.current_dir(cwd);
        }
        let output = match tokio::time::timeout_at(
            deadline,
            cmd.args([
                "run", &qualified, "--force", "--retry", "0", "--delay", "0", "--quiet", "--",
            ])
            .args(&bridge_argv)
            .output(),
        )
        .await
        {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                return Err(Error::Io(std::io::Error::new(
                    e.kind(),
                    format!("pitchfork run: {e}"),
                )));
            }
            Err(_) => {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for `pitchfork run {qualified}` after {:?}",
                        self.start_timeout
                    ),
                )));
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(Error::Io(std::io::Error::other(format!(
                "pitchfork run `{qualified}` failed: {stdout}{stderr}"
            ))));
        }

        // Cross-platform readiness poll directly in Rust (avoids POSIX `test -s` shell command).
        while TokioInstant::now() < deadline {
            if let Some(ep) = self.read_verified_endpoint(&name, Some(expected_kind)) {
                match tokio::time::timeout_at(
                    deadline,
                    probe_health(&ep.url, ep.token.as_deref(), Some(expected_kind)),
                )
                .await
                {
                    Ok(true) => {
                        if let Some(guard) = headers_guard {
                            let _ = guard.disarm();
                        }
                        return Ok(ep);
                    }
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
            let remaining = deadline.saturating_duration_since(TokioInstant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(30))).await;
        }
        Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("timed out waiting for Pitchfork bridge `{qualified}` to become healthy"),
        )))
    }

    /// List running Pitchfork-supervised bridge sessions, sweeping any exited ghosts first.
    pub async fn sessions(&self, kind: Option<&str>) -> Result<Vec<SupervisedSession>, Error> {
        self.sweep_stopped().await;
        let entries = self.pitchfork_list().await?;
        let mut out = Vec::new();
        for entry in entries {
            if entry.namespace != self.namespace {
                continue;
            }
            let entry_kind = entry.name.split('-').next().unwrap_or_default().to_string();
            if let Some(wanted) = kind
                && entry_kind != wanted
            {
                continue;
            }
            let ep = self.read_verified_endpoint(&entry.name, Some(&entry_kind));
            let mut idle_ms = None;
            let mut idle_timeout_ms = ep.as_ref().and_then(|e| e.idle_timeout_ms);
            if entry.status == "running"
                && let Some(ref endpoint) = ep
                && let Some(health) =
                    fetch_health(&endpoint.url, endpoint.token.as_deref(), Some(&entry_kind)).await
            {
                idle_ms = health.get("idle_ms").and_then(|v| v.as_u64());
                if let Some(t) = health.get("idle_timeout_ms").and_then(|v| v.as_u64()) {
                    idle_timeout_ms = Some(t);
                }
            }
            out.push(SupervisedSession {
                id: entry.id,
                kind: entry_kind,
                status: entry.status,
                pid: entry.pid,
                url: ep.as_ref().map(|e| e.url.clone()),
                target: ep.as_ref().map(|e| e.target.clone()),
                idle_ms,
                idle_timeout_ms,
            });
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    /// Stop and clean Pitchfork-supervised bridge daemons matching `kind` and optional `filter`.
    pub async fn close(&self, kind: Option<&str>, filter: Option<&str>) -> Result<usize, Error> {
        let entries = self.pitchfork_list().await?;
        let mut closed = 0;
        for entry in entries {
            if entry.namespace != self.namespace {
                continue;
            }
            let entry_kind = entry.name.split('-').next().unwrap_or_default();
            if let Some(wanted) = kind
                && entry_kind != wanted
            {
                continue;
            }
            let ep_file = self.endpoint_file(&entry.name);
            let ep = self.read_verified_endpoint(&entry.name, Some(entry_kind));
            if let Some(f) = filter {
                let target_matches = ep
                    .as_ref()
                    .is_some_and(|e| e.target.contains(f) || e.url.contains(f));
                if !entry.id.contains(f) && !entry.name.contains(f) && !target_matches {
                    continue;
                }
            }

            let _ = AsyncCommand::new(&self.pitchfork_bin)
                .args(["stop", &entry.id])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            let _ = AsyncCommand::new(&self.pitchfork_bin)
                .args(["clean", "--daemon", &entry.id])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            let _ = std::fs::remove_file(&ep_file);
            self.cleanup_headers_files(&entry.name);
            closed += 1;
        }
        Ok(closed)
    }

    /// Clean stopped/errored one-off ghosts left in our namespace after idle expiry.
    async fn sweep_stopped(&self) {
        let Ok(entries) = self.pitchfork_list().await else {
            return;
        };
        for entry in entries {
            if entry.namespace == self.namespace && entry.status != "running" {
                let _ = AsyncCommand::new(&self.pitchfork_bin)
                    .args(["clean", "--daemon", &entry.id])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await;
                let _ = std::fs::remove_file(self.endpoint_file(&entry.name));
                self.cleanup_headers_files(&entry.name);
            }
        }
    }

    async fn pitchfork_list(&self) -> Result<Vec<PitchforkListEntry>, Error> {
        let mut cmd = AsyncCommand::new(&self.pitchfork_bin);
        cmd.kill_on_drop(true);
        let out = cmd.args(["list", "--json"]).output().await.map_err(|e| {
            Error::Io(std::io::Error::new(
                e.kind(),
                format!("pitchfork list: {e}"),
            ))
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(Error::Io(std::io::Error::other(format!(
                "pitchfork list --json failed: {stderr}"
            ))));
        }
        serde_json::from_slice(&out.stdout).map_err(Error::Json)
    }

    fn write_headers_file(
        &self,
        daemon_name: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<TempFileGuard, Error> {
        let bytes = serde_json::to_vec(headers)?;
        let file_name = unique_json_name(daemon_name);
        create_private_file_in_subdir(&self.state_dir, "headers", &file_name, |file| {
            file.write_all(&bytes)?;
            Ok(())
        })
    }

    fn cleanup_headers_files(&self, daemon_name: &str) {
        let dir = self.headers_dir();
        if !is_verified_non_symlink_dir(&dir) {
            return;
        }
        let prefix = format!("{daemon_name}-");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(&prefix) && name_str.ends_with(".json") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    fn prepare_bridge_argv(
        &self,
        spec: &BridgeSpec,
        daemon_name: &str,
        ep_file: &Path,
    ) -> Result<(Vec<String>, Option<TempFileGuard>), Error> {
        let headers_file = match spec.headers() {
            Some(headers) => Some(self.write_headers_file(daemon_name, headers)?),
            None => None,
        };
        let argv = self.bridge_argv(
            spec,
            ep_file,
            headers_file.as_ref().map(TempFileGuard::path),
        );
        Ok((argv, headers_file))
    }

    fn bridge_argv(
        &self,
        spec: &BridgeSpec,
        ep_file: &Path,
        headers_file: Option<&Path>,
    ) -> Vec<String> {
        let mut argv = vec![
            self.nus_bin.to_string_lossy().into_owned(),
            "bridge".to_string(),
            "--kind".to_string(),
            spec.kind().to_string(),
            "--idle".to_string(),
            self.idle.clone(),
            "--listen".to_string(),
            "127.0.0.1:0".to_string(),
            "--endpoint-file".to_string(),
            ep_file.to_string_lossy().into_owned(),
        ];

        match spec {
            BridgeSpec::Mcp { target, name, .. } => {
                if let Some(n) = name {
                    argv.push("--name".to_string());
                    argv.push(n.clone());
                }
                match target {
                    McpTarget::Stdio { command, args } => {
                        argv.push("--transport".to_string());
                        argv.push("stdio".to_string());
                        argv.push("--target".to_string());
                        argv.push(command.clone());
                        if !args.is_empty() {
                            argv.push("--args-json".to_string());
                            argv.push(serde_json::to_string(args).unwrap_or_default());
                        }
                    }
                    McpTarget::Http { url, .. } => {
                        argv.push("--transport".to_string());
                        argv.push("http".to_string());
                        argv.push("--target".to_string());
                        argv.push(url.clone());
                    }
                    McpTarget::WebMcp {
                        cdp_url,
                        session_id,
                        ..
                    } => {
                        argv.push("--transport".to_string());
                        argv.push("ws".to_string());
                        argv.push("--target".to_string());
                        argv.push(cdp_url.clone());
                        if let Some(sid) = session_id {
                            argv.push("--session-id".to_string());
                            argv.push(sid.clone());
                        }
                    }
                }
            }
            BridgeSpec::WebMcp {
                cdp_url,
                session_id,
                name,
                ..
            } => {
                if let Some(n) = name {
                    argv.push("--name".to_string());
                    argv.push(n.clone());
                }
                argv.push("--transport".to_string());
                argv.push("ws".to_string());
                argv.push("--target".to_string());
                argv.push(cdp_url.clone());
                if let Some(sid) = session_id {
                    argv.push("--session-id".to_string());
                    argv.push(sid.clone());
                }
            }
            BridgeSpec::Rpc { target, .. } => match target {
                RpcTarget::Stdio {
                    command,
                    args,
                    framing,
                } => {
                    argv.push("--transport".to_string());
                    argv.push("stdio".to_string());
                    argv.push("--target".to_string());
                    argv.push(command.clone());
                    if !args.is_empty() {
                        argv.push("--args-json".to_string());
                        argv.push(serde_json::to_string(args).unwrap_or_default());
                    }
                    argv.push("--framing".to_string());
                    argv.push(
                        match framing {
                            Framing::Ndjson => "ndjson",
                            Framing::ContentLength => "content-length",
                        }
                        .to_string(),
                    );
                }
                RpcTarget::Ws {
                    url, omit_jsonrpc, ..
                } => {
                    argv.push("--transport".to_string());
                    argv.push("ws".to_string());
                    argv.push("--target".to_string());
                    argv.push(url.clone());
                    if *omit_jsonrpc || crate::jsonrpc::is_cdp_ws_url(url) {
                        argv.push("--no-jsonrpc".to_string());
                    }
                }
                RpcTarget::Http { url, .. } => {
                    argv.push("--transport".to_string());
                    argv.push("http".to_string());
                    argv.push("--target".to_string());
                    argv.push(url.clone());
                }
            },
            BridgeSpec::Ws { key } => {
                argv.push("--transport".to_string());
                argv.push("ws".to_string());
                argv.push("--target".to_string());
                argv.push(key.url.clone());
            }
        }

        if let Some(path) = headers_file {
            argv.push("--headers-file".to_string());
            argv.push(path.to_string_lossy().into_owned());
        }

        argv
    }
}

fn default_bridge_start_timeout() -> Duration {
    crate::parse_duration_env("NUSAGE_BRIDGE_START_TIMEOUT").unwrap_or(DEFAULT_BRIDGE_START_TIMEOUT)
}

async fn acquire_lock_before(
    path: &Path,
    deadline: TokioInstant,
    timeout: Duration,
) -> Result<std::fs::File, Error> {
    if TokioInstant::now() >= deadline {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "timed out before opening Pitchfork cold-start lock `{}` after {timeout:?}",
                path.display()
            ),
        )));
    }
    let open_path = path.to_path_buf();
    let file = match tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&open_path)
        }),
    )
    .await
    {
        Ok(Ok(Ok(file))) => file,
        Ok(Ok(Err(err))) => return Err(Error::Io(err)),
        Ok(Err(join_err)) => return Err(Error::Io(std::io::Error::other(join_err.to_string()))),
        Err(_) => {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out opening Pitchfork cold-start lock `{}` after {timeout:?}",
                    path.display()
                ),
            )));
        }
    };

    loop {
        if TokioInstant::now() >= deadline {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out waiting for Pitchfork cold-start lock `{}` after {timeout:?}",
                    path.display()
                ),
            )));
        }
        match file.try_lock() {
            Ok(()) => {
                if TokioInstant::now() >= deadline {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out after acquiring Pitchfork cold-start lock `{}` after {timeout:?}",
                            path.display()
                        ),
                    )));
                }
                return Ok(file);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(TokioInstant::now());
                if remaining.is_zero() {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting for Pitchfork cold-start lock `{}` after {timeout:?}",
                            path.display()
                        ),
                    )));
                }
                tokio::time::sleep(remaining.min(Duration::from_millis(20))).await;
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(Error::Io(err)),
        }
    }
}

/// Whether a request may go to this bridge without asking for its health first.
///
/// One that is too old would run a request without a sign that it did, or that it did not.
pub(crate) fn takes_requests_directly(endpoint: &BridgeEndpoint) -> bool {
    endpoint.protocol >= BRIDGE_PROTOCOL && is_running(endpoint.pid)
}

/// Ask a process to end. A bridge then closes its session and removes its endpoint file.
#[cfg(unix)]
fn terminate(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| {
            rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
        })
}

#[cfg(not(unix))]
fn terminate(_pid: u32) -> bool {
    false
}

/// Whether a process with this id exists.
#[cfg(unix)]
fn is_running(pid: u32) -> bool {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| {
            // Not being allowed to signal a process also means that it exists.
            rustix::process::test_kill_process(pid) != Err(rustix::io::Errno::SRCH)
        })
}

/// Without a check for processes, a bridge has to be asked for its health.
#[cfg(not(unix))]
fn is_running(_pid: u32) -> bool {
    false
}

async fn probe_health(base_url: &str, token: Option<&str>, expected_kind: Option<&str>) -> bool {
    fetch_health(base_url, token, expected_kind).await.is_some()
}

fn header_matches_bridge_kind(
    headers: &reqwest::header::HeaderMap,
    expected_kind: Option<&str>,
) -> bool {
    let Some(actual) = headers
        .get(BRIDGE_MARKER_HEADER)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    match expected_kind {
        Some(kind) => actual == kind,
        None => matches!(actual, "mcp" | "webmcp" | "rpc" | "ws"),
    }
}

async fn fetch_health(
    base_url: &str,
    token: Option<&str>,
    expected_kind: Option<&str>,
) -> Option<serde_json::Value> {
    if !is_loopback_http_origin(base_url) {
        return None;
    }
    let req = BridgePeer::confirmed(base_url, token)
        .request(reqwest::Method::GET, "/health")
        .timeout(Duration::from_millis(800));
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if !header_matches_bridge_kind(resp.headers(), expected_kind) {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    if body.get("ok") != Some(&serde_json::Value::Bool(true)) {
        return None;
    }
    if let Some(kind) = expected_kind
        && body.get("kind").and_then(|v| v.as_str()) != Some(kind)
    {
        return None;
    }
    Some(body)
}

fn default_state_dir_from(
    xdg_state: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    xdg_runtime: Option<std::ffi::OsString>,
    local_app_data: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(xdg) = xdg_state.filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("nusage").join("bridges");
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("nusage")
            .join("bridges");
    }
    if let Some(runtime) = xdg_runtime.filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime).join("nusage").join("bridges");
    }
    if let Some(local) = local_app_data.filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("nusage").join("bridges");
    }
    static FALLBACK_DIR: OnceLock<PathBuf> = OnceLock::new();
    FALLBACK_DIR
        .get_or_init(|| {
            std::env::temp_dir().join(format!("nusage-bridges-{}", Uuid::new_v4().simple()))
        })
        .clone()
}

fn default_state_dir() -> PathBuf {
    default_state_dir_from(
        std::env::var_os("XDG_STATE_HOME"),
        std::env::var_os("HOME"),
        if cfg!(unix) {
            std::env::var_os("XDG_RUNTIME_DIR")
        } else {
            None
        },
        if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
        } else {
            None
        },
    )
}

fn resolve_nus_bin() -> PathBuf {
    for var in ["NUSAGE_BIN", "NUS_BIN"] {
        if let Some(val) = std::env::var_os(var)
            && !val.is_empty()
        {
            return PathBuf::from(val);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if stem == "nus" {
            return exe;
        }
        let sibling_name = if cfg!(windows) { "nus.exe" } else { "nus" };
        let sibling = exe.with_file_name(sibling_name);
        if sibling.is_file() {
            return sibling;
        }
        if let Some(parent_bin) = exe
            .parent()
            .and_then(Path::parent)
            .map(|p| p.join(sibling_name))
            && parent_bin.is_file()
        {
            return parent_bin;
        }
    }
    PathBuf::from("nus")
}

fn fnv1a_hex(s: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in s.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_pitchfork_is_used_unasked_only_where_bridges_can_run() {
        use SupervisorMode::{Auto, InProcess, Pitchfork};
        assert_eq!(Auto.given(true), Auto);
        assert_eq!(Auto.given(false), InProcess);
        assert_eq!(Pitchfork.given(false), Pitchfork);

        // Both succeed whatever they are asked, so also when asked whether the supervisor runs.
        let dir = std::env::temp_dir().join(format!("nusage-unasked-{}", std::process::id()));
        let running = if cfg!(windows) {
            std::fs::create_dir_all(&dir).unwrap();
            let running = dir.join("pitchfork.cmd");
            std::fs::write(&running, "@exit /b 0\r\n").unwrap();
            running
        } else {
            PathBuf::from("true")
        };
        let supervisor =
            PitchforkSupervisor::new(dir.join("state"), "nusage-test", "5m", "nus".into())
                .with_pitchfork_bin(running);
        let pool = |mode| crate::ClientPool::with_supervisor(supervisor.clone(), mode).unwrap();
        let uses = |mode| {
            let pool = pool(mode);
            [
                pool.uses_pitchfork().unwrap(),
                pool.block_on(pool.uses_pitchfork_async()).unwrap(),
                supervisor.should_use(mode).unwrap(),
            ]
        };
        assert_eq!(uses(Auto), [private_fs::SUPPORTED; 3]);
        assert_eq!(uses(Pitchfork), [true; 3]);
        assert_eq!(uses(InProcess), [false; 3]);

        // Who asks for Pitchfork where bridges can't run is told so.
        if !private_fs::SUPPORTED {
            let target = RpcTarget::Stdio {
                command: "nus".into(),
                args: Vec::new(),
                framing: Framing::Ndjson,
            };
            let pool = pool(Pitchfork);
            let error = pool
                .block_on(pool.rpc_call(&target, "ping", serde_json::Value::Null))
                .unwrap_err();
            assert!(
                matches!(&error, Error::Io(io) if io.kind() == std::io::ErrorKind::Unsupported),
                "{error:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_name_and_cli_argv_are_stable_and_cwd_scoped_for_stdio() {
        let spec_a = BridgeSpec::Rpc {
            target: RpcTarget::Stdio {
                command: "agy".into(),
                args: vec!["acp".into(), "--stdio".into()],
                framing: Framing::Ndjson,
            },
            cwd: Some(PathBuf::from("/tmp/project-a")),
        };
        let spec_b = BridgeSpec::Rpc {
            target: RpcTarget::Stdio {
                command: "agy".into(),
                args: vec!["acp".into(), "--stdio".into()],
                framing: Framing::Ndjson,
            },
            cwd: Some(PathBuf::from("/tmp/project-b")),
        };
        let name_a = spec_a.daemon_name();
        let name_b = spec_b.daemon_name();
        assert!(name_a.starts_with("rpc-agy-"), "got {name_a}");
        assert_ne!(
            name_a, name_b,
            "different working directories must produce distinct stdio bridge daemons"
        );

        let sup = PitchforkSupervisor::new(
            PathBuf::from("/tmp/pf-test"),
            "nusage-pool",
            "5m",
            PathBuf::from("/usr/local/bin/nus"),
        );
        let argv = sup.bridge_argv(&spec_a, Path::new("/tmp/pf-test/ep.json"), None);
        assert_eq!(argv[0], "/usr/local/bin/nus");
        assert_eq!(argv[1], "bridge");
        assert!(argv.contains(&"--idle".to_string()));
        assert!(argv.contains(&"5m".to_string()));
        assert!(argv.contains(&"agy".to_string()));
        assert!(!argv.contains(&"--headers-file".to_string()));
        assert!(!argv.contains(&"--headers-json".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn bridge_headers_are_written_to_0600_file_never_passed_on_argv() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-pf-headers-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let sup = PitchforkSupervisor::new(
            dir.clone(),
            "nusage-pool",
            "5m",
            PathBuf::from("/usr/local/bin/nus"),
        )
        .with_start_timeout(Duration::from_secs(25));
        assert_eq!(sup.start_timeout(), Duration::from_secs(25));

        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_string(),
            "Bearer top-secret-token-123".to_string(),
        );
        headers.insert("X-Api-Key".to_string(), "super-secret-key".to_string());

        let specs = vec![
            BridgeSpec::Ws {
                key: WsKey {
                    url: "wss://example.com/ws".into(),
                    headers: headers.clone(),
                },
            },
            BridgeSpec::Rpc {
                target: RpcTarget::Ws {
                    url: "wss://example.com/rpc".into(),
                    headers: headers.clone(),
                    omit_jsonrpc: false,
                },
                cwd: None,
            },
            BridgeSpec::WebMcp {
                cdp_url: "ws://127.0.0.1:9222/devtools/browser/1".into(),
                headers: headers.clone(),
                session_id: Some("tab-1".into()),
                name: Some("browser".into()),
            },
            BridgeSpec::Mcp {
                target: McpTarget::Http {
                    url: "https://example.com/mcp".into(),
                    headers: headers.clone(),
                },
                name: Some("remote".into()),
                cwd: None,
            },
        ];

        for spec in specs {
            let name = spec.daemon_name();
            let (argv, hfile) = sup
                .prepare_bridge_argv(&spec, &name, &dir.join("ep.json"))
                .expect("prepare argv");
            assert!(
                !argv.iter().any(|a| a == "--headers-json"),
                "must never pass --headers-json on pitchfork argv: {argv:?}"
            );
            assert!(
                !argv
                    .iter()
                    .any(|a| a.contains("top-secret-token-123") || a.contains("super-secret-key")),
                "credentials leaked onto argv: {argv:?}"
            );
            let hguard = hfile.expect("headers file created");
            let hpath = hguard.path();
            assert!(argv.contains(&"--headers-file".to_string()));
            assert!(argv.contains(&hpath.to_string_lossy().into_owned()));

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir_mode = std::fs::metadata(sup.headers_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(dir_mode, 0o700, "headers dir must be 0700");
                let mode = std::fs::metadata(hpath).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "headers file must be 0600");
            }
            let parsed: BTreeMap<String, String> =
                serde_json::from_slice(&std::fs::read(hpath).unwrap()).unwrap();
            assert_eq!(parsed, headers);
            let removed_path = hpath.to_path_buf();
            drop(hguard);
            assert!(
                !removed_path.exists(),
                "dropping RAII headers guard must unlink credential file"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_state_dir_is_unpredictable() {
        let fallback = default_state_dir_from(None, None, None, None);
        let name = fallback
            .file_name()
            .and_then(|s| s.to_str())
            .expect("dir name");
        assert!(
            name.starts_with("nusage-bridges-") && name.len() > "nusage-bridges-".len() + 16,
            "fallback state dir must include random suffix, got: {}",
            fallback.display()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_bridge_startup_deadline_includes_pitchfork_run_and_cleans_headers_file() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-pf-deadline-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret-cleanup".into());
        let spec = BridgeSpec::Ws {
            key: WsKey {
                url: "ws://127.0.0.1:9999/ws".into(),
                headers,
            },
        };

        // 1. Spawn error (missing pitchfork binary) cleans up the headers file via RAII guard.
        let sup_missing = PitchforkSupervisor::new(
            dir.join("state-missing"),
            "nusage-pool",
            "5m",
            PathBuf::from("/usr/local/bin/nus"),
        )
        .with_pitchfork_bin(dir.join("definitely-missing-pitchfork"))
        .with_start_timeout(Duration::from_millis(500));
        let err = sup_missing.ensure_bridge(&spec).await.unwrap_err();
        assert!(err.to_string().contains("pitchfork run"), "{err}");
        let leftover: Vec<_> = std::fs::read_dir(sup_missing.headers_dir())
            .unwrap()
            .flatten()
            .collect();
        assert!(
            leftover.is_empty(),
            "headers file must be cleaned up on spawn failure: {leftover:?}"
        );

        // 2. Slow `pitchfork run` is bounded by start_timeout started BEFORE spawn and cleans up.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fake_pf = dir.join("fake-pitchfork");
            std::fs::write(
                &fake_pf,
                "#!/bin/sh\nif [ \"$1\" = \"list\" ]; then printf '[]\\n'; exit 0; fi\nsleep 5\n",
            )
            .unwrap();
            std::fs::set_permissions(&fake_pf, std::fs::Permissions::from_mode(0o755)).unwrap();

            let sup_slow = PitchforkSupervisor::new(
                dir.join("state-slow"),
                "nusage-pool",
                "5m",
                PathBuf::from("/usr/local/bin/nus"),
            )
            .with_pitchfork_bin(fake_pf)
            .with_start_timeout(Duration::from_millis(250));

            let started = std::time::Instant::now();
            let err = sup_slow.ensure_bridge(&spec).await.unwrap_err();
            let elapsed = started.elapsed();
            assert!(
                matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
                "expected TimedOut, got: {err:?}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "deadline must bound pitchfork run itself, took {elapsed:?}"
            );
            let leftover: Vec<_> = std::fs::read_dir(sup_slow.headers_dir())
                .unwrap()
                .flatten()
                .collect();
            assert!(
                leftover.is_empty(),
                "headers file must be cleaned up on startup timeout: {leftover:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_bridge_times_out_when_cold_start_lock_is_held() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-pf-lock-timeout-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let state_dir = dir.join("state");
        let spec = BridgeSpec::Ws {
            key: WsKey {
                url: "ws://127.0.0.1:9999/ws".into(),
                headers: BTreeMap::new(),
            },
        };
        let sup = PitchforkSupervisor::new(
            state_dir.clone(),
            "nusage-pool",
            "5m",
            PathBuf::from("/usr/local/bin/nus"),
        )
        .with_start_timeout(Duration::from_millis(200));

        ensure_private_dir(&state_dir).unwrap();
        ensure_private_dir(&sup.endpoints_dir()).unwrap();
        ensure_private_dir(&sup.locks_dir()).unwrap();
        let lock_path = sup.lock_file(&spec.daemon_name());
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.lock().unwrap();

        let started = std::time::Instant::now();
        let err = sup.ensure_bridge(&spec).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut while advisory lock is held, got: {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "lock acquisition must respect start_timeout, took {elapsed:?}"
        );

        drop(holder);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_bridge_deadline_expiry_during_health_recheck_preserves_endpoint_and_skips_spawn()
     {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let dir = std::env::temp_dir().join(format!(
            "nusage-pf-health-deadline-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let state_dir = dir.join("state");
        let spawn_marker = dir.join("pitchfork-was-spawned");
        let fake_pf = dir.join("fake-pitchfork");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &fake_pf,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"list\" ]; then printf '[]\\n'; exit 0; fi\ntouch \"{}\"\nexit 1\n",
                spawn_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_pf, std::fs::Permissions::from_mode(0o755)).unwrap();

        let health_entered = Arc::new(Notify::new());
        let health_release = Arc::new(Notify::new());
        let health_stall = Arc::new(AtomicBool::new(true));

        let entered_srv = health_entered.clone();
        let release_srv = health_release.clone();
        let stall_srv = health_stall.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/health",
            axum::routing::get(move || {
                let entered = entered_srv.clone();
                let release = release_srv.clone();
                let stall = stall_srv.clone();
                async move {
                    if stall.load(Ordering::SeqCst) {
                        entered.notify_waiters();
                        release.notified().await;
                    }
                    (
                        axum::http::StatusCode::OK,
                        [(BRIDGE_MARKER_HEADER, "ws")],
                        axum::Json(serde_json::json!({ "ok": true, "kind": "ws" })),
                    )
                }
            }),
        );
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let spec = BridgeSpec::Ws {
            key: WsKey {
                url: "ws://127.0.0.1:9999/ws-health-deadline".into(),
                headers: BTreeMap::new(),
            },
        };
        let sup = PitchforkSupervisor::new(
            state_dir.clone(),
            "nusage-pool",
            "5m",
            PathBuf::from("/usr/local/bin/nus"),
        )
        .with_pitchfork_bin(fake_pf)
        // Room for a busy machine to reach the health recheck, and still under the 800 ms after
        // which the probe itself gives up and reports the endpoint as unhealthy.
        .with_start_timeout(Duration::from_millis(600));

        ensure_private_dir(&state_dir).unwrap();
        ensure_private_dir(&sup.endpoints_dir()).unwrap();
        ensure_private_dir(&sup.locks_dir()).unwrap();

        let daemon_name = spec.daemon_name();
        let ep_file = sup.endpoint_file(&daemon_name);
        let lock_path = sup.lock_file(&daemon_name);
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        holder.lock().unwrap();

        let ep_bytes = serde_json::to_vec(&BridgeEndpoint {
            kind: "ws".into(),
            url: format!("http://{addr}"),
            target: "ws://127.0.0.1:9999/ws-health-deadline".into(),
            pid: std::process::id(),
            idle_timeout_ms: Some(60_000),
            token: Some("healthy-token".into()),
            protocol: BRIDGE_PROTOCOL,
        })
        .unwrap();

        // Caller 2 starts cold while caller 1 holds the lock (no endpoint file yet).
        let sup_caller2 = sup.clone();
        let spec_caller2 = spec.clone();
        let entered_wait = health_entered.notified();
        tokio::pin!(entered_wait);
        let caller2 = tokio::spawn(async move { sup_caller2.ensure_bridge(&spec_caller2).await });

        // Caller 1 publishes the healthy endpoint and releases the lock before caller 2's deadline.
        tokio::time::sleep(Duration::from_millis(40)).await;
        std::fs::write(&ep_file, &ep_bytes).unwrap();
        std::fs::set_permissions(&ep_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        drop(holder);

        // Confirm caller 2 acquired the lock and entered the post-lock health recheck.
        tokio::time::timeout(Duration::from_secs(2), entered_wait)
            .await
            .expect("caller 2 should enter post-lock health recheck");

        // Keep `/health` stalled until caller 2 hits its startup deadline.
        let err = tokio::time::timeout(Duration::from_secs(2), caller2)
            .await
            .expect("caller 2 must finish promptly at deadline")
            .unwrap()
            .expect_err("caller 2 must time out when health recheck hits deadline");
        assert!(
            matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut on deadline expiry during health recheck, got: {err:?}"
        );
        assert!(
            ep_file.exists(),
            "expired health recheck must NEVER delete a healthy endpoint file"
        );
        assert_eq!(
            std::fs::read(&ep_file).unwrap(),
            ep_bytes,
            "healthy endpoint file contents must remain untouched"
        );
        assert!(
            !spawn_marker.exists(),
            "expired health recheck must NEVER invoke `pitchfork run --force`"
        );

        // Once `/health` responds normally, a subsequent caller reuses the preserved endpoint.
        health_stall.store(false, Ordering::SeqCst);
        health_release.notify_waiters();
        let reused = sup
            .with_start_timeout(Duration::from_secs(2))
            .ensure_bridge(&spec)
            .await
            .expect("preserved healthy endpoint should be reused");
        assert_eq!(reused.url, format!("http://{addr}"));
        assert!(!spawn_marker.exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn acquire_lock_before_rejects_already_expired_deadline_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-pf-expired-lock-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("expired.lock");

        let err = acquire_lock_before(&lock_path, TokioInstant::now(), Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::TimedOut),
            "expected TimedOut for already-expired deadline, got: {err:?}"
        );
        assert!(
            !lock_path.exists(),
            "expired deadline must not open/create the lock file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
