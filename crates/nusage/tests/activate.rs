//! `nus activate nu` in a real Nushell, with a `mise` that answers as mise does for a project directory, `proj`, and for anywhere else.
//! Each step is its own evaluation in one session, as each line at a prompt is: `nu --mcp` evaluates them in turn without a terminal, and the hook's condition and code are run as the hook would run them.
//! `nus modules` is the real one.
//! Without Nushell on PATH the session is skipped, except in CI, where it fails.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

/// A directory of its own for a test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-activate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn executable(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The Nushell on PATH: the first `nu` that is a file named `nu` once its links are followed, as `nus nu` finds it, passing over a version manager's wrapper, a link to another program.
fn nushell() -> Option<PathBuf> {
    let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("nu"))
        .find(|file| {
            std::fs::canonicalize(file)
                .is_ok_and(|real| real.is_file() && real.file_name() == Some("nu".as_ref()))
        });
    if found.is_none() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI runs Nushell, and nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
    }
    found
}

/// A Nushell session that evaluates one step at a time.
struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Session {
    fn start(nu: &Path, dir: &Path, path: &str) -> Self {
        // No startup files: a machine's own, such as an autoload that puts its tools first on
        // PATH, would be in the session.
        let mut child = Command::new(nu)
            .args(["--no-config-file", "--mcp"])
            .current_dir(dir)
            .env("PATH", path)
            .env_remove("NUS_MODULES")
            .env_remove("NUS_TOOLS")
            .env_remove("MISE_ENV")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut session = Session {
            child,
            stdin,
            stdout,
            id: 0,
        };
        session.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "nusage-tests", "version": "0"}}),
        );
        session.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        session
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(self.stdout.read_line(&mut line).unwrap() > 0, "nu ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == json!(id) {
                return message;
            }
        }
    }

    /// The value of `code`, as the session evaluates it.
    fn eval(&mut self, code: &str) -> Value {
        let reply = self.request(
            "tools/call",
            json!({"name": "evaluate", "arguments": {"input": code}}),
        );
        let result = &reply["result"];
        assert!(result["isError"] != json!(true), "{code}: {result}");
        result["structuredContent"]["output"].clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[cfg(unix)]
fn the_overlays_follow_the_directory_and_leave_what_was_set_at_the_prompt() {
    let Some(nushell) = nushell() else {
        return;
    };
    let dir = scratch("overlays");
    let module = dir.join("greet");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(
        module.join("mod.nu"),
        "export def main [] { 'typed main' }\nexport def \"greet hello\" [] { 'typed hello' }\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("proj")).unwrap();
    // The project has a package on PATH, as Mise installs it, and names the module above.
    let tools = dir.join("tools/.mise-bins");
    executable(&tools.join("wave"), "#!/bin/sh\n");
    std::fs::create_dir_all(dir.join("tools/.mise-packslip/assets")).unwrap();
    std::fs::write(
        dir.join("tools/.mise-packslip/assets/wave.nu"),
        "export def \"wave twice\" [] { 'typed wave' }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("tools/.mise-packslip.json"),
        r#"{"predicate": {"resources": [{"kind": "nu-module", "name": "wave", "asset": "wave.nu"}]}}"#,
    )
    .unwrap();
    // mise, as far as the activation asks it: `env --json` for the working directory, with
    // `LEVEL` from `MISE_ENV` in the project, and what it adds before the PATH it is given;
    // and as its `mise` asks it, the variables `mise shell` sets, in an activated shell.
    executable(
        &dir.join("bin/mise"),
        &format!(
            r#"#!/bin/sh
dir=$PWD
if [ "$1" = "-C" ]; then dir=$2; shift 2; fi
case "$1 $2" in
"env --json")
  case "$dir" in
  */proj) printf '{{"FOO": "proj", "LEVEL": "%s", "NUS_MODULES": "{{greet: %s}}", "PATH": "%s:%s"}}\n' "${{MISE_ENV:-read}}" "'{module}'" "{tools}" "$PATH" ;;
  *) printf '{{"PATH": "%s"}}\n' "$PATH" ;;
  esac ;;
"hook-env -s") printf 'set,PATH,/elsewhere\nset,__MISE_DIFF,hooked\n' ;;
"shell jujutsu@0.45.1")
  [ "$MISE_SHELL" = nu ] && [ "$__MISE_DIFF" = hooked ] && printf 'set,MISE_JUJUTSU_VERSION,0.45.1\n' ;;
"shell --unset") printf 'hide,MISE_JUJUTSU_VERSION,\n' ;;
"--version ") echo "mise, standing in" ;;
esac
"#,
            module = module.display(),
            tools = tools.display(),
        ),
    );
    // The nus under test is the one on PATH, as the environment's own would be.
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nus"), dir.join("bin/nus")).unwrap();
    let script = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["activate", "nu"])
        .output()
        .unwrap();
    assert!(script.status.success(), "{script:?}");
    std::fs::write(dir.join("activate.nu"), &script.stdout).unwrap();

    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut nu = Session::start(&nushell, &dir, &path);
    let word = |path: &Path| serde_json::to_string(&path.to_string_lossy()).unwrap();
    let cache = word(&dir.join("cache/test"));
    // A session with no startup files is not activated as a shell at a prompt is, and the
    // `--mcp` it serves is not activated at all; its PATH is still a string, as before
    // Nushell's configuration converts it.
    nu.eval(&format!("source {}", word(&dir.join("activate.nu"))));
    assert_eq!(
        nu.eval("[($env.__NUS_PATH? | default unset) ($env.config.hooks.pre_prompt | length)]"),
        json!(["unset", 0])
    );
    nu.eval("$env.PATH = ($env.PATH | split row (char esep))");

    // A shell that starts in the project with mise's environment already set, as a wrapper or
    // an editor starts it, has it taken out: what is left is the shell's own environment.
    let module_word = format!("{{greet: '{}'}}", module.display());
    assert_eq!(
        nu.eval(&format!(
            r#"cd proj; $env.FOO = "proj"; $env.LEVEL = "read"; $env.NUS_MODULES = "{module_word}"
            $env.PATH = ($env.PATH | prepend {tools}); $env.__MISE_DIFF = "x"; $env.OWN = "mine"
            nus-revert
            [($env.FOO? | default gone) ($env.NUS_MODULES? | default gone) ($env.__MISE_DIFF? | default gone)
             ($env.PATH.0 == {tools}) ($env.PATH == $env.__NUS_PATH) $env.OWN]"#,
            tools = word(&tools),
        )),
        json!(["gone", "gone", "gone", false, true, "mine"])
    );

    // As the hook does before a prompt: what changes the overlays for the directory, and the
    // change when the environment changed.
    let prompt = |nu: &mut Session| -> bool {
        let changed = nu.eval(&format!("nus-overlays {cache}"));
        if changed == json!(true) {
            let code = nu.eval(&format!("nus-overlays-code {cache}"));
            nu.eval(code.as_str().unwrap());
        }
        changed == json!(true)
    };
    // The overlays in use, their numbers left out.
    let state = r#"[($env.FOO? | default gone) ($env.LEVEL? | default none) ($env.PATH.0 == $env.__NUS_PATH.0)
        ($env.MINE? | default lost) (scope commands | where name == "greet hello" | length)
        (overlay list | where active | get name | each { str replace --regex '-[0-9]+$' '' })]"#;

    assert!(prompt(&mut nu));
    assert_eq!(nu.eval("greet hello"), json!("typed hello"));
    assert_eq!(nu.eval("wave twice"), json!("typed wave"));
    assert_eq!(nu.eval("$env.PATH.0"), json!(tools.to_string_lossy()));
    assert_eq!(
        nu.eval(state),
        json!([
            "proj",
            "read",
            false,
            "lost",
            1,
            ["zero", "mise", "nus", "prompt"]
        ])
    );
    // What is set at the prompt stays; another `MISE_ENV` is another environment.
    nu.eval(r#"$env.MINE = "kept"; $env.MISE_ENV = "write""#);
    assert!(prompt(&mut nu));
    assert_eq!(
        nu.eval(state),
        json!([
            "proj",
            "write",
            false,
            "kept",
            1,
            ["zero", "mise", "nus", "prompt"]
        ])
    );
    // An environment that has not changed changes nothing.
    assert!(!prompt(&mut nu));

    // Leaving takes away all the overlays set, variables and commands, and keeps the rest.
    nu.eval("cd ..");
    assert!(prompt(&mut nu));
    assert_eq!(
        nu.eval(state),
        json!(["gone", "none", true, "kept", 0, ["zero", "mise", "prompt"]])
    );
    assert_eq!(
        nu.eval(r#"scope commands | where name == "wave twice" | length"#),
        json!(0)
    );
    assert_eq!(
        nu.eval("pwd"),
        json!(dir.canonicalize().unwrap().to_string_lossy())
    );
    // What the shell started with from mise is not passed to the programs it runs, either.
    assert_eq!(
        nu.eval(r#"^sh -c 'echo ${FOO-absent} ${NUS_MODULES-absent}' | str trim"#),
        json!("absent absent")
    );

    // An environment met again has its overlays back.
    nu.eval("cd proj");
    assert!(prompt(&mut nu));
    assert_eq!(
        nu.eval(state),
        json!([
            "proj",
            "write",
            false,
            "kept",
            1,
            ["zero", "mise", "nus", "prompt"]
        ])
    );
    assert_eq!(
        nu.eval(r#"(which "mise run" | get type.0)"#),
        json!("custom")
    );
    // `mise shell` sets a tool's version in the shell, as mise's own activation has it, and
    // takes it away again; `mise` is otherwise mise's own. Last, as this session merges no
    // environment between steps as a prompt does, so that a command that changes it, as
    // `mise shell` does, leaves the whole of it in the top overlay.
    assert_eq!(
        nu.eval("mise shell jujutsu@0.45.1; $env.MISE_JUJUTSU_VERSION"),
        json!("0.45.1")
    );
    assert_eq!(
        nu.eval(r#"mise shell --unset jujutsu; [($env.MISE_JUJUTSU_VERSION? | default unset) (^sh -c 'echo ${MISE_JUJUTSU_VERSION-absent}' | str trim)]"#),
        json!(["unset", "absent"])
    );
    assert_eq!(
        nu.eval("mise --version | str trim"),
        json!("mise, standing in")
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_nushell_is_activated() {
    let advertised = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("__usage_spec__")
        .output()
        .unwrap();
    assert!(advertised.status.success());
    let spec: usage::Spec = String::from_utf8(advertised.stdout)
        .unwrap()
        .parse()
        .unwrap();
    let shell = &spec.cmd.subcommands["activate"].args[0];
    assert_eq!(shell.choices.as_ref().unwrap().choices, ["nu"]);

    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["activate", "bash"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("bash") && error.contains("nu"), "{error}");
}

#[test]
fn the_packages_module_exports_each_package_its_tool_allows() {
    let dir = scratch("modules");
    let package = |name: &str, version: &str| {
        let module = dir.join(name).join(name);
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(
            module.join("mod.nu"),
            format!("export def main [] {{ '{name}' }}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join(name).join("package.nuon"),
            format!(
                "{{name: {name}, version: \"0.1.0\", module: {name}, \
                 tool: {{name: {name}-tool, bin: {name}, version: \"{version}\"}}}}"
            ),
        )
        .unwrap();
        module
    };
    let same = package("same", "1.0.0");
    let other = package("other", "1.0.0");
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("modules")
        .env(
            "NUS_MODULES",
            format!(
                "{{same: '{}', other: '{}'}}",
                same.display(),
                other.display()
            ),
        )
        .env("NUS_TOOLS", "{same-tool: '1.0.0', other-tool: '2.0.0'}")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(
        stdout.starts_with("export use ") && stdout.contains("same"),
        "{stdout}"
    );
    assert!(
        stderr.contains("other-tool 1.0.0") && stderr.contains("other-tool 2.0.0"),
        "{stderr}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn modules_omits_stale_missing_directories_with_warning() {
    let dir = scratch("stale-modules");
    let present = dir.join("ok/ok");
    std::fs::create_dir_all(&present).unwrap();
    std::fs::write(present.join("mod.nu"), "export def main [] { 'ok' }\n").unwrap();
    let missing = dir.join("gone/ghost");

    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("modules")
        .env(
            "NUS_MODULES",
            format!(
                "{{ok: '{}', ghost: '{}'}}",
                present.display(),
                missing.display()
            ),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(stdout.contains("ok"), "{stdout}");
    assert!(!stdout.contains("ghost"), "{stdout}");
    assert!(stderr.contains("does not exist"), "{stderr}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg(unix)]
fn activate_fast_path_prompt_upgrade_module_retry_path_preservation_and_mise_shell_exit() {
    let Some(nushell) = nushell() else {
        return;
    };
    let dir = scratch("hardening");
    let module = dir.join("greet");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(
        module.join("mod.nu"),
        "export def \"greet hi\" [] { 'hi from retry' }\n",
    )
    .unwrap();
    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("mise.toml"), "[env]\nFOO = 'v1'\n").unwrap();
    let proj_tools = dir.join("proj-tools");
    std::fs::create_dir_all(&proj_tools).unwrap();
    let custom_bin = dir.join("custom-bin");
    std::fs::create_dir_all(&custom_bin).unwrap();
    let env_calls_log = dir.join("mise-env-calls.log");
    let mod_fail_once = dir.join("nus-mod-failed.flag");

    // Project-local `nus` wrapper: fails once on `modules` to verify retry without saving `$key`,
    // then delegates to the real `nus` binary on subsequent calls. Notice `nus` is ONLY inside
    // `proj-tools`, NOT on initial global PATH!
    executable(
        &proj_tools.join("nus"),
        &format!(
            r#"#!/bin/sh
if [ "$1" = "modules" ] && [ ! -f "{flag}" ]; then
  touch "{flag}"
  echo "transient modules error" >&2
  exit 1
fi
exec "{real_nus}" "$@"
"#,
            flag = mod_fail_once.display(),
            real_nus = env!("CARGO_BIN_EXE_nus"),
        ),
    );

    // Fake `mise`: logs every `env --json` invocation, adds `proj-tools` in `proj/`,
    // and fails with exit 42 on `mise shell fail@1`.
    executable(
        &dir.join("bin/mise"),
        &format!(
            r#"#!/bin/sh
dir=$PWD
if [ "$1" = "-C" ]; then dir=$2; shift 2; fi
case "$1 $2" in
"env --json")
  echo "x" >> "{log}"
  case "$dir" in
  */proj) printf '{{"FOO": "proj", "NUS_MODULES": "{{greet: %s}}", "PATH": "%s:%s"}}\n' "'{module}'" "{tools}" "$PATH" ;;
  *) printf '{{"PATH": "%s"}}\n' "$PATH" ;;
  esac ;;
"hook-env -s") printf 'set,__MISE_DIFF,hooked\n' ;;
"run hello") echo "hello-from-external-mise" ;;
"shell fail@1")
  echo "no such tool fail@1" >&2
  exit 42 ;;
esac
"#,
            log = env_calls_log.display(),
            module = module.display(),
            tools = proj_tools.display(),
        ),
    );

    let script = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["activate", "nu"])
        .output()
        .unwrap();
    assert!(script.status.success(), "{script:?}");
    let script_text = String::from_utf8_lossy(&script.stdout);
    // Session cache dir must not rely solely on `$nu.pid`.
    assert!(
        script_text.contains("random uuid"),
        "expected collision-safe UUID in session cache dir"
    );
    std::fs::write(dir.join("activate.nu"), &script.stdout).unwrap();

    // Start WITHOUT `nus` on initial PATH (only fake `bin/mise` + system PATH without target/debug).
    let base_sys_path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| !p.join("nus").is_file())
        .collect::<Vec<_>>();
    let path = std::env::join_paths(std::iter::once(dir.join("bin")).chain(base_sys_path)).unwrap();
    let mut nu = Session::start(&nushell, &dir, &path.to_string_lossy());
    let word = |p: &Path| serde_json::to_string(&p.to_string_lossy()).unwrap();
    let cache = word(&dir.join("cache/session"));

    nu.eval(&format!("source {}", word(&dir.join("activate.nu"))));
    nu.eval("$env.PATH = ($env.PATH | split row (char esep))");
    nu.eval("nus-revert");
    let _ = std::fs::remove_file(&env_calls_log);

    let prompt = |nu: &mut Session| -> bool {
        let changed = nu.eval(&format!("nus-overlays {cache}"));
        if changed == json!(true) {
            let code = nu.eval(&format!("nus-overlays-code {cache}"));
            nu.eval(code.as_str().unwrap());
        }
        changed == json!(true)
    };
    let env_calls = || -> usize {
        std::fs::read_to_string(&env_calls_log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // 1. Prompt outside `proj` where global `nus` is absent: prompt.nu has no `mise run` wrapper yet.
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 1);
    assert_eq!(
        nu.eval(r#"which "mise run" | length"#),
        json!(0),
        "no global nus yet, so mise run wrapper is not installed yet"
    );
    // Repeated prompt in same unchanged directory MUST hit fast-path (zero extra `^mise env --json`!).
    assert!(!prompt(&mut nu));
    assert!(!prompt(&mut nu));
    assert_eq!(
        env_calls(),
        1,
        "fast-path must skip spawning `mise env --json` on unchanged prompts"
    );

    // Keep a prompt var + user prompt-level PATH edit before entering `proj`.
    nu.eval(&format!(
        r#"$env.MINE = "kept"; $env.PATH = ($env.PATH | prepend {})"#,
        word(&custom_bin)
    ));

    // 2. Enter `proj`:
    //    - `proj-tools/nus` is now on resolved PATH -> `prompt.nu` MUST regenerate with `mise run` wrapper!
    //    - First `nus modules` fails transiently -> `$key` MUST NOT be saved!
    //    - Prompt var `$env.MINE` and custom PATH entry MUST be preserved!
    nu.eval("cd proj");
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 2);
    assert_eq!(nu.eval("$env.MINE"), json!("kept"));
    assert_eq!(
        nu.eval(r#"which "mise run" | get type.0"#),
        json!("custom"),
        "prompt.nu must regenerate using environment-resolved `$nus`"
    );
    assert_eq!(
        nu.eval(r#"scope commands | where name == "greet hi" | length"#),
        json!(0),
        "transient modules failure skips nus overlay on first attempt"
    );
    assert_eq!(
        nu.eval(&format!("{} in $env.PATH", word(&custom_bin))),
        json!(true),
        "prompt-level PATH edit must survive entering proj"
    );
    assert_eq!(
        nu.eval(&format!("{} in $env.PATH", word(&proj_tools))),
        json!(true),
        "proj tools must be present on PATH alongside prompt edit"
    );

    // 3. Next prompt in `proj` retries `nus modules` automatically because `$key` was NOT saved!
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 3);
    assert_eq!(nu.eval("greet hi"), json!("hi from retry"));

    // 4. Subsequent unchanged prompts in `proj` hit fast-path (zero extra `^mise env --json` calls!).
    assert!(!prompt(&mut nu));
    assert!(!prompt(&mut nu));
    assert_eq!(env_calls(), 3);

    // 5. Editing `mise.toml` invalidates the fast-path fingerprint!
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("mise.toml"), "[env]\nFOO = 'v2'\n").unwrap();
    let _ = prompt(&mut nu);
    assert_eq!(
        env_calls(),
        4,
        "editing mise.toml must invalidate the fast-path and re-query mise"
    );

    // 6. Leaving `proj` removes `proj-tools` from PATH while preserving `$custom_bin`, and
    //    `mise run` continues to work cleanly without invoking a missing `^nus`.
    nu.eval("cd ..");
    assert!(prompt(&mut nu));
    assert_eq!(
        nu.eval(&format!("{} in $env.PATH", word(&custom_bin))),
        json!(true),
        "prompt-level PATH edit must survive leaving proj"
    );
    assert_eq!(
        nu.eval(&format!("{} in $env.PATH", word(&proj_tools))),
        json!(false),
        "leaving proj must still remove old mise tools from PATH"
    );
    assert_eq!(
        nu.eval("mise run hello | str trim"),
        json!("hello-from-external-mise"),
        "leaving a project that provided nus must not break mise run"
    );

    // 7. `mise shell` preserves the exact numeric external exit code instead of replacing it with 1.
    let shell_code = nu.eval("try { mise shell fail@1; 0 } catch { $env.LAST_EXIT_CODE }");
    assert_eq!(
        shell_code,
        json!(42),
        "expected mise shell to preserve exit code 42"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg(unix)]
fn activate_fingerprint_tracks_symlink_targets_and_mise_dotenv() {
    let Some(nushell) = nushell() else {
        return;
    };
    let dir = scratch("symlink-dotenv");
    let shared = dir.join("shared");
    let proj = dir.join("proj");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&proj).unwrap();

    let real_cfg = shared.join("mise.toml");
    let dotenv_file = shared.join(".env.custom");
    std::fs::write(&dotenv_file, "SECRET=one\n").unwrap();
    std::fs::write(&real_cfg, "[env]\n_.file = \".env.custom\"\n").unwrap();
    std::os::unix::fs::symlink(&real_cfg, proj.join("mise.toml")).unwrap();

    let env_calls_log = dir.join("mise-env-calls.log");
    executable(
        &dir.join("bin/mise"),
        &format!(
            r#"#!/bin/sh
case "$1 $2" in
"env --json")
  echo "x" >> "{log}"
  printf '{{"PATH": "%s", "STAMP": "%s"}}\n' "$PATH" "$(wc -l < "{log}" | tr -d ' ')"
  ;;
esac
"#,
            log = env_calls_log.display(),
        ),
    );
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nus"), dir.join("bin/nus")).unwrap();
    let script = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["activate", "nu"])
        .output()
        .unwrap();
    assert!(script.status.success(), "{script:?}");
    std::fs::write(dir.join("activate.nu"), &script.stdout).unwrap();

    let path = format!(
        "{}:{}",
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut nu = Session::start(&nushell, &proj, &path);
    let word = |p: &Path| serde_json::to_string(&p.to_string_lossy()).unwrap();
    let cache = word(&dir.join("cache/session"));

    nu.eval(&format!("source {}", word(&dir.join("activate.nu"))));
    nu.eval("$env.PATH = ($env.PATH | split row (char esep))");
    nu.eval("nus-revert");
    let _ = std::fs::remove_file(&env_calls_log);

    let prompt = |nu: &mut Session| -> bool {
        let changed = nu.eval(&format!("nus-overlays {cache}"));
        if changed == json!(true) {
            let code = nu.eval(&format!("nus-overlays-code {cache}"));
            nu.eval(code.as_str().unwrap());
        }
        changed == json!(true)
    };
    let env_calls = || -> usize {
        std::fs::read_to_string(&env_calls_log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // Initial prompt queries mise; unchanged prompt hits fast-path.
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 1);
    assert!(!prompt(&mut nu));
    assert_eq!(env_calls(), 1);

    // 1. Editing symlink target invalidates fingerprint even though symlink's own mtime is unchanged.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&real_cfg, "[env]\n_.file = \".env.custom\"\n# edited\n").unwrap();
    assert!(prompt(&mut nu));
    assert_eq!(
        env_calls(),
        2,
        "symlink target edit must invalidate fast-path"
    );

    // 2. Editing the Mise dotenv file referenced by `_.file` invalidates fingerprint.
    assert!(!prompt(&mut nu));
    assert_eq!(env_calls(), 2);
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&dotenv_file, "SECRET=two\n").unwrap();
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 3, "dotenv edit must invalidate fast-path");

    // 3. Dynamic Tera `_.file` refreshes conservatively instead of caching a stale fast-path stamp.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&real_cfg, "[env]\n_.file = \"{{ env.DYNAMIC_ENV }}\"\n").unwrap();
    assert!(prompt(&mut nu));
    assert_eq!(env_calls(), 4);
    assert!(prompt(&mut nu));
    assert_eq!(
        env_calls(),
        5,
        "unknown/dynamic dotenv reference must refresh conservatively"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
