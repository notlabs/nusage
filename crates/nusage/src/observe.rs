//! Observe one foreground invocation. Each pipe preserves its own ordering.
//! The foreground child handles terminal interrupts. Signal the observer to cancel the group.
//! Output draining after child exit is bounded so detached writers never hang the observer.

use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
    pin::pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nusage_model::{Execution, Framing, ParamKind};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufWriter, Stdout},
    process::Command,
    time::sleep,
};

#[cfg(unix)]
mod terminal;

/// Runtime observation limits and stdio policy.
#[derive(Clone, Copy)]
pub(crate) struct Options {
    pub timeout_ms: Option<u64>,
    pub grace_ms: Option<u64>,
    pub drain_ms: Option<u64>,
    pub stdin_null: bool,
}

impl Options {
    fn grace(self) -> Duration {
        self.grace_ms
            .map(Duration::from_millis)
            .unwrap_or(SIGNAL_GRACE)
    }

    fn drain(self) -> Duration {
        self.drain_ms
            .map(Duration::from_millis)
            .unwrap_or(DRAIN_LIMIT)
    }
}

/// A validated observation target ready to spawn.
pub(crate) enum Prepared {
    Script { target: PathBuf, args: Vec<String> },
    Mise { target: PathBuf, args: Vec<String> },
    BinaryWrapper { bin: String, args: Vec<String> },
    ProtocolWrapper { code: String, pass_stdin: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Script,
    Mise,
    Wrapper,
}

/// Emit a terminal JSONL `finished` event for a pre-spawn validation failure and exit non-zero.
pub(crate) fn validation_failure(message: &str) -> Result<(), String> {
    let event = json!({
        "event": "finished",
        "reason": "validation",
        "exit_code": 1,
        "signal": null,
        "output_incomplete": false,
        "failure": {
            "kind": "validation",
            "message": message,
        }
    });
    let mut line = serde_json::to_vec(&event).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    out.write_all(&line).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    std::process::exit(1);
}

/// Prepare a `.kdl` protocol/HTTP wrapper command for observed execution via Nushell.
///
/// Rebinds the checked explicit CLI arguments against the live environment rather than draft-validation context facts.
pub(crate) fn prepare_protocol_wrapper(
    source: &Path,
    overlays: &[PathBuf],
    mapping: &Path,
    argv: &[String],
    stdin_null: bool,
) -> Result<Prepared, String> {
    let live_facts = crate::SpecContext::default();
    let mut assembled =
        crate::explain::wrapper::model_declarations(source, overlays, Some(mapping), &live_facts)
            .map_err(|e| e.to_string())?;
    let parsed = usage::parse::Parser::new(&assembled.spec)
        .parse(argv)
        .map_err(|e| e.to_string())?;
    assembled
        .apply_route(&parsed.cmds)
        .map_err(|e| e.to_string())?;
    let tree = nusage_model::model_with_context(&assembled, Some(&live_facts))
        .map_err(|e| e.to_string())?;
    let selected = crate::route::command_path(&parsed);
    let command = tree
        .commands
        .iter()
        .find(|candidate| candidate.path == selected)
        .ok_or_else(|| format!("no command for `{selected}`"))?;
    let record =
        crate::interpret::usage_record(command, &parsed, Some(&tree), Some(&assembled.headers))?;
    let module_text =
        crate::generate_with(source, None, overlays, Some(mapping)).map_err(|e| e.to_string())?;
    let module_file = written_wrapper(&tree.bin, &module_text)
        .map_err(|e| format!("cannot cache wrapper: {e}"))?;

    let mut invocation = if command.path.is_root() {
        nusage_nu::word(&tree.bin)
    } else {
        format!(
            "{} {}",
            nusage_nu::word(&tree.bin),
            command
                .path
                .words()
                .iter()
                .map(|w| nusage_nu::word(w))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };

    let flags_val = record.get_data_by_key("flags");
    for param in command.flags.iter().filter(|p| !p.clause) {
        let Some(value) = flags_val
            .as_ref()
            .and_then(|rec| rec.get_data_by_key(&param.key))
        else {
            continue;
        };
        let long = param
            .nushell_long()
            .unwrap_or_else(|| param.usage_name.clone());
        match param.kind {
            ParamKind::Switch => {
                if value.as_bool().unwrap_or(false) {
                    invocation.push_str(&format!(" --{long}"));
                } else if let Some(negate) = &param.negate
                    && param
                        .default
                        .as_ref()
                        .and_then(|v| v.as_bool().ok())
                        .unwrap_or(false)
                {
                    invocation.push_str(&format!(" --{negate}"));
                }
            }
            ParamKind::Count => {
                if let Ok(count) = value.as_int()
                    && count > 0
                {
                    invocation.push_str(&format!(" --{long} ({count})"));
                }
            }
            ParamKind::Repeated => {
                if let Ok(items) = value.as_list()
                    && !items.is_empty()
                {
                    invocation.push_str(&format!(" --{long} ({})", nusage_nu::nuon(&value)));
                }
            }
            ParamKind::Valued => {
                if !value.is_nothing() {
                    invocation.push_str(&format!(" --{long} ({})", nusage_nu::nuon(&value)));
                }
            }
            ParamKind::Required | ParamKind::Optional | ParamKind::Rest => {}
        }
    }

    let args_val = record.get_data_by_key("args");
    let non_rest: Vec<_> = command
        .positionals
        .iter()
        .filter(|p| !p.clause && p.kind != ParamKind::Rest)
        .collect();
    let rest_param = command
        .positionals
        .iter()
        .find(|p| !p.clause && p.kind == ParamKind::Rest);
    let rest_items = rest_param
        .and_then(|p| {
            args_val
                .as_ref()
                .and_then(|rec| rec.get_data_by_key(&p.key))
        })
        .and_then(|v| v.into_list().ok())
        .unwrap_or_default();
    let positional_values: Vec<_> = non_rest
        .iter()
        .map(|p| {
            args_val
                .as_ref()
                .and_then(|rec| rec.get_data_by_key(&p.key))
                .unwrap_or_else(|| nu_protocol::Value::nothing(nu_protocol::Span::unknown()))
        })
        .collect();
    let keep_until = if !rest_items.is_empty() {
        positional_values.len()
    } else {
        positional_values
            .iter()
            .rposition(|v| !v.is_nothing())
            .map_or(0, |idx| idx + 1)
    };
    for value in &positional_values[..keep_until] {
        invocation.push_str(&format!(" ({})", nusage_nu::nuon(value)));
    }
    for item in &rest_items {
        invocation.push_str(&format!(" ({})", nusage_nu::nuon(item)));
    }

    let body_media = match &command.execution {
        Execution::Request(req) => req.body.as_ref().map(|b| b.media.as_str()),
        Execution::Graphql(call) if call.body_var.is_some() => Some("application/json"),
        Execution::Rpc(call) if call.body.is_some() => Some("application/json"),
        Execution::Mcp(call) if call.body.is_some() => Some("application/json"),
        Execution::Grpc(call) if call.body.is_some() => Some("application/json"),
        _ => None,
    };
    let has_stdin = !stdin_null
        && (crate::interpret::stdin_is_stream()
            || (!cfg!(unix) && !std::io::IsTerminal::is_terminal(&io::stdin())));
    let pass_stdin = body_media.is_some() && has_stdin;
    let pipe_prefix = match body_media {
        Some(media) if pass_stdin && media.to_ascii_lowercase().contains("json") => {
            "($in | from json) | "
        }
        Some(_) if pass_stdin => "$in | ",
        _ => "",
    };
    let output_suffix = match command.structured.as_ref().map(|s| s.framing) {
        Some(Framing::Json) => " | to json --raw",
        Some(Framing::Jsonl) => " | each --keep-empty { to json --raw } | str join (char nl)",
        _ => "",
    };
    let code = format!(
        "use {} *\n{pipe_prefix}{invocation}{output_suffix}\n",
        nusage_nu::word(&module_file.to_string_lossy()),
    );
    Ok(Prepared::ProtocolWrapper { code, pass_stdin })
}

fn written_wrapper(bin: &str, text: &str) -> io::Result<PathBuf> {
    let name = crate::common::fnv1a(text.bytes());
    let dir = crate::common::cache_dir()
        .join("nusage")
        .join("wrappers")
        .join(name);
    let stem: String = bin
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if stem.is_empty() { "wrapper" } else { &stem };
    let file = dir.join(format!("{stem}.nu"));
    if std::fs::read_to_string(&file).ok().as_deref() == Some(text) {
        return Ok(file);
    }
    std::fs::create_dir_all(&dir)?;
    let partial = dir.join(format!(".{stem}.{}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &file)?;
    Ok(file)
}

pub(crate) fn run(prepared: Prepared, options: Options) -> Result<(), String> {
    let (mut command, kind) = match prepared {
        Prepared::Script { target, args } => {
            let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            command.arg(target).args(args);
            (command, TargetKind::Script)
        }
        Prepared::Mise { target, args } => {
            let mut command = Command::new("mise");
            command.arg("run").arg(target).args(args);
            (command, TargetKind::Mise)
        }
        Prepared::BinaryWrapper { bin, args } => {
            let mut command = Command::new(bin);
            command.args(args);
            (command, TargetKind::Wrapper)
        }
        Prepared::ProtocolWrapper { code, pass_stdin } => {
            let mut command = Command::new(crate::nu::real_nu());
            command.arg("-n");
            if pass_stdin {
                command.arg("--stdin");
            }
            command.arg("-c").arg(code);
            (command, TargetKind::Wrapper)
        }
    };
    command
        .stdin(if options.stdin_null {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let code = observe(command.into(), options, kind).map_err(|e| e.to_string())?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Cancellation {
    Interrupt,
    Terminate,
    #[cfg(unix)]
    Hangup,
    Timeout,
}

const SIGNAL_GRACE: Duration = Duration::from_millis(250);
const DRAIN_LIMIT: Duration = Duration::from_millis(250);
#[cfg(unix)]
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(15);
#[cfg(unix)]
const POST_KILL_DRAIN_LIMIT: Duration = Duration::from_millis(500);
const STDERR_TAIL_MAX_BYTES: usize = 1024 * 1024;

/// Bounded tracker for trailing stderr bytes.
///
/// Distinguishes a `#!/usr/bin/env nus` typed-error `Err` envelope (single-line or multiline JSON/NUON) from an ordinary `exit 3` without buffering unbounded stderr in memory.
struct StderrTail {
    tail: Vec<u8>,
    current_prefix: Vec<u8>,
    current_len: usize,
    current_has_non_ws: bool,
    last_line_prefix: Vec<u8>,
    last_line_overflow: bool,
}

const TYPED_ERROR_PREFIX_CAPTURE: usize = 64;
const MAX_ENVELOPE_PARSE_ATTEMPTS: usize = 32;

impl StderrTail {
    fn new() -> Self {
        Self {
            tail: Vec::new(),
            current_prefix: Vec::new(),
            current_len: 0,
            current_has_non_ws: false,
            last_line_prefix: Vec::new(),
            last_line_overflow: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= STDERR_TAIL_MAX_BYTES {
            self.tail.clear();
            self.tail
                .extend_from_slice(&bytes[bytes.len() - STDERR_TAIL_MAX_BYTES..]);
        } else {
            let overflow = self
                .tail
                .len()
                .saturating_add(bytes.len())
                .saturating_sub(STDERR_TAIL_MAX_BYTES);
            if overflow > 0 {
                self.tail.drain(..overflow);
            }
            self.tail.extend_from_slice(bytes);
        }

        for &byte in bytes {
            if byte == b'\n' {
                self.finish_line();
            } else {
                self.current_len = self.current_len.saturating_add(1);
                if !self.current_has_non_ws && !byte.is_ascii_whitespace() {
                    self.current_has_non_ws = true;
                }
                if self.current_has_non_ws && self.current_prefix.len() < TYPED_ERROR_PREFIX_CAPTURE
                {
                    self.current_prefix.push(byte);
                }
            }
        }
    }

    fn finish_line(&mut self) {
        if self.current_has_non_ws {
            self.last_line_prefix.clear();
            self.last_line_prefix
                .extend_from_slice(&self.current_prefix);
            self.last_line_overflow = self.current_len > STDERR_TAIL_MAX_BYTES;
        }
        self.current_prefix.clear();
        self.current_len = 0;
        self.current_has_non_ws = false;
    }

    fn is_typed_error_envelope(&self) -> bool {
        let Some(last_non_ws) = self.tail.iter().rposition(|b| !b.is_ascii_whitespace()) else {
            return false;
        };
        let end = last_non_ws + 1;
        if self.tail[last_non_ws] != b'}' {
            return false;
        }

        // Walk backward across candidate line starts inside the bounded byte tail so multiline
        // NUON/JSON envelopes (e.g. strings containing literal newlines) and arbitrary preceding
        // stderr lines (including invalid UTF-8 diagnostics) are handled cleanly.
        let mut attempts = 0usize;
        let mut cursor = end;
        loop {
            let line_start = self.tail[..cursor]
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |nl| nl + 1);
            let trimmed_start = self.tail[line_start..end]
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .map_or(end, |off| line_start + off);
            if trimmed_start < end && self.tail[trimmed_start] == b'{' {
                let first_line_end = self.tail[trimmed_start..end]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(end, |off| trimmed_start + off);
                if let Ok(first_line) =
                    std::str::from_utf8(&self.tail[trimmed_start..first_line_end])
                    && is_typed_error_header(first_line)
                {
                    if let Ok(candidate) = std::str::from_utf8(&self.tail[trimmed_start..end])
                        && (is_typed_error_json(candidate) || is_typed_error_nuon(candidate))
                    {
                        return true;
                    }
                    attempts += 1;
                    if attempts >= MAX_ENVELOPE_PARSE_ATTEMPTS {
                        break;
                    }
                }
            }
            if line_start == 0 {
                break;
            }
            cursor = line_start - 1;
        }

        // Fallback when a single envelope line itself exceeded `STDERR_TAIL_MAX_BYTES`.
        let (prefix, overflow) = if self.current_has_non_ws {
            (
                self.current_prefix.as_slice(),
                self.current_len > STDERR_TAIL_MAX_BYTES,
            )
        } else {
            (self.last_line_prefix.as_slice(), self.last_line_overflow)
        };
        overflow
            && std::str::from_utf8(prefix)
                .ok()
                .is_some_and(is_typed_error_prefix)
    }
}

fn is_typed_error_header(first_line: &str) -> bool {
    first_line.starts_with(r#"{"_tag":"Err""#)
        || first_line.starts_with(r#"{"_tag": "Err""#)
        || first_line.starts_with("{_tag: Err")
        || first_line.starts_with(r#"{_tag: "Err""#)
}

fn is_typed_error_prefix(trimmed: &str) -> bool {
    trimmed.starts_with(r#"{"_tag":"Err","error":{"_tag":"#)
        || trimmed.starts_with(r#"{"_tag": "Err", "error": {"_tag":"#)
        || trimmed.starts_with("{_tag: Err, error: {_tag:")
        || trimmed.starts_with(r#"{_tag: "Err", error: {_tag:"#)
}

fn is_typed_error_json(trimmed: &str) -> bool {
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    if root.len() != 2 || root.get("_tag").and_then(Value::as_str) != Some("Err") {
        return false;
    }
    let Some(Value::Object(err)) = root.get("error") else {
        return false;
    };
    err.len() == 2
        && err
            .get("_tag")
            .and_then(Value::as_str)
            .is_some_and(|tag| !tag.is_empty())
        && err.contains_key("data")
}

fn is_typed_error_nuon(trimmed: &str) -> bool {
    let Ok(val) = nuon::from_nuon(trimmed, None) else {
        return false;
    };
    let Ok(root) = val.as_record() else {
        return false;
    };
    if root.len() != 2 || root.get("_tag").and_then(|v| v.as_str().ok()) != Some("Err") {
        return false;
    }
    let Some(err) = root.get("error").and_then(|v| v.as_record().ok()) else {
        return false;
    };
    err.len() == 2
        && err
            .get("_tag")
            .and_then(|v| v.as_str().ok())
            .is_some_and(|tag| !tag.is_empty())
        && err.get("data").is_some()
}

#[cfg(unix)]
struct GroupWatcher(tokio::signal::unix::Signal);

#[cfg(unix)]
impl GroupWatcher {
    fn new() -> io::Result<Self> {
        Ok(Self(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::child(),
        )?))
    }

    async fn recv(&mut self) {
        let _ = self.0.recv().await;
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_pgrp(stat: &[u8]) -> Option<(char, i32)> {
    // Per proc(5), field 2 (`comm`) is enclosed in `(...)` and can contain spaces,
    // literal `)`, newlines, or truncated invalid UTF-8 bytes; find the LAST `)`.
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(stat.get(close + 1..)?).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = match fields.next()?.as_bytes() {
        [byte] if byte.is_ascii() => *byte as char,
        _ => return None,
    };
    let _ppid: i32 = fields.next()?.parse().ok()?;
    let pgrp: i32 = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
fn is_transient_proc_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
        || err.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
}

/// Check `proc_root` (`/proc`) for any live (non-zombie, non-dead) member of `target` PGID other than `target` itself.
///
/// Returns `Some(true)` if a live non-leader member is observed, `Some(false)` only when every live numeric PID entry was read and parsed cleanly with no match, and `None` (inconclusive) on any non-transient enumeration, read, or parse failure.
#[cfg(target_os = "linux")]
fn linux_group_has_live_members_in(proc_root: &Path, target: i32) -> Option<bool> {
    let entries = std::fs::read_dir(proc_root).ok()?;
    let mut inconclusive = false;
    for entry in entries {
        let Ok(entry) = entry else {
            inconclusive = true;
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<i32>() else {
            inconclusive = true;
            continue;
        };
        if pid == target {
            continue;
        }
        match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => match parse_proc_stat_pgrp(&stat) {
                Some((state, pgrp)) => {
                    if pgrp == target && !matches!(state, 'Z' | 'X' | 'x') {
                        return Some(true);
                    }
                }
                None => inconclusive = true,
            },
            Err(err) if is_transient_proc_error(&err) => continue,
            Err(_) => inconclusive = true,
        }
    }
    (!inconclusive).then_some(false)
}

#[cfg(target_os = "linux")]
fn unix_group_has_live_members_excluding(pgid: nix::unistd::Pid) -> Option<bool> {
    linux_group_has_live_members_in(Path::new("/proc"), pgid.as_raw())
}

#[cfg(target_os = "macos")]
fn unix_group_has_live_members_excluding(pgid: nix::unistd::Pid) -> Option<bool> {
    use libproc::bsd_info::BSDInfo;
    use libproc::proc_pid::pidinfo;
    use libproc::processes::{ProcFilter, pids_by_type};

    const SZOMB: u32 = 5;
    let Ok(target) = u32::try_from(pgid.as_raw()) else {
        return None;
    };
    let pids = pids_by_type(ProcFilter::ByProgramGroup { pgrpid: target }).ok()?;
    let mut inconclusive = false;
    for pid in pids {
        if pid == 0 || pid == target {
            continue;
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            inconclusive = true;
            continue;
        };
        match pidinfo::<BSDInfo>(raw_pid, 0) {
            Ok(info) => {
                if info.pbi_status != SZOMB {
                    return Some(true);
                }
            }
            Err(_) => {
                if nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw_pid), None)
                    == Err(nix::errno::Errno::ESRCH)
                {
                    continue;
                }
                inconclusive = true;
            }
        }
    }
    (!inconclusive).then_some(false)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_group_has_live_members_excluding(_pgid: nix::unistd::Pid) -> Option<bool> {
    None
}

#[cfg(all(
    unix,
    not(any(
        target_os = "cygwin",
        target_os = "horizon",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi"
    ))
))]
fn unix_leader_terminated(pgid: nix::unistd::Pid) -> io::Result<bool> {
    use rustix::io::Errno;
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

    let Some(pid) = Pid::from_raw(pgid.as_raw()) else {
        return Ok(true);
    };
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), flags) {
            Ok(None) => return Ok(false),
            Ok(Some(status)) => {
                return Ok(status.exited() || status.killed() || status.dumped());
            }
            Err(Errno::INTR) => continue,
            Err(Errno::CHILD) => return Ok(true),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

/// Ownership state pinning a Unix PGID until the leader child is reaped.
///
/// While `pgid` is `Some`, the leader has not been reaped (alive or zombie), so the kernel cannot recycle the PGID to an unrelated process group.
/// Calling [`Self::mark_reaped`] clears `pgid` atomically and structurally disables all subsequent group signals.
#[cfg(unix)]
struct GroupPin {
    pgid: Option<nix::unistd::Pid>,
    leader_exited: bool,
    reaped: Option<ExitStatus>,
}

#[cfg(unix)]
impl GroupPin {
    fn new(pgid: Option<nix::unistd::Pid>) -> Self {
        Self {
            pgid,
            leader_exited: false,
            reaped: None,
        }
    }

    fn pinned_pgid(&self) -> Option<nix::unistd::Pid> {
        self.pgid
    }

    fn leader_exited(&self) -> bool {
        self.leader_exited || self.reaped.is_some()
    }

    fn mark_leader_exited(&mut self) {
        self.leader_exited = true;
    }

    fn mark_reaped(&mut self, status: ExitStatus) -> ExitStatus {
        self.pgid = None;
        self.leader_exited = true;
        self.reaped = Some(status);
        status
    }

    fn reaped_status(&self) -> Option<ExitStatus> {
        self.reaped
    }

    fn dispatch_signal<E>(
        &self,
        dispatch: impl FnOnce(nix::unistd::Pid) -> Result<(), E>,
    ) -> Result<bool, E> {
        let Some(pgid) = self.pgid else {
            return Ok(false);
        };
        dispatch(pgid)?;
        Ok(true)
    }
}

/// Process supervisor owning the spawned child wrapper and enforcing platform lifecycle invariants.
///
/// On Unix, keeps the leader child unreaped (alive or zombie) until the final possible `killpg` completes so PGID reuse is structurally impossible.
/// On Windows, separates leader-exit observation (`inner_mut().wait()`) from Job Object wait (`wait()`) so normal completion with background descendants never hangs.
struct ObservedProcess {
    child: Box<dyn ChildWrapper>,
    #[cfg(unix)]
    pin: GroupPin,
}

impl ObservedProcess {
    fn new(child: Box<dyn ChildWrapper>) -> Self {
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .map(nix::unistd::Pid::from_raw);
        Self {
            child,
            #[cfg(unix)]
            pin: GroupPin::new(pgid),
        }
    }

    fn id(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            self.pin
                .pinned_pgid()
                .map(|pgid| pgid.as_raw() as u32)
                .or_else(|| self.child.id())
        }
        #[cfg(not(unix))]
        {
            self.child.id()
        }
    }

    fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout().take()
    }

    fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr().take()
    }

    #[cfg(unix)]
    fn pinned_pgid(&self) -> Option<nix::unistd::Pid> {
        self.pin.pinned_pgid()
    }

    #[cfg(unix)]
    fn leader_exited(&self) -> bool {
        self.pin.leader_exited()
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) -> io::Result<bool> {
        self.pin
            .dispatch_signal(|pgid| nix::sys::signal::killpg(pgid, signal).map_err(io::Error::from))
    }

    #[cfg(unix)]
    fn poll_leader_exited(&mut self) -> io::Result<bool> {
        if self.pin.leader_exited() {
            return Ok(true);
        }
        let Some(pgid) = self.pin.pinned_pgid() else {
            return Ok(true);
        };
        #[cfg(not(any(
            target_os = "cygwin",
            target_os = "horizon",
            target_os = "openbsd",
            target_os = "redox",
            target_os = "wasi"
        )))]
        {
            if unix_leader_terminated(pgid)? {
                self.pin.mark_leader_exited();
                return Ok(true);
            }
            Ok(false)
        }
        #[cfg(any(
            target_os = "cygwin",
            target_os = "horizon",
            target_os = "openbsd",
            target_os = "redox",
            target_os = "wasi"
        ))]
        {
            let _ = pgid;
            if let Some(status) = self.child.try_wait()? {
                self.pin.mark_reaped(status);
                return Ok(true);
            }
            Ok(false)
        }
    }

    #[cfg(unix)]
    fn has_live_descendants(&self) -> Option<bool> {
        let Some(pgid) = self.pin.pinned_pgid() else {
            return Some(false);
        };
        unix_group_has_live_members_excluding(pgid)
    }

    #[cfg(unix)]
    async fn wait_group_drain(&self) {
        if self.pin.pinned_pgid().is_none() {
            return;
        }
        let deadline = tokio::time::Instant::now() + POST_KILL_DRAIN_LIMIT;
        while tokio::time::Instant::now() < deadline {
            if self.has_live_descendants() == Some(false) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.pin.reaped_status() {
            return Ok(status);
        }
        let status = self.child.wait().await?;
        Ok(self.pin.mark_reaped(status))
    }

    #[cfg(unix)]
    async fn kill_group_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.pin.reaped_status() {
            return Ok(status);
        }
        // Leader is still unreaped (alive or zombie), pinning PGID against reuse.
        match self.signal_group(nix::sys::signal::Signal::SIGKILL) {
            Ok(_) => {}
            Err(err) if err.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32) => {}
            Err(err) => {
                if !self.poll_leader_exited()? {
                    return Err(err);
                }
            }
        }
        self.wait_group_drain().await;
        self.reap().await
    }

    #[cfg(windows)]
    async fn wait_leader(&mut self) -> io::Result<ExitStatus> {
        // Await only the underlying Tokio `Child` (the leader), not `JobObjectChild::wait`,
        // so normal completion with a background descendant starts the drain timer immediately.
        self.child.inner_mut().wait().await
    }

    #[cfg(all(not(unix), not(windows)))]
    async fn wait_leader(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    #[cfg(not(unix))]
    async fn wait_job(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    #[cfg(windows)]
    fn send_ctrl_break(&self) -> bool {
        self.child.id().is_some_and(send_windows_ctrl_break)
    }

    #[cfg(not(unix))]
    async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        // The group/job can disappear between the cancellation request and termination.
        // Only ignore a failed kill if the child/job has actually exited.
        if let Err(error) = self.child.start_kill() {
            return self.child.try_wait()?.ok_or(error);
        }
        self.child.wait().await
    }
}

#[cfg(windows)]
fn send_windows_ctrl_break(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    uucore::process::sys::generate_console_ctrl_event(
        uucore::windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
        pid,
    )
    .is_ok()
}

/// Buffered JSONL event writer that reuses one `tokio::io::Stdout` handle and line buffer.
struct EventSink {
    writer: BufWriter<Stdout>,
    line: Vec<u8>,
}

impl EventSink {
    fn new() -> Self {
        Self {
            writer: BufWriter::with_capacity(16 * 1024, tokio::io::stdout()),
            line: Vec::with_capacity(16 * 1024),
        }
    }

    async fn emit(mut self, event: Value) -> io::Result<Self> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, &event)?;
        self.line.push(b'\n');
        self.writer.write_all(&self.line).await?;
        self.writer.flush().await?;
        Ok(self)
    }
}

/// Register handlers before spawning so a supervisor can cancel on the started event.
fn cancellation(timeout_ms: Option<u64>) -> io::Result<impl Future<Output = Cancellation>> {
    #[cfg(unix)]
    let (mut interrupt, mut terminate, mut hangup) = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        )
    };
    #[cfg(windows)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::windows::{ctrl_break, ctrl_c};
        (ctrl_c()?, ctrl_break()?)
    };
    Ok(async move {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = interrupt.recv() => Cancellation::Interrupt,
                _ = terminate.recv() => Cancellation::Terminate,
                _ = hangup.recv() => Cancellation::Hangup,
                _ = sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                    if timeout_ms.is_some() => Cancellation::Timeout,
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = interrupt.recv() => Cancellation::Interrupt,
                _ = terminate.recv() => Cancellation::Terminate,
                _ = sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                    if timeout_ms.is_some() => Cancellation::Timeout,
            }
        }
    })
}

#[tokio::main(flavor = "current_thread")]
async fn observe(mut command: CommandWrap, options: Options, kind: TargetKind) -> io::Result<i32> {
    let cancel = cancellation(options.timeout_ms)?;
    #[cfg(unix)]
    let watcher = GroupWatcher::new()?;
    command.wrap(KillOnDrop);
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        command.wrap(process_wrap::tokio::CreationFlags(
            uucore::windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        ));
        command.wrap(process_wrap::tokio::JobObject);
    }
    let sink = EventSink::new();
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(sink, "spawn", error).await,
    };
    let mut proc = ObservedProcess::new(child);
    match forward(
        &mut proc,
        #[cfg(unix)]
        watcher,
        cancel,
        options,
        sink,
    )
    .await
    {
        Ok((sink, status, cancelled, incomplete, typed_error_envelope)) => {
            finish(
                sink,
                status,
                cancelled,
                incomplete,
                kind,
                typed_error_envelope,
            )
            .await
        }
        Err(error) => {
            // A failed reader or event sink must not orphan the workload.
            // On Unix, `kill_group_and_reap` signals only while the leader pins PGID and
            // is a guaranteed no-op if the leader was already reaped.
            #[cfg(unix)]
            let _ = proc.kill_group_and_reap().await;
            #[cfg(not(unix))]
            let _ = proc.kill_and_wait().await;
            failed(EventSink::new(), "observe", error).await
        }
    }
}

async fn failed(sink: EventSink, kind: &str, error: io::Error) -> io::Result<i32> {
    let _ = sink
        .emit(json!({
            "event": "finished",
            "reason": kind,
            "exit_code": 1,
            "signal": null,
            "output_incomplete": false,
            "failure": {
                "kind": kind,
                "message": error.to_string(),
                "os_code": error.raw_os_error(),
            }
        }))
        .await?;
    Ok(1)
}

enum Lifecycle {
    Running,
    /// On Unix, leader exited normally and stays unreaped (pinning PGID) while output drains.
    #[cfg(unix)]
    Draining,
    Cancelling,
    Stopped(ExitStatus),
}

async fn forward(
    proc: &mut ObservedProcess,
    #[cfg(unix)] mut watcher: GroupWatcher,
    cancel: impl Future<Output = Cancellation>,
    options: Options,
    sink: EventSink,
) -> io::Result<(EventSink, ExitStatus, Option<Cancellation>, bool, bool)> {
    #[cfg(unix)]
    let mut terminal = if options.stdin_null {
        None
    } else {
        terminal::give_to(proc.pinned_pgid())?
    };
    let mut stdout = proc.take_stdout().expect("piped stdout");
    let mut stderr = proc.take_stderr().expect("piped stderr");
    // Keep at most one write in flight. Backpressure pauses both reads, but
    // the same write stays pinned while we supervise and reap the group.
    let mut sink_slot: Option<EventSink> = None;
    let mut write = pin!(sink.emit(json!({"event": "started", "pid": proc.id()})));
    let mut writing = true;
    let mut cancel = pin!(cancel);
    let mut cancelled = None;
    let mut lifecycle = Lifecycle::Running;
    let mut grace_deadline = pin!(sleep(Duration::ZERO));
    let mut drain_deadline = pin!(sleep(Duration::ZERO));
    #[cfg(unix)]
    let mut group_poll = pin!(sleep(Duration::ZERO));
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);
    let mut stderr_tail = StderrTail::new();

    let status = loop {
        let drained = !out_open && !err_open;
        #[cfg(unix)]
        match lifecycle {
            Lifecycle::Running => {
                if proc.poll_leader_exited()? {
                    terminal = None;
                    if drained {
                        break proc.reap().await?;
                    }
                    lifecycle = Lifecycle::Draining;
                    drain_deadline.set(sleep(options.drain()));
                }
            }
            Lifecycle::Draining => {
                if drained {
                    break proc.reap().await?;
                }
            }
            Lifecycle::Cancelling => {
                if !proc.leader_exited() && proc.poll_leader_exited()? {
                    terminal = None;
                }
                if proc.leader_exited() && proc.has_live_descendants() == Some(false) {
                    let status = proc.reap().await?;
                    terminal = None;
                    if drained {
                        break status;
                    }
                    lifecycle = Lifecycle::Stopped(status);
                    drain_deadline.set(sleep(options.drain()));
                }
            }
            Lifecycle::Stopped(status) if drained => break status,
            Lifecycle::Stopped(_) => {}
        }
        #[cfg(not(unix))]
        if drained && let Lifecycle::Stopped(status) = lifecycle {
            break status;
        }

        let grace_active = matches!(lifecycle, Lifecycle::Cancelling);
        #[cfg(unix)]
        let drain_active =
            matches!(lifecycle, Lifecycle::Draining | Lifecycle::Stopped(_)) && !drained;
        #[cfg(not(unix))]
        let drain_active = matches!(lifecycle, Lifecycle::Stopped(_)) && !drained;
        #[cfg(unix)]
        let watch_sigchld = matches!(lifecycle, Lifecycle::Running | Lifecycle::Cancelling);
        #[cfg(unix)]
        let poll_group = matches!(lifecycle, Lifecycle::Cancelling);
        #[cfg(not(unix))]
        let wait_for_child = matches!(lifecycle, Lifecycle::Running | Lifecycle::Cancelling);
        #[cfg(not(unix))]
        let wait_job = matches!(lifecycle, Lifecycle::Cancelling);

        #[cfg(unix)]
        let (event, bytes, total) = tokio::select! {
            reason = &mut cancel, if matches!(lifecycle, Lifecycle::Running) => {
                cancelled = Some(reason);
                let signal = match reason {
                    Cancellation::Interrupt => nix::sys::signal::Signal::SIGINT,
                    Cancellation::Terminate | Cancellation::Timeout => {
                        nix::sys::signal::Signal::SIGTERM
                    }
                    Cancellation::Hangup => nix::sys::signal::Signal::SIGHUP,
                };
                let delay = if proc.signal_group(signal).unwrap_or(false) {
                    options.grace()
                } else {
                    Duration::ZERO
                };
                lifecycle = Lifecycle::Cancelling;
                grace_deadline.set(sleep(delay));
                group_poll.set(sleep(GROUP_POLL_INTERVAL));
                continue;
            }
            _ = watcher.recv(), if watch_sigchld => {
                continue;
            }
            _ = &mut group_poll, if poll_group => {
                group_poll.set(sleep(GROUP_POLL_INTERVAL));
                continue;
            }
            _ = &mut grace_deadline, if grace_active => {
                let status = proc.kill_group_and_reap().await?;
                terminal = None;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            _ = &mut drain_deadline, if drain_active => {
                match lifecycle {
                    Lifecycle::Draining => {
                        // A detached writer still holds stdout or stderr open past the drain limit.
                        // Reap now (releasing the PGID pin) before finishing any in-flight write.
                        let status = proc.reap().await?;
                        break status;
                    }
                    Lifecycle::Stopped(status) => break status,
                    _ => continue,
                }
            }
            done = &mut write, if writing => {
                sink_slot = Some(done?);
                writing = false;
                continue;
            }
            n = stdout.read(&mut out), if out_open && !writing => {
                let n = n?;
                out_open = n != 0;
                ("stdout", &out[..n], &mut stdout_bytes)
            },
            n = stderr.read(&mut err), if err_open && !writing => {
                let n = n?;
                err_open = n != 0;
                if n != 0 {
                    stderr_tail.push(&err[..n]);
                }
                ("stderr", &err[..n], &mut stderr_bytes)
            },
        };

        #[cfg(not(unix))]
        let (event, bytes, total) = tokio::select! {
            status = async {
                if wait_job {
                    proc.wait_job().await
                } else {
                    proc.wait_leader().await
                }
            }, if wait_for_child => {
                let status = status?;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            reason = &mut cancel, if matches!(lifecycle, Lifecycle::Running) => {
                cancelled = Some(reason);
                lifecycle = Lifecycle::Cancelling;
                #[cfg(windows)]
                let delay = if proc.send_ctrl_break() {
                    options.grace()
                } else {
                    Duration::ZERO
                };
                #[cfg(not(windows))]
                let delay = Duration::ZERO;
                grace_deadline.set(sleep(delay));
                continue;
            }
            _ = &mut grace_deadline, if grace_active => {
                let status = proc.kill_and_wait().await?;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            _ = &mut drain_deadline, if drain_active => {
                if let Lifecycle::Stopped(status) = lifecycle {
                    // A detached writer still holds stdout or stderr open past the drain limit.
                    break status;
                }
                continue;
            }
            done = &mut write, if writing => {
                sink_slot = Some(done?);
                writing = false;
                continue;
            }
            n = stdout.read(&mut out), if out_open && !writing => {
                let n = n?;
                out_open = n != 0;
                ("stdout", &out[..n], &mut stdout_bytes)
            },
            n = stderr.read(&mut err), if err_open && !writing => {
                let n = n?;
                err_open = n != 0;
                if n != 0 {
                    stderr_tail.push(&err[..n]);
                }
                ("stderr", &err[..n], &mut stderr_bytes)
            },
        };

        if !bytes.is_empty() {
            *total += bytes.len() as u64;
            let current = sink_slot.take().expect("sink available when not writing");
            write.set(current.emit(json!({
                "event": event, "base64": STANDARD.encode(bytes), "bytes": *total
            })));
            writing = true;
        }
    };
    #[cfg(unix)]
    drop(terminal);
    // A drain timeout may leave part of a line in the pipe. Finish that
    // line before the terminal event, after the child has been stopped.
    let sink = if writing {
        write.await?
    } else {
        sink_slot.take().expect("sink available")
    };
    Ok((
        sink,
        status,
        cancelled,
        out_open || err_open,
        stderr_tail.is_typed_error_envelope(),
    ))
}

async fn finish(
    sink: EventSink,
    status: ExitStatus,
    cancelled: Option<Cancellation>,
    incomplete: bool,
    kind: TargetKind,
    typed_error_envelope: bool,
) -> io::Result<i32> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let raw_code = status.code().unwrap_or(1);
    let is_typed_error = cancelled.is_none()
        && signal.is_none()
        && matches!(kind, TargetKind::Script | TargetKind::Mise)
        && raw_code == crate::script_contract::TYPED_ERROR_EXIT_CODE
        && typed_error_envelope;
    let (reason, exit_code) = match (cancelled, signal) {
        (Some(Cancellation::Interrupt), _) => ("interrupt", 130),
        (Some(Cancellation::Terminate), _) => ("terminate", 143),
        #[cfg(unix)]
        (Some(Cancellation::Hangup), _) => ("hangup", 129),
        (Some(Cancellation::Timeout), _) => ("timeout", 124),
        (None, Some(number)) => ("signal", 128 + number),
        (None, None) if is_typed_error => ("typed_error", raw_code),
        (None, None) => ("exited", raw_code),
    };
    let failure = if cancelled.is_some() {
        Some(json!({"kind": "cancelled", "reason": reason, "output_incomplete": incomplete}))
    } else if let Some(number) = signal {
        Some(json!({"kind": "signal", "signal": number}))
    } else if is_typed_error {
        Some(json!({"kind": "typed_error", "code": exit_code}))
    } else if exit_code != 0 {
        Some(json!({"kind": "exit", "code": exit_code}))
    } else {
        None
    };
    let _ = sink
        .emit(json!({
            "event": "finished",
            "exit_code": exit_code,
            "signal": signal,
            "reason": reason,
            "output_incomplete": incomplete,
            "failure": failure,
        }))
        .await?;
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_grace_honors_explicit_or_default_duration() {
        let default_opts = Options {
            timeout_ms: None,
            grace_ms: None,
            drain_ms: None,
            stdin_null: false,
        };
        assert_eq!(default_opts.grace(), SIGNAL_GRACE);
        let custom_opts = Options {
            grace_ms: Some(75),
            ..default_opts
        };
        assert_eq!(custom_opts.grace(), Duration::from_millis(75));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_parser_handles_spaces_parentheses_non_utf8_and_states() {
        assert_eq!(
            parse_proc_stat_pgrp(b"1234 (my ) weird (cmd) S 1000 1234 1234 0 -1"),
            Some(('S', 1234))
        );
        // 15-byte truncated `aaaaaaaaaaaaaaé` (`0xc3` orphaned UTF-8 lead byte in comm).
        assert_eq!(
            parse_proc_stat_pgrp(b"4321 (aaaaaaaaaaaaaa\xc3) S 1000 5600 5600 0 -1\n"),
            Some(('S', 5600))
        );
        // Both literal `)` and invalid UTF-8 inside `comm`.
        assert_eq!(
            parse_proc_stat_pgrp(b"4322 (bad)\xc3\xff) R 1 5600 5600 0 -1\n"),
            Some(('R', 5600))
        );
        assert_eq!(
            parse_proc_stat_pgrp(b"5678 (sleep) Z 1 5600 5600 0 -1"),
            Some(('Z', 5600))
        );
        assert_eq!(parse_proc_stat_pgrp(b"malformed"), None);
        assert_eq!(parse_proc_stat_pgrp(b"1234 (cmd) S not_a_ppid 5600"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_scan_handles_non_utf8_and_fails_closed_on_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Missing /proc root -> inconclusive (None), never Some(false).
        assert_eq!(
            linux_group_has_live_members_in(&root.join("nonexistent"), 5600),
            None
        );

        // Non-PID entries, leader itself, zombie in group, and unrelated live process -> Some(false).
        std::fs::create_dir(root.join("self")).unwrap();
        std::fs::create_dir(root.join("5600")).unwrap();
        std::fs::write(
            root.join("5600/stat"),
            b"5600 (leader) S 1 5600 5600 0 -1\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("5601")).unwrap();
        std::fs::write(
            root.join("5601/stat"),
            b"5601 (zombie) Z 5600 5600 5600 0 -1\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("9999")).unwrap();
        std::fs::write(root.join("9999/stat"), b"9999 (other) S 1 9999 9999 0 -1\n").unwrap();
        // Transient exit: PID dir without `stat` (`NotFound`) is skipped cleanly.
        std::fs::create_dir(root.join("7777")).unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), Some(false));

        // Malformed stat on a live PID fails closed -> None (never Some(false)).
        std::fs::create_dir(root.join("8888")).unwrap();
        std::fs::write(root.join("8888/stat"), b"corrupt").unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), None);
        std::fs::remove_dir_all(root.join("8888")).unwrap();

        // Live descendant with invalid-UTF-8 comm in target group -> Some(true).
        std::fs::create_dir(root.join("5602")).unwrap();
        std::fs::write(
            root.join("5602/stat"),
            b"5602 (aaaaaaaaaaaaaa\xc3) S 1 5600 5600 0 -1\n",
        )
        .unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn group_pin_disables_signal_dispatch_once_reaped() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut pin = GroupPin::new(Some(nix::unistd::Pid::from_raw(4242)));
        let calls = AtomicUsize::new(0);
        assert_eq!(pin.pinned_pgid(), Some(nix::unistd::Pid::from_raw(4242)));
        assert!(!pin.leader_exited());

        // Signals dispatch while leader is alive.
        let sent = pin
            .dispatch_signal::<()>(|pgid| {
                assert_eq!(pgid, nix::unistd::Pid::from_raw(4242));
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(sent);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Observing leader exit via NOWAIT keeps the PGID pinned for escalation.
        pin.mark_leader_exited();
        assert!(pin.leader_exited());
        assert_eq!(pin.pinned_pgid(), Some(nix::unistd::Pid::from_raw(4242)));
        let sent_while_zombie = pin
            .dispatch_signal::<()>(|_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(sent_while_zombie);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Reaping clears the PGID and structurally blocks all further group signals.
        let status = ExitStatus::from_raw(0);
        assert_eq!(pin.mark_reaped(status), status);
        assert_eq!(pin.pinned_pgid(), None);
        assert_eq!(pin.reaped_status(), Some(status));
        let sent_after_reap = pin
            .dispatch_signal::<()>(|_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!sent_after_reap);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observed_process_unpins_pgid_after_reap() {
        let mut command: CommandWrap = Command::new("true").into();
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        let child = command.spawn().unwrap();
        let mut proc = ObservedProcess::new(child);
        assert!(proc.pinned_pgid().is_some());

        let status = proc.reap().await.unwrap();
        assert!(status.success());
        assert_eq!(proc.pinned_pgid(), None);
        assert!(
            !proc
                .signal_group(nix::sys::signal::Signal::SIGKILL)
                .unwrap()
        );
        assert_eq!(proc.kill_group_and_reap().await.unwrap(), status);
    }

    #[test]
    fn stderr_tail_distinguishes_typed_error_envelopes_from_plain_exit_3() {
        let mut json_env = StderrTail::new();
        json_env.push(b"debug warning\n");
        json_env.push(br#"{"_tag":"Err","error":{"_tag":"NotFound","data":{"id":7}}}"#);
        json_env.push(b"\n\n");
        assert!(json_env.is_typed_error_envelope());

        let mut nuon_env = StderrTail::new();
        nuon_env.push(b"{_tag: Err, error: {_tag: Empty, data: null}}\n");
        assert!(nuon_env.is_typed_error_envelope());

        // Multiline NUON string (Nu 0.117 preserves literal newlines inside `to nuon` strings).
        let mut multiline_nuon = StderrTail::new();
        multiline_nuon.push(b"diagnostic note\n");
        multiline_nuon.push(b"{_tag: Err, error: {_tag: Fail, data: \"one\ntwo\"}}\n");
        assert!(multiline_nuon.is_typed_error_envelope());

        // Multiline NUON preceded by invalid UTF-8 bytes and containing an inner `{_tag: ...}` line.
        let mut tricky_nuon = StderrTail::new();
        tricky_nuon.push(b"bad bytes: \xff\xfe\n");
        tricky_nuon
            .push(b"{_tag: Err, error: {_tag: Fail, data: \"one\n{_tag: Err, bogus}\ntwo\"}}\n");
        assert!(tricky_nuon.is_typed_error_envelope());

        let mut plain = StderrTail::new();
        plain.push(b"ordinary error message\n");
        assert!(!plain.is_typed_error_envelope());

        let empty = StderrTail::new();
        assert!(!empty.is_typed_error_envelope());

        let mut wrong_tag = StderrTail::new();
        wrong_tag.push(br#"{"_tag":"Ok","value":1}"#);
        assert!(!wrong_tag.is_typed_error_envelope());

        let mut extra_field = StderrTail::new();
        extra_field.push(br#"{"_tag":"Err","error":{"_tag":"A","data":1},"extra":2}"#);
        assert!(!extra_field.is_typed_error_envelope());
    }
}
