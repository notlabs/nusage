//! End-to-end integration tests for inline script execution (`nus -c` / `nus --commands`), native `$mise` binding without `NUS_MISE`/`NUS_MISE_VARS` (including `MISE_TASK_MATRIX` and `MISE_TASK_LOCKS`), and live `mise run` tasks using `shell = "nus -c"`.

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
        &["-c", "1 + 2"][..],
        &["--commands", "1 + 2"][..],
        &["--commands=1 + 2"][..],
    ] {
        let out = run_nus(dir, argv, None, &[]);
        assert!(out.status.success(), "{argv:?}: {out:?}");
        assert_eq!(stdout(&out), "3", "{argv:?}");
    }

    // Plain inline Nu script with `#USAGE` inside a multiline string literal after code.
    let embedded = "let s = \"\n#USAGE arg \\\"<ignored>\\\"\n\"\n($s | str trim)";
    let out = run_nus(dir, &["-c", embedded], None, &[]);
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
        &["-c", script, "ada", "--times", "4", "--loud"][..],
        &["-c", script, "--", "ada", "--times", "4", "--loud"][..],
        &["--commands", script, "--", "ada", "--times", "4", "--loud"][..],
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
    let out = run_nus(dir, &["-c", literal, "--", "--", "--not-a-flag"], None, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out), "--not-a-flag");

    // Missing required arg exits with Usage error code 2.
    let missing = run_nus(dir, &["-c", script], None, &[]);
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
        &["-c", io_script, "--", "--add", "5"],
        Some(r#"{"x":37}"#),
        &[],
    );
    assert!(ok.status.success(), "{ok:?}");
    let val: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(val, serde_json::json!({"sum": 42}));

    // Missing required stdin exits 2.
    let no_stdin = run_nus(dir, &["-c", io_script], None, &[]);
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
    let bad_out = run_nus(dir, &["-c", bad_out_script], None, &[]);
    assert!(!bad_out.status.success(), "{bad_out:?}");

    // `output` with `nusage-decode` parses cleanly and enforces the declared type.
    let decode_script = r#"
#USAGE output ("table<name: string, n: int>")"text" default=#true {
#USAGE   nusage-decode "lines | parse \"{name} {n}\""
#USAGE }
[{name: "a", n: 1}, {name: "b", n: 2}]
"#;
    let dec_ok = run_nus(dir, &["-c", decode_script], None, &[]);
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
    let ok_res = run_nus(dir, &["-c", err_script, "--", "ok"], None, &[]);
    assert!(ok_res.status.success(), "{ok_res:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_res.stdout).unwrap(),
        serde_json::json!({"ok": true})
    );

    let err_res = run_nus(dir, &["-c", err_script, "--", "err"], None, &[]);
    assert_eq!(err_res.status.code(), Some(3), "{err_res:?}");
    assert!(stdout(&err_res).is_empty(), "{err_res:?}");
    let err_json: serde_json::Value = serde_json::from_slice(&err_res.stderr).unwrap();
    assert_eq!(
        err_json,
        serde_json::json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": "missing item"}})
    );

    let defect_res = run_nus(dir, &["-c", err_script, "--", "defect"], None, &[]);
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

    // Missing script argument after `-c` or `--commands`.
    for flag in ["-c", "--commands"] {
        let out = run_nus(dir, &[flag], None, &[]);
        assert!(!out.status.success(), "{flag}: {out:?}");
        assert!(
            stderr(&out).contains("missing script argument"),
            "{flag}: {out:?}"
        );
    }

    // `--help`, `-h`, and `--version` behave identically to a file-based script.
    let inline = "#USAGE about \"Inline help demo\"\n#USAGE version \"9.8.7\"\n#USAGE flag \"--dry-run\" help=\"Preview only\"\n42\n";
    let file_script = dir.join("demo.nu");
    std::fs::write(&file_script, format!("#!/usr/bin/env nus\n{inline}")).unwrap();

    for flag in ["--help", "-h", "--version"] {
        let inline_out = run_nus(dir, &["-c", inline, flag], None, &[]);
        let inline_sep = run_nus(dir, &["-c", inline, "--", flag], None, &[]);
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
    let sub_out = run_nus(dir, &["-c", sub_script, "--", "greet", "ada"], None, &[]);
    assert!(sub_out.status.success(), "{sub_out:?}");
    assert_eq!(stdout(&sub_out), "hi ada");

    let main_script = "#USAGE arg \"<name>\"\ndef main [usage] { $\"main:($usage.args.name)\" }";
    let main_out = run_nus(dir, &["-c", main_script, "bob"], None, &[]);
    assert!(main_out.status.success(), "{main_out:?}");
    assert_eq!(stdout(&main_out), "main:bob");

    // `-c` after a subcommand (`nus nu -c ...`) passes through to that subcommand.
    let nu_sub = run_nus(dir, &["nu", "-n", "-c", "2 + 3"], None, &[]);
    assert!(nu_sub.status.success(), "{nu_sub:?}");
    assert_eq!(stdout(&nu_sub), "5");

    // Inline script can invoke sibling nusage scripts with typed values.
    let callee = dir.join("double.nu");
    std::fs::write(
        &callee,
        "#!/usr/bin/env nus\n#USAGE arg (int)\"<n>\"\n#USAGE output (int)\"nuon\" default=#true\n$usage.args.n * 2\n",
    )
    .unwrap();
    let caller_out = run_nus(dir, &["-c", "(./double.nu 21) + 1"], None, &[]);
    assert!(caller_out.status.success(), "{caller_out:?}");
    assert_eq!(stdout(&caller_out), "43");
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
        &["-c", "$mise | to json --raw"],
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
        &["-c", "$mise.task.name"],
        None,
        &[("MISE_ENV", "dev"), ("MISE_PROJECT_ROOT", "/proj")],
    );
    assert!(!ambient.status.success(), "{ambient:?}");
    assert!(stderr(&ambient).contains("$mise"), "{ambient:?}");

    // Merging `NUS_MISE` + `NUS_MISE_VARS` + `MISE_TASK_MATRIX` + `MISE_TASK_LOCKS`.
    let merged = run_nus(
        dir,
        &["-c", "$mise | to json --raw"],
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

    // Root `mise.toml` uses `[task_config] shell = "nus -c"`, explicit task `shell = "nus -c"`,
    // `[monorepo.task_defaults]`, locks, matrix, `#USAGE`, typed output, and NO `NUS_MISE` exports.
    std::fs::write(
        project.join("mise.toml"),
        r#"
monorepo_root = true

[monorepo]
config_roots = ["sub"]

[task_config]
shell = "nus -c"

[monorepo.task_defaults.subcheck]
shell = "nus -c"

[tasks.plain_mise]
run = '{task: $mise.task.name, project: $mise.project.root, config_root: $mise.config_root, file: $mise.task.file, dir: $mise.task.dir} | to json --raw'

[tasks.typed_usage]
shell = "nus -c"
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

    // 1. Plain inline Nu task using `[task_config] shell = "nus -c"` reads native `$mise`.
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

    // 2. Explicit task `shell = "nus -c"` with `#USAGE` flags/defaults + typed JSON output + `$mise`.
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

    // 5. `[monorepo.task_defaults]` inheriting `shell = "nus -c"` in a subproject.
    let sub_out = run_mise(&["//sub:subcheck"]);
    assert!(sub_out.status.success(), "{sub_out:?}");
    let sub_val: serde_json::Value = serde_json::from_slice(&sub_out.stdout).unwrap();
    assert_eq!(sub_val["task"], "//sub:subcheck");
    assert_eq!(sub_val["monorepo"], project.to_string_lossy().as_ref());
    assert_eq!(sub_val["project"], sub.to_string_lossy().as_ref());
}
