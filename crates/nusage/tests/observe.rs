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
            assert!(!out.status.success(), "{mode} {values:?} {out:?}");
            let event: Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("{mode} {values:?}: {e} ({out:?})"));
            assert_eq!(event["event"], "finished");
            assert_eq!(event["failure"]["kind"], "validation");
            assert!(
                event["failure"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Mise"),
                "{mode} {values:?} {event}"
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
            assert!(!out.status.success(), "{out:?}");
            let event: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(event["event"], "finished");
            assert_eq!(event["failure"]["kind"], "validation");
            assert!(
                event["failure"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Mise"),
                "{event}"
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
    let event: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["reason"], "validation");
    assert_eq!(event["failure"]["kind"], "validation");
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
        let event: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(event["event"], "finished");
        assert_eq!(event["failure"]["kind"], "validation");
        assert!(
            event["failure"]["message"]
                .as_str()
                .unwrap()
                .contains("literal Mise task"),
            "{event}"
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

#[test]
fn pre_spawn_validation_failures_emit_jsonl_finished() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("ok.nu");
    fs::write(&script, "#!/usr/bin/env nus\nprint ok\n").unwrap();
    let script_str = script.to_str().unwrap();

    for (label, args, needle) in [
        ("missing_target", vec!["observe"], "missing required target"),
        (
            "missing_mise_target",
            vec!["observe", "--mise"],
            "missing required Mise task name",
        ),
        ("missing_file", vec!["observe", "missing.nu"], "script file"),
        (
            "context_without_draft",
            vec![
                "observe",
                "--context-json",
                r#"{"usage_env":{}}"#,
                script_str,
            ],
            "--context",
        ),
        (
            "invalid_draft_json",
            vec!["observe", "--draft-json", "{bad", script_str],
            "invalid draft",
        ),
        (
            "mise_task_separator",
            vec!["observe", "--mise", "demo", "--", "a", ":::", "b"],
            "starts another task",
        ),
        (
            "overlay_on_script",
            vec!["observe", "--overlay", "x.kdl", script_str],
            "spec file",
        ),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir.path())
            .env("PATH", "")
            .args(&args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{label}: {out:?}");
        let lines: Vec<Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{label}: {lines:?}");
        let event = &lines[0];
        assert_eq!(event["event"], "finished", "{label}: {event}");
        assert_eq!(event["reason"], "validation", "{label}: {event}");
        assert_eq!(event["exit_code"], 1, "{label}: {event}");
        assert_eq!(event["output_incomplete"], false, "{label}: {event}");
        assert_eq!(event["failure"]["kind"], "validation", "{label}: {event}");
        assert!(
            event["failure"]["message"]
                .as_str()
                .unwrap()
                .contains(needle),
            "{label}: expected `{needle}` in {event}"
        );
    }
}

#[cfg(unix)]
#[test]
fn graceful_cancel_reaps_immediately_without_waiting_out_grace() {
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((_dir, mut cmd)) = project(
        "grace-fast",
        r#"exec sh -c 'trap "echo bye; exit 0" TERM; echo ready; sleep 20 & wait'"#,
    ) else {
        return;
    };
    let mut child = cmd
        .args(["--grace-ms", "4000", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(reader.next().unwrap()["event"], "started");
    let first_out = reader.next().unwrap();
    assert_eq!(first_out["event"], "stdout", "{first_out}");

    let before = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(
        elapsed < Duration::from_millis(1500),
        "observer waited out grace period instead of reaping cleanly exited child: {elapsed:?}"
    );
    let finished = rest.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert!(
        finished["signal"].is_null(),
        "cleanly exiting child should not have been SIGKILLed: {finished}"
    );
    assert_eq!(finished["output_incomplete"], false);
    assert_eq!(finished["failure"]["output_incomplete"], false);
    let out_text = String::from_utf8(stream(&rest, "stdout")).unwrap();
    assert!(out_text.contains("bye"), "{out_text:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn normal_exit_with_detached_grandchild_finishes_within_drain_limit() {
    use std::time::{Duration, Instant};
    let Some((_dir, mut cmd)) = project(
        "detached-normal",
        r#"^sh -c 'setsid sh -c "sleep 10" </dev/null & echo done; exit 0'"#,
    ) else {
        return;
    };
    let before = Instant::now();
    let out = cmd
        .args(["--drain-ms", "100", "--timeout-ms", "15000", "run.nu"])
        .output()
        .unwrap();
    let elapsed = before.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "normal exit hung waiting for detached grandchild pipe: {elapsed:?}"
    );
    assert!(out.status.success(), "{out:?}");
    let events = events(&out.stdout);
    let stdout = String::from_utf8(stream(&events, "stdout")).unwrap();
    assert!(stdout.contains("done"), "{stdout:?}");
    let finished = events.last().unwrap();
    assert_eq!(finished["reason"], "exited");
    assert_eq!(finished["exit_code"], 0);
    assert_eq!(finished["output_incomplete"], true);
    assert!(finished["failure"].is_null(), "{finished}");
}

#[cfg(unix)]
#[test]
fn sighup_cancels_observed_process_group() {
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((_dir, mut cmd)) = project("sighup", "print ready; sleep 20sec") else {
        return;
    };
    let mut child = cmd
        .args(["--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(lines.next().unwrap()["event"], "started");
    assert_eq!(lines.next().unwrap()["event"], "stdout");
    let before = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let finished = lines.find(|e| e["event"] == "finished").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(129));
    assert!(before.elapsed() < Duration::from_secs(3));
    assert_eq!(finished["reason"], "hangup");
    assert_eq!(finished["exit_code"], 129);
    assert_eq!(finished["failure"]["kind"], "cancelled");
    assert_eq!(finished["failure"]["reason"], "hangup");
    assert_eq!(finished["output_incomplete"], false);
}

#[cfg(unix)]
#[test]
fn cancellation_kills_same_group_descendant_even_after_leader_exits_and_pipes_close() {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((dir, mut cmd)) = project(
        "leader-exit-descendant",
        r#"exec sh -c '
sh -c "trap \"\" TERM; echo \$\$ > descendant.pid; exec sleep 30" </dev/null >/dev/null 2>&1 &
while [ ! -s descendant.pid ]; do sleep 0.01; done
trap "exit 0" TERM
echo ready
sleep 20 &
wait
'"#,
    ) else {
        return;
    };
    let mut child = cmd
        .args(["--grace-ms", "150", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(reader.next().unwrap()["event"], "started");
    let first_out = reader.next().unwrap();
    assert_eq!(first_out["event"], "stdout", "{first_out}");

    let descendant_pid: i32 = fs::read_to_string(dir.path().join("descendant.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        kill(Pid::from_raw(descendant_pid), None).is_ok(),
        "descendant {descendant_pid} should be alive before cancellation"
    );

    let before = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(
        elapsed >= Duration::from_millis(120),
        "observer skipped grace period before escalating SIGKILL: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "observer hung waiting for descendant: {elapsed:?}"
    );
    let finished = rest.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert_eq!(finished["exit_code"], 143);
    assert_eq!(finished["failure"]["kind"], "cancelled");
    assert_eq!(finished["output_incomplete"], false);

    // The same-group descendant must already be dead when `nus observe` exits.
    assert_eq!(
        kill(Pid::from_raw(descendant_pid), None),
        Err(Errno::ESRCH),
        "same-group descendant {descendant_pid} survived after observe exited"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cancellation_kills_same_group_descendant_with_truncated_non_utf8_comm() {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::symlink,
        time::{Duration, Instant},
    };
    let sleep_path = Command::new("sh")
        .args(["-c", "command -v sleep"])
        .output()
        .unwrap();
    assert!(sleep_path.status.success(), "{sleep_path:?}");
    let sleep_bin = Path::new(std::str::from_utf8(&sleep_path.stdout).unwrap().trim()).to_owned();

    // 14 ASCII 'a' + 2-byte UTF-8 'é' = 16 bytes; Linux truncates task->comm at 15 bytes,
    // leaving an orphaned 0xc3 lead byte in `/proc/<pid>/stat`.
    let non_utf8_name = "aaaaaaaaaaaaaaé";
    let Some((dir, mut cmd)) = project(
        "non-utf8-comm",
        r#"exec sh -c '
sh -c "trap \"\" TERM; echo \$\$ > descendant.pid; exec ./aaaaaaaaaaaaaaé 30" </dev/null >/dev/null 2>&1 &
while [ ! -s descendant.pid ]; do sleep 0.01; done
trap "exit 0" TERM
echo ready
sleep 20 &
wait
'"#,
    ) else {
        return;
    };
    symlink(&sleep_bin, dir.path().join(non_utf8_name)).unwrap();

    let mut child = cmd
        .args(["--grace-ms", "150", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(reader.next().unwrap()["event"], "started");
    let first_out = reader.next().unwrap();
    assert_eq!(first_out["event"], "stdout", "{first_out}");

    let descendant_pid: i32 = fs::read_to_string(dir.path().join("descendant.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stat_path = format!("/proc/{descendant_pid}/stat");
    let wait_exec = Instant::now() + Duration::from_secs(2);
    loop {
        let raw = fs::read(&stat_path).unwrap();
        if raw.windows(15).any(|w| w == b"aaaaaaaaaaaaaa\xc3") {
            break;
        }
        assert!(
            Instant::now() < wait_exec,
            "descendant never exec'd truncated non-UTF-8 comm: {:?}",
            String::from_utf8_lossy(&raw)
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fs::read_to_string(&stat_path).is_err(),
        "expected /proc/<pid>/stat to be invalid UTF-8"
    );
    assert!(kill(Pid::from_raw(descendant_pid), None).is_ok());

    let before = Instant::now();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(
        elapsed >= Duration::from_millis(120),
        "observer skipped grace period on non-UTF-8 comm descendant: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    let finished = rest.last().unwrap();
    assert_eq!(finished["reason"], "terminate");
    assert_eq!(finished["failure"]["kind"], "cancelled");
    assert_eq!(
        kill(Pid::from_raw(descendant_pid), None),
        Err(Errno::ESRCH),
        "non-UTF-8 comm descendant {descendant_pid} survived after observe exited"
    );
}

#[cfg(unix)]
#[test]
fn broken_event_sink_during_forward_kills_lingering_same_group_descendant() {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    // Leader exits cleanly while a TERM-ignoring same-group descendant keeps writing to stdout.
    // Dropping the event reader triggers EPIPE during drain while the leader zombie still pins PGID.
    let Some((dir, mut cmd)) = project(
        "epipe-drain-descendant",
        r#"exec sh -c '
sh -c "trap \"\" TERM; echo \$\$ > descendant.pid; echo ready; i=0; while [ \$i -lt 40 ]; do sleep 0.03; echo tick-\$i; i=\$((i+1)); done; exec sleep 30" </dev/null &
while [ ! -s descendant.pid ]; do sleep 0.01; done
exit 0
'"#,
    ) else {
        return;
    };
    let mut child = cmd
        .args(["--drain-ms", "2000", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["event"],
        "started"
    );
    line.clear();
    reader.read_line(&mut line).unwrap();
    let ev: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ev["event"], "stdout", "{ev}");

    let descendant_pid: i32 = fs::read_to_string(dir.path().join("descendant.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        kill(Pid::from_raw(descendant_pid), None).is_ok(),
        "descendant {descendant_pid} should be alive before closing event pipe"
    );

    // Close the event sink so the next write inside `forward` fails with EPIPE.
    drop(reader);
    let before = Instant::now();
    let status = child.wait().unwrap();
    assert!(!status.success(), "{status:?}");
    assert!(before.elapsed() < Duration::from_secs(3));
    assert_eq!(
        kill(Pid::from_raw(descendant_pid), None),
        Err(Errno::ESRCH),
        "same-group descendant {descendant_pid} survived forward EPIPE cleanup"
    );
}

#[cfg(windows)]
#[test]
fn windows_cancellation_honors_grace_and_terminates_job_descendants() {
    use std::{
        io::{BufRead, BufReader, Write},
        time::{Duration, Instant},
    };
    if let Ok(role) = std::env::var("NUS_TEST_WIN_HELPER") {
        uucore::process::enable_ctrl_forwarding().unwrap();
        match role.as_str() {
            "descendant" => {
                fs::write("descendant.pid", std::process::id().to_string()).unwrap();
                for _ in 0..300 {
                    // Explicitly consume and ignore CTRL_BREAK so only Job termination stops us.
                    let _ = uucore::process::take_last_ctrl_signal();
                    std::thread::sleep(Duration::from_millis(100));
                }
                let _ = fs::write("escaped", "late");
            }
            "leader" => {
                let mut desc = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "windows_cancellation_honors_grace_and_terminates_job_descendants",
                    ])
                    .env("NUS_TEST_WIN_HELPER", "descendant")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let wait_pid = Instant::now() + Duration::from_secs(5);
                while fs::read_to_string("descendant.pid")
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    assert!(Instant::now() < wait_pid, "descendant did not write pid");
                    std::thread::sleep(Duration::from_millis(10));
                }
                println!("ready");
                std::io::stdout().flush().unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    if uucore::process::take_last_ctrl_signal().is_some() {
                        fs::write("ctrl_break.seen", "yes").unwrap();
                        println!("caught-break");
                        std::io::stdout().flush().unwrap();
                        std::process::exit(0);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = desc.kill();
                let _ = desc.wait();
                std::process::exit(1);
            }
            _ => panic!("unknown helper role: {role}"),
        }
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let exe = std::env::current_exe().unwrap();
    let spec = format!(
        "name \"winhelper\"\nbin {}\nflag \"--exact\"\nflag \"--nocapture\"\narg \"[filter]\"\n",
        serde_json::to_string(&exe.to_string_lossy()).unwrap()
    );
    fs::write(dir.join("winhelper.usage.kdl"), spec).unwrap();

    // Put the observer in its own console process group so we trigger cancellation only AFTER
    // observing the leader's readiness handshake instead of racing startup time.
    let mut observer_cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    uucore::process::configure_process_group(&mut observer_cmd);
    let mut observer = observer_cmd
        .current_dir(dir)
        .env("NUS_TEST_WIN_HELPER", "leader")
        .args([
            "observe",
            "--timeout-ms",
            "15000",
            "--grace-ms",
            "300",
            "winhelper.usage.kdl",
            "--",
            "--exact",
            "--nocapture",
            "windows_cancellation_honors_grace_and_terminates_job_descendants",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(observer.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(lines.next().unwrap()["event"], "started");

    // Accumulate decoded stdout across JSONL chunks before matching readiness or
    // `caught-break` so chunk splits never miss markers and no temporary borrows occur.
    let mut stdout_bytes = Vec::new();
    let mut saw_ready = false;
    let mut observed = Vec::new();
    for event in lines.by_ref() {
        if event["event"] == "stdout" {
            let decoded = STANDARD.decode(event["base64"].as_str().unwrap()).unwrap();
            stdout_bytes.extend_from_slice(&decoded);
        }
        observed.push(event);
        if String::from_utf8_lossy(&stdout_bytes).contains("ready") {
            saw_ready = true;
            break;
        }
    }
    assert!(
        saw_ready,
        "did not receive readiness handshake: {observed:?}"
    );

    let descendant_pid: u32 = fs::read_to_string(dir.join("descendant.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        uucore::process::send_signal_to_pid(descendant_pid, 0).is_ok(),
        "descendant {descendant_pid} should be alive before cancellation"
    );

    // Start cancellation only after readiness is confirmed, measuring elapsed grace from the
    // moment `CTRL_BREAK_EVENT` is sent so scheduling latency on `caught-break` cannot flake.
    let before_break = Instant::now();
    uucore::process::sys::generate_console_ctrl_event(
        uucore::windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
        observer.id(),
    )
    .unwrap();

    let mut saw_caught_break = String::from_utf8_lossy(&stdout_bytes).contains("caught-break");
    for event in lines {
        if event["event"] == "stdout" {
            let decoded = STANDARD.decode(event["base64"].as_str().unwrap()).unwrap();
            stdout_bytes.extend_from_slice(&decoded);
            if !saw_caught_break && String::from_utf8_lossy(&stdout_bytes).contains("caught-break")
            {
                saw_caught_break = true;
            }
        }
        observed.push(event);
    }
    let status = observer.wait().unwrap();
    let grace_elapsed = before_break.elapsed();
    assert_eq!(status.code(), Some(143), "{observed:?}");
    assert!(grace_elapsed < Duration::from_secs(5), "{grace_elapsed:?}");
    let finished = observed.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert_eq!(finished["exit_code"], 143);
    assert_eq!(finished["failure"]["kind"], "cancelled");

    // Both leader CTRL_BREAK handling AND grace wait + forced job termination must have happened.
    assert!(saw_caught_break, "{observed:?}");
    assert!(
        dir.join("ctrl_break.seen").exists(),
        "leader did not receive CTRL_BREAK_EVENT before forced job termination"
    );
    assert!(
        grace_elapsed >= Duration::from_millis(180),
        "observer terminated immediately after CTRL_BREAK without honoring grace period: {grace_elapsed:?}"
    );
    assert!(
        uucore::process::send_signal_to_pid(descendant_pid, 0).is_err(),
        "job descendant {descendant_pid} survived after observe exited"
    );
    assert!(!dir.join("escaped").exists());
}

#[cfg(windows)]
#[test]
fn windows_normal_exit_with_background_descendant_finishes_within_drain_limit() {
    use std::{
        io::Write,
        time::{Duration, Instant},
    };
    if let Ok(role) = std::env::var("NUS_TEST_WIN_NORMAL_HELPER") {
        match role.as_str() {
            "descendant" => {
                fs::write("descendant.pid", std::process::id().to_string()).unwrap();
                std::thread::sleep(Duration::from_secs(30));
            }
            "leader" => {
                let _desc = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "--nocapture",
                        "windows_normal_exit_with_background_descendant_finishes_within_drain_limit",
                    ])
                    .env("NUS_TEST_WIN_NORMAL_HELPER", "descendant")
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap();
                let wait_pid = Instant::now() + Duration::from_secs(5);
                while fs::read_to_string("descendant.pid")
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    assert!(Instant::now() < wait_pid, "descendant did not write pid");
                    std::thread::sleep(Duration::from_millis(10));
                }
                println!("done");
                std::io::stdout().flush().unwrap();
                std::process::exit(0);
            }
            _ => panic!("unknown helper role: {role}"),
        }
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let exe = std::env::current_exe().unwrap();
    let spec = format!(
        "name \"winbg\"\nbin {}\nflag \"--exact\"\nflag \"--nocapture\"\narg \"[filter]\"\n",
        serde_json::to_string(&exe.to_string_lossy()).unwrap()
    );
    fs::write(dir.join("winbg.usage.kdl"), spec).unwrap();

    // No `--timeout-ms`: normal leader exit must start `--drain-ms` immediately instead of
    // blocking on the Job Object until the 30-second background descendant exits.
    let before = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("NUS_TEST_WIN_NORMAL_HELPER", "leader")
        .args([
            "observe",
            "--drain-ms",
            "100",
            "winbg.usage.kdl",
            "--",
            "--exact",
            "--nocapture",
            "windows_normal_exit_with_background_descendant_finishes_within_drain_limit",
        ])
        .output()
        .unwrap();
    let elapsed = before.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "normal exit hung waiting for background job descendant: {elapsed:?}"
    );
    assert!(out.status.success(), "{out:?}");
    let evs = events(&out.stdout);
    let stdout = String::from_utf8(stream(&evs, "stdout")).unwrap();
    assert!(stdout.contains("done"), "{stdout:?}");
    let finished = evs.last().unwrap();
    assert_eq!(finished["reason"], "exited");
    assert_eq!(finished["exit_code"], 0);
    assert_eq!(finished["output_incomplete"], true);
    assert!(finished["failure"].is_null(), "{finished}");

    // Normal completion must NOT kill surviving background descendants (no JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).
    let desc_pid: u32 = fs::read_to_string(dir.join("descendant.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let still_alive = uucore::process::send_signal_to_pid(desc_pid, 0);
    let _ = uucore::process::send_signal_to_pid(desc_pid, 9);
    let cleanup_deadline = Instant::now() + Duration::from_secs(2);
    while uucore::process::send_signal_to_pid(desc_pid, 0).is_ok()
        && Instant::now() < cleanup_deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        still_alive.is_ok(),
        "normal completion killed surviving background descendant {desc_pid}: {still_alive:?}"
    );
}

#[test]
fn typed_error_exit_code_is_surfaced_in_finished() {
    let Some((_dir, mut cmd)) = project(
        "typed-err",
        r#"#NUSAGE nusage-error ("record<id: int>")"NotFound"
{_tag: "Err", error: {_tag: "NotFound", data: {id: 7}}}"#,
    ) else {
        return;
    };
    let out = cmd.arg("run.nu").output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let evs = events(&out.stdout);
    let finished = evs.last().unwrap();
    assert_eq!(finished["exit_code"], 3);
    assert_eq!(finished["reason"], "typed_error");
    assert_eq!(finished["output_incomplete"], false);
    assert_eq!(finished["failure"]["kind"], "typed_error");
    assert_eq!(finished["failure"]["code"], 3);
    let stderr = String::from_utf8(stream(&evs, "stderr")).unwrap();
    let envelope: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(envelope["_tag"], "Err");
    assert_eq!(envelope["error"]["_tag"], "NotFound");
    assert_eq!(envelope["error"]["data"]["id"], 7);

    // NUON-framed typed errors are also recognized by their stderr Err envelope.
    let Some((_dir_nuon, mut cmd_nuon)) = project(
        "typed-err-nuon",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("record<id: int>")"NotFound"
print -e "diagnostic note"
{_tag: "Err", error: {_tag: "NotFound", data: {id: 9}}}"#,
    ) else {
        return;
    };
    let out_nuon = cmd_nuon.arg("run.nu").output().unwrap();
    assert_eq!(out_nuon.status.code(), Some(3), "{out_nuon:?}");
    let evs_nuon = events(&out_nuon.stdout);
    let fin_nuon = evs_nuon.last().unwrap();
    assert_eq!(fin_nuon["exit_code"], 3);
    assert_eq!(fin_nuon["reason"], "typed_error");
    assert_eq!(fin_nuon["failure"]["kind"], "typed_error");

    // Multiline NUON typed errors (Nu 0.117 preserves literal newlines inside `to nuon` strings)
    // must still be recognized as `typed_error` rather than plain exit 3.
    let Some((_dir_multi, mut cmd_multi)) = project(
        "typed-err-nuon-multiline",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("string")"Fail"
print -e "diagnostic note"
{_tag: "Err", error: {_tag: "Fail", data: "one\ntwo"}}"#,
    ) else {
        return;
    };
    let out_multi = cmd_multi.arg("run.nu").output().unwrap();
    assert_eq!(out_multi.status.code(), Some(3), "{out_multi:?}");
    let evs_multi = events(&out_multi.stdout);
    let fin_multi = evs_multi.last().unwrap();
    assert_eq!(fin_multi["exit_code"], 3, "{fin_multi}");
    assert_eq!(fin_multi["reason"], "typed_error", "{fin_multi}");
    assert_eq!(fin_multi["failure"]["kind"], "typed_error", "{fin_multi}");
    assert_eq!(fin_multi["failure"]["code"], 3, "{fin_multi}");
    let multi_stderr = String::from_utf8(stream(&evs_multi, "stderr")).unwrap();
    let multi_envelope = multi_stderr
        .strip_prefix("diagnostic note\n")
        .unwrap_or(&multi_stderr)
        .trim();
    assert!(
        multi_envelope.contains('\n'),
        "expected Nu 0.117 `to nuon` to emit a multiline envelope: {multi_envelope:?}"
    );
    let parsed_multi = nuon::from_nuon(multi_envelope, None).unwrap();
    assert_eq!(
        parsed_multi
            .get_data_by_key("error")
            .unwrap()
            .get_data_by_key("data")
            .unwrap()
            .as_str()
            .unwrap(),
        "one\ntwo"
    );

    // Plain `exit 3` without a typed-error stderr envelope stays an ordinary exit failure.
    for (label, body) in [
        ("bare-exit-3", "exit 3"),
        ("stderr-exit-3", "print -e 'plain failure'\nexit 3"),
        (
            "malformed-garbage-exit-3",
            "print -e '{_tag: Err, garbage: 123}'\nexit 3",
        ),
        (
            "oversized-garbage-exit-3",
            "let pad = ('x' | fill -w 1100000 -c 'x')\nprint -e $\"{_tag: Err, error: {_tag: Bad}, garbage: \\\"($pad)\\\"}\"\nexit 3",
        ),
    ] {
        let Some((_dir_plain, mut cmd_plain)) = project(label, body) else {
            return;
        };
        let out_plain = cmd_plain.arg("run.nu").output().unwrap();
        assert_eq!(out_plain.status.code(), Some(3), "{label}: {out_plain:?}");
        let evs_plain = events(&out_plain.stdout);
        let fin_plain = evs_plain.last().unwrap();
        assert_eq!(fin_plain["exit_code"], 3, "{label}: {fin_plain}");
        assert_eq!(fin_plain["reason"], "exited", "{label}: {fin_plain}");
        assert_eq!(fin_plain["failure"]["kind"], "exit", "{label}: {fin_plain}");
        assert_eq!(fin_plain["failure"]["code"], 3, "{label}: {fin_plain}");
    }

    // Valid NUON typed error with 33+ inner `{_tag: Err` lines is classified as `typed_error`.
    let Some((_dir_33, mut cmd_33)) = project(
        "typed-err-nuon-33-inner",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("string")"Fail"
let payload = (1..33 | each { "{_tag: Err" } | str join (char nl))
{_tag: "Err", error: {_tag: "Fail", data: $payload}}"#,
    ) else {
        return;
    };
    let out_33 = cmd_33.arg("run.nu").output().unwrap();
    assert_eq!(out_33.status.code(), Some(3), "{out_33:?}");
    let evs_33 = events(&out_33.stdout);
    let fin_33 = evs_33.last().unwrap();
    assert_eq!(fin_33["reason"], "typed_error", "{fin_33}");
    assert_eq!(fin_33["failure"]["kind"], "typed_error", "{fin_33}");

    // 50,000 blank lines + `}` must complete in linear time (not quadratic) on both exit 0 and exit 3.
    for (label, exit_code) in [("blank-flood-0", 0), ("blank-flood-3", 3)] {
        let body = format!(
            "let blanks = ('' | fill -w 50000 -c (char nl))\nprint -e -n $\"($blanks)}}\" \nexit {exit_code}"
        );
        let Some((_dir_flood, mut cmd_flood)) = project(label, &body) else {
            return;
        };
        let started = std::time::Instant::now();
        let out_flood = cmd_flood.arg("run.nu").output().unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            out_flood.status.code(),
            Some(exit_code),
            "{label}: {out_flood:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "{label}: stderr classification delayed completion: {elapsed:?}"
        );
        let evs_flood = events(&out_flood.stdout);
        let fin_flood = evs_flood.last().unwrap();
        assert_eq!(fin_flood["reason"], "exited", "{label}: {fin_flood}");
        assert_eq!(fin_flood["exit_code"], exit_code, "{label}: {fin_flood}");
    }

    // Blocker 2 exact reproducer: 1,000,000 bytes of `"{_tag: Err\n"` + raw invalid UTF-8
    // `0x[ff 7d]` exiting 3 must classify in linear time as ordinary `exited` (never quadratic).
    let Some((_dir_bad_utf8, mut cmd_bad_utf8)) = project(
        "invalid-utf8-flood-3",
        r#"let prefix = (1..90910 | each { "{_tag: Err" } | str join (char nl) | str substring 0..<1000000 | encode utf8)
($prefix ++ 0x[ff 7d]) | print -e -n --raw
exit 3"#,
    ) else {
        return;
    };
    let started = std::time::Instant::now();
    let out_bad_utf8 = cmd_bad_utf8.arg("run.nu").output().unwrap();
    let elapsed = started.elapsed();
    assert_eq!(out_bad_utf8.status.code(), Some(3), "{out_bad_utf8:?}");
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "invalid-UTF-8 flood delayed completion: {elapsed:?}"
    );
    let evs_bad_utf8 = events(&out_bad_utf8.stdout);
    let bad_utf8_stderr = stream(&evs_bad_utf8, "stderr");
    assert_eq!(bad_utf8_stderr.len(), 1_000_002);
    assert!(
        bad_utf8_stderr.ends_with(&[0xff, 0x7d]),
        "expected raw non-UTF-8 suffix [0xff, 0x7d] on stderr"
    );
    let fin_bad_utf8 = evs_bad_utf8.last().unwrap();
    assert_eq!(fin_bad_utf8["reason"], "exited", "{fin_bad_utf8}");
    assert_eq!(fin_bad_utf8["failure"]["kind"], "exit", "{fin_bad_utf8}");

    // Raw binary garbage BEFORE a valid trailing NUON typed error must still classify as `typed_error`.
    let Some((_dir_bin_before, mut cmd_bin_before)) = project(
        "typed-err-nuon-after-binary",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("string")"Fail"
0x[ff fe 80 c3 0a] | print -e -n --raw
{_tag: "Err", error: {_tag: "Fail", data: "after binary"}}"#,
    ) else {
        return;
    };
    let out_bin_before = cmd_bin_before.arg("run.nu").output().unwrap();
    assert_eq!(out_bin_before.status.code(), Some(3), "{out_bin_before:?}");
    let evs_bin_before = events(&out_bin_before.stdout);
    let bin_before_stderr = stream(&evs_bin_before, "stderr");
    assert!(
        bin_before_stderr.starts_with(&[0xff, 0xfe, 0x80, 0xc3, 0x0a]),
        "expected raw binary prefix [0xff, 0xfe, 0x80, 0xc3, 0x0a] on stderr, got {:?}",
        &bin_before_stderr[..bin_before_stderr.len().min(32)]
    );
    let fin_bin_before = evs_bin_before.last().unwrap();
    assert_eq!(fin_bin_before["reason"], "typed_error", "{fin_bin_before}");
    assert_eq!(
        fin_bin_before["failure"]["kind"], "typed_error",
        "{fin_bin_before}"
    );

    // Blocker 3 exact reproducer: 6+ fake `{_tag: Err, error: fake` lines on stderr before AND
    // inside a 500 KB NUON `data` payload must classify as `typed_error`.
    let Some((_dir_500k, mut cmd_500k)) = project(
        "typed-err-nuon-500kb-fake-lines",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("string")"Fail"
let fakes = (1..6 | each { "{_tag: Err, error: fake" } | str join (char nl))
print -e $fakes
let pad = ("" | fill -w 512000 -c "x")
{_tag: "Err", error: {_tag: "Fail", data: $"($fakes)\n($pad)"}}"#,
    ) else {
        return;
    };
    let out_500k = cmd_500k.arg("run.nu").output().unwrap();
    assert_eq!(out_500k.status.code(), Some(3), "{out_500k:?}");
    let evs_500k = events(&out_500k.stdout);
    let fin_500k = evs_500k.last().unwrap();
    assert_eq!(fin_500k["reason"], "typed_error", "{fin_500k}");
    assert_eq!(fin_500k["failure"]["kind"], "typed_error", "{fin_500k}");

    // NUON typed errors with escaped quotes/braces, backslashes, single-quoted strings, and raw strings.
    let Some((_dir_quotes, mut cmd_quotes)) = project(
        "typed-err-nuon-escaped-strings",
        r#"#USAGE output (int)"nuon" default=#true
#NUSAGE nusage-error ("string")"Fail"
print -e "broken diagnostic \" and { and ' before envelope"
{_tag: "Err", error: {_tag: "Fail", data: "one\ntwo \" } \\\\ 'single } quote' r#'raw \" } ' string'#"}}"#,
    ) else {
        return;
    };
    let out_quotes = cmd_quotes.arg("run.nu").output().unwrap();
    assert_eq!(out_quotes.status.code(), Some(3), "{out_quotes:?}");
    let evs_quotes = events(&out_quotes.stdout);
    let fin_quotes = evs_quotes.last().unwrap();
    assert_eq!(fin_quotes["reason"], "typed_error", "{fin_quotes}");
    assert_eq!(fin_quotes["failure"]["kind"], "typed_error", "{fin_quotes}");

    // Hand-emitted NUON envelopes using single-quoted, raw strings (including embedded
    // `r##'` openers), Nu `#` comments, and prose/brace noise before the envelope.
    for (label, body, expected_reason, expected_failure_kind) in [
        (
            "nuon-single-quoted-literal",
            r#"print -e 'noise " with { unmatched'
print -e r##'{_tag: Err, error: {_tag: Fail, data: 'single } quote'}}'##
exit 3"#,
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-raw-string-literal",
            r#"print -e 'noise " with { unmatched'
print -e r##'{_tag: Err, error: {_tag: Fail, data: r#'raw " } ' string'#}}'##
exit 3"#,
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-raw-string-embedded-opener",
            r#"print -e r####'{_tag: Err, error: {_tag: Fail, data: r##'a } r##' z'##}}'####
exit 3"#,
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-trailing-comment",
            r#"print -e '{_tag: Err, error: {_tag: Fail, data: "ok"}} # trailing'
exit 3"#,
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-inner-comment-with-brace",
            "print -e \"{_tag: Err, error: {_tag: Fail, data: ok # } comment\n}}\"\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-prose-apostrophe-before-envelope",
            "print -e \"warning: can't read\"\nprint -e '{_tag: Err, error: {_tag: Fail, data: \"ok\"}}'\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-open-brace-apostrophe-before-envelope",
            "print -e \"{ can't\"\nprint -e '{_tag: Err, error: {_tag: Fail, data: \"ok\"}}'\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-garbage-with-commented-envelope",
            r#"print -e '{_tag: Err, garbage: 123} # {_tag: Err, error: {_tag: Fail, data: "ok"}}'
exit 3"#,
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-outer-colon-newline-indented",
            "print -e \"{_tag: Err, garbage:\n  {_tag: Err, error: {_tag: Fail, data: ok}}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-outer-colon-newline-indented-exact",
            "print -e \"{_tag: Err, garbage:\n  {_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-outer-colon-newline-col0",
            "print -e \"{_tag: Err, garbage:\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-outer-colon-comment-newline-col0",
            "print -e \"{_tag: Err, garbage: # comment\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-comment-bare-cr-before-envelope",
            "print -e -n \"# ignore\r{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-comment-bare-cr-after-envelope",
            "print -e -n \"{_tag: Err, error: {_tag: Fail, data: ok}} # text\rdiscard\"\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-comment-crlf-before-envelope",
            "print -e -n \"# ignore\r\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-comment-crlf-after-envelope-with-trailing-token",
            "print -e -n \"{_tag: Err, error: {_tag: Fail, data: ok}} # text\r\ndiscard\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-twelve-broken-raw-lines-before-envelope",
            "let broken = (1..12 | each { \"{ r#'broken\" } | str join (char nl))\nprint -e $broken\nprint -e '{_tag: Err, error: {_tag: Fail, data: \"ok\"}}'\nexit 3",
            "typed_error",
            "typed_error",
        ),
        (
            "nuon-unclosed-record-list-after-item-col0",
            "print -e -n \"{x: [1\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-top-level-list-indented",
            "print -e -n \"[\n  {_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-top-level-list-col0",
            "print -e -n \"[\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-unclosed-top-level-paren-col0",
            "print -e -n \"(\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "exited",
            "exit",
        ),
        (
            "nuon-six-fake-open-brace-lines-before-col0-envelope",
            "let fakes = (1..6 | each { \"{_tag: Err, error: fake\" } | str join (char nl))\nprint -e $fakes\nprint -e -n \"{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3",
            "typed_error",
            "typed_error",
        ),
    ] {
        let Some((_dir_lit, mut cmd_lit)) = project(label, body) else {
            return;
        };
        let out_lit = cmd_lit.arg("run.nu").output().unwrap();
        assert_eq!(out_lit.status.code(), Some(3), "{label}: {out_lit:?}");
        let evs_lit = events(&out_lit.stdout);
        let fin_lit = evs_lit.last().unwrap();
        assert_eq!(fin_lit["reason"], expected_reason, "{label}: {fin_lit}");
        assert_eq!(
            fin_lit["failure"]["kind"], expected_failure_kind,
            "{label}: {fin_lit}"
        );
    }
}

#[test]
fn stdin_null_detaches_child_from_parent_stdin() {
    use std::io::Write;
    let Some((_dir, mut cmd)) = project("stdin-null", r#"print -n ($in | describe)"#) else {
        return;
    };
    let mut child = cmd
        .args(["--stdin-null", "run.nu"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(b"should-not-arrive");
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let events = events(&out.stdout);
    assert_eq!(stream(&events, "stdout"), b"nothing");
}

#[cfg(unix)]
#[test]
fn observe_runs_kdl_binary_wrapper_with_overlay_and_draft() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("wraptool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        dir.join("wraptool.usage.kdl"),
        r#"name "wraptool"
bin "wraptool"
cmd "ls" {
    flag "--json"
    arg (int)"[limit]"
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("wraptool.overlay.kdl"),
        r#"cmd "ls" {
    output "text" default=#true
    output "json" framing="json" select="--json"
}
"#,
    )
    .unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Direct `.kdl` wrapper invocation with `--overlay` injects `--json` and runs `wraptool`.
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--overlay",
            "wraptool.overlay.kdl",
            "wraptool.usage.kdl",
            "--",
            "ls",
            "5",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let evs = events(&out.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --json 5\n");

    // 2. Wrapper draft produced by `explain` replays through `observe`.
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args([
            "explain",
            "--overlay",
            "wraptool.overlay.kdl",
            "wraptool.usage.kdl",
            "--",
            "ls",
            "7",
        ])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
    let draft = report["draft"].clone();
    let replayed = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--overlay",
            "wraptool.overlay.kdl",
            "--draft-json",
            &draft.to_string(),
            "wraptool.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(replayed.status.success(), "{replayed:?}");
    let evs = events(&replayed.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --json 7\n");

    // 3. Invalid wrapper draft emits JSONL validation failure and never runs the binary.
    let _ = fs::remove_file(dir.join("invoked"));
    let mut bad = draft;
    bad["fields"][0]["value"] = serde_json::json!("not-an-int");
    let refused = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--overlay",
            "wraptool.overlay.kdl",
            "--draft-json",
            &bad.to_string(),
            "wraptool.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let event: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["reason"], "validation");
    assert_eq!(event["exit_code"], 1);
    assert_eq!(event["failure"]["kind"], "validation");
    assert!(!dir.join("invoked").exists());

    // 4. Direct invalid binary wrapper arguments emit a single validation event and never spawn.
    let _ = fs::remove_file(dir.join("invoked"));
    let direct_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "wraptool.usage.kdl", "--", "ls", "not-an-int"])
        .output()
        .unwrap();
    assert_eq!(direct_bad.status.code(), Some(1), "{direct_bad:?}");
    let lines: Vec<Value> = std::str::from_utf8(&direct_bad.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["event"], "finished");
    assert_eq!(lines[0]["reason"], "validation");
    assert_eq!(lines[0]["exit_code"], 1);
    assert_eq!(lines[0]["failure"]["kind"], "validation");
    assert!(
        !dir.join("invoked").exists(),
        "invalid binary wrapper arguments must not spawn the executable"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_rejects_invalid_hidden_ancestor_and_positional_typed_args() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("wraptool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        dir.join("wraptool.usage.kdl"),
        r#"name "wraptool"
bin "wraptool"
flag (int)"--port <p>" env="WRAPTOOL_TEST_PORT"
flag (int)"--hidden-root <h>" hide=#true
flag (int)"--global-hidden <g>" global=#true hide=#true env="WRAPTOOL_TEST_GLOBAL_HIDDEN"
arg (int)"[root_count]"
cmd "ls" {
    flag (int)"--secret <n>" hide=#true env="WRAPTOOL_TEST_SECRET"
    arg (int)"[limit]"
}
"#,
    )
    .unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (label, args, env_pair) in [
        (
            "hidden_subcommand_flag",
            vec![
                "observe",
                "wraptool.usage.kdl",
                "--",
                "ls",
                "--secret",
                "nope",
            ],
            None,
        ),
        (
            "ancestor_flag",
            vec![
                "observe",
                "wraptool.usage.kdl",
                "--",
                "--port",
                "nope",
                "ls",
            ],
            None,
        ),
        (
            "hidden_ancestor_flag",
            vec![
                "observe",
                "wraptool.usage.kdl",
                "--",
                "--hidden-root",
                "nope",
                "ls",
            ],
            None,
        ),
        (
            "hidden_global_flag",
            vec![
                "observe",
                "wraptool.usage.kdl",
                "--",
                "ls",
                "--global-hidden",
                "nope",
            ],
            None,
        ),
        (
            "invalid_subcommand_positional",
            vec!["observe", "wraptool.usage.kdl", "--", "ls", "nope"],
            None,
        ),
        (
            "invalid_root_positional",
            vec!["observe", "wraptool.usage.kdl", "--", "nope"],
            None,
        ),
        (
            "root_env_fallback",
            vec!["observe", "wraptool.usage.kdl"],
            Some(("WRAPTOOL_TEST_PORT", "nope")),
        ),
        (
            "hidden_global_env_fallback",
            vec!["observe", "wraptool.usage.kdl", "--", "ls"],
            Some(("WRAPTOOL_TEST_GLOBAL_HIDDEN", "nope")),
        ),
        (
            "hidden_subcommand_env_fallback",
            vec!["observe", "wraptool.usage.kdl", "--", "ls"],
            Some(("WRAPTOOL_TEST_SECRET", "nope")),
        ),
    ] {
        let _ = fs::remove_file(dir.join("invoked"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        cmd.current_dir(dir)
            .env("PATH", &path)
            .env_remove("WRAPTOOL_TEST_PORT")
            .env_remove("WRAPTOOL_TEST_GLOBAL_HIDDEN")
            .env_remove("WRAPTOOL_TEST_SECRET")
            .args(&args);
        if let Some((k, v)) = env_pair {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{label}: {out:?}");
        let lines: Vec<Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{label}: {lines:?}");
        assert_eq!(lines[0]["event"], "finished", "{label}: {:?}", lines[0]);
        assert_eq!(lines[0]["reason"], "validation", "{label}: {:?}", lines[0]);
        assert_eq!(
            lines[0]["failure"]["kind"], "validation",
            "{label}: {:?}",
            lines[0]
        );
        assert!(
            !dir.join("invoked").exists(),
            "{label}: invalid binary wrapper invocation must never spawn the executable"
        );
    }

    // Valid typed arguments across ancestor, hidden, global-hidden, and positional parameters run.
    let _ = fs::remove_file(dir.join("invoked"));
    let ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .env_remove("WRAPTOOL_TEST_PORT")
        .env_remove("WRAPTOOL_TEST_GLOBAL_HIDDEN")
        .env_remove("WRAPTOOL_TEST_SECRET")
        .args([
            "observe",
            "wraptool.usage.kdl",
            "--",
            "--port",
            "8080",
            "--hidden-root",
            "2",
            "ls",
            "--secret",
            "3",
            "--global-hidden",
            "4",
            "5",
        ])
        .output()
        .unwrap();
    assert!(ok.status.success(), "{ok:?}");
    let evs = events(&ok.stdout);
    assert_eq!(
        stream(&evs, "stdout"),
        b"--port 8080 --hidden-root 2 ls --secret 3 --global-hidden 4 5\n"
    );
    assert!(dir.join("invoked").exists());
}

#[test]
fn observe_runs_http_kdl_wrapper_and_draft() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let Some(nu) = installed_nu() else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut req = String::new();
            reader.read_line(&mut req).unwrap();
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
            }
            let body = r#"[{"id":1,"name":"Fido"}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).unwrap();
        }
    });

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/http-petstore");
    let nus_dir = Path::new(env!("CARGO_BIN_EXE_nus"))
        .parent()
        .unwrap()
        .to_owned();
    let nu_dir = Path::new(nu).parent().unwrap().to_owned();
    let path = std::env::join_paths(
        [nus_dir, nu_dir]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let cache = tempfile::tempdir().unwrap();

    // 1. Raw HTTP wrapper invocation
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&fixture)
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", cache.path())
        .env("PETSTORE_URL", &url)
        .env("PETSTORE_TOKEN", "test-token")
        .args([
            "observe",
            "--http",
            "petstore.http.kdl",
            "petstore.usage.kdl",
            "--",
            "list-pets",
            "--limit",
            "2",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let evs = events(&out.stdout);
    let body: Value = serde_json::from_slice(&stream(&evs, "stdout")).unwrap();
    assert_eq!(body[0]["name"], "Fido");

    // 2. Wrapper draft replay through `observe --http`
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&fixture)
        .args([
            "explain",
            "--http",
            "petstore.http.kdl",
            "petstore.usage.kdl",
            "--",
            "list-pets",
            "--limit",
            "2",
        ])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
    let replayed = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&fixture)
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", cache.path())
        .env("PETSTORE_URL", &url)
        .env("PETSTORE_TOKEN", "test-token")
        .args([
            "observe",
            "--http",
            "petstore.http.kdl",
            "--draft-json",
            &report["draft"].to_string(),
            "petstore.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(replayed.status.success(), "{replayed:?}");
    let evs = events(&replayed.stdout);
    let body: Value = serde_json::from_slice(&stream(&evs, "stdout")).unwrap();
    assert_eq!(body[0]["id"], 1);
    server.join().unwrap();
}

#[test]
fn observe_protocol_wrapper_draft_context_env_does_not_leak_into_live_execution() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };
    let Some(nu) = installed_nu() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("items.usage.kdl"),
        r#"name "items"
bin "items"
cmd "list" {
    flag (int)"--limit <limit>" env="ITEMS_TEST_LIMIT" default="10"
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("items.http.kdl"),
        r#"base "http://127.0.0.1:0"
cmd "list" method="get" path="/items" {
    query "limit" flag="limit"
}
"#,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_server = Arc::clone(&seen);
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut req = String::new();
            reader.read_line(&mut req).unwrap();
            seen_server.lock().unwrap().push(req.trim().to_owned());
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
            }
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).unwrap();
        }
    });

    let nus_dir = Path::new(env!("CARGO_BIN_EXE_nus"))
        .parent()
        .unwrap()
        .to_owned();
    let nu_dir = Path::new(nu).parent().unwrap().to_owned();
    let path = std::env::join_paths(
        [nus_dir, nu_dir]
            .into_iter()
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let cache = dir.path().join(".cache");
    let draft = serde_json::json!({"version": 1, "command": ["list"], "fields": []}).to_string();
    let valid_ctx = serde_json::json!({"usage_env": {"ITEMS_TEST_LIMIT": "99"}}).to_string();

    // 1. Live env (`4`) takes precedence over draft validation context (`99`).
    let live_env = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir.path())
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", &cache)
        .env("ITEMS_URL", &url)
        .env("ITEMS_TEST_LIMIT", "4")
        .args([
            "observe",
            "--http",
            "items.http.kdl",
            "--draft-json",
            &draft,
            "--context-json",
            &valid_ctx,
            "items.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(live_env.status.success(), "{live_env:?}");

    // 2. Unset live env falls back to spec default (`10`), never validation context (`99`).
    let live_default = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir.path())
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", &cache)
        .env("ITEMS_URL", &url)
        .env_remove("ITEMS_TEST_LIMIT")
        .args([
            "observe",
            "--http",
            "items.http.kdl",
            "--draft-json",
            &draft,
            "--context-json",
            &valid_ctx,
            "items.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(live_default.status.success(), "{live_default:?}");

    // 3. Invalid validation context still rejects the draft before sending any request.
    let bad_ctx = serde_json::json!({"usage_env": {"ITEMS_TEST_LIMIT": "nope"}}).to_string();
    let refused = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir.path())
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", &cache)
        .env("ITEMS_URL", &url)
        .env("ITEMS_TEST_LIMIT", "4")
        .args([
            "observe",
            "--http",
            "items.http.kdl",
            "--draft-json",
            &draft,
            "--context-json",
            &bad_ctx,
            "items.usage.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let event: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["reason"], "validation");
    assert_eq!(event["failure"]["kind"], "validation");

    server.join().unwrap();
    let requests = seen.lock().unwrap();
    assert_eq!(
        *requests,
        vec![
            "GET /items?limit=4 HTTP/1.1".to_string(),
            "GET /items?limit=10 HTTP/1.1".to_string(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_hidden_and_nested_hidden_subcommands_without_spawning() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("hiddentool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        dir.join("hidden.usage.kdl"),
        r#"name "hiddentool"
bin "hiddentool"
cmd "ls" hide=#true {
    flag (int)"--secret <n>" hide=#true
    arg (int)"[limit]"
}
cmd "internal" hide=#true {
    flag (int)"--parent-n <n>" global=#true
    cmd "deep" {
        flag (int)"--depth <d>" hide=#true env="HIDDEN_DEEP_DEPTH"
        arg (int)"[count]"
    }
}
cmd "visible" {
    cmd "secret" hide=#true {
        flag (int)"--count <n>" default="nope"
        arg (int)"[limit]"
    }
}
"#,
    )
    .unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (label, args, env_pair) in [
        (
            "hidden_subcommand_flag_and_arg",
            vec![
                "observe",
                "hidden.usage.kdl",
                "--",
                "ls",
                "--secret",
                "nope",
                "nope",
            ],
            None,
        ),
        (
            "hidden_subcommand_flag_only",
            vec![
                "observe",
                "hidden.usage.kdl",
                "--",
                "ls",
                "--secret",
                "nope",
            ],
            None,
        ),
        (
            "hidden_subcommand_arg_only",
            vec!["observe", "hidden.usage.kdl", "--", "ls", "nope"],
            None,
        ),
        (
            "nested_hidden_parent_global_flag",
            vec![
                "observe",
                "hidden.usage.kdl",
                "--",
                "internal",
                "deep",
                "--parent-n",
                "nope",
            ],
            None,
        ),
        (
            "nested_hidden_child_env_fallback",
            vec!["observe", "hidden.usage.kdl", "--", "internal", "deep"],
            Some(("HIDDEN_DEEP_DEPTH", "nope")),
        ),
        (
            "nested_hidden_child_arg",
            vec![
                "observe",
                "hidden.usage.kdl",
                "--",
                "internal",
                "deep",
                "nope",
            ],
            None,
        ),
        (
            "visible_parent_hidden_child_invalid_default",
            vec!["observe", "hidden.usage.kdl", "--", "visible", "secret"],
            None,
        ),
    ] {
        let _ = fs::remove_file(dir.join("invoked"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        cmd.current_dir(dir)
            .env("PATH", &path)
            .env_remove("HIDDEN_DEEP_DEPTH")
            .args(&args);
        if let Some((k, v)) = env_pair {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{label}: {out:?}");
        let lines: Vec<Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{label}: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{label}: {:?}", lines[0]);
        assert_eq!(
            lines[0]["failure"]["kind"], "validation",
            "{label}: {:?}",
            lines[0]
        );
        assert!(
            !dir.join("invoked").exists(),
            "{label}: invalid hidden subcommand args must never spawn the binary"
        );
    }

    // Valid typed arguments on hidden and nested hidden subcommands run cleanly.
    let _ = fs::remove_file(dir.join("invoked"));
    let ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .env_remove("HIDDEN_DEEP_DEPTH")
        .args([
            "observe",
            "hidden.usage.kdl",
            "--",
            "ls",
            "--secret",
            "3",
            "5",
        ])
        .output()
        .unwrap();
    assert!(ok.status.success(), "{ok:?}");
    let evs = events(&ok.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --secret 3 5\n");
    assert!(dir.join("invoked").exists());
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_resolves_reused_short_flags_to_exact_owner_without_spawning() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("shorttool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        dir.join("reused.usage.kdl"),
        r#"name "shorttool"
bin "shorttool"
flag (int)"-p --port <n>" hide=#true global=#true env="REVIEW_PORT"
cmd "ls" {
    flag (string)"-p --path <path>"
}
"#,
    )
    .unwrap();

    fs::write(
        dir.join("reused-default.usage.kdl"),
        r#"name "shorttool"
bin "shorttool"
flag (int)"-p --port <n>" hide=#true global=#true default="nope"
cmd "ls" {
    flag (string)"-p --path <path>"
}
"#,
    )
    .unwrap();

    fs::write(
        dir.join("reused-shadow.usage.kdl"),
        r#"name "shorttool"
bin "shorttool"
flag (int)"-p --port <n>" hide=#true global=#true
cmd "ls" {
    flag (string)"-p --path <path>" global=#true
}
"#,
    )
    .unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (label, spec, args, env_pair) in [
        (
            "long_port_after_subcommand",
            "reused.usage.kdl",
            vec!["ls", "--port", "nope"],
            None,
        ),
        (
            "long_port_before_subcommand",
            "reused.usage.kdl",
            vec!["--port", "nope", "ls"],
            None,
        ),
        (
            "env_fallback_review_port",
            "reused.usage.kdl",
            vec!["ls"],
            Some(("REVIEW_PORT", "nope")),
        ),
        (
            "invalid_default_on_root_port",
            "reused-default.usage.kdl",
            vec!["ls"],
            None,
        ),
    ] {
        let _ = fs::remove_file(dir.join("invoked"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        cmd.current_dir(dir)
            .env("PATH", &path)
            .env_remove("REVIEW_PORT")
            .args(["observe", spec, "--"])
            .args(&args);
        if let Some((k, v)) = env_pair {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{label}: {out:?}");
        let lines: Vec<Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{label}: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{label}: {:?}", lines[0]);
        assert!(
            !dir.join("invoked").exists(),
            "{label}: reused-short invalid type must never spawn binary"
        );
    }

    // Valid `--path /tmp/x --port 42` on `reused.usage.kdl` spawns cleanly.
    let _ = fs::remove_file(dir.join("invoked"));
    let ok_long = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .env_remove("REVIEW_PORT")
        .args([
            "observe",
            "reused.usage.kdl",
            "--",
            "ls",
            "--path",
            "/tmp/x",
            "--port",
            "42",
        ])
        .output()
        .unwrap();
    assert!(ok_long.status.success(), "{ok_long:?}");
    let evs = events(&ok_long.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --path /tmp/x --port 42\n");

    // When `ls` shadows `-p` as global, `ls -p /tmp/x --port 42` binds `-p` as string and `--port` as int.
    let _ = fs::remove_file(dir.join("invoked"));
    let ok_shadow = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .env_remove("REVIEW_PORT")
        .args([
            "observe",
            "reused-shadow.usage.kdl",
            "--",
            "ls",
            "-p",
            "/tmp/x",
            "--port",
            "42",
        ])
        .output()
        .unwrap();
    assert!(ok_shadow.status.success(), "{ok_shadow:?}");
    let evs = events(&ok_shadow.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls -p /tmp/x --port 42\n");
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_hidden_variadic_positional_spellings_without_spawning() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("vartool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (index, spelling) in [
        "[limit]...",
        "[limit...]",
        "<limit...>",
        "[limit]…",
        "<limit>…",
    ]
    .iter()
    .enumerate()
    {
        let spec_name = format!("hidden-var-{index}.usage.kdl");
        fs::write(
            dir.join(&spec_name),
            format!(
                "name \"vartool\"\nbin \"vartool\"\ncmd \"ls\" hide=#true {{\n    arg (int)\"{spelling}\"\n}}\n"
            ),
        )
        .unwrap();

        let _ = fs::remove_file(dir.join("invoked"));
        let bad = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", &spec_name, "--", "ls", "1", "nope"])
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(1), "{spelling}: {bad:?}");
        let lines: Vec<Value> = std::str::from_utf8(&bad.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{spelling}: {lines:?}");
        assert_eq!(
            lines[0]["reason"], "validation",
            "{spelling}: {:?}",
            lines[0]
        );
        assert_eq!(
            lines[0]["failure"]["kind"], "validation",
            "{spelling}: {:?}",
            lines[0]
        );
        assert!(
            !dir.join("invoked").exists(),
            "{spelling}: invalid hidden variadic positional must never spawn binary"
        );

        let _ = fs::remove_file(dir.join("invoked"));
        let ok = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", &spec_name, "--", "ls", "1", "2"])
            .output()
            .unwrap();
        assert!(ok.status.success(), "{spelling}: {ok:?}");
        let evs = events(&ok.stdout);
        assert_eq!(stream(&evs, "stdout"), b"ls 1 2\n", "{spelling}");
        assert!(dir.join("invoked").exists(), "{spelling}");
    }
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_value_names_and_sigil_args_without_spawning() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("vntool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    struct Case {
        label: &'static str,
        arg_decl: &'static str,
        bad_argv: &'static [&'static str],
        ok_argv: &'static [&'static str],
        expected_stdout: &'static [u8],
    }
    let cases = [
        Case {
            label: "single_value_name",
            arg_decl: r#"arg (int)"<limit>" { value_names "COUNT" }"#,
            bad_argv: &["sentinel", "nope"],
            ok_argv: &["sentinel", "7"],
            expected_stdout: b"sentinel 7\n",
        },
        Case {
            label: "multiple_value_names",
            arg_decl: r#"arg (int)"<pair>" { value_names "FROM" "TO" }"#,
            bad_argv: &["sentinel", "1", "nope"],
            ok_argv: &["sentinel", "1", "2"],
            expected_stdout: b"sentinel 1 2\n",
        },
        Case {
            label: "sigil_prop_and_value_names",
            arg_decl: r#"arg (int)"[@rev]" sigil="@" { value_names "REV" }"#,
            bad_argv: &["sentinel", "@nope"],
            ok_argv: &["sentinel", "@7"],
            expected_stdout: b"sentinel @7\n",
        },
        Case {
            label: "sigil_child_and_value_names",
            arg_decl: r#"arg (int)"[@rev]" { sigil "@"; value_names "REV" }"#,
            bad_argv: &["sentinel", "@nope"],
            ok_argv: &["sentinel", "@7"],
            expected_stdout: b"sentinel @7\n",
        },
    ];

    for Case {
        label,
        arg_decl,
        bad_argv,
        ok_argv,
        expected_stdout,
    } in cases
    {
        for (visibility, hide_attr) in [("visible", ""), ("hidden", " hide=#true")] {
            let spec_name = format!("vn-{label}-{visibility}.usage.kdl");
            fs::write(
                dir.join(&spec_name),
                format!(
                    "name \"vntool\"\nbin \"vntool\"\ncmd \"sentinel\"{hide_attr} {{\n    {arg_decl}\n}}\n"
                ),
            )
            .unwrap();

            let _ = fs::remove_file(dir.join("invoked"));
            let bad = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", &spec_name, "--"])
                .args(bad_argv)
                .output()
                .unwrap();
            assert_eq!(
                bad.status.code(),
                Some(1),
                "{label} ({visibility}): {bad:?}"
            );
            let lines: Vec<Value> = std::str::from_utf8(&bad.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines.len(), 1, "{label} ({visibility}): {lines:?}");
            assert_eq!(
                lines[0]["reason"], "validation",
                "{label} ({visibility}): {:?}",
                lines[0]
            );
            assert_eq!(
                lines[0]["failure"]["kind"], "validation",
                "{label} ({visibility}): {:?}",
                lines[0]
            );
            assert!(
                !dir.join("invoked").exists(),
                "{label} ({visibility}): invalid value_names typed arg must never spawn binary"
            );

            let _ = fs::remove_file(dir.join("invoked"));
            let ok = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", &spec_name, "--"])
                .args(ok_argv)
                .output()
                .unwrap();
            assert!(ok.status.success(), "{label} ({visibility}): {ok:?}");
            let evs = events(&ok.stdout);
            assert_eq!(
                stream(&evs, "stdout"),
                expected_stdout,
                "{label} ({visibility})"
            );
            assert!(dir.join("invoked").exists(), "{label} ({visibility})");
        }
    }
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_enforces_live_dynamic_choices_for_direct_and_draft_runs() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("choicetool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (visibility, hide_attr) in [("visible", ""), ("hidden", " hide=#true")] {
        let spec_name = format!("choices-{visibility}.usage.kdl");
        fs::write(
            dir.join(&spec_name),
            format!(
                "name \"choicetool\"\nbin \"choicetool\"\ncmd \"sentinel\"{hide_attr} {{\n    arg \"<item>\" {{ choices run=\"echo allowed\" }}\n}}\n"
            ),
        )
        .unwrap();

        // 1. Direct `nus observe` rejects invalid dynamic choice without spawning binary.
        let _ = fs::remove_file(dir.join("invoked"));
        let bad_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", &spec_name, "--", "sentinel", "nope"])
            .output()
            .unwrap();
        assert_eq!(
            bad_direct.status.code(),
            Some(1),
            "{visibility} direct bad: {bad_direct:?}"
        );
        let lines: Vec<Value> = std::str::from_utf8(&bad_direct.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{visibility} direct bad: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
        assert_eq!(lines[0]["failure"]["kind"], "validation", "{lines:?}");
        assert!(
            !dir.join("invoked").exists(),
            "{visibility}: invalid dynamic choice must never spawn binary"
        );

        // 2. Direct `nus observe` accepts valid dynamic choice and spawns binary.
        let _ = fs::remove_file(dir.join("invoked"));
        let ok_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", &spec_name, "--", "sentinel", "allowed"])
            .output()
            .unwrap();
        assert!(
            ok_direct.status.success(),
            "{visibility} direct ok: {ok_direct:?}"
        );
        let evs = events(&ok_direct.stdout);
        assert_eq!(stream(&evs, "stdout"), b"sentinel allowed\n");
        assert!(dir.join("invoked").exists(), "{visibility} direct ok");

        // 3. Draft replay for visible command rejects invalid choice and accepts valid choice.
        if visibility == "visible" {
            let explain_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["explain", &spec_name, "--", "sentinel", "nope"])
                .output()
                .unwrap();
            assert!(explain_bad.status.success(), "{explain_bad:?}");
            let bad_report: Value = serde_json::from_slice(&explain_bad.stdout).unwrap();
            assert!(bad_report["valid"].is_null(), "{bad_report}");
            let bad_draft = bad_report["draft"].to_string();
            assert!(!bad_report["draft"].is_null(), "{bad_report}");

            let _ = fs::remove_file(dir.join("invoked"));
            let replay_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", "--draft-json", &bad_draft, &spec_name])
                .output()
                .unwrap();
            assert_eq!(replay_bad.status.code(), Some(1), "{replay_bad:?}");
            let lines: Vec<Value> = std::str::from_utf8(&replay_bad.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
            assert_eq!(lines[0]["failure"]["kind"], "validation", "{lines:?}");
            assert!(
                !dir.join("invoked").exists(),
                "draft replay with invalid dynamic choice must never spawn binary"
            );

            let explain_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["explain", &spec_name, "--", "sentinel", "allowed"])
                .output()
                .unwrap();
            assert!(explain_ok.status.success(), "{explain_ok:?}");
            let ok_report: Value = serde_json::from_slice(&explain_ok.stdout).unwrap();
            assert!(ok_report["valid"].is_null(), "{ok_report}");
            let ok_draft = ok_report["draft"].to_string();

            let _ = fs::remove_file(dir.join("invoked"));
            let replay_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", "--draft-json", &ok_draft, &spec_name])
                .output()
                .unwrap();
            assert!(replay_ok.status.success(), "{replay_ok:?}");
            let evs = events(&replay_ok.stdout);
            assert_eq!(stream(&evs, "stdout"), b"sentinel allowed\n");
            assert!(dir.join("invoked").exists());
        } else {
            // Hidden binary subcommands are excluded from the public model tree, so `explain`
            // must mark them non-editable with `draft: null` and `contract: null` rather than
            // advertising a draft that `observe --draft-json` cannot replay.
            let explain_hidden = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["explain", &spec_name, "--", "sentinel", "allowed"])
                .output()
                .unwrap();
            assert!(explain_hidden.status.success(), "{explain_hidden:?}");
            let hidden_report: Value = serde_json::from_slice(&explain_hidden.stdout).unwrap();
            assert!(hidden_report["contract"].is_null(), "{hidden_report}");
            assert_eq!(hidden_report["editable"], false, "{hidden_report}");
            assert!(hidden_report["draft"].is_null(), "{hidden_report}");

            let forged = serde_json::json!({
                "version": 1,
                "command": ["sentinel"],
                "fields": [{"path": ["args", "item"], "value": "allowed"}],
            });
            let _ = fs::remove_file(dir.join("invoked"));
            let replay_forged = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", "--draft-json", &forged.to_string(), &spec_name])
                .output()
                .unwrap();
            assert_eq!(replay_forged.status.code(), Some(1), "{replay_forged:?}");
            let lines: Vec<Value> = std::str::from_utf8(&replay_forged.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
            assert!(!dir.join("invoked").exists());
        }
    }

    // 4. Failing dynamic choice provider refuses to spawn the binary.
    fs::write(
        dir.join("failing-choices.usage.kdl"),
        r#"name "choicetool"
bin "choicetool"
cmd "sentinel" {
    arg "<item>" { choices run="exit 1" }
}
"#,
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("invoked"));
    let failing = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "failing-choices.usage.kdl",
            "--",
            "sentinel",
            "any",
        ])
        .output()
        .unwrap();
    assert_eq!(failing.status.code(), Some(1), "{failing:?}");
    let lines: Vec<Value> = std::str::from_utf8(&failing.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
    assert!(
        !dir.join("invoked").exists(),
        "failing dynamic choice provider must never spawn binary"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_strips_draft_mount_outputs_and_requires_live_mounts() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("mounttool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // Failing live mount must never accept draft-only `mount_outputs` for either dynamic-choices
    // or static mounted subcommands, and must execute neither the fake choices provider nor binary.
    fs::write(
        dir.join("failing-mount.usage.kdl"),
        r#"name "mounttool"
bin "mounttool"
cmd "dynamic" {
    mount run="exit 1"
}
"#,
    )
    .unwrap();

    for (label, mount_kdl) in [
        (
            "dynamic_mounted_choices",
            r#"cmd "leaf" { arg "<item>" { choices run="echo provider >> ran; echo allowed" } }"#,
        ),
        ("static_mounted_command", r#"cmd "leaf" { arg "<item>" }"#),
    ] {
        let ctx = serde_json::json!({"mount_outputs": {"exit 1": mount_kdl}}).to_string();
        let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "explain",
                "--context-json",
                &ctx,
                "failing-mount.usage.kdl",
                "--",
                "dynamic",
                "leaf",
                "allowed",
            ])
            .output()
            .unwrap();
        assert!(explained.status.success(), "{label}: {explained:?}");
        let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
        assert!(!report["draft"].is_null(), "{label}: {report}");
        let draft = report["draft"].to_string();

        let _ = fs::remove_file(dir.join("invoked"));
        let _ = fs::remove_file(dir.join("ran"));
        let refused = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "observe",
                "--context-json",
                &ctx,
                "--draft-json",
                &draft,
                "failing-mount.usage.kdl",
            ])
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(1), "{label}: {refused:?}");
        let lines: Vec<Value> = std::str::from_utf8(&refused.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{label}: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{label}: {lines:?}");
        assert_eq!(
            lines[0]["failure"]["kind"], "validation",
            "{label}: {lines:?}"
        );
        assert!(
            !dir.join("ran").exists(),
            "{label}: draft-only mounted choices provider must never execute"
        );
        assert!(
            !dir.join("invoked").exists(),
            "{label}: draft-only mount_outputs must never spawn binary"
        );
    }

    // Direct `observe` against a failing live mount also rejects cleanly without spawning.
    let _ = fs::remove_file(dir.join("invoked"));
    let direct_fail = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "failing-mount.usage.kdl",
            "--",
            "dynamic",
            "leaf",
            "allowed",
        ])
        .output()
        .unwrap();
    assert_eq!(direct_fail.status.code(), Some(1), "{direct_fail:?}");
    assert!(!dir.join("invoked").exists());

    // Positive control: a working live mount resolves natively, and a draft whose offline
    // `mount_outputs` omitted the real live mount's `choices run=` is still checked live.
    let live_mount_cmd = r#"printf 'cmd "leaf" { arg "<item>" { choices run="echo allowed" } }\n'"#;
    fs::write(
        dir.join("live-mount.usage.kdl"),
        format!(
            "name \"mounttool\"\nbin \"mounttool\"\ncmd \"dynamic\" {{\n    mount run={}\n}}\n",
            serde_json::to_string(live_mount_cmd).unwrap()
        ),
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("invoked"));
    let live_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "live-mount.usage.kdl",
            "--",
            "dynamic",
            "leaf",
            "allowed",
        ])
        .output()
        .unwrap();
    assert!(live_ok.status.success(), "{live_ok:?}");
    let evs = events(&live_ok.stdout);
    assert_eq!(stream(&evs, "stdout"), b"dynamic leaf allowed\n");
    assert!(dir.join("invoked").exists());

    let lenient_ctx = serde_json::json!({
        "mount_outputs": { (live_mount_cmd): r#"cmd "leaf" { arg "<item>" }"# }
    })
    .to_string();
    let lenient_draft = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &lenient_ctx,
            "live-mount.usage.kdl",
            "--",
            "dynamic",
            "leaf",
            "nope",
        ])
        .output()
        .unwrap();
    assert!(lenient_draft.status.success(), "{lenient_draft:?}");
    let lenient_report: Value = serde_json::from_slice(&lenient_draft.stdout).unwrap();
    assert_eq!(lenient_report["valid"], true, "{lenient_report}");

    let _ = fs::remove_file(dir.join("invoked"));
    let live_reject = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &lenient_ctx,
            "--draft-json",
            &lenient_report["draft"].to_string(),
            "live-mount.usage.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(live_reject.status.code(), Some(1), "{live_reject:?}");
    assert!(
        !dir.join("invoked").exists(),
        "live mount choices must reject invalid value even when offline mount_outputs omitted choices"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_shared_long_aliases_without_spawning() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("aliastool");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    for (visibility, hide_attr) in [("visible", ""), ("hidden", " hide=#true")] {
        let spec_name = format!("shared-alias-{visibility}.usage.kdl");
        fs::write(
            dir.join(&spec_name),
            format!(
                r#"name "aliastool"
bin "aliastool"
cmd "sentinel"{hide_attr} {{
    flag (string)"--left <x>" {{ alias "--value" }}
    flag (int)"--right <x>" {{ alias "--value" }}
}}
"#
            ),
        )
        .unwrap();

        let _ = fs::remove_file(dir.join("invoked"));
        let bad = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", &spec_name, "--", "sentinel", "--right", "nope"])
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(1), "{visibility}: {bad:?}");
        let lines: Vec<Value> = std::str::from_utf8(&bad.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{visibility}: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{visibility}: {lines:?}");
        assert!(
            !dir.join("invoked").exists(),
            "{visibility}: shared long alias must not mask --right int validation"
        );

        let _ = fs::remove_file(dir.join("invoked"));
        let ok = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "observe", &spec_name, "--", "sentinel", "--left", "nope", "--right", "42",
            ])
            .output()
            .unwrap();
        assert!(ok.status.success(), "{visibility}: {ok:?}");
        let evs = events(&ok.stdout);
        assert_eq!(
            stream(&evs, "stdout"),
            b"sentinel --left nope --right 42\n",
            "{visibility}"
        );
        assert!(dir.join("invoked").exists(), "{visibility}");

        if visibility == "visible" {
            let bad_draft = serde_json::json!({
                "version": 1,
                "command": ["sentinel"],
                "fields": [{"path": ["flags", "right"], "value": "nope"}],
            });
            let _ = fs::remove_file(dir.join("invoked"));
            let bad_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args([
                    "observe",
                    "--draft-json",
                    &bad_draft.to_string(),
                    &spec_name,
                ])
                .output()
                .unwrap();
            assert_eq!(bad_replay.status.code(), Some(1), "{bad_replay:?}");
            assert!(!dir.join("invoked").exists());

            let ok_draft = serde_json::json!({
                "version": 1,
                "command": ["sentinel"],
                "fields": [
                    {"path": ["flags", "left"], "value": "nope"},
                    {"path": ["flags", "right"], "value": "42"},
                ],
            });
            let _ = fs::remove_file(dir.join("invoked"));
            let ok_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir)
                .env("PATH", &path)
                .args(["observe", "--draft-json", &ok_draft.to_string(), &spec_name])
                .output()
                .unwrap();
            assert!(ok_replay.status.success(), "{ok_replay:?}");
            assert!(dir.join("invoked").exists());
        }
    }
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_runs_dynamic_choices_provider_once_with_selector_injection() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("selecttool");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    fs::write(
        dir.join("select.usage.kdl"),
        r#"name "selecttool"
bin "selecttool"
cmd "ls" {
    flag "--json"
    arg "<item>" { choices run="echo tick >> provider.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" select="--json"
}
cmd "render" {
    flag "--template <format>" { choices run="echo selector >> selector.log; echo text" }
    arg "<item>" { choices run="echo tick >> provider.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" { nusage-args "--template" "json" }
}
"#,
    )
    .unwrap();

    // 1. Direct observe with `--json` auto-injection runs `<item>`'s provider exactly once.
    let _ = fs::remove_file(dir.join("provider.log"));
    let direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "select.usage.kdl", "--", "ls", "allowed"])
        .output()
        .unwrap();
    assert!(direct.status.success(), "{direct:?}");
    let evs = events(&direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --json allowed\n");
    let runs: Vec<_> = fs::read_to_string(dir.join("provider.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        runs,
        vec!["tick"],
        "direct observe ran provider more than once"
    );

    // 2. Draft replay with `--json` auto-injection also runs `<item>`'s provider exactly once.
    let _ = fs::remove_file(dir.join("provider.log"));
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "select.usage.kdl", "--", "ls", "allowed"])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    assert!(
        !dir.join("provider.log").exists(),
        "offline explain must not execute choices provider"
    );
    let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
    let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &report["draft"].to_string(),
            "select.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay.status.success(), "{replay:?}");
    let evs = events(&replay.stdout);
    assert_eq!(stream(&evs, "stdout"), b"ls --json allowed\n");
    let runs: Vec<_> = fs::read_to_string(dir.join("provider.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        runs,
        vec!["tick"],
        "draft observe ran provider more than once"
    );

    // 3. When the auto-injected selector itself has a strict `choices run=` that rejects the
    //    injected value, the selector proposal is declined AND the caller's `<item>` provider
    //    still ran exactly once.
    let _ = fs::remove_file(dir.join("provider.log"));
    let _ = fs::remove_file(dir.join("selector.log"));
    let render = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "select.usage.kdl", "--", "render", "allowed"])
        .output()
        .unwrap();
    assert!(render.status.success(), "{render:?}");
    let evs = events(&render.stdout);
    assert_eq!(stream(&evs, "stdout"), b"render allowed\n");
    let item_runs: Vec<_> = fs::read_to_string(dir.join("provider.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(item_runs, vec!["tick"]);
    let selector_runs: Vec<_> = fs::read_to_string(dir.join("selector.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(selector_runs, vec!["selector"]);
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_injected_positional_sigil_and_defaulted_selector_choices_once()
{
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Injected positional argument with strict dynamic choices (`pos.kdl` reproducer):
    //    `"forbidden"` must validate against live provider (declining `--json forbidden`),
    //    NEVER spawn `echo run --json forbidden`, and execute the provider exactly once.
    fs::write(
        dir.join("pos.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg "[item]" { choices run="echo positional >> pos.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "forbidden"
    }
}
"#,
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("pos.log"));
    let _ = fs::remove_file(dir.join("invoked"));
    let pos_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "pos.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(pos_direct.status.success(), "{pos_direct:?}");
    let evs = events(&pos_direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run\n");
    let pos_runs: Vec<_> = fs::read_to_string(dir.join("pos.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(pos_runs, vec!["positional"]);

    // Draft replay of `pos.kdl` also validates `"forbidden"` live, declines it, and runs provider once.
    let _ = fs::remove_file(dir.join("pos.log"));
    let pos_explain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "pos.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(pos_explain.status.success(), "{pos_explain:?}");
    assert!(
        !dir.join("pos.log").exists(),
        "offline explain must not run positional choices provider"
    );
    let pos_report: Value = serde_json::from_slice(&pos_explain.stdout).unwrap();
    let pos_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &pos_report["draft"].to_string(),
            "pos.kdl",
        ])
        .output()
        .unwrap();
    assert!(pos_replay.status.success(), "{pos_replay:?}");
    let evs = events(&pos_replay.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run\n");
    let pos_runs: Vec<_> = fs::read_to_string(dir.join("pos.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(pos_runs, vec!["positional"]);

    // Positive control: injected positional `"allowed"` passes live validation and runs once.
    fs::write(
        dir.join("pos-ok.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg "[item]" { choices run="echo positional >> pos-ok.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "allowed"
    }
}
"#,
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("pos-ok.log"));
    let pos_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "pos-ok.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(pos_ok.status.success(), "{pos_ok:?}");
    let evs = events(&pos_ok.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run --json allowed\n");
    let pos_ok_runs: Vec<_> = fs::read_to_string(dir.join("pos-ok.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(pos_ok_runs, vec!["positional"]);

    // 2. Injected sigil argument with strict dynamic choices:
    //    `"@forbidden"` is validated live and declined; `"@allowed"` passes; provider runs once.
    fs::write(
        dir.join("sigil.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg "[@rev]" sigil="@" { choices run="echo sigil >> sigil.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "@forbidden"
    }
}
cmd "run-ok" {
    flag "--json"
    arg "[@rev]" sigil="@" { choices run="echo sigil-ok >> sigil-ok.log; echo allowed" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "@allowed"
    }
}
"#,
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("sigil.log"));
    let sigil_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "sigil.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(sigil_direct.status.success(), "{sigil_direct:?}");
    let evs = events(&sigil_direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run\n");
    let sigil_runs: Vec<_> = fs::read_to_string(dir.join("sigil.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sigil_runs, vec!["sigil"]);

    let _ = fs::remove_file(dir.join("sigil.log"));
    let sigil_explain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "sigil.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(sigil_explain.status.success(), "{sigil_explain:?}");
    let sigil_report: Value = serde_json::from_slice(&sigil_explain.stdout).unwrap();
    let sigil_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &sigil_report["draft"].to_string(),
            "sigil.kdl",
        ])
        .output()
        .unwrap();
    assert!(sigil_replay.status.success(), "{sigil_replay:?}");
    let evs = events(&sigil_replay.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run\n");
    let sigil_runs: Vec<_> = fs::read_to_string(dir.join("sigil.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sigil_runs, vec!["sigil"]);

    let _ = fs::remove_file(dir.join("sigil-ok.log"));
    let sigil_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "sigil.kdl", "--", "run-ok"])
        .output()
        .unwrap();
    assert!(sigil_ok.status.success(), "{sigil_ok:?}");
    let evs = events(&sigil_ok.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run-ok --json @allowed\n");
    let sigil_ok_runs: Vec<_> = fs::read_to_string(dir.join("sigil-ok.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(sigil_ok_runs, vec!["sigil-ok"]);

    // 3. Defaulted `--format` selector with `nusage-args "--format" "json"` runs provider
    //    EXACTLY ONCE across Pass 1 (default `"text"`) and Pass 2 (injected `"json"`).
    fs::write(
        dir.join("fmt.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--format <fmt>" default="text" { choices run="echo fmt >> fmt.log; echo text; echo json" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--format" "json"
    }
}
cmd "bad-selector" {
    flag "--format <fmt>" default="text" { choices run="echo badfmt >> badfmt.log; echo text" }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--format" "json"
    }
}
"#,
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("fmt.log"));
    let fmt_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "fmt.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(fmt_direct.status.success(), "{fmt_direct:?}");
    let evs = events(&fmt_direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run --format json\n");
    let fmt_runs: Vec<_> = fs::read_to_string(dir.join("fmt.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        fmt_runs,
        vec!["fmt"],
        "defaulted selector ran provider more than once"
    );

    let _ = fs::remove_file(dir.join("fmt.log"));
    let fmt_explain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "fmt.kdl", "--", "run"])
        .output()
        .unwrap();
    assert!(fmt_explain.status.success(), "{fmt_explain:?}");
    assert!(!dir.join("fmt.log").exists());
    let fmt_report: Value = serde_json::from_slice(&fmt_explain.stdout).unwrap();
    let fmt_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &fmt_report["draft"].to_string(),
            "fmt.kdl",
        ])
        .output()
        .unwrap();
    assert!(fmt_replay.status.success(), "{fmt_replay:?}");
    let evs = events(&fmt_replay.stdout);
    assert_eq!(stream(&evs, "stdout"), b"run --format json\n");
    let fmt_runs: Vec<_> = fs::read_to_string(dir.join("fmt.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        fmt_runs,
        vec!["fmt"],
        "draft replay defaulted selector ran provider more than once"
    );

    // Rejected defaulted selector also runs its provider once and declines `--format json`.
    let _ = fs::remove_file(dir.join("badfmt.log"));
    let badfmt = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "fmt.kdl", "--", "bad-selector"])
        .output()
        .unwrap();
    assert!(badfmt.status.success(), "{badfmt:?}");
    let evs = events(&badfmt.stdout);
    assert_eq!(stream(&evs, "stdout"), b"bad-selector\n");
    let badfmt_runs: Vec<_> = fs::read_to_string(dir.join("badfmt.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(badfmt_runs, vec!["badfmt"]);
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_preserves_automatic_output_selectors_on_live_mounted_commands() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let mount_kdl = r#"cmd "leaf" { flag "--json"; output "text" default=#true; output "json" framing="json" select="--json" }"#;
    let mount_cmd = format!("echo mount >> mount.log; printf '%s\\n' '{mount_kdl}'");
    fs::write(
        dir.join("msel.kdl"),
        format!(
            "name \"echo\"\nbin \"echo\"\ncmd \"dynamic\" {{\n    mount run={}\n}}\n",
            serde_json::to_string(&mount_cmd).unwrap()
        ),
    )
    .unwrap();

    // 1. Direct `nus observe msel.kdl -- dynamic leaf` injects `--json` and runs mount ONCE.
    let _ = fs::remove_file(dir.join("mount.log"));
    let direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "msel.kdl", "--", "dynamic", "leaf"])
        .output()
        .unwrap();
    assert!(direct.status.success(), "{direct:?}");
    let evs = events(&direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"dynamic leaf --json\n");
    let mount_runs: Vec<_> = fs::read_to_string(dir.join("mount.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        mount_runs,
        vec!["mount"],
        "direct mounted selector ran mount more than once"
    );

    // 2. Draft replay of `dynamic leaf` injects `--json` and runs live mount ONCE.
    let _ = fs::remove_file(dir.join("mount.log"));
    let ctx = serde_json::json!({
        "mount_outputs": { (&mount_cmd): mount_kdl }
    })
    .to_string();
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &ctx,
            "msel.kdl",
            "--",
            "dynamic",
            "leaf",
        ])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    assert!(
        !dir.join("mount.log").exists(),
        "offline explain must not execute mount"
    );
    let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
    assert!(!report["draft"].is_null(), "{report}");

    let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &ctx,
            "--draft-json",
            &report["draft"].to_string(),
            "msel.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay.status.success(), "{replay:?}");
    let evs = events(&replay.stdout);
    assert_eq!(stream(&evs, "stdout"), b"dynamic leaf --json\n");
    let mount_runs: Vec<_> = fs::read_to_string(dir.join("mount.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        mount_runs,
        vec!["mount"],
        "draft replay mounted selector ran live mount more than once"
    );

    // 3. Root-level mount also preserves automatic output selectors and runs mount ONCE.
    let root_mount_cmd = format!("echo root-mount >> root-mount.log; printf '%s\\n' '{mount_kdl}'");
    fs::write(
        dir.join("root-msel.kdl"),
        format!(
            "name \"echo\"\nbin \"echo\"\nmount run={}\n",
            serde_json::to_string(&root_mount_cmd).unwrap()
        ),
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("root-mount.log"));
    let root_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "root-msel.kdl", "--", "leaf"])
        .output()
        .unwrap();
    assert!(root_direct.status.success(), "{root_direct:?}");
    let evs = events(&root_direct.stdout);
    assert_eq!(stream(&evs, "stdout"), b"leaf --json\n");
    let root_runs: Vec<_> = fs::read_to_string(dir.join("root-mount.log"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(root_runs, vec!["root-mount"]);

    // 4. Failing live mount with draft-only `mount_outputs` declaring a selector AND a counted
    //    `choices run=` provider STILL fails with zero provider or binary execution.
    let fail_mount_kdl = r#"cmd "leaf" { flag "--json"; arg "[item]" { choices run="echo mounted-provider >> fail-provider.log; echo item" }; output "text" default=#true; output "json" framing="json" select="--json" }"#;
    fs::write(
        dir.join("fail-msel.kdl"),
        r#"name "echo"
bin "echo"
flag "--env <env>" global=#true {
    choices run="echo global-provider >> fail-provider.log; echo prod"
}
cmd "dynamic" {
    mount run="exit 1"
}
"#,
    )
    .unwrap();
    let fail_ctx = serde_json::json!({
        "mount_outputs": { "exit 1": fail_mount_kdl }
    })
    .to_string();
    let _ = fs::remove_file(dir.join("fail-provider.log"));
    let fail_explain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "fail-msel.kdl",
            "--",
            "--env",
            "prod",
            "dynamic",
            "leaf",
            "item",
        ])
        .output()
        .unwrap();
    assert!(fail_explain.status.success(), "{fail_explain:?}");
    assert!(
        !dir.join("fail-provider.log").exists(),
        "offline explain must not execute choices provider"
    );
    let fail_report: Value = serde_json::from_slice(&fail_explain.stdout).unwrap();
    assert!(!fail_report["draft"].is_null(), "{fail_report}");
    let _ = fs::remove_file(dir.join("invoked"));
    let fail_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &fail_ctx,
            "--draft-json",
            &fail_report["draft"].to_string(),
            "fail-msel.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_replay.status.code(), Some(1), "{fail_replay:?}");
    let lines: Vec<Value> = std::str::from_utf8(&fail_replay.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
    assert!(
        !dir.join("fail-provider.log").exists(),
        "failing live mount must never execute choices provider"
    );
    assert!(
        !dir.join("invoked").exists(),
        "failing live mount with draft-only mount_outputs must never spawn binary"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_repeated_bare_default_missing_choices() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    fs::write(
        dir.join("missing.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--mode <val>" default_missing="bad" {
        choices "ok" run="echo mode >> calls; echo allowed"
    }
}
"#,
    )
    .unwrap();

    // 1. Direct `nus observe missing.kdl -- run --mode --mode ok` and `--mode --mode=ok`
    //    must validate the first bare occurrence's `default_missing="bad"`, run the provider ONCE,
    //    and reject without spawning `echo`.
    for argv in [
        &["run", "--mode", "--mode", "ok"][..],
        &["run", "--mode", "--mode=ok"][..],
    ] {
        let _ = fs::remove_file(dir.join("calls"));
        let _ = fs::remove_file(dir.join("invoked"));
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", "missing.kdl", "--"])
            .args(argv)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{argv:?}: {out:?}");
        let lines: Vec<Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{argv:?}: {lines:?}");
        assert_eq!(lines[0]["reason"], "validation", "{argv:?}: {lines:?}");
        assert!(
            !dir.join("invoked").exists(),
            "{argv:?}: rejected repeated bare flag must not invoke binary"
        );
        let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(calls, vec!["mode"], "{argv:?}: provider must run once");
    }

    // 2. Direct valid `run --mode ok` (no bare occurrence) succeeds with ZERO provider calls.
    let _ = fs::remove_file(dir.join("calls"));
    let _ = fs::remove_file(dir.join("invoked"));
    let ok_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "missing.kdl", "--", "run", "--mode", "ok"])
        .output()
        .unwrap();
    assert!(ok_out.status.success(), "{ok_out:?}");
    assert_eq!(
        stream(&events(&ok_out.stdout), "stdout"),
        b"run --mode ok\n"
    );
    assert!(
        !dir.join("calls").exists(),
        "static choice without bare default_missing should not run provider"
    );

    // 3. Injected `nusage-args` producing `--mode --mode ok` (both direct and via draft replay)
    //    validates the bare `default_missing="bad"`, runs the provider ONCE, and declines injection.
    fs::write(
        dir.join("missing-sel.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    flag "--mode <val>" default_missing="bad" {
        choices "ok" run="echo mode >> calls; echo allowed"
    }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "--mode" "--mode" "ok"
    }
}
cmd "prepend" {
    flag "--json"
    flag "--mode <val>" default_missing="bad" {
        choices "ok" run="echo mode >> calls; echo allowed"
    }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "--mode"
    }
}
"#,
    )
    .unwrap();

    for (args, expected_stdout) in [
        (&["run"][..], &b"run\n"[..]),
        (
            &["prepend", "--mode", "ok"][..],
            &b"prepend --mode ok\n"[..],
        ),
    ] {
        // Direct observe declines the bad injected selector after running provider once.
        let _ = fs::remove_file(dir.join("calls"));
        let direct = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["observe", "missing-sel.kdl", "--"])
            .args(args)
            .output()
            .unwrap();
        assert!(direct.status.success(), "{args:?}: {direct:?}");
        assert_eq!(stream(&events(&direct.stdout), "stdout"), expected_stdout);
        let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls,
            vec!["mode"],
            "{args:?}: direct selector provider run count"
        );

        // Explain + draft replay also runs provider once and declines the bad injected selector.
        let _ = fs::remove_file(dir.join("calls"));
        let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["explain", "missing-sel.kdl", "--"])
            .args(args)
            .output()
            .unwrap();
        assert!(explained.status.success(), "{args:?}: {explained:?}");
        assert!(
            !dir.join("calls").exists(),
            "{args:?}: offline explain must not run provider"
        );
        let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
        assert!(
            !report["draft"].is_null(),
            "{args:?}: caller command must remain editable despite injected bare flag: {report}"
        );

        let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "observe",
                "--draft-json",
                &report["draft"].to_string(),
                "missing-sel.kdl",
            ])
            .output()
            .unwrap();
        assert!(replay.status.success(), "{args:?}: {replay:?}");
        let replay_stdout = stream(&events(&replay.stdout), "stdout");
        assert!(
            !std::str::from_utf8(&replay_stdout)
                .unwrap()
                .contains("--json"),
            "{args:?}: bad injected selector must be declined on replay: {:?}",
            String::from_utf8_lossy(&replay_stdout)
        );
        let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            calls,
            vec!["mode"],
            "{args:?}: replay selector provider run count"
        );
    }

    // 4. Draft replay of a spec whose caller passed `--mode` via a draft is rejected if a bare
    //    `default_missing="bad"` is triggered directly: verify offline `explain` also flags
    //    `run --mode --mode ok` as pending live dynamic choices rather than `valid: true`.
    let explained_bare = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "missing.kdl",
            "--",
            "run",
            "--mode",
            "--mode",
            "ok",
        ])
        .output()
        .unwrap();
    assert!(explained_bare.status.success(), "{explained_bare:?}");
    let bare_report: Value = serde_json::from_slice(&explained_bare.stdout).unwrap();
    assert!(
        bare_report["valid"].is_null(),
        "repeated bare flag with dynamic choices must remain pending offline: {bare_report}"
    );
    assert!(
        !bare_report["pending"].as_array().unwrap().is_empty(),
        "pending list must include dynamic choices check: {bare_report}"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_freezes_empty_root_mount_triggered_by_sigil() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Empty live root mount triggered by `@dev` WITH `choices run=`:
    //    both direct observe and draft replay run mount & choices ONCE each and inject `--json`.
    let mount_cmd = "echo mount >> calls; echo";
    fs::write(
        dir.join("empty.kdl"),
        format!(
            r#"name "echo"
bin "echo"
mount run="{mount_cmd}"
arg "[@rev]" sigil="@" {{
    choices run="echo choices >> calls; echo dev"
}}
flag "--json"
output "text" default=#true
output "json" framing="json" select="--json"
"#
        ),
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("calls"));
    let direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "empty.kdl", "--", "@dev"])
        .output()
        .unwrap();
    assert!(direct.status.success(), "{direct:?}");
    assert_eq!(stream(&events(&direct.stdout), "stdout"), b"--json @dev\n");
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["mount", "choices"]);

    let _ = fs::remove_file(dir.join("calls"));
    let ctx = serde_json::json!({ "mount_outputs": { mount_cmd: "" } }).to_string();
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "--context-json", &ctx, "empty.kdl", "--", "@dev"])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    assert!(!dir.join("calls").exists());
    let report: Value = serde_json::from_slice(&explained.stdout).unwrap();
    assert!(!report["draft"].is_null(), "{report}");

    let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &ctx,
            "--draft-json",
            &report["draft"].to_string(),
            "empty.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay.status.success(), "{replay:?}");
    assert_eq!(stream(&events(&replay.stdout), "stdout"), b"--json @dev\n");
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["mount", "choices"]);

    // 2. Empty live root mount triggered by `@dev` WITHOUT `choices`:
    //    must STILL inject `--json` and run mount ONCE across direct and draft replay.
    fs::write(
        dir.join("empty-plain.kdl"),
        format!(
            r#"name "echo"
bin "echo"
mount run="{mount_cmd}"
arg "[@rev]" sigil="@"
flag "--json"
output "text" default=#true
output "json" framing="json" select="--json"
"#
        ),
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("calls"));
    let direct_plain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "empty-plain.kdl", "--", "@dev"])
        .output()
        .unwrap();
    assert!(direct_plain.status.success(), "{direct_plain:?}");
    assert_eq!(
        stream(&events(&direct_plain.stdout), "stdout"),
        b"--json @dev\n"
    );
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["mount"]);

    let _ = fs::remove_file(dir.join("calls"));
    let explained_plain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &ctx,
            "empty-plain.kdl",
            "--",
            "@dev",
        ])
        .output()
        .unwrap();
    assert!(explained_plain.status.success(), "{explained_plain:?}");
    let report_plain: Value = serde_json::from_slice(&explained_plain.stdout).unwrap();
    assert!(!report_plain["draft"].is_null(), "{report_plain}");

    let replay_plain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &ctx,
            "--draft-json",
            &report_plain["draft"].to_string(),
            "empty-plain.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_plain.status.success(), "{replay_plain:?}");
    assert_eq!(
        stream(&events(&replay_plain.stdout), "stdout"),
        b"--json @dev\n"
    );
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["mount"]);

    // 3. Failing live root mount (`exit 1`) triggered by `@dev` STILL rejects with zero
    //    choices provider or binary execution (both direct and draft replay).
    fs::write(
        dir.join("empty-fail.kdl"),
        r#"name "echo"
bin "echo"
mount run="exit 1"
arg "[@rev]" sigil="@" {
    choices run="echo choices >> calls; echo dev"
}
flag "--json"
output "text" default=#true
output "json" framing="json" select="--json"
"#,
    )
    .unwrap();

    let _ = fs::remove_file(dir.join("calls"));
    let _ = fs::remove_file(dir.join("invoked"));
    let fail_direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "empty-fail.kdl", "--", "@dev"])
        .output()
        .unwrap();
    assert_eq!(fail_direct.status.code(), Some(1), "{fail_direct:?}");
    let lines: Vec<Value> = std::str::from_utf8(&fail_direct.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
    assert!(!dir.join("calls").exists());
    assert!(!dir.join("invoked").exists());

    let fail_ctx = serde_json::json!({ "mount_outputs": { "exit 1": "" } }).to_string();
    let fail_explain = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "empty-fail.kdl",
            "--",
            "@dev",
        ])
        .output()
        .unwrap();
    assert!(fail_explain.status.success(), "{fail_explain:?}");
    let fail_report: Value = serde_json::from_slice(&fail_explain.stdout).unwrap();
    assert!(!fail_report["draft"].is_null(), "{fail_report}");

    let fail_replay = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &fail_ctx,
            "--draft-json",
            &fail_report["draft"].to_string(),
            "empty-fail.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_replay.status.code(), Some(1), "{fail_replay:?}");
    let lines: Vec<Value> = std::str::from_utf8(&fail_replay.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
    assert!(!dir.join("calls").exists());
    assert!(!dir.join("invoked").exists());
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_injected_clauses_and_positionals_produce_replayable_drafts() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Forbidden injected clause: explain produces row-0 draft, draft replay succeeds
    //    (declining the forbidden injected clause) and runs provider ONCE.
    fs::write(
        dir.join("clause-forbidden.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    clause "groups" separator=":::" {
        arg "<item>" {
            choices run="echo grp >> calls; echo allowed"
        }
    }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "forbidden" ":::"
    }
}
"#,
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("calls"));
    let exp_forb = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "clause-forbidden.kdl", "--", "run", "allowed"])
        .output()
        .unwrap();
    assert!(exp_forb.status.success(), "{exp_forb:?}");
    assert!(!dir.join("calls").exists());
    let rep_forb: Value = serde_json::from_slice(&exp_forb.stdout).unwrap();
    assert_eq!(
        rep_forb["draft"]["fields"][0]["path"],
        serde_json::json!(["clauses", "groups", 0, "args", "item"]),
        "{rep_forb}"
    );
    let rep_forb_obs = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &rep_forb["draft"].to_string(),
            "clause-forbidden.kdl",
        ])
        .output()
        .unwrap();
    assert!(rep_forb_obs.status.success(), "{rep_forb_obs:?}");
    assert_eq!(
        stream(&events(&rep_forb_obs.stdout), "stdout"),
        b"run allowed\n"
    );
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["grp"]);

    // 2. Allowed injected clause: explain produces row-0 draft, draft replay succeeds
    //    with `--json` and the injected clause intact, running provider ONCE.
    fs::write(
        dir.join("clause-allowed.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    clause "groups" separator=":::" {
        arg "<item>" {
            choices run="echo grp >> calls; echo allowed"
        }
    }
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "allowed" ":::"
    }
}
"#,
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("calls"));
    let exp_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "clause-allowed.kdl", "--", "run", "allowed"])
        .output()
        .unwrap();
    assert!(exp_ok.status.success(), "{exp_ok:?}");
    assert!(!dir.join("calls").exists());
    let rep_ok: Value = serde_json::from_slice(&exp_ok.stdout).unwrap();
    assert_eq!(
        rep_ok["draft"]["fields"][0]["path"],
        serde_json::json!(["clauses", "groups", 0, "args", "item"]),
        "{rep_ok}"
    );
    let rep_ok_obs = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &rep_ok["draft"].to_string(),
            "clause-allowed.kdl",
        ])
        .output()
        .unwrap();
    assert!(rep_ok_obs.status.success(), "{rep_ok_obs:?}");
    assert_eq!(
        stream(&events(&rep_ok_obs.stdout), "stdout"),
        b"run --json allowed ::: allowed\n"
    );
    let calls: Vec<_> = fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(calls, vec!["grp"]);

    // 3. Two optional positionals with an injected first positional: explain keeps caller's
    //    word on `[first]` so draft replay does NOT fail with `positional_gap`.
    fs::write(
        dir.join("pos.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg "[first]"
    arg "[second]"
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "injected_first"
    }
}
"#,
    )
    .unwrap();
    let exp_pos = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "pos.kdl", "--", "run", "caller_val"])
        .output()
        .unwrap();
    assert!(exp_pos.status.success(), "{exp_pos:?}");
    let rep_pos: Value = serde_json::from_slice(&exp_pos.stdout).unwrap();
    assert_eq!(
        rep_pos["draft"]["fields"][0]["path"],
        serde_json::json!(["args", "first"]),
        "{rep_pos}"
    );
    let rep_pos_obs = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &rep_pos["draft"].to_string(),
            "pos.kdl",
        ])
        .output()
        .unwrap();
    assert!(rep_pos_obs.status.success(), "{rep_pos_obs:?}");
    assert_eq!(
        stream(&events(&rep_pos_obs.stdout), "stdout"),
        b"run --json injected_first caller_val\n"
    );
}

#[test]
fn observe_script_preserves_enclosing_list_paren_depth_and_handles_deep_nuon() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();

    // 1. Unclosed `[` list with multiline string + unclosed quote before envelope -> `exited`.
    let list_script = dir.join("unclosed-list.nu");
    fs::write(
        &list_script,
        "#!/usr/bin/env nus\nprint -e -n \"[\\\"a\\nb\\\" \\\"\\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3\n",
    )
    .unwrap();
    let list_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["observe", list_script.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(list_out.status.code(), Some(3), "{list_out:?}");
    let list_evs = events(&list_out.stdout);
    let list_fin = list_evs.iter().find(|e| e["event"] == "finished").unwrap();
    assert_eq!(list_fin["reason"], "exited", "{list_evs:?}");
    assert_eq!(list_fin["exit_code"], 3);

    // 2. Unclosed `(` group with unclosed quote before envelope -> `exited`.
    let paren_script = dir.join("unclosed-paren.nu");
    fs::write(
        &paren_script,
        "#!/usr/bin/env nus\nprint -e -n \"(\\n\\\"\\n{_tag: Err, error: {_tag: Fail, data: ok}}\"\nexit 3\n",
    )
    .unwrap();
    let paren_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["observe", paren_script.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(paren_out.status.code(), Some(3), "{paren_out:?}");
    let paren_evs = events(&paren_out.stdout);
    let paren_fin = paren_evs.iter().find(|e| e["event"] == "finished").unwrap();
    assert_eq!(paren_fin["reason"], "exited", "{paren_evs:?}");
    assert_eq!(paren_fin["exit_code"], 3);

    // 3. 200-deep valid NUON envelope emits `finished` with `reason: "typed_error"` (no stack overflow!).
    let deep200 = dir.join("deep200.nu");
    fs::write(
        &deep200,
        "#!/usr/bin/env nus\nlet left = ('' | fill -w 200 -c '[')\nlet right = ('' | fill -w 200 -c ']')\nprint -e -n ('{_tag: Err, error: {_tag: Fail, data: ' + $left + '1' + $right + '}}')\nexit 3\n",
    )
    .unwrap();
    let deep200_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["observe", deep200.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(deep200_out.status.code(), Some(3), "{deep200_out:?}");
    let deep200_evs = events(&deep200_out.stdout);
    let deep200_fin = deep200_evs
        .iter()
        .find(|e| e["event"] == "finished")
        .unwrap();
    assert_eq!(deep200_fin["reason"], "typed_error", "{deep200_evs:?}");
    assert_eq!(deep200_fin["exit_code"], 3);

    // 4. 200-deep malformed envelopes (`garbage` key and unbalanced `data`) emit `reason: "exited"`.
    for (name, body) in [
        (
            "deep200-garbage.nu",
            "#!/usr/bin/env nus\nlet left = ('' | fill -w 200 -c '[')\nlet right = ('' | fill -w 200 -c ']')\nprint -e -n ('{_tag: Err, garbage: {_tag: Fail, data: ' + $left + '1' + $right + '}}')\nexit 3\n",
        ),
        (
            "deep200-unbalanced.nu",
            "#!/usr/bin/env nus\nlet left = ('' | fill -w 200 -c '[')\nlet right = ('' | fill -w 199 -c ']')\nprint -e -n ('{_tag: Err, error: {_tag: Fail, data: ' + $left + '1' + $right + '}}')\nexit 3\n",
        ),
    ] {
        let script = dir.join(name);
        fs::write(&script, body).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["observe", script.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{name}: {out:?}");
        let evs = events(&out.stdout);
        let fin = evs.iter().find(|e| e["event"] == "finished").unwrap();
        assert_eq!(fin["reason"], "exited", "{name}: {evs:?}");
        assert_eq!(fin["exit_code"], 3);
    }

    // 5. 2,000-deep valid NUON envelope ALSO emits `finished` with `reason: "typed_error"`.
    let deep2000 = dir.join("deep2000.nu");
    fs::write(
        &deep2000,
        "#!/usr/bin/env nus\nlet left = ('' | fill -w 2000 -c '[')\nlet right = ('' | fill -w 2000 -c ']')\nprint -e -n ('{_tag: Err, error: {_tag: Fail, data: ' + $left + '1' + $right + '}}')\nexit 3\n",
    )
    .unwrap();
    let deep2000_out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["observe", deep2000.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(deep2000_out.status.code(), Some(3), "{deep2000_out:?}");
    let deep2000_evs = events(&deep2000_out.stdout);
    let deep2000_fin = deep2000_evs
        .iter()
        .find(|e| e["event"] == "finished")
        .unwrap();
    assert_eq!(deep2000_fin["reason"], "typed_error", "{deep2000_evs:?}");
    assert_eq!(deep2000_fin["exit_code"], 3);

    // 6. 200-deep invalid NUON leaves MUST report `exited` and 200-deep valid NUON leaves
    //    MUST report `typed_error`, matching native Nu 0.117 `from nuon` parity.
    for (idx, (leaf, expected_reason)) in [
        ("0xgg", "exited"),
        ("0b222", "exited"),
        ("0o8", "exited"),
        ("0o[777]", "exited"),
        ("{x:1y:2}", "exited"),
        ("[[a];]", "exited"),
        ("0x[f]", "typed_error"),
        ("0b[1]", "typed_error"),
        ("0x[00, ff]", "typed_error"),
        ("[[true]; [1]]", "typed_error"),
        ("[[1name b]; [1 2]]", "typed_error"),
    ]
    .iter()
    .enumerate()
    {
        let script = dir.join(format!("deep200-leaf-{idx}.nu"));
        let leaf_json = serde_json::to_string(leaf).unwrap();
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env nus\nlet left = ('' | fill -w 200 -c '[')\nlet right = ('' | fill -w 200 -c ']')\nprint -e -n ('{{_tag: Err, error: {{_tag: Fail, data: ' + $left + {leaf_json} + $right + '}}}}')\nexit 3\n"
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["observe", script.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{leaf}: {out:?}");
        let evs = events(&out.stdout);
        let fin = evs.iter().find(|e| e["event"] == "finished").unwrap();
        assert_eq!(
            fin["reason"], *expected_reason,
            "leaf {leaf:?}: expected {expected_reason}, got {evs:?}"
        );
        assert_eq!(fin["exit_code"], 3);
    }
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_declines_drafts_that_alter_mount_discovery() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Repro A (`overrides_default`): implicit default_subcommand `@dev` triggers root
    //    mount `false`, whereas canonical draft encoding `run @dev` skips root discovery.
    fs::write(
        dir.join("overrides.kdl"),
        r#"name "echo"
bin "echo"
mount run="false" overrides_default=#true
default_subcommand "run"
cmd "run" {
    arg "[@rev]" sigil="@" {
        choices run="echo choices >> calls; echo dev"
    }
}
"#,
    )
    .unwrap();
    let fail_ctx = serde_json::json!({ "mount_outputs": { "false": "" } }).to_string();

    let _ = fs::remove_file(dir.join("calls"));
    let _ = fs::remove_file(dir.join("invoked"));
    let direct_a = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "overrides.kdl", "--", "@dev"])
        .output()
        .unwrap();
    assert_eq!(direct_a.status.code(), Some(1), "{direct_a:?}");
    assert!(!dir.join("calls").exists());
    assert!(!dir.join("invoked").exists());

    let explain_a = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "overrides.kdl",
            "--",
            "@dev",
        ])
        .output()
        .unwrap();
    assert!(explain_a.status.success(), "{explain_a:?}");
    let report_a: Value = serde_json::from_slice(&explain_a.stdout).unwrap();
    assert_eq!(report_a["editable"], false, "{report_a}");
    assert!(report_a["draft"].is_null(), "{report_a}");

    // Control: explicit `run @dev` never triggers root mount, so it stays editable and replays.
    let explain_a_explicit = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "overrides.kdl",
            "--",
            "run",
            "@dev",
        ])
        .output()
        .unwrap();
    assert!(
        explain_a_explicit.status.success(),
        "{explain_a_explicit:?}"
    );
    let report_a_explicit: Value = serde_json::from_slice(&explain_a_explicit.stdout).unwrap();
    assert_eq!(report_a_explicit["editable"], true, "{report_a_explicit}");
    assert!(!report_a_explicit["draft"].is_null(), "{report_a_explicit}");
    let replay_a_explicit = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &fail_ctx,
            "--draft-json",
            &report_a_explicit["draft"].to_string(),
            "overrides.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_a_explicit.status.success(), "{replay_a_explicit:?}");
    assert_eq!(
        stream(&events(&replay_a_explicit.stdout), "stdout"),
        b"run @dev\n"
    );

    // 2. Repro B (variadic flag): `--include a b` triggers root mount `false`, whereas
    //    canonical draft encoding `--include=a --include=b` skips root discovery.
    fs::write(
        dir.join("variadic.kdl"),
        r#"name "echo"
bin "echo"
mount run="false"
flag "--include <file>..."
arg "[x]"
"#,
    )
    .unwrap();
    let _ = fs::remove_file(dir.join("invoked"));
    let direct_b = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "variadic.kdl", "--", "--include", "a", "b"])
        .output()
        .unwrap();
    assert_eq!(direct_b.status.code(), Some(1), "{direct_b:?}");
    assert!(!dir.join("invoked").exists());

    let explain_b = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "variadic.kdl",
            "--",
            "--include",
            "a",
            "b",
        ])
        .output()
        .unwrap();
    assert!(explain_b.status.success(), "{explain_b:?}");
    let report_b: Value = serde_json::from_slice(&explain_b.stdout).unwrap();
    assert_eq!(report_b["editable"], false, "{report_b}");
    assert!(report_b["draft"].is_null(), "{report_b}");

    // Control: attached `--include=a --include=b` never triggers root mount and replays cleanly.
    let explain_b_attached = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "variadic.kdl",
            "--",
            "--include=a",
            "--include=b",
        ])
        .output()
        .unwrap();
    assert!(
        explain_b_attached.status.success(),
        "{explain_b_attached:?}"
    );
    let report_b_attached: Value = serde_json::from_slice(&explain_b_attached.stdout).unwrap();
    assert_eq!(report_b_attached["editable"], true, "{report_b_attached}");
    assert!(!report_b_attached["draft"].is_null(), "{report_b_attached}");
    let replay_b_attached = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &fail_ctx,
            "--draft-json",
            &report_b_attached["draft"].to_string(),
            "variadic.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_b_attached.status.success(), "{replay_b_attached:?}");
    assert_eq!(
        stream(&events(&replay_b_attached.stdout), "stdout"),
        b"--include=a --include=b\n"
    );

    // 3. Repro C (explicit `--` before ordinary positional): direct `-- a` avoids failing
    //    root mount `false`, whereas dropping `--` to `a` would introduce it on replay.
    fs::write(
        dir.join("dash.kdl"),
        r#"name "echo"
bin "echo"
mount run="false"
arg "[x]"
"#,
    )
    .unwrap();
    let direct_c = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "dash.kdl", "--", "--", "a"])
        .output()
        .unwrap();
    assert!(direct_c.status.success(), "{direct_c:?}");
    assert_eq!(stream(&events(&direct_c.stdout), "stdout"), b"-- a\n");

    for extra_args in [&[][..], &["--context-json", &fail_ctx][..]] {
        let explain_c = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .arg("explain")
            .args(extra_args)
            .args(["dash.kdl", "--", "--", "a"])
            .output()
            .unwrap();
        assert!(explain_c.status.success(), "{explain_c:?}");
        let report_c: Value = serde_json::from_slice(&explain_c.stdout).unwrap();
        assert_eq!(report_c["editable"], false, "{extra_args:?}: {report_c}");
        assert!(report_c["draft"].is_null(), "{extra_args:?}: {report_c}");
    }

    // Control: bare `a` triggers root mount identically on direct and replay (both fail before spawn).
    let _ = fs::remove_file(dir.join("invoked"));
    let explain_c_bare = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &fail_ctx,
            "dash.kdl",
            "--",
            "a",
        ])
        .output()
        .unwrap();
    assert!(explain_c_bare.status.success(), "{explain_c_bare:?}");
    let report_c_bare: Value = serde_json::from_slice(&explain_c_bare.stdout).unwrap();
    assert_eq!(report_c_bare["editable"], true, "{report_c_bare}");
    assert!(!report_c_bare["draft"].is_null(), "{report_c_bare}");
    let replay_c_bare = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &fail_ctx,
            "--draft-json",
            &report_c_bare["draft"].to_string(),
            "dash.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(replay_c_bare.status.code(), Some(1), "{replay_c_bare:?}");
    assert!(!dir.join("invoked").exists());

    // Control: `-- -a` keeps `--` in canonical encoding, so mount discovery stays empty and replays.
    let explain_c_flaglike = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "dash.kdl", "--", "--", "-a"])
        .output()
        .unwrap();
    assert!(
        explain_c_flaglike.status.success(),
        "{explain_c_flaglike:?}"
    );
    let report_c_flaglike: Value = serde_json::from_slice(&explain_c_flaglike.stdout).unwrap();
    assert_eq!(report_c_flaglike["editable"], true, "{report_c_flaglike}");
    assert!(!report_c_flaglike["draft"].is_null(), "{report_c_flaglike}");
    let replay_c_flaglike = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &report_c_flaglike["draft"].to_string(),
            "dash.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_c_flaglike.status.success(), "{replay_c_flaglike:?}");
    assert_eq!(
        stream(&events(&replay_c_flaglike.stdout), "stdout"),
        b"-- -a\n"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_mounted_variadic_flag_contract_fingerprint_stays_consistent() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Root-mounted binary spec with variadic flag and no declared args:
    //    `explain` and draft replay must derive the exact same contract fingerprint
    //    (zero `stale_contract` even when `mount_outputs` resolves and clears `cmd.mounts`).
    fs::write(
        dir.join("root-mount.kdl"),
        r#"name "echo"
bin "echo"
mount run="true"
flag "--include <file>..."
"#,
    )
    .unwrap();
    let ctx = serde_json::json!({ "mount_outputs": { "true": "" } }).to_string();

    // Direct observe succeeds on `--include a b`.
    let direct = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "root-mount.kdl", "--", "--include", "a", "b"])
        .output()
        .unwrap();
    assert!(direct.status.success(), "{direct:?}");
    assert_eq!(
        stream(&events(&direct.stdout), "stdout"),
        b"--include a b\n"
    );

    // Explain on `--include a b`: declines editable due to root-mount drift, AND still
    // publishes a contract fingerprint identical to draft replay (no `stale_contract`).
    let exp_detached = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &ctx,
            "root-mount.kdl",
            "--",
            "--include",
            "a",
            "b",
        ])
        .output()
        .unwrap();
    assert!(exp_detached.status.success(), "{exp_detached:?}");
    let rep_detached: Value = serde_json::from_slice(&exp_detached.stdout).unwrap();
    assert_eq!(rep_detached["valid"], true, "{rep_detached}");
    assert_eq!(rep_detached["editable"], false, "{rep_detached}");
    assert!(rep_detached["draft"].is_null(), "{rep_detached}");
    assert!(rep_detached["contract"].is_string(), "{rep_detached}");
    let manual_draft = serde_json::json!({
        "version": 1,
        "command": rep_detached["command"],
        "fields": rep_detached["occurrences"],
        "contract": rep_detached["contract"],
    });
    let exp_manual = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &ctx,
            "--draft-json",
            &manual_draft.to_string(),
            "root-mount.kdl",
        ])
        .output()
        .unwrap();
    assert!(exp_manual.status.success(), "{exp_manual:?}");
    let rep_manual: Value = serde_json::from_slice(&exp_manual.stdout).unwrap();
    assert_eq!(
        rep_manual["valid"], true,
        "must not fail stale_contract: {rep_manual}"
    );
    assert_eq!(rep_manual["contract"], rep_detached["contract"]);

    // Unchanged drafts for attached `--include=a --include=b`, single `--include a`, and empty
    // args all replay cleanly with zero `stale_contract`.
    for (args, expected_stdout) in [
        (
            &["--include=a", "--include=b"][..],
            "--include=a --include=b\n",
        ),
        (&["--include", "a"][..], "--include=a\n"),
        (&[][..], "\n"),
    ] {
        let exp = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args(["explain", "--context-json", &ctx, "root-mount.kdl", "--"])
            .args(args)
            .output()
            .unwrap();
        assert!(exp.status.success(), "{args:?}: {exp:?}");
        let rep: Value = serde_json::from_slice(&exp.stdout).unwrap();
        assert_eq!(rep["valid"], true, "{args:?}: {rep}");
        assert_eq!(rep["editable"], true, "{args:?}: {rep}");
        assert!(!rep["draft"].is_null(), "{args:?}: {rep}");

        let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "observe",
                "--context-json",
                &ctx,
                "--draft-json",
                &rep["draft"].to_string(),
                "root-mount.kdl",
            ])
            .output()
            .unwrap();
        assert!(replay.status.success(), "{args:?}: {replay:?}");
        assert_eq!(
            stream(&events(&replay.stdout), "stdout"),
            expected_stdout.as_bytes()
        );
    }

    // 2. Subcommand-mounted variadic flag (`sub --include a b`): mount discovery is identical
    //    on original and canonical replay, so `explain` emits an editable draft AND unchanged
    //    replay succeeds without `stale_contract`.
    fs::write(
        dir.join("sub-mount.kdl"),
        r#"name "echo"
bin "echo"
cmd "sub" {
    mount run="true"
    flag "--include <file>..."
}
"#,
    )
    .unwrap();
    let exp_sub = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &ctx,
            "sub-mount.kdl",
            "--",
            "sub",
            "--include",
            "a",
            "b",
        ])
        .output()
        .unwrap();
    assert!(exp_sub.status.success(), "{exp_sub:?}");
    let rep_sub: Value = serde_json::from_slice(&exp_sub.stdout).unwrap();
    assert_eq!(rep_sub["valid"], true, "{rep_sub}");
    assert_eq!(rep_sub["editable"], true, "{rep_sub}");
    assert!(!rep_sub["draft"].is_null(), "{rep_sub}");
    let replay_sub = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &ctx,
            "--draft-json",
            &rep_sub["draft"].to_string(),
            "sub-mount.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_sub.status.success(), "{replay_sub:?}");
    assert_eq!(
        stream(&events(&replay_sub.stdout), "stdout"),
        b"sub --include=a --include=b\n"
    );

    // 3. Non-empty root mount adding a mounted subcommand + statically declared child `local`:
    //    root `--include=a`, declared child `local --flag`, and mounted child `leaf 1` all
    //    produce consistent contract fingerprints and replay cleanly without `stale_contract`.
    fs::write(
        dir.join("non-empty-mount.kdl"),
        r#"name "echo"
bin "echo"
mount run="true"
flag "--include <file>..."
cmd "local" {
    flag "--flag"
}
"#,
    )
    .unwrap();
    let subcmd_mount_ctx =
        serde_json::json!({ "mount_outputs": { "true": "cmd \"leaf\" { arg \"<id>\" }" } })
            .to_string();
    for (args, expected) in [
        (&["--include=a"][..], "--include=a\n"),
        (&["local", "--flag"][..], "local --flag\n"),
    ] {
        let exp = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "explain",
                "--context-json",
                &subcmd_mount_ctx,
                "non-empty-mount.kdl",
                "--",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(exp.status.success(), "{args:?}: {exp:?}");
        let rep: Value = serde_json::from_slice(&exp.stdout).unwrap();
        assert_eq!(rep["valid"], true, "{args:?}: {rep}");
        assert!(!rep["draft"].is_null(), "{args:?}: {rep}");
        let replay = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir)
            .env("PATH", &path)
            .args([
                "observe",
                "--context-json",
                &subcmd_mount_ctx,
                "--draft-json",
                &rep["draft"].to_string(),
                "non-empty-mount.kdl",
            ])
            .output()
            .unwrap();
        assert!(replay.status.success(), "{args:?}: {replay:?}");
        assert_eq!(
            stream(&events(&replay.stdout), "stdout"),
            expected.as_bytes()
        );
    }

    // 4. Non-empty root mount declaring a global flag + statically declared child `local`:
    //    `local --flag` bypasses root discovery on both `explain` and draft replay (`selected = ["local"]`),
    //    so its unchanged draft replays cleanly without `stale_contract`.
    let global_mount_ctx =
        serde_json::json!({ "mount_outputs": { "true": "flag \"--extra <v>\" global=#true" } })
            .to_string();
    let exp_local = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--context-json",
            &global_mount_ctx,
            "non-empty-mount.kdl",
            "--",
            "local",
            "--flag",
        ])
        .output()
        .unwrap();
    assert!(exp_local.status.success(), "{exp_local:?}");
    let rep_local: Value = serde_json::from_slice(&exp_local.stdout).unwrap();
    assert_eq!(rep_local["valid"], true, "{rep_local}");
    assert!(!rep_local["draft"].is_null(), "{rep_local}");
    let replay_local = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--context-json",
            &global_mount_ctx,
            "--draft-json",
            &rep_local["draft"].to_string(),
            "non-empty-mount.kdl",
        ])
        .output()
        .unwrap();
    assert!(replay_local.status.success(), "{replay_local:?}");
    assert_eq!(
        stream(&events(&replay_local.stdout), "stdout"),
        b"local --flag\n"
    );
}

#[cfg(unix)]
#[test]
fn observe_binary_wrapper_validates_caller_declared_types_before_selector_injection() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let bin_dir = dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake = bin_dir.join("echo");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s\\n' \"$*\"\nprintf 'ran' > invoked\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    // 1. Injected positional `"1"` must NEVER mask caller `first=nope` (`int` violation).
    fs::write(
        dir.join("check.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg (int)"[first]"
    arg "[second]"
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "1"
    }
}
"#,
    )
    .unwrap();

    // `explain` must produce `invalid_type` for `first=nope` without injecting `--json 1`.
    let exp_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "check.kdl", "--", "run", "nope"])
        .output()
        .unwrap();
    assert!(exp_bad.status.success(), "{exp_bad:?}");
    let rep_bad: Value = serde_json::from_slice(&exp_bad.stdout).unwrap();
    assert_eq!(rep_bad["valid"], false, "{rep_bad}");
    assert_eq!(rep_bad["injected"], serde_json::json!([]), "{rep_bad}");
    let bad_issue = rep_bad["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "invalid_type")
        .unwrap_or_else(|| panic!("missing invalid_type in {rep_bad}"));
    assert_eq!(bad_issue["path"], serde_json::json!(["args", "first"]));
    assert_eq!(bad_issue["value"], "nope");
    assert_eq!(bad_issue["expected"], "int");

    // Direct `observe` must fail validation with zero binary execution.
    let _ = fs::remove_file(dir.join("invoked"));
    let obs_bad = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "check.kdl", "--", "run", "nope"])
        .output()
        .unwrap();
    assert_eq!(obs_bad.status.code(), Some(1), "{obs_bad:?}");
    let lines: Vec<Value> = std::str::from_utf8(&obs_bad.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["reason"], "validation", "{lines:?}");
    assert!(!dir.join("invoked").exists());

    // Draft replay (`explain --draft-json` AND `observe --draft-json`) must also produce
    // `invalid_type` and prevent execution.
    let bad_draft = if rep_bad["draft"].is_null() {
        serde_json::json!({
            "version": 1,
            "command": ["run"],
            "fields": [{"path": ["args", "first"], "value": "nope"}],
        })
    } else {
        rep_bad["draft"].clone()
    };
    let exp_bad_draft = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "explain",
            "--draft-json",
            &bad_draft.to_string(),
            "check.kdl",
        ])
        .output()
        .unwrap();
    assert!(exp_bad_draft.status.success(), "{exp_bad_draft:?}");
    let rep_bad_draft: Value = serde_json::from_slice(&exp_bad_draft.stdout).unwrap();
    assert_eq!(rep_bad_draft["valid"], false, "{rep_bad_draft}");
    assert!(
        rep_bad_draft["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "invalid_type"
                && d["path"] == serde_json::json!(["args", "first"])
                && d["value"] == "nope"),
        "{rep_bad_draft}"
    );

    let obs_bad_draft = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &bad_draft.to_string(),
            "check.kdl",
        ])
        .output()
        .unwrap();
    assert_eq!(obs_bad_draft.status.code(), Some(1), "{obs_bad_draft:?}");
    assert!(!dir.join("invoked").exists());

    // Valid `run 42` succeeds across `explain`, direct `observe`, and draft replay.
    let exp_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "check.kdl", "--", "run", "42"])
        .output()
        .unwrap();
    assert!(exp_ok.status.success(), "{exp_ok:?}");
    let rep_ok: Value = serde_json::from_slice(&exp_ok.stdout).unwrap();
    assert_eq!(rep_ok["valid"], true, "{rep_ok}");
    assert_eq!(rep_ok["injected"], serde_json::json!([2, 3]), "{rep_ok}");
    assert!(!rep_ok["draft"].is_null(), "{rep_ok}");

    let obs_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "check.kdl", "--", "run", "42"])
        .output()
        .unwrap();
    assert!(obs_ok.status.success(), "{obs_ok:?}");
    assert_eq!(
        stream(&events(&obs_ok.stdout), "stdout"),
        b"run --json 1 42\n"
    );

    let obs_ok_draft = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &rep_ok["draft"].to_string(),
            "check.kdl",
        ])
        .output()
        .unwrap();
    assert!(obs_ok_draft.status.success(), "{obs_ok_draft:?}");
    assert_eq!(
        stream(&events(&obs_ok_draft.stdout), "stdout"),
        b"run --json 1 42\n"
    );

    // 2. When caller input is valid (`first=hello`) but injecting a positional would shift
    //    it into a type-incompatible slot (`second: int`), decline selector injection and
    //    fall back cleanly to the plain command.
    fs::write(
        dir.join("shift-conflict.kdl"),
        r#"name "echo"
bin "echo"
cmd "run" {
    flag "--json"
    arg (string)"[first]"
    arg (int)"[second]"
    output "text" default=#true
    output "json" framing="json" {
        nusage-args "--json" "injected_str"
    }
}
"#,
    )
    .unwrap();
    let exp_shift = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["explain", "shift-conflict.kdl", "--", "run", "hello"])
        .output()
        .unwrap();
    assert!(exp_shift.status.success(), "{exp_shift:?}");
    let rep_shift: Value = serde_json::from_slice(&exp_shift.stdout).unwrap();
    assert_eq!(rep_shift["valid"], true, "{rep_shift}");
    assert_eq!(rep_shift["injected"], serde_json::json!([]), "{rep_shift}");
    let obs_shift = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args(["observe", "shift-conflict.kdl", "--", "run", "hello"])
        .output()
        .unwrap();
    assert!(obs_shift.status.success(), "{obs_shift:?}");
    assert_eq!(stream(&events(&obs_shift.stdout), "stdout"), b"run hello\n");
    let obs_shift_draft = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--draft-json",
            &rep_shift["draft"].to_string(),
            "shift-conflict.kdl",
        ])
        .output()
        .unwrap();
    assert!(obs_shift_draft.status.success(), "{obs_shift_draft:?}");
    assert_eq!(
        stream(&events(&obs_shift_draft.stdout), "stdout"),
        b"run hello\n"
    );
}
