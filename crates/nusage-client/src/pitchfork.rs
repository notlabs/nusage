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
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::process::Command as AsyncCommand;
use uuid::Uuid;

use crate::Error;
use crate::bridge::BridgeEndpoint;
use crate::jsonrpc::{Framing, Target as RpcTarget};
use crate::mcp::McpTarget;
use crate::ws::WsKey;

const DEFAULT_BRIDGE_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Supervision mode controlled by `NUSAGE_SUPERVISOR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorMode {
    /// Use Pitchfork when its supervisor is running; otherwise fall back to the in-process pool.
    Auto,
    /// Require Pitchfork supervision (fail if Pitchfork is unavailable or not running).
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
    start_timeout: Duration,
}

impl PitchforkSupervisor {
    /// Construct from environment overrides or standard XDG state paths.
    pub fn from_env() -> Self {
        let state_dir = std::env::var_os("NUSAGE_BRIDGE_DIR")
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
            start_timeout: default_bridge_start_timeout(),
        }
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
        Command::new("pitchfork")
            .args(["supervisor", "status"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Non-blocking async check for whether `pitchfork` is installed and its supervisor is running.
    pub async fn is_available_async(&self) -> bool {
        AsyncCommand::new("pitchfork")
            .args(["supervisor", "status"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    }

    /// Resolve whether Pitchfork supervision should be used under `mode`.
    pub fn should_use(&self, mode: SupervisorMode) -> Result<bool, Error> {
        match mode {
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

    /// Ensure a dynamic Pitchfork-supervised bridge daemon is running via `pitchfork run`.
    pub async fn ensure_bridge(&self, spec: &BridgeSpec) -> Result<BridgeEndpoint, Error> {
        let name = spec.daemon_name();
        let ep_file = self.endpoint_file(&name);

        // Lock-free hot path: endpoint file exists and authenticated `/health` returns 200 OK.
        if let Some(ep) = read_endpoint(&ep_file)
            && probe_health(&ep.url, ep.token.as_deref()).await
        {
            return Ok(ep);
        }

        // Cold path: serialize concurrent cold starts for the same daemon via advisory file lock.
        std::fs::create_dir_all(self.endpoints_dir())?;
        std::fs::create_dir_all(self.locks_dir())?;
        let lock_path = self.lock_file(&name);
        let _lock_guard = tokio::task::spawn_blocking(move || acquire_lock(&lock_path))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))??;

        // Re-check after acquiring lock in case a concurrent caller just finished starting it.
        if let Some(ep) = read_endpoint(&ep_file)
            && probe_health(&ep.url, ep.token.as_deref()).await
        {
            return Ok(ep);
        }

        let _ = std::fs::remove_file(&ep_file);
        self.sweep_stopped().await;

        let qualified = format!("{}/{name}", self.namespace);
        let (bridge_argv, headers_file) = self.prepare_bridge_argv(spec, &name, &ep_file)?;

        let mut cmd = AsyncCommand::new("pitchfork");
        if let Some(cwd) = spec.effective_stdio_cwd() {
            cmd.current_dir(cwd);
        }
        let output = match cmd
            .args([
                "run", &qualified, "--force", "--retry", "0", "--delay", "0", "--quiet", "--",
            ])
            .args(&bridge_argv)
            .output()
            .await
        {
            Ok(out) => out,
            Err(e) => {
                if let Some(path) = headers_file {
                    let _ = std::fs::remove_file(path);
                }
                return Err(Error::Io(std::io::Error::new(
                    e.kind(),
                    format!("pitchfork run: {e}"),
                )));
            }
        };
        if !output.status.success() {
            if let Some(path) = headers_file {
                let _ = std::fs::remove_file(path);
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(Error::Io(std::io::Error::other(format!(
                "pitchfork run `{qualified}` failed: {stdout}{stderr}"
            ))));
        }

        // Cross-platform readiness poll directly in Rust (avoids POSIX `test -s` shell command).
        let deadline = Instant::now() + self.start_timeout;
        while Instant::now() < deadline {
            if let Some(ep) = read_endpoint(&ep_file)
                && probe_health(&ep.url, ep.token.as_deref()).await
            {
                return Ok(ep);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if let Some(path) = headers_file {
            let _ = std::fs::remove_file(path);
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
            let ep = read_endpoint(&self.endpoint_file(&entry.name));
            let mut idle_ms = None;
            let mut idle_timeout_ms = ep.as_ref().and_then(|e| e.idle_timeout_ms);
            if entry.status == "running"
                && let Some(ref endpoint) = ep
                && let Some(health) = fetch_health(&endpoint.url, endpoint.token.as_deref()).await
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
            let ep = read_endpoint(&ep_file);
            if let Some(f) = filter {
                let target_matches = ep
                    .as_ref()
                    .is_some_and(|e| e.target.contains(f) || e.url.contains(f));
                if !entry.id.contains(f) && !entry.name.contains(f) && !target_matches {
                    continue;
                }
            }

            let _ = AsyncCommand::new("pitchfork")
                .args(["stop", &entry.id])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            let _ = AsyncCommand::new("pitchfork")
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
                let _ = AsyncCommand::new("pitchfork")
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
        let out = AsyncCommand::new("pitchfork")
            .args(["list", "--json"])
            .output()
            .await
            .map_err(|e| {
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
    ) -> Result<PathBuf, Error> {
        let dir = self.headers_dir();
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = dir.join(format!("{daemon_name}-{}.json", Uuid::new_v4().simple()));
        let bytes = serde_json::to_vec(headers)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(path)
    }

    fn cleanup_headers_files(&self, daemon_name: &str) {
        let prefix = format!("{daemon_name}-");
        let Ok(entries) = std::fs::read_dir(self.headers_dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(&prefix) && name_str.ends_with(".json") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn prepare_bridge_argv(
        &self,
        spec: &BridgeSpec,
        daemon_name: &str,
        ep_file: &Path,
    ) -> Result<(Vec<String>, Option<PathBuf>), Error> {
        let headers_file = match spec.headers() {
            Some(headers) => Some(self.write_headers_file(daemon_name, headers)?),
            None => None,
        };
        let argv = self.bridge_argv(spec, ep_file, headers_file.as_deref());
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

fn acquire_lock(path: &Path) -> Result<std::fs::File, Error> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

fn read_endpoint(path: &Path) -> Option<BridgeEndpoint> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn probe_health(base_url: &str, token: Option<&str>) -> bool {
    fetch_health(base_url, token).await.is_some()
}

async fn fetch_health(base_url: &str, token: Option<&str>) -> Option<serde_json::Value> {
    let mut req = crate::shared_http_client()
        .get(format!("{}/health", base_url.trim_end_matches('/')))
        .timeout(Duration::from_millis(800));
    if let Some(t) = token
        && !t.is_empty()
    {
        req = req.bearer_auth(t);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

fn default_state_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("nusage").join("bridges");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("nusage")
            .join("bridges");
    }
    std::env::temp_dir().join("nusage-bridges")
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
            let hpath = hfile.expect("headers file created");
            assert!(argv.contains(&"--headers-file".to_string()));
            assert!(argv.contains(&hpath.to_string_lossy().into_owned()));

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&hpath).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "headers file must be 0600");
            }
            let parsed: BTreeMap<String, String> =
                serde_json::from_slice(&std::fs::read(&hpath).unwrap()).unwrap();
            assert_eq!(parsed, headers);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
