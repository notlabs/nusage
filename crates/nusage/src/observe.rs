//! Observe one foreground invocation. Each pipe preserves its own ordering.
//! The foreground child handles terminal interrupts. Signal the observer to cancel the group.
//! Cancellation reports incomplete output if a detached writer holds a pipe open.

use std::{
    io,
    path::Path,
    pin::pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::sleep,
};

#[cfg(unix)]
mod terminal;

pub(crate) fn run(
    target: &Path,
    mise: bool,
    args: &[String],
    timeout_ms: Option<u64>,
) -> Result<(), String> {
    let mut command = if mise {
        crate::task::task_name(target).map_err(|why| why.to_string())?;
        crate::task::single_task(args)?;
        let mut command = Command::new("mise");
        command.arg("run").arg(target);
        command
    } else {
        // A missing file must never be reinterpreted as a nus subcommand.
        if !target.is_file() {
            return Err(format!("expected a script file: {}", target.display()));
        }
        let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        command.arg(std::path::absolute(target).map_err(|e| e.to_string())?);
        command
    };
    command
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let code = observe(command.into(), timeout_ms).map_err(|e| e.to_string())?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Cancellation {
    Interrupt,
    Terminate,
    Timeout,
}

#[cfg(unix)]
const SIGNAL_GRACE: Duration = Duration::from_millis(250);
const DRAIN_LIMIT: Duration = Duration::from_millis(250);

/// Register handlers before spawning so a supervisor can cancel on the started event.
fn cancellation(timeout_ms: Option<u64>) -> io::Result<impl Future<Output = Cancellation>> {
    #[cfg(unix)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    #[cfg(windows)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::windows::{ctrl_break, ctrl_c};
        (ctrl_c()?, ctrl_break()?)
    };
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => Cancellation::Interrupt,
            _ = terminate.recv() => Cancellation::Terminate,
            _ = sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                if timeout_ms.is_some() => Cancellation::Timeout,
        }
    })
}

#[tokio::main(flavor = "current_thread")]
async fn observe(mut command: CommandWrap, timeout_ms: Option<u64>) -> io::Result<i32> {
    let cancel = cancellation(timeout_ms)?;
    command.wrap(KillOnDrop);
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    command.wrap(process_wrap::tokio::JobObject);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed("spawn", error).await,
    };
    match forward(child.as_mut(), cancel).await {
        Ok((status, cancelled, incomplete)) => finish(status, cancelled, incomplete).await,
        Err(error) => {
            // A failed reader or event sink must not orphan the workload.
            if child.id().is_some() {
                let _ = kill_and_wait(child.as_mut()).await;
            }
            failed("observe", error).await
        }
    }
}

async fn emit(event: Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(&event)?;
    line.push(b'\n');
    let mut sink = tokio::io::stdout();
    sink.write_all(&line).await?;
    sink.flush().await
}

async fn failed(kind: &str, error: io::Error) -> io::Result<i32> {
    emit(
        json!({"event":"finished","reason":kind,"exit_code":1,"signal":null,
        "failure":{"kind":kind,"message":error.to_string(),"os_code":error.raw_os_error()}}),
    )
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

async fn forward(
    child: &mut dyn ChildWrapper,
    cancel: impl Future<Output = Cancellation>,
) -> io::Result<(ExitStatus, Option<Cancellation>, bool)> {
    #[cfg(unix)]
    let terminal = terminal::give_to(child)?;
    let mut stdout = child.stdout().take().expect("piped stdout");
    let mut stderr = child.stderr().take().expect("piped stderr");
    // Keep at most one write in flight. Backpressure pauses both reads, but
    // the same write stays pinned while we supervise and reap the group.
    let mut write = pin!(emit(json!({"event": "started", "pid": child.id()})));
    let mut writing = true;
    let mut cancel = pin!(cancel);
    let mut cancelled = None;
    let mut deadline = pin!(sleep(Duration::ZERO));
    let mut stopped = None;
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);
    // Keep the leader unreaped during the grace period so we can still signal
    // the same group if a descendant ignores the first signal.
    let status = loop {
        let drained = !out_open && !err_open;
        if drained && let Some(status) = stopped {
            break status;
        }
        let (event, bytes, total) = tokio::select! {
            status = async { child.wait().await }, if drained && cancelled.is_none() => break status?,
            reason = &mut cancel, if cancelled.is_none() => {
                cancelled = Some(reason);
                #[cfg(unix)]
                {
                    use tokio::signal::unix::SignalKind;
                    // A previous wait may have reaped the leader. Avoid sending
                    // a signal to a group ID that could already be reused.
                    if child.id().is_none() {
                        break child.wait().await?;
                    }
                    let signal = match reason {
                        Cancellation::Interrupt => SignalKind::interrupt(),
                        Cancellation::Terminate | Cancellation::Timeout => SignalKind::terminate(),
                    };
                    if child.signal(signal.as_raw_value()).is_ok() {
                        deadline.set(sleep(SIGNAL_GRACE));
                        continue;
                    }
                }
                // Windows job objects and failed signal delivery use a hard stop.
                deadline.set(sleep(Duration::ZERO));
                continue;
            }
            _ = &mut deadline, if cancelled.is_some() => {
                if let Some(status) = stopped {
                    // A descendant outside the group still has a writer.
                    break status;
                }
                stopped = Some(kill_and_wait(child).await?);
                deadline.set(sleep(DRAIN_LIMIT));
                continue;
            }
            done = &mut write, if writing => {
                done?;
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
            write.set(emit(json!({
                "event": event, "base64": STANDARD.encode(bytes), "bytes": *total
            })));
            writing = true;
        }
    };
    #[cfg(unix)]
    drop(terminal);
    // A drain timeout may leave part of a line in the pipe. Finish that
    // line before the terminal event, after the child has been stopped.
    if writing {
        write.await?;
    }
    Ok((status, cancelled, out_open || err_open))
}

async fn finish(
    status: ExitStatus,
    cancelled: Option<Cancellation>,
    incomplete: bool,
) -> io::Result<i32> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let (reason, exit_code) = match (cancelled, signal) {
        (Some(Cancellation::Interrupt), _) => ("interrupt", 130),
        (Some(Cancellation::Terminate), _) => ("terminate", 143),
        (Some(Cancellation::Timeout), _) => ("timeout", 124),
        (None, Some(number)) => ("signal", 128 + number),
        (None, None) => ("exited", status.code().unwrap_or(1)),
    };
    let failure = if cancelled.is_some() {
        Some(json!({"kind":"cancelled", "reason":reason, "output_incomplete":incomplete}))
    } else if let Some(number) = signal {
        Some(json!({"kind":"signal", "signal":number}))
    } else if exit_code != 0 {
        Some(json!({"kind":"exit", "code":exit_code}))
    } else {
        None
    };
    emit(json!({
        "event": "finished", "exit_code": exit_code, "signal": signal, "reason": reason, "failure":failure
    }))
    .await?;
    Ok(exit_code)
}
