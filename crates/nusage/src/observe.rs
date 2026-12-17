//! Observe one foreground invocation. An interrupt or termination signal cancels the group.
//! Each stream is lossless. The two independent pipes have no shared ordering guarantee.

use std::{
    io,
    path::Path,
    pin::pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use process_wrap::tokio::{CommandWrap, KillOnDrop};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStderr, ChildStdout, Command},
};

pub(crate) fn run(
    target: &Path,
    mise: bool,
    args: &[String],
    timeout_ms: Option<u64>,
) -> Result<(), String> {
    let mut command = if mise {
        let task = target.to_string_lossy();
        if task.is_empty() || task.starts_with('-') || task == ":::" {
            return Err("expected a Mise task name".into());
        }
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

/// Register handlers before spawning so a supervisor can cancel on the started event.
fn cancellation(timeout_ms: Option<u64>) -> io::Result<impl Future<Output = (&'static str, i32)>> {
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
            _ = interrupt.recv() => ("interrupt", 130),
            _ = terminate.recv() => ("terminate", 143),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                if timeout_ms.is_some() => ("timeout", 124),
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
        Err(error) => {
            emit(json!({"event":"finished","reason":"spawn","exit_code":1,"signal":null,
                "failure":{"kind":"spawn","message":error.to_string(),"os_code":error.raw_os_error()}})).await?;
            return Ok(1);
        }
    };
    let pid = child.id();
    let stdout = child.stdout().take().expect("piped stdout");
    let stderr = child.stderr().take().expect("piped stderr");
    let mut stream = pin!(forward(pid, stdout, stderr));
    // Keep ownership of the PID until both pipes close. A descendant can
    // still hold a writer after its immediate parent exits.
    let mut drained = false;
    let (status, cancelled) = tokio::select! {
        result = async {
            stream.as_mut().await?;
            drained = true;
            child.wait().await
        } => match result {
            Ok(status) => (status, None),
            Err(error) => {
                // A failed reader or event sink must not orphan the workload.
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(error);
            }
        },
        reason = cancel => {
            child.start_kill()?;
            let status = child.wait().await?;
            if !drained {
                stream.await?;
            }
            (status, Some(reason))
        }
    };
    finish(status, cancelled).await
}

async fn emit(event: Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(&event)?;
    line.push(b'\n');
    let mut sink = tokio::io::stdout();
    sink.write_all(&line).await?;
    sink.flush().await
}

async fn forward(
    pid: Option<u32>,
    mut stdout: ChildStdout,
    mut stderr: ChildStderr,
) -> io::Result<()> {
    emit(json!({"event": "started", "pid": pid})).await?;
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);
    while out_open || err_open {
        let (event, bytes, total) = tokio::select! {
            n = stdout.read(&mut out), if out_open => {
                let n = n?;
                out_open = n != 0;
                ("stdout", &out[..n], &mut stdout_bytes)
            },
            n = stderr.read(&mut err), if err_open => {
                let n = n?;
                err_open = n != 0;
                ("stderr", &err[..n], &mut stderr_bytes)
            },
        };
        if !bytes.is_empty() {
            *total += bytes.len() as u64;
            emit(json!({"event": event, "base64": STANDARD.encode(bytes), "bytes": *total}))
                .await?;
        }
    }
    Ok(())
}

async fn finish(status: ExitStatus, cancelled: Option<(&str, i32)>) -> io::Result<i32> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let (reason, exit_code) = cancelled.unwrap_or_else(|| match signal {
        Some(number) => ("signal", 128 + number),
        None => ("exited", status.code().unwrap_or(1)),
    });
    let failure = if cancelled.is_some() {
        Some(json!({"kind":"cancelled", "reason":reason}))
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
