//! Observe real child processes. Each fixture only touches its own temporary directory.
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use tempfile::TempDir;

fn installed_nu() -> Option<&'static str> {
    static NU: OnceLock<Option<String>> = OnceLock::new();
    NU.get_or_init(|| {
        let Ok(nu) = Command::new("nu")
            .args(["-n", "-c", "$nu.current-exe"])
            .output()
        else {
            assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
            return None;
        };
        assert!(nu.status.success(), "{nu:?}");
        Some(String::from_utf8(nu.stdout).unwrap().trim().to_owned())
    })
    .as_deref()
}

fn project(label: &str, body: &str) -> Option<(TempDir, Command)> {
    let nu = installed_nu()?;
    let temp = tempfile::Builder::new()
        .prefix(&format!("nus-observe-{label}-"))
        .tempdir()
        .unwrap();
    let dir = temp.path();
    fs::write(dir.join("run.nu"), format!("#!/usr/bin/env nus\n{body}\n")).unwrap();
    // Keep using this project's Nu even under a Mise shim in a fresh directory.
    let path = std::env::join_paths(
        std::iter::once(Path::new(nu).parent().unwrap().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command
        .current_dir(dir)
        .env("PATH", path)
        .env("OBSERVE_NU", nu)
        .env("XDG_CACHE_HOME", dir.join(".cache"))
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .arg("observe");
    Some((temp, command))
}

fn events(bytes: &[u8]) -> Vec<Value> {
    let list = std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(list[0]["event"], "started");
    assert!(list[0]["pid"].is_u64());
    assert_eq!(list.last().unwrap()["event"], "finished");
    assert!(
        list[1..list.len() - 1]
            .iter()
            .all(|e| e["event"] == "stdout" || e["event"] == "stderr")
    );
    list
}

fn stream(events: &[Value], name: &str) -> Vec<u8> {
    events
        .iter()
        .filter(|e| e["event"] == name)
        .flat_map(|e| STANDARD.decode(e["base64"].as_str().unwrap()).unwrap())
        .collect()
}

#[test]
#[cfg(unix)]
fn observe_preserves_words_stdin_bytes_stderr_and_exit_code() {
    use std::io::Write;
    let Some((dir, mut cmd)) = project(
        "bytes",
        r#"#USAGE arg "<message>"
let input = ($in | into string)
print -n $usage.args.message
print -n $input
print -n -e 'progress'
^cat payload
exit 23"#,
    ) else {
        return;
    };
    let payload: Vec<_> = (0..=255u8).cycle().take(131_073).collect();
    fs::write(dir.path().join("payload"), &payload).unwrap();
    let mut child = cmd
        .args(["run.nu", "--", "a; $x ' b"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"stdin").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(23), "{:?}", out.stderr);
    let events = events(&out.stdout);
    assert_eq!(stream(&events, "stderr"), b"progress");
    let mut bytes = b"a; $x ' bstdin".to_vec();
    bytes.extend(payload);
    assert_eq!(stream(&events, "stdout"), bytes);
    for (name, count) in [("stdout", bytes.len()), ("stderr", 8)] {
        let last = events.iter().rfind(|event| event["event"] == name).unwrap();
        assert_eq!(last["bytes"], count);
    }
    assert_eq!(events.last().unwrap()["failure"]["kind"], "exit");
    assert_eq!(events.last().unwrap()["exit_code"], 23);
    assert_eq!(events.last().unwrap()["reason"], "exited");
}

#[test]
fn observe_deadline_stops_a_silent_child() {
    let Some((_dir, mut cmd)) = project("timeout", "sleep 20sec") else {
        return;
    };
    let out = cmd
        .args(["--timeout-ms", "120", "run.nu"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let events = events(&out.stdout);
    assert_eq!(events.last().unwrap()["reason"], "timeout");
    assert_eq!(events.last().unwrap()["failure"]["kind"], "cancelled");
    assert_eq!(events.last().unwrap()["exit_code"], 124);
    assert_eq!(
        events.last().unwrap()["failure"]["output_incomplete"],
        false
    );
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_input_reaches_the_observed_process_group() {
    use std::{
        fs::File,
        io::{BufRead, BufReader, Read, Write},
    };
    // This foreground reader deliberately handles Ctrl-C by ignoring it.
    let Some((dir, cmd)) = project("tty", "exec env --ignore-signal=INT cat /dev/tty") else {
        return;
    };
    // Give the observer its own controlling terminal, with an ordinary
    // pipe for events. A reader left in the background would stop on SIGTTIN.
    let tty = nix::pty::openpty(None, None).unwrap();
    let mut master = File::from(tty.master);
    let mut child = Command::new("setsid")
        .args(["--ctty", "--wait"])
        .arg(cmd.get_program())
        .args(cmd.get_args())
        .args(["--timeout-ms", "5000", "run.nu"])
        .current_dir(dir.path())
        .envs(cmd.get_envs().filter_map(|(k, v)| Some((k, v?))))
        .stdin(tty.slave)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    let mut bytes = vec![];
    master.write_all(b"ready\n").unwrap();
    for event in ["started", "stdout"] {
        let start = bytes.len();
        lines.read_until(b'\n', &mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes[start..]).unwrap()["event"],
            event
        );
    }
    // The terminal sends SIGINT to cat. The observer must not manufacture
    // a cancellation when the foreground program continues and exits normally.
    master.write_all(b"\x03still here\n\x04").unwrap();
    lines.read_to_end(&mut bytes).unwrap();
    let events = events(&bytes);
    assert!(child.wait().unwrap().success(), "{events:?}");
    assert_eq!(
        stream(&events, "stdout"),
        b"ready\nstill here\n",
        "{events:?}"
    );
    assert_eq!(events.last().unwrap()["reason"], "exited");
}

#[cfg(target_os = "linux")]
#[test]
fn observer_reclaims_the_terminal_after_a_nested_handoff() {
    use nix::{
        sys::signal::{SigSet, SigmaskHow, Signal, kill},
        unistd::{Pid, getpgrp, tcgetpgrp, tcsetpgrp},
    };
    use std::{
        io::{BufRead, BufReader, stdin},
        os::unix::process::CommandExt,
    };

    // Isolate job control from the test runner and its other tests.
    if std::env::var_os("NUS_TEST_TTY_SESSION").is_none() {
        let tty = nix::pty::openpty(None, None).unwrap();
        let result = Command::new("setsid")
            .args(["--ctty", "--wait"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("NUS_TEST_TTY_SESSION", "1")
            .stdin(tty.slave)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        return;
    }
    let Some((_dir, mut cmd)) = project("nested-tty", "print ready; sleep 20sec") else {
        return;
    };
    let mut observer = cmd
        .args(["--timeout-ms", "5000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(observer.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    let started = events.next().unwrap();
    assert_eq!(events.next().unwrap()["event"], "stdout");
    assert_eq!(
        tcgetpgrp(stdin()).unwrap().as_raw(),
        started["pid"].as_i64().unwrap() as i32
    );

    // Simulate a shell handing the terminal to a second group and dying
    // without reclaiming it. Only the observer can return it to our group.
    let mut nested = Command::new("sleep")
        .arg("5")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut block = SigSet::empty();
    block.add(Signal::SIGTTOU);
    let old = block.thread_swap_mask(SigmaskHow::SIG_BLOCK).unwrap();
    tcsetpgrp(stdin(), Pid::from_raw(nested.id() as i32)).unwrap();
    old.thread_set_mask().unwrap();
    kill(Pid::from_raw(observer.id() as i32), Signal::SIGINT).unwrap();
    let finished = events.last().unwrap();
    let status = observer.wait().unwrap();
    let foreground = tcgetpgrp(stdin()).unwrap();
    let _ = nested.kill();
    nested.wait().unwrap();
    assert_eq!(foreground, getpgrp());
    assert_eq!(status.code(), Some(130));
    assert_eq!(finished["reason"], "interrupt");
    assert_eq!(finished["failure"]["kind"], "cancelled");
}

#[test]
fn zero_timeout_still_brackets_the_invocation() {
    let Some((_dir, mut cmd)) = project("zero", "sleep 20sec") else {
        return;
    };
    let out = cmd.args(["--timeout-ms", "0", "run.nu"]).output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let events = events(&out.stdout);
    assert_eq!(events.last().unwrap()["reason"], "timeout");
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_event_pipe_does_not_delay_process_group_cancellation() {
    use std::{
        io::{BufRead, BufReader, Read},
        time::{Duration, Instant},
    };
    let Some((dir, mut cmd)) = project("slow-reader", "^cat payload; sleep 20sec") else {
        return;
    };
    fs::write(dir.path().join("payload"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
    let mut child = cmd
        .args(["--timeout-ms", "1200", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut bytes = vec![];
    reader.read_until(b'\n', &mut bytes).unwrap();
    let started: Value = serde_json::from_slice(&bytes).unwrap();
    let leader = Path::new("/proc").join(started["pid"].to_string());
    // Let stdout fill, leaving the reader open. The leader must be reaped
    // before we accept any more events, including the end of a partial line.
    let deadline = Instant::now() + Duration::from_secs(4);
    while leader.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let reaped = !leader.exists();
    reader.read_to_end(&mut bytes).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(124));
    assert!(reaped, "the child survived until the event pipe drained");
    let events = events(&bytes);
    assert!(!stream(&events, "stdout").is_empty());
    assert_eq!(events.last().unwrap()["reason"], "timeout");
}

#[cfg(unix)]
fn terminate_after_progress(mut cmd: Command) -> Value {
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let mut child = cmd
        .args(["--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(events.next().unwrap()["event"], "started");
    let ready = events.next().unwrap();
    assert_eq!(ready["event"], "stdout", "{ready}");
    let before = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let finished = events.find(|e| e["event"] == "finished").unwrap();
    assert!(events.next().is_none());
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(before.elapsed() < Duration::from_secs(3));
    assert_eq!(finished["reason"], "terminate");
    finished
}

#[cfg(unix)]
#[test]
fn supervisor_can_stop_a_running_descendant_after_reading_progress() {
    let Some((dir, cmd)) = project(
        "term",
        r#"^$env.OBSERVE_NU -n -c 'print "ready"; sleep 2sec; "late" | save escaped'"#,
    ) else {
        return;
    };
    let finished = terminate_after_progress(cmd);
    assert_eq!(
        finished["signal"],
        tokio::signal::unix::SignalKind::terminate().as_raw_value()
    );
    assert_eq!(finished["failure"]["output_incomplete"], false);
    assert!(!dir.path().join("escaped").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_finishes_even_when_a_detached_writer_holds_the_pipe() {
    // The writer exits when the test directory goes away, or after five seconds
    // even if an observer regression makes the parent wait for EOF.
    let Some((_dir, cmd)) = project(
        "detached",
        r#"^setsid $env.OBSERVE_NU -n -c 'print "ready"; for _ in 1..100 { if not ("run.nu" | path exists) { break }; sleep 50ms }'"#,
    ) else {
        return;
    };
    let finished = terminate_after_progress(cmd);
    assert_eq!(finished["failure"]["output_incomplete"], true);
}

#[test]
fn a_broken_event_sink_stops_the_invocation() {
    let Some((dir, mut cmd)) = project("sink", "sleep 2sec; 'late' | save escaped") else {
        return;
    };
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = cmd.arg("run.nu").stdout(writer).output().unwrap();
    assert!(!out.status.success());
    assert!(!dir.path().join("escaped").exists());
}

fn mise_project(task: &str) -> Option<(TempDir, Command)> {
    if Command::new("mise").arg("--version").output().is_err() {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return None;
    }
    let (temp, mut cmd) = project("mise", "")?;
    let dir = temp.path();
    let nu = installed_nu().unwrap();
    let shell = serde_json::to_string(&format!(r#""{nu}" -n -c"#)).unwrap();
    // File tasks run outside the configured inline shell. Give their shebang
    // interpreter the same Nu even when Mise rebuilds PATH for this project.
    let bin = serde_json::to_string(Path::new(nu).parent().unwrap()).unwrap();
    fs::write(
        dir.join("mise.toml"),
        format!(
            "[env]\n_.path = [{bin}]\n[task_config]\nshell = {shell}\n[tasks.record]\n{task}\n"
        ),
    )
    .unwrap();
    cmd.arg("--mise")
        .env("MISE_TRUSTED_CONFIG_PATHS", dir)
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env("MISE_CONFIG_DIR", dir.join(".mise-config"))
        .env(
            "MISE_GLOBAL_CONFIG_FILE",
            dir.join(".mise-config/config.toml"),
        )
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_NU_VERSION")
        .env_remove("MISE_ENV")
        .env_remove("__MISE_DIFF")
        .env_remove("__MISE_ORIG_PATH")
        .env_remove("__MISE_SESSION");
    Some((temp, cmd))
}

#[test]
fn observe_mise_runs_once_in_the_callers_project() {
    for draft in [false, true] {
        observe_mise_alias(draft);
    }
}

fn observe_mise_alias(draft: bool) {
    let Some((dir, mut cmd)) = mise_project(
        r#"alias = "rows"
usage = 'arg "<message>"'
run = '''
"x" | save -a -r calls
print $env.usage_message
'''"#,
    ) else {
        return;
    };
    let dir = dir.path();
    fs::create_dir(dir.join("rows")).unwrap();
    // A project cannot replace the observing entry point with a local script.
    fs::write(dir.join("observe"), "#!/usr/bin/env nus\nexit 41\n").unwrap();
    if draft {
        let fields =
            serde_json::json!({"fields":[{"path":["args","message"],"value":"a; $x ' b"}]});
        cmd.args(["--draft-json", &fields.to_string(), "rows"]);
    } else {
        cmd.args(["rows", "--", "a; $x ' b"]);
    }
    let out = cmd.output().unwrap();
    let events = events(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&stream(&events, "stderr"))
    );
    assert_eq!(stream(&events, "stdout"), b"a; $x ' b\n");
    assert_eq!(fs::read_to_string(dir.join("calls")).unwrap(), "x");
}

fn message_draft(values: &[&str]) -> String {
    let fields = values
        .iter()
        .map(|value| serde_json::json!({"path":["args","message"],"value":value}))
        .collect::<Vec<_>>();
    serde_json::json!({"fields": fields}).to_string()
}

#[test]
fn observe_mise_preserves_the_checked_separator_once() {
    for (mode, values) in [
        ("optional", &["--format"][..]),
        ("automatic", &["--format"]),
        ("optional", &["--"]),
        ("required", &["--format"]),
        ("preserve", &["--", "--format"]),
        ("optional", &["--help"]),
        ("required", &["-h"]),
        ("preserve", &["--"]),
    ] {
        let Some((dir, mut cmd)) = mise_project(&format!(
            r#"usage = '''
flag "--format"
arg "<message>..." double_dash="{mode}"
'''
run = '[$env.usage_message? $env.usage_format?] | to json -r | save received'"#
        )) else {
            return;
        };
        let out = cmd
            .args(["--draft-json", &message_draft(values), "record"])
            .output()
            .unwrap();
        let received = dir.path().join("received");
        if matches!(values, ["--help" | "-h"]) || (mode == "preserve" && values == ["--"]) {
            assert!(
                !out.status.success() && out.stdout.is_empty(),
                "{mode} {values:?} {out:?}"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Mise"),
                "{mode} {values:?} {out:?}"
            );
            assert!(!received.exists());
        } else {
            assert!(out.status.success(), "{mode} {values:?} {out:?}");
            let got: Value = serde_json::from_slice(&fs::read(received).unwrap()).unwrap();
            assert_eq!(
                got,
                serde_json::json!([values.join(" "), null]),
                "{mode} {values:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn observe_mise_checks_both_file_argv_and_task_binding() {
    use std::os::unix::fs::PermissionsExt;
    for mode in ["optional", "required"] {
        let Some((dir, mut cmd)) = mise_project(r#"file = "record.nu""#) else {
            return;
        };
        let script = dir.path().join("record.nu");
        fs::write(
            &script,
            format!(
                r#"#!{}
#USAGE flag "--format"
#USAGE arg "<message>" double_dash="{mode}"
[$usage.args.message $env.usage_message?] | to json -r | save received
"#,
                env!("CARGO_BIN_EXE_nus")
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let out = cmd
            .args(["--draft-json", &message_draft(&["--format"]), "record"])
            .output()
            .unwrap();
        let received = dir.path().join("received");
        if mode == "required" {
            assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Mise"),
                "{out:?}"
            );
            assert!(!received.exists());
        } else {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&stream(&events(&out.stdout), "stderr"))
            );
            let got: Value = serde_json::from_slice(&fs::read(received).unwrap()).unwrap();
            assert_eq!(got, serde_json::json!(["--format", "--format"]));
        }
    }
}

#[test]
fn observe_mise_uses_the_nested_contract_and_leaves_raw_invocations_alone() {
    for draft in [false, true] {
        let Some((dir, mut cmd)) = mise_project(
            r#"usage = '''
cmd "show" {
    flag "--format"
    arg "<message>..." double_dash="required"
}
'''
run = '$env.usage_message | save received'"#,
        ) else {
            return;
        };
        if draft {
            let mut fields: Value = serde_json::from_str(&message_draft(&["--format"])).unwrap();
            fields["command"] = serde_json::json!(["show"]);
            cmd.args(["--draft-json", &fields.to_string(), "record"]);
        } else {
            cmd.args(["record", "--", "show", "--", "--format"]);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join("received")).unwrap(),
            "--format"
        );
    }
}

#[test]
fn task_names_cannot_inject_mise_runner_flags() {
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["observe", "--mise", "--", "--help"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
}

#[test]
fn task_patterns_are_rejected_before_spawning_mise() {
    for pattern in ["*", "test:*", "{a,b}", "task?", "task[12]", "//...:check"] {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .env("PATH", "")
            .args(["observe", "--mise", pattern])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("literal Mise task"),
            "{out:?}"
        );
    }
}

#[test]
fn failure_to_spawn_mise_is_a_terminal_event() {
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .args(["observe", "--mise", "unavailable"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let event: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["failure"]["kind"], "spawn");
    assert_eq!(event["exit_code"], 1);
}
