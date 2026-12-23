//! How a script that `nus` runs ends when it uses generated commands.
//! After a failure it leaves uncaught, it exits with the tool's exit code, and otherwise it ends as Nushell ends it.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A directory with a stand-in for the CLI of `fixtures/binary-everyday`, or nothing without `nu`.
fn project(name: &str) -> Option<PathBuf> {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        return None;
    }
    let dir = std::env::temp_dir().join(format!("nusage-uncaught-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("repo");
    fs::write(
        &fake,
        r#"#!/bin/sh
case " $* " in
*" nope "*) echo "no such revision" >&2; exit 23 ;;
*" quiet "*) exit 23 ;;
*" killed "*) kill -TERM $$ ;;
esac
echo '{"id":"a"}'
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    Some(dir)
}

fn module() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/binary-everyday/expected/repo.nu")
}

/// The script, which has the generated module. A `#USAGE` header comes first in it.
fn write(dir: &Path, body: &str) -> PathBuf {
    let module = nusage_nu::word(&module().to_string_lossy());
    let (header, body): (Vec<_>, Vec<_>) = body
        .lines()
        .partition(|line| line.starts_with("#USAGE") || line.starts_with("#NUSAGE"));
    let script = dir.join("script.nu");
    let text = [
        "#!/usr/bin/env nus",
        &header.join("\n"),
        &format!("use {module} *"),
        &body.join("\n"),
    ];
    fs::write(&script, text.join("\n") + "\n").unwrap();
    script
}

fn command(dir: &Path, program: &str) -> Command {
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        [dir.to_owned()]
            .into_iter()
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env("PATH", path)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn output(mut command: Command, input: Option<&str>) -> Output {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        // A script that doesn't read its input may be gone already.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

const NUS: &str = env!("CARGO_BIN_EXE_nus");

#[test]
fn an_uncaught_failure_exits_as_the_tool_did_and_shows_its_text_once() {
    let Some(dir) = project("failure") else {
        return;
    };
    let said = "no such revision";
    for (body, args, input, stdout) in [
        (
            "print start; repo log -r nope; print never",
            vec![],
            None,
            "start\n",
        ),
        ("def main [] { repo log -r nope }", vec![], None, ""),
        ("let log = repo log -r nope\n$log.id", vec![], None, ""),
        // The list fails while it is printed.
        ("[nope] | each {|rev| repo log -r $rev }", vec![], None, ""),
        // The script passes the error on.
        (
            "try { repo log -r nope } catch {|err| error make $err }",
            vec![],
            None,
            "",
        ),
        (
            "$in | lines | each {|rev| repo log -r $rev }",
            vec![],
            Some("nope\n"),
            "",
        ),
        (
            "def main [] { lines | each {|rev| repo log -r $rev } }",
            vec![],
            Some("nope\n"),
            "",
        ),
        (
            "#USAGE output \"json\" default=#true\nrepo log -r nope",
            vec![],
            None,
            "",
        ),
        (
            "#USAGE subcommand_required #true\n#USAGE cmd \"show\" { arg \"<rev>\" }\nexport def show [usage] { repo log -r $usage.args.rev }",
            vec!["show", "nope"],
            None,
            "",
        ),
    ] {
        let script = write(&dir, body);
        let mut nus = command(&dir, NUS);
        nus.arg(&script).args(args);
        let out = output(nus, input);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(23), "{body}: {out:?}");
        assert_eq!(stderr.matches(said).count(), 1, "{body}: {stderr}");
        assert!(
            stderr.contains("`repo` exited with code 23"),
            "{body}: {stderr}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{body}");

        // The same script given as text.
        if !body.contains("#USAGE") {
            let source = format!(
                "#USAGE bin \"inline\"\n{}",
                fs::read_to_string(&script).unwrap()
            );
            let mut nus = command(&dir, NUS);
            nus.args(["nu", "-n", "-c"]).arg(source);
            let inline = output(nus, input);
            assert_eq!(inline.status.code(), Some(23), "{body}: {inline:?}");
            assert_eq!(inline.stdout, out.stdout, "{body}");
        }
    }
    for (rev, code, ended) in [
        ("quiet", 23, "`repo` exited with code 23"),
        // As Nushell exits after an external that a signal stopped.
        ("killed", 256 - 15, "`repo` was stopped by signal 15"),
    ] {
        let script = write(&dir, &format!("repo log -r {rev}"));
        let mut nus = command(&dir, NUS);
        nus.arg(&script);
        let out = output(nus, None);
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(ended),
            "{out:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failure_in_a_command_that_nus_defines_exits_as_the_tool_did() {
    let Some(dir) = project("defined") else {
        return;
    };
    let child = dir.join("child.nu");
    fs::rename(write(&dir, "repo log -r nope"), &child).unwrap();
    let package = dir.join("package/repo");
    fs::create_dir_all(&package).unwrap();
    fs::copy(module(), package.join("mod.nu")).unwrap();
    let modules = format!("{{repo: '{}'}}", package.display());
    for (body, modules) in [
        // A script calls another, or the module of an installed package.
        ("./child.nu", None),
        ("[1] | each {|_| ./child.nu }", None),
        ("repo log -r nope", Some(&modules)),
        ("def main [] { repo log -r nope | get id }", Some(&modules)),
    ] {
        let script = dir.join("script.nu");
        fs::write(&script, format!("#!/usr/bin/env nus\n{body}\n")).unwrap();
        let mut nus = command(&dir, NUS);
        nus.arg(&script);
        if let Some(modules) = modules {
            nus.env("NUS_MODULES", modules);
        }
        let out = output(nus, None);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(23), "{body}: {out:?}");
        assert_eq!(
            stderr.matches("no such revision").count(),
            1,
            "{body}: {stderr}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

/// Nushell itself is what these are compared with, so its own changes don't matter here.
#[test]
fn everything_else_ends_as_in_nushell() {
    let Some(dir) = project("same") else {
        return;
    };
    for (body, input) in [
        ("repo log", None),
        ("[[a b]; [1 {c: 2}] [3 [4 5]]]", None),
        ("{a: 1, b: [1 2]}", None),
        ("'text'", None),
        ("\"line\\n\"", None),
        ("1..3 | each {|n| $n * 2 }", None),
        ("0x[00 01 ff]", None),
        ("null", None),
        ("print printed", None),
        ("^echo external", None),
        ("^echo external; [1]", None),
        ("[1 2] | to json", None),
        ("[a b] | table", None),
        ("$in | lines", Some("one\ntwo\n")),
        ("^cat", Some("one\ntwo\n")),
        ("def main [] { str length }", Some("one\ntwo\n")),
        ("print before; exit 5", None),
        ("^sh -c 'exit 7'", None),
        ("^sh -c 'exit 7' | lines", None),
        ("[1] | each {|n| ^sh -c 'exit 7'; $n }", None),
        ("^sh -c 'kill -TERM $$'", None),
        ("error make {msg: broken, code: 'my::code'}", None),
        ("let zero = 0; 1 / $zero", None),
        ("{a: 1} | get b", None),
        ("try { repo log -r nope } catch {|err| $err.msg }", None),
    ] {
        let script = write(&dir, body);
        let mut nus = command(&dir, NUS);
        nus.arg(&script);
        let ours = output(nus, input);
        let mut nu = command(&dir, "nu");
        nu.arg("-n");
        if input.is_some() {
            nu.arg("--stdin");
        }
        let path = nusage_nu::word(&script.to_string_lossy());
        nu.arg("-c").arg(match input {
            Some(_) => format!("$in | run {path}"),
            None => format!("run {path}"),
        });
        let theirs = output(nu, input);
        assert_eq!(ours.status.code(), theirs.status.code(), "{body}: {ours:?}");
        for (ours, theirs) in [(ours.stdout, theirs.stdout), (ours.stderr, theirs.stderr)] {
            assert_eq!(
                String::from_utf8_lossy(&ours),
                String::from_utf8_lossy(&theirs),
                "{body}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

/// The list holds until the test has read its first row, so the row can only have come before the end.
#[test]
fn a_slow_list_shows_as_it_arrives() {
    let Some(dir) = project("slow") else {
        return;
    };
    // Nushell shows the rows of each second together.
    let script = write(
        &dir,
        r#"[first second] | each {|row|
    if $row == first { sleep 1100ms } else {
        for _ in 1..500 { if ($env.SEEN | path exists) { break }; sleep 20ms }
        if not ($env.SEEN | path exists) { error make {msg: "nobody read the first row"} }
    }
    $row
}"#,
    );
    let seen = dir.join("seen");
    let mut nus = command(&dir, NUS);
    let mut nus = nus.arg(&script).env("SEEN", &seen).spawn().unwrap();
    let mut lines = BufReader::new(nus.stdout.take().unwrap()).lines();
    assert!(lines.any(|line| line.unwrap().contains("first")));
    fs::write(&seen, "").unwrap();
    assert!(lines.any(|line| line.unwrap().contains("second")));
    assert!(nus.wait().unwrap().success());
    fs::remove_dir_all(dir).unwrap();
}

/// The input stays open while the script runs, as in a terminal or below a program that holds the pipe.
#[test]
fn a_script_does_not_wait_for_input_it_never_reads() {
    let Some(dir) = project("open") else {
        return;
    };
    for (body, code) in [
        ("repo log", 0),
        ("[1 2]", 0),
        ("repo log -r nope", 23),
        ("def main [] { ^echo hi }", 0),
        ("#USAGE output \"json\" default=#true\nrepo log", 0),
        ("#USAGE output \"json\" default=#true\nrepo log -r nope", 23),
        (
            "#USAGE output \"json\" default=#true\n#NUSAGE nusage-error \"Missing\"\nrepo log -r nope",
            23,
        ),
    ] {
        let script = write(&dir, body);
        let mut nus = command(&dir, NUS);
        let mut nus = nus.arg(&script).stdin(Stdio::piped()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = nus.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                nus.kill().unwrap();
                panic!("{body}: still waits for its input");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let out = nus.wait_with_output().unwrap();
        assert_eq!(status.code(), Some(code), "{body}: {out:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

/// A program at the end of a script writes to the script's own stdout, such as a terminal, and not into a pipe.
#[test]
fn an_external_at_the_end_has_the_stdout_of_the_script() {
    let Some(dir) = project("stdout") else {
        return;
    };
    let external = "^sh -c 'if [ -f /dev/stdout ]; then echo own; else echo pipe; fi'";
    for (body, expected) in [
        (external.to_string(), "own"),
        (
            format!("def main [] {{ if true {{ {external} }} else {{ [1] }} }}"),
            "own",
        ),
        // Nushell's own way to ask, whose answer a pipe would change.
        ("def main [] { is-redirected }".to_string(), "false"),
    ] {
        let script = write(&dir, &body);
        let file = dir.join("stdout.txt");
        let mut nus = command(&dir, NUS);
        nus.arg(&script).stdout(fs::File::create(&file).unwrap());
        let out = output(nus, None);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            fs::read_to_string(&file).unwrap().trim(),
            expected,
            "{body}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
