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

/// Bounded tracker for the last non-empty stderr line.
///
/// Distinguishes a `#!/usr/bin/env nus` typed-error `Err` envelope (JSON or NUON) from an ordinary `exit 3` without buffering unbounded stderr in memory.
struct StderrTail {
    current: Vec<u8>,
    current_overflow: bool,
    last_non_empty: Vec<u8>,
    last_overflow: bool,
}

impl StderrTail {
    fn new() -> Self {
        Self {
            current: Vec::new(),
            current_overflow: false,
            last_non_empty: Vec::new(),
            last_overflow: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.finish_line();
            } else if self.current.len() < STDERR_TAIL_MAX_BYTES {
                self.current.push(byte);
            } else {
                self.current_overflow = true;
            }
        }
    }

    fn finish_line(&mut self) {
        if self.current.iter().any(|b| !b.is_ascii_whitespace()) || self.current_overflow {
            self.last_non_empty.clear();
            self.last_non_empty.extend_from_slice(&self.current);
            self.last_overflow = self.current_overflow;
        }
        self.current.clear();
        self.current_overflow = false;
    }

    fn is_typed_error_envelope(&self) -> bool {
        let (line, overflow) =
            if self.current.iter().any(|b| !b.is_ascii_whitespace()) || self.current_overflow {
                (self.current.as_slice(), self.current_overflow)
            } else {
                (self.last_non_empty.as_slice(), self.last_overflow)
            };
        let Ok(text) = std::str::from_utf8(line) else {
            return false;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        if overflow {
            return is_typed_error_prefix(trimmed);
        }
        is_typed_error_json(trimmed) || is_typed_error_nuon(trimmed)
    }
}

fn is_typed_error_prefix(trimmed: &str) -> bool {
    trimmed.starts_with(r#"{"_tag":"Err","error":{"_tag":"#)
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

#[cfg(not(unix))]
struct GroupWatcher;

#[cfg(not(unix))]
impl GroupWatcher {
    fn new() -> io::Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) {
        std::future::pending::<()>().await
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_pgrp(stat: &str) -> Option<(char, i32)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp: i32 = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

/// Check `/proc` for any live (non-zombie, non-dead) member of `pgid` other than `pgid`.
/// Returns `None` if `/proc` cannot be enumerated.
#[cfg(target_os = "linux")]
fn linux_group_has_live_members_excluding(pgid: nix::unistd::Pid) -> Option<bool> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let target = pgid.as_raw();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        if pid == target {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, pgrp)) = parse_proc_stat_pgrp(&stat)
            && pgrp == target
            && !matches!(state, 'Z' | 'X' | 'x')
        {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(target_os = "linux")]
fn linux_leader_terminated(pgid: nix::unistd::Pid) -> io::Result<bool> {
    use nix::errno::Errno;
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};

    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
    loop {
        match waitid(Id::Pid(pgid), flags) {
            Ok(WaitStatus::StillAlive) => return Ok(false),
            Ok(WaitStatus::Exited(..) | WaitStatus::Signaled(..)) => return Ok(true),
            Ok(_) => return Ok(false),
            Err(Errno::EINTR) => continue,
            Err(Errno::ECHILD) => return Ok(true),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

#[cfg(target_os = "linux")]
async fn wait_group_drain(pgid: nix::unistd::Pid) {
    let deadline = tokio::time::Instant::now() + POST_KILL_DRAIN_LIMIT;
    while tokio::time::Instant::now() < deadline {
        if linux_group_has_live_members_excluding(pgid) == Some(false) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn unix_group_alive(pgid: nix::unistd::Pid) -> bool {
    use nix::errno::Errno;
    !matches!(nix::sys::signal::killpg(pgid, None), Err(Errno::ESRCH))
}

#[cfg(all(unix, not(target_os = "linux")))]
async fn wait_group_drain(pgid: nix::unistd::Pid) {
    let deadline = tokio::time::Instant::now() + POST_KILL_DRAIN_LIMIT;
    while tokio::time::Instant::now() < deadline {
        if !unix_group_alive(pgid) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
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
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(sink, "spawn", error).await,
    };
    #[cfg(unix)]
    let leader_pgid = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .map(nix::unistd::Pid::from_raw);
    match forward(
        child.as_mut(),
        #[cfg(unix)]
        leader_pgid,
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
            if child.id().is_some() {
                let _ = kill_and_wait(child.as_mut()).await;
            }
            #[cfg(unix)]
            if let Some(pgid) = leader_pgid {
                let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
                wait_group_drain(pgid).await;
            }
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

async fn kill_and_wait(child: &mut dyn ChildWrapper) -> io::Result<ExitStatus> {
    // The group can disappear between the cancellation request and the signal.
    // Only ignore a failed kill if the child has actually exited.
    if let Err(error) = child.start_kill() {
        return child.try_wait()?.ok_or(error);
    }
    child.wait().await
}

enum Lifecycle {
    Running,
    Cancelling {
        /// Tracks leader termination on Unix while same-group descendants may still be alive.
        /// On Linux `Some(None)` holds the leader zombie to pin PGID; on other Unix targets `Some(Some(status))` retains the reaped status while polling `killpg`.
        #[cfg(unix)]
        leader_status: Option<Option<ExitStatus>>,
    },
    Stopped(ExitStatus),
}

async fn forward(
    child: &mut dyn ChildWrapper,
    #[cfg(unix)] leader_pgid: Option<nix::unistd::Pid>,
    cancel: impl Future<Output = Cancellation>,
    options: Options,
    sink: EventSink,
) -> io::Result<(EventSink, ExitStatus, Option<Cancellation>, bool, bool)> {
    #[cfg(unix)]
    let mut terminal = if options.stdin_null {
        None
    } else {
        terminal::give_to(child)?
    };
    let mut watcher = GroupWatcher::new()?;
    let mut stdout = child.stdout().take().expect("piped stdout");
    let mut stderr = child.stderr().take().expect("piped stderr");
    // Keep at most one write in flight. Backpressure pauses both reads, but
    // the same write stays pinned while we supervise and reap the group.
    let mut sink_slot: Option<EventSink> = None;
    let mut write = pin!(sink.emit(json!({"event": "started", "pid": child.id()})));
    let mut writing = true;
    let mut cancel = pin!(cancel);
    let mut cancelled = None;
    let mut lifecycle = Lifecycle::Running;
    let mut grace_deadline = pin!(sleep(Duration::ZERO));
    let mut drain_deadline = pin!(sleep(Duration::ZERO));
    let mut group_poll = pin!(sleep(Duration::ZERO));
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);
    let mut stderr_tail = StderrTail::new();

    let status = loop {
        let drained = !out_open && !err_open;
        if drained && let Lifecycle::Stopped(status) = lifecycle {
            break status;
        }
        let wait_for_child = match &lifecycle {
            Lifecycle::Running => true,
            #[cfg(target_os = "linux")]
            Lifecycle::Cancelling { .. } => false,
            #[cfg(all(unix, not(target_os = "linux")))]
            Lifecycle::Cancelling { leader_status } => leader_status.is_none(),
            #[cfg(not(unix))]
            Lifecycle::Cancelling { .. } => true,
            Lifecycle::Stopped(_) => false,
        };
        let grace_active = matches!(lifecycle, Lifecycle::Cancelling { .. });
        let drain_active = matches!(lifecycle, Lifecycle::Stopped(_)) && !drained;
        #[cfg(target_os = "linux")]
        let poll_group = matches!(lifecycle, Lifecycle::Cancelling { .. });
        #[cfg(all(unix, not(target_os = "linux")))]
        let poll_group = matches!(
            lifecycle,
            Lifecycle::Cancelling {
                leader_status: Some(_)
            }
        );
        #[cfg(not(unix))]
        let poll_group = false;

        let (event, bytes, total) = tokio::select! {
            status = async { child.wait().await }, if wait_for_child => {
                let status = status?;
                #[cfg(unix)]
                {
                    terminal = None;
                }
                #[cfg(all(unix, not(target_os = "linux")))]
                if let Lifecycle::Cancelling { leader_status } = &mut lifecycle
                    && leader_pgid.is_some_and(unix_group_alive)
                {
                    *leader_status = Some(Some(status));
                    group_poll.set(sleep(GROUP_POLL_INTERVAL));
                    continue;
                }
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            reason = &mut cancel, if matches!(lifecycle, Lifecycle::Running) => {
                cancelled = Some(reason);
                #[cfg(unix)]
                {
                    use tokio::signal::unix::SignalKind;
                    if child.id().is_none() {
                        let status = child.wait().await?;
                        terminal = None;
                        lifecycle = Lifecycle::Stopped(status);
                        if !drained {
                            drain_deadline.set(sleep(options.drain()));
                        }
                        continue;
                    }
                    let signal = match reason {
                        Cancellation::Interrupt => SignalKind::interrupt(),
                        Cancellation::Terminate | Cancellation::Timeout => SignalKind::terminate(),
                        Cancellation::Hangup => SignalKind::hangup(),
                    };
                    let delay = if child.signal(signal.as_raw_value()).is_ok() {
                        options.grace()
                    } else {
                        Duration::ZERO
                    };
                    lifecycle = Lifecycle::Cancelling { leader_status: None };
                    grace_deadline.set(sleep(delay));
                    group_poll.set(sleep(GROUP_POLL_INTERVAL));
                    continue;
                }
                #[cfg(windows)]
                {
                    lifecycle = Lifecycle::Cancelling {};
                    let delay = if child.id().is_some_and(send_windows_ctrl_break) {
                        options.grace()
                    } else {
                        Duration::ZERO
                    };
                    grace_deadline.set(sleep(delay));
                    continue;
                }
                #[cfg(not(any(unix, windows)))]
                {
                    lifecycle = Lifecycle::Cancelling {};
                    grace_deadline.set(sleep(Duration::ZERO));
                    continue;
                }
            }
            _ = watcher.recv(), if poll_group => {
                #[cfg(target_os = "linux")]
                if let Lifecycle::Cancelling { leader_status } = &mut lifecycle
                    && let Some(pgid) = leader_pgid
                {
                    if leader_status.is_none() && linux_leader_terminated(pgid)? {
                        *leader_status = Some(None);
                        terminal = None;
                    }
                    if leader_status.is_some()
                        && linux_group_has_live_members_excluding(pgid) == Some(false)
                    {
                        let status = match leader_status.take().flatten() {
                            Some(status) => status,
                            None => child.wait().await?,
                        };
                        terminal = None;
                        lifecycle = Lifecycle::Stopped(status);
                        if !drained {
                            drain_deadline.set(sleep(options.drain()));
                        }
                    }
                }
                continue;
            }
            _ = &mut group_poll, if poll_group => {
                #[cfg(target_os = "linux")]
                if let Lifecycle::Cancelling { leader_status } = &mut lifecycle
                    && let Some(pgid) = leader_pgid
                {
                    if leader_status.is_none() && linux_leader_terminated(pgid)? {
                        *leader_status = Some(None);
                        terminal = None;
                    }
                    if leader_status.is_some()
                        && linux_group_has_live_members_excluding(pgid) == Some(false)
                    {
                        let status = match leader_status.take().flatten() {
                            Some(status) => status,
                            None => child.wait().await?,
                        };
                        terminal = None;
                        lifecycle = Lifecycle::Stopped(status);
                        if !drained {
                            drain_deadline.set(sleep(options.drain()));
                        }
                        continue;
                    }
                    group_poll.set(sleep(GROUP_POLL_INTERVAL));
                }
                #[cfg(all(unix, not(target_os = "linux")))]
                if let Lifecycle::Cancelling { leader_status } = &mut lifecycle
                    && let Some(pgid) = leader_pgid
                {
                    if !unix_group_alive(pgid) {
                        let status = match leader_status.take().flatten() {
                            Some(status) => status,
                            None => child.wait().await?,
                        };
                        lifecycle = Lifecycle::Stopped(status);
                        if !drained {
                            drain_deadline.set(sleep(options.drain()));
                        }
                        continue;
                    }
                    group_poll.set(sleep(GROUP_POLL_INTERVAL));
                }
                continue;
            }
            _ = &mut grace_deadline, if grace_active => {
                #[cfg(unix)]
                let status = {
                    let reaped = match &mut lifecycle {
                        Lifecycle::Cancelling { leader_status } => leader_status.take().flatten(),
                        _ => None,
                    };
                    if let Some(status) = reaped {
                        if let Some(pgid) = leader_pgid {
                            let _ = nix::sys::signal::killpg(
                                pgid,
                                nix::sys::signal::Signal::SIGKILL,
                            );
                            wait_group_drain(pgid).await;
                        }
                        status
                    } else {
                        // Leader is still unreaped (alive or zombie), pinning PGID against reuse.
                        if let Err(error) = child.start_kill() {
                            if let Some(status) = child.try_wait()? {
                                if let Some(pgid) = leader_pgid {
                                    wait_group_drain(pgid).await;
                                }
                                status
                            } else {
                                return Err(error);
                            }
                        } else {
                            if let Some(pgid) = leader_pgid {
                                wait_group_drain(pgid).await;
                            }
                            child.wait().await?
                        }
                    }
                };
                #[cfg(not(unix))]
                let status = kill_and_wait(child).await?;
                #[cfg(unix)]
                {
                    terminal = None;
                }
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
    fn proc_stat_parser_handles_spaces_parentheses_and_states() {
        assert_eq!(
            parse_proc_stat_pgrp("1234 (my ) weird (cmd) S 1000 1234 1234 0 -1"),
            Some(('S', 1234))
        );
        assert_eq!(
            parse_proc_stat_pgrp("5678 (sleep) Z 1 5600 5600 0 -1"),
            Some(('Z', 5600))
        );
        assert_eq!(parse_proc_stat_pgrp("malformed"), None);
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
