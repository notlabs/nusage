//! Observe real child processes. Each fixture only touches its own temporary directory.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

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

fn project(label: &str, body: &str) -> Option<(PathBuf, Command)> {
    let nu = installed_nu()?;
    let dir = std::env::temp_dir().join(format!("nus-observe-{label}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("run.nu"), format!("#!/usr/bin/env nus\n{body}\n")).unwrap();
    // Keep using this project's Nu even under a Mise shim in a fresh directory.
    let path = std::env::join_paths(
        std::iter::once(Path::new(nu).parent().unwrap().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command
        .current_dir(&dir)
        .env("PATH", path)
        .env("OBSERVE_NU", nu)
        .env("XDG_CACHE_HOME", dir.join(".cache"))
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .arg("observe");
    Some((dir, command))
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
    fs::write(dir.join("payload"), &payload).unwrap();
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
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn observe_deadline_stops_a_silent_child() {
    let Some((dir, mut cmd)) = project("timeout", "sleep 20sec") else {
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
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn supervisor_can_stop_a_running_descendant_after_reading_progress() {
    use std::io::{BufRead, BufReader};
    let Some((dir, mut cmd)) = project(
        "term",
        r#"^$env.OBSERVE_NU -n -c 'print "ready"; sleep 2sec; "late" | save escaped'"#,
    ) else {
        return;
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
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let finished = events.last().unwrap();
    assert_eq!(finished["reason"], "terminate");
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(!dir.join("escaped").exists());
    fs::remove_dir_all(dir).unwrap();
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
    assert!(!dir.join("escaped").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn observe_mise_runs_once_in_the_callers_project() {
    if Command::new("mise").arg("--version").output().is_err() {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    }
    let Some((dir, mut cmd)) = project("mise", "") else {
        return;
    };
    // A project cannot replace the observing entry point with a local script.
    fs::write(dir.join("observe"), "#!/usr/bin/env nus\nexit 41\n").unwrap();
    let shell = serde_json::to_string(&format!(r#""{}" -n -c"#, installed_nu().unwrap())).unwrap();
    fs::write(
        dir.join("mise.toml"),
        format!(
            r#"[task_config]
shell = {shell}
[tasks.record]
alias = "rows"
usage = 'arg "<message>"'
run = '''
"x" | save -a -r calls
print $env.usage_message
'''
"#
        ),
    )
    .unwrap();
    let out = cmd
        .env("MISE_TRUSTED_CONFIG_PATHS", &dir)
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env("MISE_CONFIG_DIR", dir.join(".mise-config"))
        .env(
            "MISE_GLOBAL_CONFIG_FILE",
            dir.join(".mise-config/config.toml"),
        )
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_ENV")
        .env_remove("__MISE_DIFF")
        .env_remove("__MISE_ORIG_PATH")
        .env_remove("__MISE_SESSION")
        .args(["--mise", "rows", "--", "a; $x ' b"])
        .output()
        .unwrap();
    let events = events(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&stream(&events, "stderr"))
    );
    assert_eq!(stream(&events, "stdout"), b"a; $x ' b\n");
    assert_eq!(fs::read_to_string(dir.join("calls")).unwrap(), "x");
    fs::remove_dir_all(dir).unwrap();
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
