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
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufWriter, Stdout},
    process::Command,
    time::{sleep, timeout},
};

#[cfg(unix)]
mod terminal;
#[cfg(windows)]
mod windows;

/// The version of the events `nus observe` prints, `schema_version` in `observe-event.schema.json`: raised whenever a reader of the last one could misread the next.
/// `started` and `finished` carry it, so the first event always does: one that fails to start has no other.
pub const OBSERVE_EVENT_SCHEMA_VERSION: u32 = 1;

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
        "schema_version": OBSERVE_EVENT_SCHEMA_VERSION,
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
pub(crate) fn prepare_protocol_wrapper(
    source: &Path,
    overlays: &[PathBuf],
    mapping: &Path,
    argv: &[String],
    facts: &crate::SpecContext,
    stdin_null: bool,
) -> Result<Prepared, String> {
    let mut assembled =
        crate::explain::wrapper::model_declarations(source, overlays, Some(mapping), facts)
            .map_err(|e| e.to_string())?;
    assembled
        .check_supplied_mount_cycles(&facts.mount_outputs)
        .map_err(|e| e.to_string())?;
    let parsed = facts
        .offline_parser(&assembled.spec)
        .parse(argv)
        .map_err(|e| e.to_string())?;
    assembled
        .apply_route_with_mounts(&parsed.cmds, &facts.mount_outputs)
        .map_err(|e| e.to_string())?;
    let tree =
        nusage_model::model_with_context(&assembled, Some(facts)).map_err(|e| e.to_string())?;
    let selected = crate::route::command_path(&parsed);
    let command = tree
        .commands
        .iter()
        .find(|candidate| candidate.path == selected)
        .ok_or_else(|| format!("no command for `{selected}`"))?;
    let record =
        crate::interpret::usage_record_in(command, &parsed, Some(&tree), Some(&assembled.headers))?;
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
    let has_stdin = !stdin_null && crate::interpret::stdin_is_stream();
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
            // Mise labels the lines of tasks that run side by side, which leaves no JSON to read.
            command
                .args(["run", "--output", "interleave"])
                .arg(target)
                .args(args);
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

#[cfg(unix)]
impl Cancellation {
    fn signal(self) -> nix::sys::signal::Signal {
        use nix::sys::signal::Signal;
        match self {
            Self::Interrupt => Signal::SIGINT,
            Self::Terminate | Self::Timeout => Signal::SIGTERM,
            Self::Hangup => Signal::SIGHUP,
        }
    }
}

const SIGNAL_GRACE: Duration = Duration::from_millis(250);
const DRAIN_LIMIT: Duration = Duration::from_millis(250);
const GROUP_PROBE_INTERVAL: Duration = Duration::from_millis(10);
/// The most a pipe holds unless a program asks for more, so all that a child can leave in one.
const PIPE_CAPACITY: usize = 64 * 1024;
/// Long enough for a read of what is in a pipe already.
const LEFT_IN_PIPE: Duration = Duration::from_millis(10);

#[cfg(unix)]
fn group_exists(pgid: Option<u32>) -> bool {
    let Some(pgid) = pgid.and_then(|id| i32::try_from(id).ok()) else {
        return false;
    };
    matches!(
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    )
}

#[cfg(not(unix))]
fn group_exists(_pgid: Option<u32>) -> bool {
    false
}

#[cfg(unix)]
fn signal_group(pgid: Option<u32>, signal: nix::sys::signal::Signal) {
    if let Some(pgid) = pgid.and_then(|id| i32::try_from(id).ok()) {
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), signal);
    }
}

#[cfg(unix)]
fn kill_group(pgid: Option<u32>) {
    signal_group(pgid, nix::sys::signal::Signal::SIGKILL);
}

#[cfg(not(unix))]
fn kill_group(_pgid: Option<u32>) {}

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

fn observe(command: CommandWrap, options: Options, kind: TargetKind) -> io::Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let observed = runtime.block_on(run_to_end(command, options, kind));
    // On Windows a thread blocks on each read of a pipe, and dropping the runtime would wait for it.
    // A program that the script left running can hold the pipe open for as long as it runs.
    runtime.shutdown_background();
    observed
}

async fn run_to_end(
    mut command: CommandWrap,
    options: Options,
    kind: TargetKind,
) -> io::Result<i32> {
    let cancel = cancellation(options.timeout_ms)?;
    let sink = EventSink::new();
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        command.wrap(process_wrap::tokio::KillOnDrop);
        // Mise puts a task in a process group of its own, which no signal to the observed one reaches.
        // It does not where it leads a session, nor for a task that reads the terminal, which a new session would lose.
        let reads_terminal = !options.stdin_null && io::stdin().is_terminal();
        if matches!(kind, TargetKind::Mise) && !reads_terminal {
            command.wrap(process_wrap::tokio::ProcessSession);
        } else {
            command.wrap(process_wrap::tokio::ProcessGroup::leader());
        }
    }
    // `KillOnDrop` would have the child's job stop what the script left running, too.
    #[cfg(windows)]
    let _job = {
        command.wrap(process_wrap::tokio::JobObject);
        match windows::keep_output().and_then(|()| windows::EndsWithObserver::new()) {
            Ok(job) => job,
            Err(error) => return failed(sink, "spawn", error).await,
        }
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(sink, "spawn", error).await,
    };
    match forward(child.as_mut(), cancel, options, sink).await {
        Ok((sink, status, cancelled, incomplete)) => {
            finish(sink, status, cancelled, incomplete, kind).await
        }
        Err(error) => {
            // A failed reader or event sink must not orphan the workload.
            if child.id().is_some() {
                let _ = kill_and_wait(child.as_mut()).await;
            }
            failed(EventSink::new(), "observe", error).await
        }
    }
}

async fn failed(sink: EventSink, kind: &str, error: io::Error) -> io::Result<i32> {
    let _ = sink
        .emit(json!({
            "event": "finished",
        "schema_version": OBSERVE_EVENT_SCHEMA_VERSION,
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

/// Wait for the script alone.
/// A job's own `wait` is for all that runs in it, so for what the script left running as well.
async fn exited(child: &mut dyn ChildWrapper) -> io::Result<ExitStatus> {
    #[cfg(windows)]
    let child = child.inner_mut();
    child.wait().await
}

async fn forward(
    child: &mut dyn ChildWrapper,
    cancel: impl Future<Output = Cancellation>,
    options: Options,
    sink: EventSink,
) -> io::Result<(EventSink, ExitStatus, Option<Cancellation>, bool)> {
    #[cfg(unix)]
    let mut terminal = if options.stdin_null {
        None
    } else {
        terminal::give_to(child)?
    };
    let pgid = child.id();
    let mut stdout = child.stdout().take().expect("piped stdout");
    let mut stderr = child.stderr().take().expect("piped stderr");
    // Keep at most one write in flight. Backpressure pauses both reads, but
    // the same write stays pinned while we supervise and reap the group.
    let mut sink_slot: Option<EventSink> = None;
    let mut write = pin!(sink.emit(json!({
        "event": "started",
        "schema_version": OBSERVE_EVENT_SCHEMA_VERSION,
        "pid": pgid,
    })));
    let mut writing = true;
    let mut cancel = pin!(cancel);
    let mut cancelled = None;
    let mut deadline = pin!(sleep(Duration::ZERO));
    let mut deadline_active = false;
    let mut group_kill_pending = false;
    #[cfg(unix)]
    let mut group_resignal: Option<Cancellation> = None;
    let mut group_probe = pin!(sleep(Duration::ZERO));
    let mut stopped = None;
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);

    let status = loop {
        let drained = !out_open && !err_open;
        if drained
            && !group_kill_pending
            && let Some(status) = stopped
        {
            break status;
        }
        let (event, bytes, total) = tokio::select! {
            status = exited(child), if stopped.is_none() => {
                stopped = Some(status?);
                // Ctrl-C reaches the script as well on Windows, and can end it before it is seen here.
                #[cfg(windows)]
                {
                    if cancelled.is_none() {
                        cancelled = tokio::select! {
                            biased;
                            reason = &mut cancel => Some(reason),
                            () = std::future::ready(()) => None,
                        };
                    }
                    if cancelled.is_some() {
                        kill_and_wait(child).await?;
                    }
                }
                #[cfg(unix)]
                {
                    terminal = None;
                }
                if cancelled.is_some() && group_exists(pgid) {
                    group_kill_pending = true;
                    #[cfg(unix)]
                    {
                        group_resignal = cancelled;
                    }
                    if !deadline_active {
                        deadline.set(sleep(options.grace()));
                        deadline_active = true;
                    }
                    group_probe.set(sleep(GROUP_PROBE_INTERVAL));
                    continue;
                }
                if drained {
                    deadline_active = false;
                } else {
                    deadline.set(sleep(options.drain()));
                    deadline_active = true;
                }
                continue;
            }
            _ = &mut group_probe, if group_kill_pending => {
                if group_exists(pgid) {
                    // A child forked right as the first signal arrived may still have been before
                    // `exec` and missed it; re-send the graceful signal once after the leader exits
                    // so it terminates promptly while children handling the signal keep their grace.
                    #[cfg(unix)]
                    if let Some(reason) = group_resignal.take() {
                        signal_group(pgid, reason.signal());
                    }
                    group_probe.set(sleep(GROUP_PROBE_INTERVAL));
                } else {
                    group_kill_pending = false;
                    #[cfg(unix)]
                    {
                        group_resignal = None;
                    }
                    if drained {
                        deadline_active = false;
                    } else {
                        deadline.set(sleep(options.drain()));
                        deadline_active = true;
                    }
                }
                continue;
            }
            reason = &mut cancel, if cancelled.is_none() && stopped.is_none() => {
                cancelled = Some(reason);
                #[cfg(unix)]
                {
                    // A previous wait may have reaped the leader. Avoid sending
                    // a signal to a group ID that could already be reused.
                    if child.id().is_none() {
                        stopped = Some(child.wait().await?);
                        terminal = None;
                        if !drained {
                            deadline.set(sleep(options.drain()));
                            deadline_active = true;
                        }
                        continue;
                    }
                    if child.signal(reason.signal() as i32).is_ok() {
                        deadline.set(sleep(options.grace()));
                        deadline_active = true;
                        continue;
                    }
                }
                // Windows job objects and failed signal delivery use a hard stop.
                deadline.set(sleep(Duration::ZERO));
                deadline_active = true;
                continue;
            }
            _ = &mut deadline, if deadline_active => {
                if group_kill_pending {
                    kill_group(pgid);
                    group_kill_pending = false;
                    #[cfg(unix)]
                    {
                        group_resignal = None;
                    }
                    if drained {
                        deadline_active = false;
                    } else {
                        deadline.set(sleep(options.drain()));
                        deadline_active = true;
                    }
                    continue;
                }
                if let Some(status) = stopped {
                    // A descendant still holds stdout or stderr open past the drain limit.
                    break status;
                }
                stopped = Some(kill_and_wait(child).await?);
                #[cfg(unix)]
                {
                    terminal = None;
                }
                if drained {
                    deadline_active = false;
                } else {
                    deadline.set(sleep(options.drain()));
                    deadline_active = true;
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
    let mut sink = if writing {
        write.await?
    } else {
        sink_slot.take().expect("sink available")
    };
    // The limit bounds the wait for a descendant. A slow reader of the events can use it up too,
    // with output of the child still in the pipes.
    if out_open {
        (sink, out_open) = rest(sink, "stdout", &mut stdout, stdout_bytes).await?;
    }
    if err_open {
        (sink, err_open) = rest(sink, "stderr", &mut stderr, stderr_bytes).await?;
    }
    Ok((sink, status, cancelled, out_open || err_open))
}

/// Forward what is in a pipe already, and say whether something still holds it open.
async fn rest(
    mut sink: EventSink,
    event: &str,
    pipe: &mut (impl AsyncRead + Unpin),
    mut total: u64,
) -> io::Result<(EventSink, bool)> {
    let mut bytes = [0; 8192];
    // One more, to see the end of a pipe that was full.
    let mut left = PIPE_CAPACITY + 1;
    while left > 0
        && let Ok(n) = timeout(LEFT_IN_PIPE, pipe.read(&mut bytes[..left.min(8192)])).await
    {
        let n = n?;
        if n == 0 {
            return Ok((sink, false));
        }
        left -= n;
        total += n as u64;
        sink = sink
            .emit(json!({"event": event, "base64": STANDARD.encode(&bytes[..n]), "bytes": total}))
            .await?;
    }
    Ok((sink, true))
}

async fn finish(
    sink: EventSink,
    status: ExitStatus,
    cancelled: Option<Cancellation>,
    incomplete: bool,
    kind: TargetKind,
) -> io::Result<i32> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let raw_code = status.code().unwrap_or(1);
    let is_typed_error = cancelled.is_none()
        && signal.is_none()
        && matches!(kind, TargetKind::Script | TargetKind::Mise)
        && raw_code == crate::script_contract::TYPED_ERROR_EXIT_CODE;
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
        "schema_version": OBSERVE_EVENT_SCHEMA_VERSION,
            "exit_code": exit_code,
            "signal": signal,
            "reason": reason,
            "output_incomplete": incomplete,
            "failure": failure,
        }))
        .await?;
    Ok(exit_code)
}
