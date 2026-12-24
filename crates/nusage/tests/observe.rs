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

#[test]
fn observe_mise_leaves_the_lines_of_a_task_as_it_printed_them() {
    let Some((_dir, mut cmd)) = mise_project(
        r#"depends = ["left", "right"]
output = "prefix"
run = "print done"
[tasks.left]
run = "print left"
[tasks.right]
run = "print right""#,
    ) else {
        return;
    };
    let out = cmd
        .arg("record")
        .env("MISE_TASK_OUTPUT", "prefix")
        .output()
        .unwrap();
    let events = events(&out.stdout);
    let printed = String::from_utf8(stream(&events, "stdout")).unwrap();
    let mut lines: Vec<_> = printed.lines().collect();
    assert_eq!(lines.pop(), Some("done"), "{printed:?}");
    lines.sort_unstable();
    assert_eq!(lines, ["left", "right"]);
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

#[cfg(unix)]
#[test]
fn graceful_cancel_re_signals_child_that_missed_first_signal() {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    // Spawning the child inside the leader's TERM trap guarantees it misses
    // the first group signal, deterministically reproducing a fork-before-exec race.
    let Some((dir, mut cmd)) = project(
        "grace-resignal",
        r#"exec sh -c 'trap "sh ./late.sh </dev/null >/dev/null 2>&1 & while [ ! -f late.pid ]; do sleep 0.01; done; echo bye; exit 0" TERM; echo ready; sleep 20 & wait'"#,
    ) else {
        return;
    };
    fs::write(
        dir.path().join("late.sh"),
        "echo $$ > late.pid.tmp\nmv late.pid.tmp late.pid\nexec sleep 20\n",
    )
    .unwrap();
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
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    assert_eq!(child.wait().unwrap().code(), Some(143));

    let late_pid = Pid::from_raw(
        fs::read_to_string(dir.path().join("late.pid"))
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap(),
    );
    let reap_deadline = Instant::now() + Duration::from_millis(500);
    let mut dead = false;
    while Instant::now() < reap_deadline {
        if matches!(kill(late_pid, None), Err(Errno::ESRCH)) {
            dead = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !dead {
        let _ = kill(late_pid, Signal::SIGKILL);
    }
    assert!(dead, "late child {late_pid} survived cancellation");
    assert!(
        elapsed < Duration::from_millis(1500),
        "observer waited out grace period for child that missed first signal: {elapsed:?}"
    );
    let finished = rest.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert!(finished["signal"].is_null(), "{finished}");
    let out_text = String::from_utf8(stream(&rest, "stdout")).unwrap();
    assert!(out_text.contains("bye"), "{out_text:?}");
}

#[cfg(unix)]
#[test]
fn graceful_cancel_gives_handling_child_its_grace_period() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((dir, mut cmd)) = project(
        "grace-cleanup",
        r#"exec sh -c 'sh ./worker.sh </dev/null >/dev/null 2>&1 & while [ ! -f worker.ready ]; do sleep 0.01; done; trap "echo bye; exit 0" TERM; echo ready; sleep 20 & wait'"#,
    ) else {
        return;
    };
    fs::write(
        dir.path().join("worker.sh"),
        "trap 'trap \"\" TERM; kill $bg 2>/dev/null; sleep 0.3; echo cleaned > cleaned.txt; exit 0' TERM\nsleep 20 &\nbg=$!\n: > worker.ready\nwait\n",
    )
    .unwrap();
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
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    assert_eq!(child.wait().unwrap().code(), Some(143));

    assert_eq!(
        fs::read_to_string(dir.path().join("cleaned.txt"))
            .unwrap_or_default()
            .trim(),
        "cleaned",
        "child handling SIGTERM should finish cleanup during the grace period"
    );
    assert!(
        elapsed >= Duration::from_millis(250),
        "observer ended before child finished cleanup: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(2000),
        "observer waited out full grace period after child finished cleanup: {elapsed:?}"
    );
    let finished = rest.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert!(finished["signal"].is_null(), "{finished}");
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

/// A script that starts a program for half a minute, which does not hold its output, and prints that program's ID.
#[cfg(windows)]
const LEAVES_ONE: &str = r#"print (^powershell -NoProfile -Command "(Start-Process ping -ArgumentList '-n 30 127.0.0.1' -WindowStyle Hidden -PassThru).Id" | str trim)"#;

#[cfg(windows)]
fn runs(pid: &str) -> bool {
    let listed = Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout).contains(&format!("\"{pid}\""))
}

#[cfg(windows)]
#[test]
fn what_a_script_leaves_running_neither_holds_the_observer_nor_ends_with_it() {
    use std::time::{Duration, Instant};
    let Some((_dir, mut cmd)) = project("left", LEAVES_ONE) else {
        return;
    };
    let before = Instant::now();
    let out = cmd.arg("run.nu").output().unwrap();
    let elapsed = before.elapsed();
    let events = events(&out.stdout);
    let pid = String::from_utf8(stream(&events, "stdout")).unwrap();
    let left = runs(pid.trim());
    let _ = Command::new("taskkill")
        .args(["/F", "/PID", pid.trim()])
        .output();
    assert!(elapsed < Duration::from_secs(20), "waited: {elapsed:?}");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(events.last().unwrap()["reason"], "exited");
    assert!(left, "stopped what the script left running");
}

#[cfg(windows)]
#[test]
fn a_program_that_holds_the_output_delays_the_observer_by_the_drain_limit_alone() {
    use std::time::{Duration, Instant};
    let Some((_dir, mut cmd)) = project(
        "left-pipe",
        r#"^cmd /c "start /b ping -n 20 127.0.0.1"; print done"#,
    ) else {
        return;
    };
    let before = Instant::now();
    let out = cmd.args(["--drain-ms", "100", "run.nu"]).output().unwrap();
    let elapsed = before.elapsed();
    assert!(elapsed < Duration::from_secs(12), "waited: {elapsed:?}");
    assert!(out.status.success(), "{out:?}");
    let events = events(&out.stdout);
    let stdout = String::from_utf8(stream(&events, "stdout")).unwrap();
    assert!(stdout.contains("done"), "{stdout:?}");
    assert_eq!(events.last().unwrap()["output_incomplete"], true);
}

#[cfg(windows)]
#[test]
fn stopping_the_observer_stops_all_that_the_script_started() {
    use std::{
        io::{BufRead, BufReader},
        thread::sleep,
        time::Duration,
    };
    for kill in [true, false] {
        let body = format!("{LEAVES_ONE}\nsleep 30sec");
        let Some((_dir, mut cmd)) = project("stop", &body) else {
            return;
        };
        let mut child = cmd
            .args(["--timeout-ms", "12000", "run.nu"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut events = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
        let script = events.next().unwrap()["pid"].to_string();
        let printed = events.next().unwrap();
        let left = String::from_utf8(stream(&[printed], "stdout")).unwrap();
        let left = left.trim();
        assert!(runs(&script) && runs(left));
        if kill {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(if kill { 1 } else { 124 }));
        // Windows stops them on its own once the observer is gone.
        sleep(Duration::from_secs(1));
        assert!(!runs(&script), "the script runs on, killed: {kill}");
        assert!(!runs(left), "what it started runs on, killed: {kill}");
    }
}

#[cfg(unix)]
#[test]
fn a_slow_reader_gets_all_that_the_script_printed() {
    use std::{
        io::{BufRead, BufReader, Read},
        thread::sleep,
        time::Duration,
    };
    // More than the pipe of events holds, and little enough for the script to end unread.
    let Some((_dir, mut cmd)) = project(
        "slow-reader",
        r#"print -n ("" | fill --character "x" --width 100000)"#,
    ) else {
        return;
    };
    let mut child = cmd
        .args(["--drain-ms", "50", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut out = Vec::new();
    reader.read_until(b'\n', &mut out).unwrap();
    let started: Value = serde_json::from_slice(&out).unwrap();
    let pid = started["pid"].to_string();
    let runs = || {
        let probe = Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status();
        probe.unwrap().success()
    };
    while runs() {
        sleep(Duration::from_millis(50));
    }
    // The limit passes with the rest unread.
    sleep(Duration::from_millis(500));
    reader.read_to_end(&mut out).unwrap();
    assert!(child.wait().unwrap().success());
    let events = events(&out);
    assert_eq!(stream(&events, "stdout"), "x".repeat(100_000).into_bytes());
    assert_eq!(events.last().unwrap()["output_incomplete"], false);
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
    let events = events(&out.stdout);
    let finished = events.last().unwrap();
    assert_eq!(finished["exit_code"], 3);
    assert_eq!(finished["reason"], "typed_error");
    assert_eq!(finished["output_incomplete"], false);
    assert_eq!(finished["failure"]["kind"], "typed_error");
    assert_eq!(finished["failure"]["code"], 3);
    let stderr = String::from_utf8(stream(&events, "stderr")).unwrap();
    let envelope: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(envelope["_tag"], "Err");
    assert_eq!(envelope["error"]["_tag"], "NotFound");
    assert_eq!(envelope["error"]["data"]["id"], 7);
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
    assert_eq!(event["failure"]["kind"], "validation");
    assert!(!dir.join("invoked").exists());

    // 4. Invalid direct binary wrapper arguments also fail pre-spawn and never run the binary.
    let _ = fs::remove_file(dir.join("invoked"));
    let invalid = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .args([
            "observe",
            "--overlay",
            "wraptool.overlay.kdl",
            "wraptool.usage.kdl",
            "--",
            "ls",
            "not-an-int",
        ])
        .output()
        .unwrap();
    assert!(!invalid.status.success(), "{invalid:?}");
    let event: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(event["event"], "finished");
    assert_eq!(event["reason"], "validation");
    assert_eq!(event["failure"]["kind"], "validation");
    assert!(!dir.join("invoked").exists());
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

#[cfg(unix)]
#[test]
fn cancellation_kills_same_group_descendant_after_leader_exits_and_pipes_close() {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((dir, mut cmd)) = project(
        "group-kill",
        r#"exec sh -c 'sh -c "trap \"\" TERM; exec >/dev/null 2>&1; echo \$\$ > child.pid.tmp; mv child.pid.tmp child.pid; exec sleep 10" & while [ ! -f child.pid ]; do sleep 0.01; done; trap "exit 0" TERM; echo ready; sleep 20 & wait'"#,
    ) else {
        return;
    };
    let mut observer = cmd
        .args(["--grace-ms", "150", "--timeout-ms", "15000", "run.nu"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(observer.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    assert_eq!(reader.next().unwrap()["event"], "started");
    let first_out = reader.next().unwrap();
    assert_eq!(first_out["event"], "stdout", "{first_out}");

    let child_pid = Pid::from_raw(
        fs::read_to_string(dir.path().join("child.pid"))
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap(),
    );
    assert!(
        kill(child_pid, None).is_ok(),
        "descendant should be alive before cancellation"
    );

    let before = Instant::now();
    kill(Pid::from_raw(observer.id() as i32), Signal::SIGTERM).unwrap();
    let rest: Vec<Value> = reader.collect();
    let elapsed = before.elapsed();
    let status = observer.wait().unwrap();

    // Wait briefly for init/subreaper to reap the SIGKILLed descendant.
    let reap_deadline = Instant::now() + Duration::from_millis(500);
    let mut dead = false;
    while Instant::now() < reap_deadline {
        if matches!(kill(child_pid, None), Err(Errno::ESRCH)) {
            dead = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !dead {
        let _ = kill(child_pid, Signal::SIGKILL);
    }
    assert!(
        dead,
        "same-group descendant {child_pid} survived cancellation after leader exited"
    );
    assert_eq!(status.code(), Some(143));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    let finished = rest.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["reason"], "terminate");
    assert_eq!(finished["output_incomplete"], false);
}

#[cfg(unix)]
#[test]
fn cancellation_kills_a_mise_task_that_ignores_it() {
    use nix::{
        errno::Errno,
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::{
        io::{BufRead, BufReader},
        time::{Duration, Instant},
    };
    let Some((_dir, mut cmd)) = mise_project(
        "shell = \"sh -c\"\nrun = \"trap '' TERM; echo $$; while :; do sleep 0.1; done\"",
    ) else {
        return;
    };
    let mut observer = cmd
        // What a Mise that runs this test tells the one it starts: that a group is there already.
        .env_remove("MISE_TASK_PGID_MANAGED")
        .args(["--stdin-null", "record"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(observer.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
    let printed = events.find(|event| event["event"] == "stdout").unwrap();
    let task = STANDARD
        .decode(printed["base64"].as_str().unwrap())
        .unwrap();
    let task = Pid::from_raw(String::from_utf8(task).unwrap().trim().parse().unwrap());
    kill(task, None).unwrap();

    kill(Pid::from_raw(observer.id() as i32), Signal::SIGTERM).unwrap();
    assert_eq!(events.last().unwrap()["reason"], "terminate");
    observer.wait().unwrap();
    // Whoever adopts the killed task may still have to reap it.
    let deadline = Instant::now() + Duration::from_secs(1);
    while kill(task, None) != Err(Errno::ESRCH) {
        if Instant::now() > deadline {
            let _ = kill(task, Signal::SIGKILL);
            panic!("the task survived");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn observe_protocol_wrapper_draft_context_does_not_leak_into_live_execution() {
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
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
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
        req_line
    });

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(
        dir.join("ctxapi.usage.kdl"),
        r#"name "ctxapi"
bin "ctxapi"
cmd "ping" {
    flag (int)"--limit <n>" env="CTXAPI_LIMIT" required=#true
    output "json" framing="json" default=#true
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("ctxapi.http.kdl"),
        r#"base "http://127.0.0.1:0"
cmd "ping" method="get" path="/ping" {
    query "limit" flag="limit"
}
"#,
    )
    .unwrap();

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

    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", cache.path())
        .env("CTXAPI_URL", &url)
        .env("CTXAPI_LIMIT", "7")
        .args([
            "observe",
            "--http",
            "ctxapi.http.kdl",
            "--draft-json",
            r#"{"version":1,"command":["ping"],"fields":[]}"#,
            "--context-json",
            r#"{"usage_env":{"CTXAPI_LIMIT":"99"}}"#,
            "ctxapi.usage.kdl",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let evs = events(&out.stdout);
    let body: Value = serde_json::from_slice(&stream(&evs, "stdout")).unwrap();
    assert_eq!(body["ok"], true);
    let req_line = server.join().unwrap();
    assert!(
        req_line.contains("/ping?limit=7 "),
        "validation context leaked into live HTTP wrapper request: {req_line:?}"
    );
}
