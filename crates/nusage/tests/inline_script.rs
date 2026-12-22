//! End-to-end integration tests for `nus nu` as Nushell with nusage in it: inline scripts (`-c` / `--commands`) and script files under Nushell's flags, native `$mise` binding without `NUS_MISE`/`NUS_MISE_VARS` (including `MISE_TASK_MATRIX` and `MISE_TASK_LOCKS`), and live `mise run` tasks using `shell = "nus nu -n -c"`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

fn require_tool(tool: &str) -> bool {
    if Command::new(tool).arg("--version").output().is_ok() {
        return true;
    }
    assert_ne!(
        std::env::var("CI").as_deref(),
        Ok("true"),
        "CI requires {tool} on PATH"
    );
    eprintln!("skipped: {tool} is not on PATH");
    false
}

/// Resolve the real `nu` binary directory once before entering isolated Mise test fixtures (where a Mise shim on PATH would have no configured global `nu` version).
fn real_nu_dir() -> &'static Path {
    static NU_DIR: LazyLock<PathBuf> = LazyLock::new(|| {
        let out = Command::new("nu")
            .args(["-n", "-c", "$nu.current-exe"])
            .output()
            .expect("nu must run to resolve real executable");
        assert!(out.status.success(), "{out:?}");
        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
            .parent()
            .expect("nu exe has parent dir")
            .to_path_buf()
    });
    NU_DIR.as_path()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_string()
}

const CLEAN_MISE_VARS: &[&str] = &[
    "NUS_MODULES",
    "NUS_TOOLS",
    "NUS_MISE",
    "NUS_MISE_VARS",
    "MISE_ORIGINAL_CWD",
    "MISE_PROJECT_ROOT",
    "MISE_MONOREPO_ROOT",
    "MISE_CONFIG_ROOT",
    "MISE_TASK_NAME",
    "MISE_TASK_FILE",
    "MISE_TASK_DIR",
    "MISE_TASK_COLOR",
    "MISE_TASK_TIMINGS",
    "MISE_TASK_MATRIX",
    "MISE_TASK_LOCKS",
    "MISE_AFFECTED",
    "MISE_AFFECTED_BASE",
    "MISE_AFFECTED_HEAD",
    "MISE_ENV",
    "MISE_ENV_FILE",
];

/// What a Mise task named `t` runs with.
const TASK: &[(&str, &str)] = &[("MISE_TASK_NAME", "t")];

fn run_nus(dir: &Path, args: &[&str], input: Option<&str>, vars: &[(&str, &str)]) -> Output {
    let cache = dir.join(".cache");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    cmd.args(args)
        .current_dir(dir)
        .env("XDG_CACHE_HOME", &cache)
        .env("LOCALAPPDATA", &cache)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in CLEAN_MISE_VARS {
        cmd.env_remove(var);
    }
    for (k, v) in vars {
        cmd.env(k, v);
    }
    match input {
        Some(text) => {
            cmd.stdin(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }
        None => cmd.stdin(Stdio::null()).output().unwrap(),
    }
}

#[test]
fn inline_plain_nu_and_usage_args_via_c_and_commands() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Plain Nu one-liner with no #USAGE header via `-c`, `--commands`, and `--commands=...`.
    for argv in [
        &["nu", "-c", "1 + 2"][..],
        &["nu", "-n", "-c", "1 + 2"][..],
        &["nu", "-nc", "1 + 2"][..],
        &["nu", "--commands", "1 + 2"][..],
        &["nu", "--commands=1 + 2"][..],
    ] {
        let out = run_nus(dir, argv, None, &[]);
        assert!(out.status.success(), "{argv:?}: {out:?}");
        assert_eq!(stdout(&out), "3", "{argv:?}");
    }

    // Plain inline Nu script with `#USAGE` inside a multiline string literal after code.
    let embedded = "let s = \"\n#USAGE arg \\\"<ignored>\\\"\n\"\n($s | str trim)";
    let out = run_nus(dir, &["nu", "-n", "-c", embedded], None, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "#USAGE arg \"<ignored>\"");

    // `#USAGE` args, typed flags, defaults, with and without `--` separator.
    let script = r#"
#USAGE arg "<who>"
#USAGE flag (int)"--times <n>" default="2"
#USAGE flag "--loud"
{who: $usage.args.who, times: $usage.flags.times, loud: $usage.flags.loud} | to json --raw
"#;
    for argv in [
        &["nu", "-n", "-c", script, "ada", "--times", "4", "--loud"][..],
        &[
            "nu", "-n", "-c", script, "--", "ada", "--times", "4", "--loud",
        ][..],
        &[
            "nu",
            "-n",
            "--commands",
            script,
            "--",
            "ada",
            "--times",
            "4",
            "--loud",
        ][..],
    ] {
        let out = run_nus(dir, argv, None, &[]);
        assert!(out.status.success(), "{argv:?}: {out:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"who": "ada", "times": 4, "loud": true})
        );
    }

    // Double `--` lets a literal dash-prefixed positional pass through to Usage.
    let literal = "#USAGE arg \"<word>\"\n$usage.args.word";
    let out = run_nus(
        dir,
        &["nu", "-n", "-c", literal, "--", "--", "--not-a-flag"],
        None,
        &[],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "--not-a-flag");

    // Missing required arg exits with Usage error code 2.
    let missing = run_nus(dir, &["nu", "-n", "-c", script], None, &[]);
    assert_eq!(missing.status.code(), Some(2), "{missing:?}");
}

#[test]
fn inline_enforces_typed_input_output_decode_and_errors() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Typed input + typed JSON output.
    let io_script = r#"
#USAGE flag (int)"--add <n>" default="1"
#USAGE output ("record<sum: int>")"json" default=#true
#NUSAGE nusage-input ("record<x: int>")"payload" framing="json" required=#true
{sum: ($in.x + $usage.flags.add)}
"#;
    let ok = run_nus(
        dir,
        &["nu", "-n", "-c", io_script, "--", "--add", "5"],
        Some(r#"{"x":37}"#),
        &[],
    );
    assert!(ok.status.success(), "{ok:?}");
    let val: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(val, serde_json::json!({"sum": 42}));

    // Missing required stdin exits 2.
    let no_stdin = run_nus(dir, &["nu", "-n", "-c", io_script], None, &[]);
    assert_eq!(no_stdin.status.code(), Some(2), "{no_stdin:?}");
    assert!(
        stderr(&no_stdin).contains("missing required stdin input"),
        "{no_stdin:?}"
    );

    // Output type violation fails non-zero.
    let bad_out_script = r#"
#USAGE output ("record<sum: int>")"json" default=#true
{sum: "not-an-int"}
"#;
    let bad_out = run_nus(dir, &["nu", "-n", "-c", bad_out_script], None, &[]);
    assert!(!bad_out.status.success(), "{bad_out:?}");

    // `output` with `nusage-decode` parses cleanly and enforces the declared type.
    let decode_script = r#"
#USAGE output ("table<name: string, n: int>")"text" default=#true {
#USAGE   nusage-decode "lines | parse \"{name} {n}\""
#USAGE }
[{name: "a", n: 1}, {name: "b", n: 2}]
"#;
    let dec_ok = run_nus(dir, &["nu", "-n", "-c", decode_script], None, &[]);
    assert!(dec_ok.status.success(), "{dec_ok:?}");

    // Typed `#NUSAGE nusage-error`: Ok -> exit 0, declared Err -> exit 3 + JSON stderr,
    // undeclared Err -> exit 1 defect.
    let err_script = r#"
#USAGE arg "<mode>"
#USAGE output ("record<ok: bool>")"json" default=#true
#NUSAGE nusage-error (string)"NotFound"
if $usage.args.mode == "ok" {
    {_tag: "Ok", value: {ok: true}}
} else if $usage.args.mode == "err" {
    {_tag: "Err", error: {_tag: "NotFound", data: "missing item"}}
} else {
    {_tag: "Err", error: {_tag: "Undeclared", data: "oops"}}
}
"#;
    let ok_res = run_nus(dir, &["nu", "-n", "-c", err_script, "--", "ok"], None, &[]);
    assert!(ok_res.status.success(), "{ok_res:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_res.stdout).unwrap(),
        serde_json::json!({"ok": true})
    );

    let err_res = run_nus(dir, &["nu", "-n", "-c", err_script, "--", "err"], None, &[]);
    assert_eq!(err_res.status.code(), Some(3), "{err_res:?}");
    assert!(stdout(&err_res).is_empty(), "{err_res:?}");
    let err_json: serde_json::Value = serde_json::from_slice(&err_res.stderr).unwrap();
    assert_eq!(
        err_json,
        serde_json::json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": "missing item"}})
    );

    let defect_res = run_nus(
        dir,
        &["nu", "-n", "-c", err_script, "--", "defect"],
        None,
        &[],
    );
    assert_eq!(defect_res.status.code(), Some(1), "{defect_res:?}");
    assert!(
        stderr(&defect_res).contains("undeclared error tag"),
        "{defect_res:?}"
    );
}

#[test]
fn inline_edge_cases_help_version_missing_script_and_non_leading_c() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // A missing script is Nushell's to refuse.
    for flag in ["-c", "--commands"] {
        let out = run_nus(dir, &["nu", flag], None, &[]);
        assert!(!out.status.success(), "{flag}: {out:?}");
        assert!(stderr(&out).contains("expects a value"), "{flag}: {out:?}");
    }

    // `nus` itself has no `-c`.
    for argv in [
        &["-c", "1 + 2"][..],
        &["--commands", "1 + 2"][..],
        &["--commands=1 + 2"][..],
    ] {
        let out = run_nus(dir, argv, None, &[]);
        assert_eq!(out.status.code(), Some(2), "{argv:?}: {out:?}");
        assert!(stdout(&out).is_empty(), "{argv:?}: {out:?}");
        assert!(
            stderr(&out).contains(argv[0].split('=').next().unwrap()),
            "{argv:?}: {out:?}"
        );
    }

    // `--help`, `-h`, and `--version` behave identically to a file-based script.
    let inline = "#USAGE about \"Inline help demo\"\n#USAGE version \"9.8.7\"\n#USAGE flag \"--dry-run\" help=\"Preview only\"\n42\n";
    let file_script = dir.join("demo.nu");
    std::fs::write(&file_script, format!("#!/usr/bin/env nus\n{inline}")).unwrap();

    for flag in ["--help", "-h", "--version"] {
        let inline_out = run_nus(dir, &["nu", "-n", "-c", inline, flag], None, &[]);
        let inline_sep = run_nus(dir, &["nu", "-n", "-c", inline, "--", flag], None, &[]);
        let file_out = run_nus(dir, &[file_script.to_str().unwrap(), flag], None, &[]);
        assert!(inline_out.status.success(), "{flag}: {inline_out:?}");
        assert!(inline_sep.status.success(), "{flag}: {inline_sep:?}");
        assert!(file_out.status.success(), "{flag}: {file_out:?}");
        if flag == "--version" {
            assert_eq!(stdout(&inline_out), "9.8.7");
            assert_eq!(stdout(&inline_sep), "9.8.7");
            assert_eq!(stdout(&file_out), "9.8.7");
        } else {
            assert!(stdout(&inline_out).contains("Inline help demo"));
            assert!(stdout(&inline_out).contains("--dry-run"));
            assert_eq!(stdout(&inline_out), stdout(&inline_sep));
        }
    }

    // `-c` AFTER a script path passes through as a flag to that script, NOT inline mode.
    let flag_script = dir.join("takes_c.nu");
    std::fs::write(
        &flag_script,
        "#!/usr/bin/env nus\n#USAGE flag \"-c <val>\"\n$usage.flags.c\n",
    )
    .unwrap();
    let pass_through = run_nus(
        dir,
        &[flag_script.to_str().unwrap(), "-c", "passed-through"],
        None,
        &[],
    );
    assert!(pass_through.status.success(), "{pass_through:?}");
    assert_eq!(stdout(&pass_through), "passed-through");

    // Static subcommands and `def main` work inside inline scripts.
    let sub_script = r#"
#USAGE subcommand_required #true
#USAGE cmd "greet" { arg "<name>" }
export def greet [usage] { $"hi ($usage.args.name)" }
"#;
    let sub_out = run_nus(
        dir,
        &["nu", "-n", "-c", sub_script, "--", "greet", "ada"],
        None,
        &[],
    );
    assert!(sub_out.status.success(), "{sub_out:?}");
    assert_eq!(stdout(&sub_out), "hi ada");

    let main_script = "#USAGE arg \"<name>\"\ndef main [usage] { $\"main:($usage.args.name)\" }";
    let main_out = run_nus(dir, &["nu", "-n", "-c", main_script, "bob"], None, &[]);
    assert!(main_out.status.success(), "{main_out:?}");
    assert_eq!(stdout(&main_out), "main:bob");

    // An inline script that asks for nusage can invoke sibling nusage scripts with typed values.
    let callee = dir.join("double.nu");
    std::fs::write(
        &callee,
        "#!/usr/bin/env nus\n#USAGE arg (int)\"<n>\"\n#USAGE output (int)\"nuon\" default=#true\n$usage.args.n * 2\n",
    )
    .unwrap();
    for marker in ["#!/usr/bin/env nus", "#USAGE about \"Double\""] {
        let caller = format!("{marker}\n(./double.nu 21) + 1");
        let out = run_nus(dir, &["nu", "-n", "-c", &caller], None, &[]);
        assert!(out.status.success(), "{marker}: {out:?}");
        assert_eq!(stdout(&out), "43", "{marker}");
    }
}

#[test]
fn nushells_own_flags_reach_the_nushell_that_runs_the_script() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let write = |name: &str, text: &str| {
        std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    };
    write("lib/greet.nu", "export def hi [] { 'from lib' }\n");
    write("config.nu", "$env.FROM_CONFIG = 'configured'\n");
    write(
        "uses.nu",
        "#USAGE arg \"<who>\"\nuse greet.nu\n$\"(greet hi) ($usage.args.who)\"\n",
    );
    write("stdin.nu", "$'got ($in | str trim)'\n");
    write("config-read.nu", "$env.FROM_CONFIG\n");

    for (argv, input, expected) in [
        (
            &["nu", "-n", "-I", "lib", "-c", "use greet.nu; greet hi"][..],
            None,
            "from lib",
        ),
        (
            &["nu", "-I", "lib", "-n", "uses.nu", "ada"][..],
            None,
            "from lib ada",
        ),
        (
            &["nu", "--stdin", "-n", "-c", "$'got ($in | str trim)'"][..],
            Some("in\n"),
            "got in",
        ),
        (
            &[
                "nu",
                "-n",
                "-c",
                "#USAGE flag \"-x\"\n$'got ($in | str trim)'",
            ][..],
            Some("in\n"),
            "got in",
        ),
        (
            &["nu", "-n", "--stdin", "stdin.nu"][..],
            Some("in\n"),
            "got in",
        ),
        (
            &["nu", "--config", "config.nu", "-c", "$env.FROM_CONFIG"][..],
            None,
            "configured",
        ),
        (
            &["nu", "--config=config.nu", "config-read.nu"][..],
            None,
            "configured",
        ),
        (
            &[
                "nu",
                "-n",
                "--no-std-lib",
                "--log-level",
                "error",
                "-c",
                "1 + 2",
            ][..],
            None,
            "3",
        ),
        // A mark left by the `nus nu` that ran this one is not the script's.
        (
            &["nu", "-n", "-c", "#USAGE flag \"-x\"\n'NUS_NU_PID' in $env"][..],
            None,
            "false",
        ),
    ] {
        let out = run_nus(dir, argv, input, &[]);
        assert!(out.status.success(), "{argv:?}: {out:?}");
        assert_eq!(stdout(&out), expected, "{argv:?}");
    }

    // A script may become another `nus nu`, in the same process.
    #[cfg(unix)]
    {
        let again = format!(
            "#USAGE flag \"-x\"\nexec '{}' nu -n -c '40 + 2'",
            env!("CARGO_BIN_EXE_nus")
        );
        let out = run_nus(dir, &["nu", "-n", "-c", &again], None, &[]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(stdout(&out), "42");
    }

    // `--no-newline` shapes what is printed.
    let out = run_nus(dir, &["nu", "-n", "--no-newline", "-c", "'x'"], None, &[]);
    assert_eq!(out.stdout, b"x", "{out:?}");

    // A flag Nushell does not have is Nushell's to refuse, and its own modes are its own.
    let refused = run_nus(dir, &["nu", "--no-such-flag", "-c", "1"], None, &[]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(stderr(&refused).contains("no-such-flag"), "{refused:?}");
    let native = Command::new("nu").arg("--version").output().unwrap();
    for argv in [&["nu", "--version"][..], &["nu", "-v", "stdin.nu"][..]] {
        let version = run_nus(dir, argv, None, &[]);
        assert_eq!(stdout(&version), stdout(&native), "{argv:?}");
    }
    let help = run_nus(dir, &["nu", "--help"], None, &[]);
    assert!(help.status.success(), "{help:?}");
    assert!(stdout(&help).contains("--no-config-file"), "{help:?}");
}

/// `nu` may be `nus nu` by a command wrapper, so a command that asks nothing of nusage has to run as Nushell runs it.
#[test]
fn a_command_that_asks_nothing_of_nusage_is_nushells() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("lib.nu"),
        "def names [] { [alpha beta] }\nexport def pick [name: string@names] { $name }\nexport def main [] { 'main ran' }\n",
    )
    .unwrap();
    for args in [
        // What it imports is in scope for completion, and a `main` it sources is not called.
        &["use lib.nu pick; 'pick ' | commandline complete | to json -r"][..],
        &["source lib.nu\n'mine'"],
        // Its own `main` reads the arguments, and without one they go unread.
        &[
            "def main [n: int, --loud] { $'($n + 1) ($loud)' }",
            "4",
            "--loud",
        ],
        &["'mine'", "a", "--help"],
        // `--lsp` after the script is the script's.
        &["def main [--lsp] { $'lsp ($lsp)' }", "--lsp"],
        // Text that reads like a use of nusage is not one: usage would refuse the argument.
        &["# $mise\n42", "a"],
        &["let mise = 1; $mise", "a"],
        &["def main [mise] { $mise }", "x"],
        &["print '$mise'", "a"],
        &["print 'mise run x'", "a"],
    ] {
        let argv = [&["-n", "-c"], args].concat();
        let native = Command::new(real_nu_dir().join("nu"))
            .args(&argv)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(native.status.success(), "{argv:?}: {native:?}");
        for vars in [&[][..], TASK] {
            let out = run_nus(dir, &[&["nu"], &argv[..]].concat(), None, vars);
            assert!(out.status.success(), "{argv:?} {vars:?}: {out:?}");
            assert_eq!(stdout(&out), stdout(&native), "{argv:?} {vars:?}");
        }
    }

    // `$mise` is nusage's to give in a Mise task, in a `main` as well, and Nushell's to refuse elsewhere.
    for script in ["$mise.task.name", "def main [] { $mise.task.name }"] {
        let argv = ["nu", "-n", "-c", script];
        let out = run_nus(dir, &argv, None, TASK);
        assert!(out.status.success(), "{script}: {out:?}");
        assert_eq!(stdout(&out), "t", "{script}");
        let native = Command::new(real_nu_dir().join("nu"))
            .args(&argv[1..])
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let out = run_nus(dir, &argv, None, &[]);
        assert!(!out.status.success(), "{script}: {out:?}");
        assert_eq!(stderr(&out), stderr(&native), "{script}");
    }
}

#[test]
fn a_script_file_runs_with_or_without_a_shebang_or_a_header() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
    let header = "#USAGE arg \"<who>\"\n#USAGE flag (int)\"--times <n>\" default=\"2\"\n";
    let body = "$\"($usage.args.who) ($usage.flags.times)\"\n";
    write("shebang.nu", &format!("#!/usr/bin/env nus\n{header}{body}"));
    write("header.nu", &format!("{header}{body}"));
    write("sidecar.nu", body);
    write(
        ".sidecar.nu.usage.kdl",
        "arg \"<who>\"\nflag (int)\"--times <n>\" default=\"2\"\n",
    );
    for script in ["shebang.nu", "header.nu", "sidecar.nu"] {
        for argv in [
            &["nu", script, "ada", "--times", "4"][..],
            &["nu", "-n", script, "ada", "--times", "4"][..],
            &["nu", "-n", "--", script, "--times", "4", "--", "ada"][..],
        ] {
            let out = run_nus(dir, argv, None, &[]);
            assert!(out.status.success(), "{argv:?}: {out:?}");
            assert_eq!(stdout(&out), "ada 4", "{argv:?}");
        }
        let missing = run_nus(dir, &["nu", "-n", script], None, &[]);
        assert_eq!(missing.status.code(), Some(2), "{script}: {missing:?}");
        let help = run_nus(dir, &["nu", "-n", script, "--help"], None, &[]);
        assert!(stdout(&help).contains("--times"), "{script}: {help:?}");
    }

    // Typed output, `$mise` and a typed call of a sibling.
    write(
        "typed.nu",
        "#USAGE output (\"record<who: string, task: string>\")\"json\" default=#true\n{who: (./shebang.nu ada --times 3), task: $mise.task.name}\n",
    );
    let typed = run_nus(
        dir,
        &["nu", "-n", "typed.nu"],
        None,
        &[("MISE_TASK_NAME", "t")],
    );
    assert!(typed.status.success(), "{typed:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&typed.stdout).unwrap(),
        serde_json::json!({"who": "ada 3", "task": "t"})
    );

    // A script that declares nothing runs as Nushell runs it, beside a plain `mod.nu` too:
    // its `main` reads the arguments, and without one they go unread.
    write("mod.nu", "export def helper [] { 1 }\n");
    write("plain.nu", "print 'hi'\n$env.FILE_PWD | path basename\n");
    write(
        "main.nu",
        "def main [n: int, --loud] { $\"($n + 1) ($loud)\" }\ndef 'main sub' [] { 'sub' }\n",
    );
    write("task.nu", "$mise.task.name\n");
    write(
        "nu-shebang.nu",
        "#!/usr/bin/env nu\ndef main [n: int] { $n * 2 }\n",
    );
    let here = dir.file_name().unwrap().to_str().unwrap();
    let hi = format!("hi\n{here}");
    for (argv, expected) in [
        (&["nu", "plain.nu"][..], hi.as_str()),
        (&["nu", "-n", "plain.nu", "a", "--b"][..], hi.as_str()),
        (&["nu", "-n", "main.nu", "5", "--loud"][..], "6 true"),
        (&["nu", "-n", "main.nu", "sub"][..], "sub"),
        (&["nu", "-n", "nu-shebang.nu", "4"][..], "8"),
        (&["nu", "-n", "task.nu"][..], "t"),
    ] {
        let out = run_nus(dir, argv, None, &[("MISE_TASK_NAME", "t")]);
        assert!(out.status.success(), "{argv:?}: {out:?}");
        assert_eq!(stdout(&out), expected, "{argv:?}");
    }
    let absent = run_nus(dir, &["nu", "-n", "absent.nu"], None, &[]);
    assert!(stderr(&absent).contains("File not found"), "{absent:?}");

    // `nus <file>` still asks for the shebang that names it.
    let bare = run_nus(dir, &["header.nu", "ada"], None, &[]);
    assert!(stderr(&bare).contains("shebang"), "{bare:?}");
}

#[test]
fn native_mise_binding_works_without_nus_mise_and_preserves_isolation() {
    if !require_tool("nu") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // Native `MISE_*` task env binds `$mise` with NO `NUS_MISE` or `NUS_MISE_VARS`.
    let out = run_nus(
        dir,
        &["nu", "-n", "-c", "$mise | to json --raw"],
        None,
        &[
            ("MISE_ORIGINAL_CWD", "/orig"),
            ("MISE_PROJECT_ROOT", "/proj"),
            ("MISE_MONOREPO_ROOT", "/mono"),
            ("MISE_CONFIG_ROOT", "/cfg"),
            ("MISE_TASK_NAME", "//svc:check"),
            ("MISE_TASK_FILE", "/cfg/mise.toml"),
            ("MISE_TASK_DIR", "/cfg"),
            ("MISE_TASK_COLOR", ""),
            ("MISE_TASK_TIMINGS", "0"),
            ("MISE_TASK_MATRIX", "node@20 pnpm@9"),
            ("MISE_TASK_LOCKS", "cargo,db"),
            ("MISE_AFFECTED", "1"),
            ("MISE_AFFECTED_BASE", "origin/main"),
            ("MISE_AFFECTED_HEAD", "HEAD"),
            ("MISE_ENV", "ci"),
            ("MISE_ENV_FILE", ".env.ci"),
            ("MISE_GITHUB_TOKEN", "do-not-expose"),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["original"]["cwd"], "/orig");
    assert_eq!(val["project"]["root"], "/proj");
    assert_eq!(val["monorepo"]["root"], "/mono");
    assert_eq!(val["config_root"], "/cfg");
    assert_eq!(val["config"]["root"], "/cfg");
    assert_eq!(val["task"]["name"], "//svc:check");
    assert_eq!(val["task"]["file"], "/cfg/mise.toml");
    assert_eq!(val["task"]["dir"], "/cfg");
    assert_eq!(val["task"]["matrix"], "node@20 pnpm@9");
    assert_eq!(val["task"]["locks"], "cargo,db");
    assert_eq!(val["affected"]["value"], "1");
    assert_eq!(val["affected"]["base"], "origin/main");
    assert_eq!(val["affected"]["head"], "HEAD");
    assert_eq!(val["env"]["value"], "ci");
    assert_eq!(val["env"]["file"], ".env.ci");
    assert!(!stdout(&out).contains("do-not-expose"));

    // Outside a Mise task (only ambient shell `MISE_ENV` / `MISE_PROJECT_ROOT`), `$mise` is NOT
    // bound.
    let ambient = run_nus(
        dir,
        &["nu", "-n", "-c", "$mise.task.name"],
        None,
        &[("MISE_ENV", "dev"), ("MISE_PROJECT_ROOT", "/proj")],
    );
    assert!(!ambient.status.success(), "{ambient:?}");
    assert!(stderr(&ambient).contains("$mise"), "{ambient:?}");

    // Merging `NUS_MISE` + `NUS_MISE_VARS` + `MISE_TASK_MATRIX` + `MISE_TASK_LOCKS`.
    let merged = run_nus(
        dir,
        &["nu", "-n", "-c", "$mise | to json --raw"],
        None,
        &[
            ("NUS_MISE", r#"{"env":{},"mise_env":["work"]}"#),
            ("NUS_MISE_VARS", r#"[["channel","nightly"]]"#),
            ("MISE_TASK_NAME", "deploy"),
            ("MISE_TASK_MATRIX", "env@staging"),
            ("MISE_TASK_LOCKS", "release"),
        ],
    );
    assert!(merged.status.success(), "{merged:?}");
    let mval: serde_json::Value = serde_json::from_slice(&merged.stdout).unwrap();
    assert_eq!(mval["mise_env"], serde_json::json!(["work"]));
    assert_eq!(mval["vars"]["channel"], "nightly");
    assert_eq!(mval["task"]["name"], "deploy");
    assert_eq!(mval["task"]["matrix"], "env@staging");
    assert_eq!(mval["task"]["locks"], "release");

    // `nus mise-context` also binds native task env without `NUS_MISE`/`NUS_MISE_VARS`, and
    // refuses outside a task context.
    let ctx_ok = run_nus(
        dir,
        &["mise-context"],
        None,
        &[
            ("MISE_TASK_NAME", "build"),
            ("MISE_TASK_MATRIX", "arch@arm64"),
            ("MISE_TASK_LOCKS", "cache"),
        ],
    );
    assert!(ctx_ok.status.success(), "{ctx_ok:?}");
    let ctx_val: serde_json::Value = serde_json::from_slice(&ctx_ok.stdout).unwrap();
    assert_eq!(ctx_val["task"]["name"], "build");
    assert_eq!(ctx_val["task"]["matrix"], "arch@arm64");
    assert_eq!(ctx_val["task"]["locks"], "cache");

    let ctx_missing = run_nus(dir, &["mise-context"], None, &[("MISE_ENV", "dev")]);
    assert!(!ctx_missing.status.success(), "{ctx_missing:?}");
    assert!(stderr(&ctx_missing).contains("$mise"), "{ctx_missing:?}");
}

#[cfg(unix)]
#[test]
fn live_mise_run_with_nus_inline_shell_and_native_mise_binding() {
    if !require_tool("nu") || !require_tool("mise") {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let project = root.join("project");
    let sub = project.join("sub");
    std::fs::create_dir_all(&sub).unwrap();

    // Root `mise.toml` uses `[task_config] shell = "nus nu -n -c"`, explicit task `shell = "nus nu -c"`,
    // `[monorepo.task_defaults]`, locks, matrix, `#USAGE`, typed output, and NO `NUS_MISE` exports.
    std::fs::write(
        project.join("mise.toml"),
        r#"
monorepo_root = true

[monorepo]
config_roots = ["sub"]

[task_config]
shell = "nus nu -n -c"

[monorepo.task_defaults.subcheck]
shell = "nus nu -n -c"

[tasks.plain_mise]
run = '{task: $mise.task.name, project: $mise.project.root, config_root: $mise.config_root, file: $mise.task.file, dir: $mise.task.dir} | to json --raw'

[tasks.typed_usage]
shell = "nus nu -c"
run = """
#USAGE flag "--target <name>" default="world"
#USAGE flag (int)"--count <n>" default="3"
#USAGE output ("record<greeting: string, count: int, task: string>")"json" default=#true
{greeting: $"hello ($usage.flags.target)", count: $usage.flags.count, task: $mise.task.name}
"""

[tasks.locked]
lock = "my-lock"
run = '{task: $mise.task.name, locks: $mise.task.locks} | to json --raw'

[tasks.matrixed]
matrix = { env = ["dev"] }
run = '{task: $mise.task.name, matrix: $mise.task.matrix} | to json --raw'
"#,
    )
    .unwrap();

    std::fs::write(
        sub.join("mise.toml"),
        r#"
[tasks.subcheck]
run = '{task: $mise.task.name, monorepo: $mise.monorepo.root, project: $mise.project.root} | to json --raw'
"#,
    )
    .unwrap();

    let nus_dir = Path::new(env!("CARGO_BIN_EXE_nus"))
        .parent()
        .expect("nus binary has parent dir");
    let nu_dir = real_nu_dir();
    let path_env = std::env::join_paths(
        [nus_dir.to_path_buf(), nu_dir.to_path_buf()]
            .into_iter()
            .chain(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            )),
    )
    .unwrap();

    let run_mise = |args: &[&str]| -> Output {
        let mut cmd = Command::new("mise");
        cmd.current_dir(&project)
            .env("PATH", &path_env)
            .env("HOME", root.join("home"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("MISE_DATA_DIR", root.join("mise-data"))
            .env("MISE_CONFIG_DIR", root.join("mise-cfg"))
            .env("MISE_GLOBAL_CONFIG_FILE", root.join("global.toml"))
            .env("MISE_TRUSTED_CONFIG_PATHS", &project)
            .env("MISE_CEILING_PATHS", root)
            .env("MISE_EXPERIMENTAL", "1")
            .env("MISE_YES", "1")
            .env("MISE_OFFLINE", "1")
            .env_remove("MISE_IGNORED_CONFIG_PATHS");
        for var in CLEAN_MISE_VARS {
            cmd.env_remove(var);
        }
        for (k, _) in std::env::vars() {
            if k.starts_with("__MISE_") {
                cmd.env_remove(k);
            }
        }
        cmd.args(["run", "-q"]).args(args).output().unwrap()
    };

    // 1. Plain inline Nu task using `[task_config] shell = "nus nu -n -c"` reads native `$mise`.
    let plain = run_mise(&["//:plain_mise"]);
    assert!(plain.status.success(), "{plain:?}");
    let plain_val: serde_json::Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert_eq!(plain_val["task"], "//:plain_mise");
    assert_eq!(plain_val["project"], project.to_string_lossy().as_ref());
    assert_eq!(plain_val["config_root"], project.to_string_lossy().as_ref());
    assert_eq!(
        plain_val["file"],
        project.join("mise.toml").to_string_lossy().as_ref()
    );
    assert_eq!(plain_val["dir"], project.to_string_lossy().as_ref());

    // 2. Explicit task `shell = "nus nu -c"` with `#USAGE` flags/defaults + typed JSON output + `$mise`.
    let typed = run_mise(&["//:typed_usage"]);
    assert!(typed.status.success(), "{typed:?}");
    let typed_val: serde_json::Value = serde_json::from_slice(&typed.stdout).unwrap();
    assert_eq!(
        typed_val,
        serde_json::json!({
            "greeting": "hello world",
            "count": 3,
            "task": "//:typed_usage"
        })
    );

    // 3. `MISE_TASK_LOCKS` flows natively into `$mise.task.locks`.
    let locked = run_mise(&["//:locked"]);
    assert!(locked.status.success(), "{locked:?}");
    let locked_val: serde_json::Value = serde_json::from_slice(&locked.stdout).unwrap();
    assert_eq!(locked_val["task"], "//:locked");
    assert_eq!(locked_val["locks"], "my-lock");

    // 4. `MISE_TASK_MATRIX` flows natively into `$mise.task.matrix`.
    let matrixed = run_mise(&["//:matrixed"]);
    assert!(matrixed.status.success(), "{matrixed:?}");
    let matrix_val: serde_json::Value = serde_json::from_slice(&matrixed.stdout).unwrap();
    assert_eq!(matrix_val["task"], "//:matrixed");
    assert_eq!(matrix_val["matrix"], "env@dev");

    // 5. `[monorepo.task_defaults]` inheriting `shell = "nus nu -n -c"` in a subproject.
    let sub_out = run_mise(&["//sub:subcheck"]);
    assert!(sub_out.status.success(), "{sub_out:?}");
    let sub_val: serde_json::Value = serde_json::from_slice(&sub_out.stdout).unwrap();
    assert_eq!(sub_val["task"], "//sub:subcheck");
    assert_eq!(sub_val["monorepo"], project.to_string_lossy().as_ref());
    assert_eq!(sub_val["project"], sub.to_string_lossy().as_ref());
}
