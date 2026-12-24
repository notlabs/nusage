//! `nus <script>` runs the script in the `nu` on PATH, as Nushell runs any script, with the definitions of the scripts it calls before it: a call returns the called script's value, typed, in the caller's own Nushell, and what the script prints, reads and exits with are Nushell's.
//! Without `nu` on PATH the runs are skipped, except in CI, where they fail.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A directory of its own for a test's scripts, each made executable.
fn scripts(files: &[(&str, &str)]) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nusage-interpret-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in files {
        let file = dir.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    dir
}

/// `nus <script> <args>` in `dir`, with `input` on standard input when given, and the cache in `dir`; `None` when there is no `nu` to run it.
fn nus(dir: &Path, script: &str, args: &[&str], input: Option<&str>) -> Option<Output> {
    nus_with(dir, script, args, input, &[])
}

/// [`nus`] with these variables set, and the modules' variables unset otherwise.
fn nus_with(
    dir: &Path,
    script: &str,
    args: &[&str],
    input: Option<&str>,
    vars: &[(&str, String)],
) -> Option<Output> {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI runs scripts in nu, and nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return None;
    }
    let cache = dir.join(".cache");
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command
        .arg(dir.join(script))
        .args(args)
        .current_dir(dir)
        .env("XDG_CACHE_HOME", &cache)
        .env("LOCALAPPDATA", &cache)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_TASK_FILE")
        .env_remove("MISE_TASK_DIR")
        .env_remove("MISE_TASK_COLOR")
        .env_remove("MISE_TASK_TIMINGS")
        .env_remove("MISE_TASK_MATRIX")
        .env_remove("MISE_TASK_LOCKS")
        .envs(vars.iter().map(|(name, value)| (*name, value)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = match input {
        Some(text) => {
            command.stdin(Stdio::piped());
            let mut child = command.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }
        None => command.stdin(Stdio::null()).output().unwrap(),
    };
    Some(output)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

const CALLEE: &str = r#"#!/usr/bin/env nus
#USAGE arg "<name>"
#USAGE flag "--times" default="2" { arg (int)"<n>" }
#USAGE output ("record<greeting: string, times: int>")"nuon" default=#true
print $"callee: ($usage.args.name)"
{greeting: $"hello ($usage.args.name)", times: $usage.flags.times}
"#;

#[test]
fn a_call_returns_the_called_scripts_value_typed() {
    let dir = scripts(&[
        ("callee.nu", CALLEE),
        (
            "caller.nu",
            "#!/usr/bin/env nus\nlet got = ./callee.nu ana\n[($got | describe) $got.times] | to nuon\n",
        ),
    ]);
    let Some(output) = nus(&dir, "caller.nu", &[], None) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
    // What the callee prints passes through, before the caller's value.
    assert_eq!(
        stdout(&output),
        "callee: ana\n[\"record<greeting: string, times: int>\", 2]"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A program that crashes on Windows ends with a code outside a byte, such as that of an access violation.
#[cfg(windows)]
#[test]
fn an_exit_code_is_passed_on_whole() {
    for code in [-1, -1_073_741_819, 256, 300] {
        let script = format!("#!/usr/bin/env nus\nexit ({code})\n");
        let dir = scripts(&[("exits.nu", &script)]);
        let Some(output) = nus(&dir, "exits.nu", &[], None) else {
            return;
        };
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn only_a_script_that_reads_its_input_waits_for_it() {
    use std::{sync::mpsc, thread, time::Duration};
    let dir = scripts(&[
        (
            "errors.nu",
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"NotFound\"\nprint done\n{_tag: Ok, value: null}\n",
        ),
        (
            "typed.nu",
            "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\nprint done\n1\n",
        ),
        (
            "caller.nu",
            "#!/usr/bin/env nus\n./errors.nu\n./typed.nu\nprint outer\n",
        ),
        (
            "reads.nu",
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"NotFound\"\nlet read = $in\nprint $\"read ($read)\"\n{_tag: Ok, value: null}\n",
        ),
    ]);
    let Some(reads) = nus(&dir, "reads.nu", &[], Some("piped")) else {
        return;
    };
    assert!(reads.status.success(), "{reads:?}");
    assert_eq!(stdout(&reads), "read piped");
    for (script, printed) in [
        ("errors.nu", "done"),
        ("typed.nu", "done\n1"),
        ("caller.nu", "done\ndone\nouter"),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg(dir.join(script))
            .current_dir(&dir)
            .env("XDG_CACHE_HOME", dir.join(".cache"))
            .env("LOCALAPPDATA", dir.join(".cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Held open, as a terminal or another program's pipe is, but not for good: a script that waits still ends.
        let input = child.stdin.take().unwrap();
        let (ended, end) = mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let waited = end.recv_timeout(Duration::from_secs(20)).is_err();
            drop(input);
            waited
        });
        let output = child.wait_with_output().unwrap();
        let _ = ended.send(());
        assert!(!holder.join().unwrap(), "{script} waited: {output:?}");
        assert!(output.status.success(), "{script}: {output:?}");
        assert_eq!(stdout(&output).replace('\r', ""), printed, "{script}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_script_runs_as_nushell_runs_one() {
    let dir = scripts(&[(
        "here.nu",
        "#!/usr/bin/env nus\n#USAGE arg \"<code>\"\nconst self = path self\nif $usage.args.code != \"0\" { exit ($usage.args.code | into int) }\n[($env.CURRENT_FILE | path basename) ($env.FILE_PWD == ($self | path dirname)) ($in | default '' | str length)] | to nuon\n",
    )]);
    let Some(output) = nus(&dir, "here.nu", &["0"], Some("piped")) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "[\"here.nu\", true, 5]");
    let exited = nus(&dir, "here.nu", &["3"], None).unwrap();
    assert_eq!(exited.status.code(), Some(3), "{exited:?}");
    let help = nus(&dir, "here.nu", &["--help"], None).unwrap();
    assert_eq!(help.status.code(), Some(0), "{help:?}");
    let rejected = nus(&dir, "here.nu", &[], None).unwrap();
    assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn direct_commands_do_not_require_sibling_templates() {
    let dir = scripts(&[
        (
            "tools/mod.nu",
            "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n",
        ),
        (
            "tools/local.nu",
            "#!/usr/bin/env nus\n#USAGE arg (int)\"<id>\"\n$usage.args.id + 1\n",
        ),
        (
            "tools/hosted.nu",
            "#!/usr/bin/env nus\n#MISE extends=\"project\"\n$usage\n",
        ),
        (
            "tools/nested/mod.nu",
            "#!/usr/bin/env nus\n#MISE extends=\"parent\"\n",
        ),
        ("tools/nested/child.nu", "#!/usr/bin/env nus\n$usage\n"),
        ("caller.nu", "#!/usr/bin/env nus\n./tools/local.nu 41\n"),
    ]);
    let Ok(nu) = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
    else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"));
        return;
    };
    std::os::unix::fs::symlink(stdout(&nu), dir.join("nu")).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .env_clear()
            .env("PATH", &dir)
            .env("HOME", &dir)
            .args(args)
            .output()
            .unwrap()
    };
    for args in [&["tools/local.nu", "41"][..], &["caller.nu"]] {
        let output = run(args);
        assert_eq!(stdout(&output), "42", "{output:?}");
    }
    let check = run(&["check", "tools/local.nu"]);
    assert!(check.status.success(), "{check:?}");
    let plan = run(&["plan", "--strict", "tools/local.nu", "--", "41"]);
    assert!(plan.status.success(), "{plan:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(report.partial_eval.residual_script.trim(), "42");
    for (args, template) in [
        (&["tools/hosted.nu"][..], "project"),
        (&["tools/nested/child.nu"], "parent"),
        (&["check", "tools"], "project"),
    ] {
        let output = run(args);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(template),
            "{output:?}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn calls_may_go_round() {
    let dir = scripts(&[(
        "count.nu",
        "#!/usr/bin/env nus\n#USAGE arg (int)\"<n>\"\n#USAGE output (\"list<int>\")\"nuon\" default=#true\nif $usage.args.n > 0 { [$usage.args.n] ++ (./count.nu ($usage.args.n - 1)) } else { [0] }\n",
    )]);
    let caller = "#!/usr/bin/env nus\n./count.nu 3 | to nuon\n";
    std::fs::write(dir.join("caller.nu"), caller).unwrap();
    let Some(output) = nus(&dir, "caller.nu", &[], None) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "[3, 2, 1, 0]");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn definitions_are_kept_once_for_their_contents() {
    let dir = scripts(&[
        ("callee.nu", CALLEE),
        ("caller.nu", "#!/usr/bin/env nus\n(./callee.nu ana).times\n"),
    ]);
    let Some(first) = nus(&dir, "caller.nu", &[], None) else {
        return;
    };
    assert!(first.status.success(), "{first:?}");
    let second = nus(&dir, "caller.nu", &[], None).unwrap();
    assert_eq!(stdout(&first), stdout(&second));
    let kept: Vec<_> = std::fs::read_dir(dir.join(".cache/nusage/definitions"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].ends_with(".nu"), "{kept:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A script's spec may mount commands, which it then runs: usage reads the arguments by the mounted spec, `$usage.cmd` names the command, and a call of it is typed by it too.
#[cfg(unix)]
#[test]
fn a_script_runs_the_commands_its_spec_mounts() {
    let dir = scripts(&[
        ("tasks.kdl", "cmd \"build\" {\n    flag \"--release\"\n}\n"),
        (
            "tool.nu",
            "#!/usr/bin/env nus\n#USAGE cmd \"run\" { mount run=\"cat tasks.kdl\" }\n#USAGE output (\"record<cmd: list<string>, release: bool>\")\"nuon\" default=#true\n{cmd: $usage.cmd, release: ($usage.flags.release? | default false)}\n",
        ),
        (
            "caller.nu",
            "#!/usr/bin/env nus\n(./tool.nu run build --release) | to nuon\n",
        ),
        (
            "misspelt.nu",
            "#!/usr/bin/env nus\n./tool.nu run build --fast\n",
        ),
    ]);
    let Some(direct) = nus(&dir, "tool.nu", &["run", "build", "--release"], None) else {
        return;
    };
    assert!(direct.status.success(), "{direct:?}");
    assert!(stdout(&direct).contains("release"), "{direct:?}");
    let refused = nus(&dir, "tool.nu", &["run", "build", "--fast"], None).unwrap();
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let called = nus(&dir, "caller.nu", &[], None).unwrap();
    assert!(called.status.success(), "{called:?}");
    assert_eq!(stdout(&called), "{cmd: [run, build], release: true}");
    let misspelt = nus(&dir, "misspelt.nu", &[], None).unwrap();
    assert!(!misspelt.status.success(), "{misspelt:?}");
    assert!(
        String::from_utf8_lossy(&misspelt.stderr).contains("fast"),
        "{misspelt:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A script gets a module by calling it: a call nothing defines whose word `NUS_MODULES` names is the module's, imported by its absolute path.
/// The project's version of the tool the package wraps must be the one it was generated from.
#[test]
fn a_call_gets_the_module_its_word_names() {
    let package = scripts(&[
        (
            "greet/mod.nu",
            "export def \"greet hello\" [who: string]: nothing -> string { $\"hello ($who)\" }\n",
        ),
        (
            "package.nuon",
            "{name: greet, version: \"0.1.0\", module: greet, tool: {name: greeter, bin: greet, version: \"1.2.0\"}}\n",
        ),
    ]);
    let dir = scripts(&[(
        "calls.nu",
        "#!/usr/bin/env nus\ngreet hello ana | str upcase\n",
    )]);
    let modules = (
        "NUS_MODULES",
        format!("{{greet: '{}'}}", package.join("greet").display()),
    );
    let tools = |version: &str| ("NUS_TOOLS", format!("{{greeter: '{version}'}}"));
    let Some(called) = nus_with(
        &dir,
        "calls.nu",
        &[],
        None,
        &[modules.clone(), tools("1.2.0")],
    ) else {
        return;
    };
    assert!(called.status.success(), "{called:?}");
    assert_eq!(stdout(&called), "HELLO ANA");
    let without = nus(&dir, "calls.nu", &[], None).unwrap();
    assert!(!without.status.success(), "{without:?}");
    let other = nus_with(&dir, "calls.nu", &[], None, &[modules, tools("1.3.0")]).unwrap();
    assert!(!other.status.success(), "{other:?}");
    let said = String::from_utf8_lossy(&other.stderr);
    assert!(
        said.contains("greeter 1.2.0") && said.contains("greeter 1.3.0"),
        "{said}"
    );
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(package).unwrap();
}

/// A package that Mise installed brings its module: nothing names it, and `^greet` is still its program.
#[test]
#[cfg(unix)]
fn a_call_gets_the_module_of_an_installed_package() {
    let install = scripts(&[
        (".mise-bins/greet", "#!/bin/sh\necho \"plain $1\"\n"),
        (
            ".mise-packslip/assets/greet.nu",
            "export def \"greet hello\" [who: string]: nothing -> record<who: string> { {who: $who} }\n",
        ),
        (
            ".mise-packslip.json",
            r#"{"predicate": {"resources": [{"kind": "nu-module", "name": "greet", "asset": "greet.nu"}]}}"#,
        ),
    ]);
    let dir = scripts(&[
        (
            "calls.nu",
            "#!/usr/bin/env nus\n[(greet hello ana).who (^greet hello | str trim)] | to nuon\n",
        ),
        ("middle.nu", "#!/usr/bin/env nus\n(greet hello bo).who\n"),
        ("nested.nu", "#!/usr/bin/env nus\n./middle.nu\n"),
    ]);
    let path = std::env::join_paths(std::iter::once(install.join(".mise-bins")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let vars = [("PATH", path.into_string().unwrap())];
    let Some(called) = nus_with(&dir, "calls.nu", &[], None, &vars) else {
        return;
    };
    assert!(called.status.success(), "{called:?}");
    assert_eq!(stdout(&called), "[ana, \"plain hello\"]");
    let nested = nus_with(&dir, "nested.nu", &[], None, &vars).unwrap();
    assert!(nested.status.success(), "{nested:?}");
    assert_eq!(stdout(&nested), "bo");
    // A release that declares a module, installed without it: the call is the program's, and why is said.
    std::fs::remove_file(install.join(".mise-packslip/assets/greet.nu")).unwrap();
    let without = nus_with(&dir, "middle.nu", &[], None, &vars).unwrap();
    let said = String::from_utf8_lossy(&without.stderr);
    assert!(said.contains("`greet` does not exist"), "{said}");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(install).unwrap();
}

#[test]
#[cfg(unix)]
fn a_nus_script_on_path_wraps_a_typed_call_and_can_make_one_itself() {
    let dir = scripts(&[
        (".mise-bins/greet", "#!/bin/sh\necho \"hello $1\"\n"),
        (
            ".mise-packslip.json",
            r#"{"predicate": {"resources": [{"kind": "nu-module", "name": "greet", "asset": "greet.nu"}]}}"#,
        ),
        (
            ".mise-packslip/assets/greet.nu",
            r#"export def "greet hello" [names: list<string>]: nothing -> record<message: string> {
    {message: (^greet ($names | str join ',') | str trim)}
}
"#,
        ),
        (
            "wrapper/greet",
            r#"#!/usr/bin/env nus
#USAGE arg "<name>"
$env.PATH = ($env.PATH | skip 1)
let reply = greet hello [$usage.args.name]
$"wrapped ($reply.message)"
"#,
        ),
        (
            "calls.nu",
            "#!/usr/bin/env nus\n(greet hello [sun moon]).message\n",
        ),
    ]);
    let nus = Path::new(env!("CARGO_BIN_EXE_nus"));
    let mut paths = vec![
        dir.join("wrapper"),
        dir.join(".mise-bins"),
        nus.parent().unwrap().to_owned(),
    ];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(paths).unwrap();
    let vars = [("PATH", path.into_string().unwrap())];
    let Some(called) = nus_with(&dir, "calls.nu", &[], None, &vars) else {
        return;
    };
    assert!(called.status.success(), "{called:?}");
    assert_eq!(stdout(&called), "wrapped hello sun,moon");

    let listed = Command::new(nus)
        .arg("modules")
        .envs(vars)
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS")
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    assert!(
        stdout(&listed).contains(".mise-packslip/assets/greet.nu"),
        "{listed:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

fn number_package(version: &str) -> (PathBuf, [(&'static str, String); 2]) {
    let package = scripts(&[
        (
            "greet/mod.nu",
            "export def \"greet twice\" [n: int]: nothing -> int { $n * 2 }\n",
        ),
        (
            "package.nuon",
            "{name: greet, version: '0.1.0', module: greet, tool: {name: greeter, bin: greet, version: '1.2.0'}}\n",
        ),
    ]);
    let vars = [
        (
            "NUS_MODULES",
            format!("{{greet: '{}'}}", package.join("greet").display()),
        ),
        ("NUS_TOOLS", format!("{{greeter: '{version}'}}")),
    ];
    (package, vars)
}

#[test]
fn nested_calls_get_modules_in_their_own_scope() {
    let (package, vars) = number_package("1.2.0");
    let dir = scripts(&[
        ("leaf.nu", "#!/usr/bin/env nus\ngreet twice 3\n"),
        ("middle.nu", "#!/usr/bin/env nus\n./leaf.nu\n"),
        (
            "caller.nu",
            "#!/usr/bin/env nus\ndef 'greet twice' [n: int] { $n + 100 }\n[(greet twice 1) (./middle.nu) (greet twice 2)] | to nuon\n",
        ),
    ]);
    let Some(direct) = nus_with(&dir, "leaf.nu", &[], None, &vars) else {
        return;
    };
    assert!(direct.status.success(), "{direct:?}");
    assert_eq!(stdout(&direct), "6");
    let nested = nus_with(&dir, "caller.nu", &[], None, &vars).unwrap();
    assert!(nested.status.success(), "{nested:?}");
    assert_eq!(stdout(&nested), "[101, 6, 102]");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(package).unwrap();
}

#[test]
fn nested_module_mismatches_stop_before_execution() {
    let (package, vars) = number_package("1.3.0");
    let dir = scripts(&[
        ("leaf.nu", "#!/usr/bin/env nus\ngreet twice 3\n"),
        ("middle.nu", "#!/usr/bin/env nus\n./leaf.nu\n"),
        (
            "caller.nu",
            "#!/usr/bin/env nus\n'ran' | save ran.txt\n./middle.nu\n",
        ),
    ]);
    let Some(output) = nus_with(&dir, "caller.nu", &[], None, &vars) else {
        return;
    };
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    for expected in ["leaf.nu", "greeter 1.2.0", "greeter 1.3.0"] {
        assert!(said.contains(expected), "{said}");
    }
    assert!(!dir.join("ran.txt").exists(), "the caller must not start");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(package).unwrap();
}

#[test]
fn mutual_calls_keep_their_modules() {
    let (package, vars) = number_package("1.2.0");
    let header =
        "#!/usr/bin/env nus\n#USAGE arg (int)\"<n>\"\n#USAGE output (int)\"nuon\" default=#true\n";
    let dir = scripts(&[
        (
            "a.nu",
            &format!(
                "{header}if $usage.args.n > 0 {{ ./b.nu ($usage.args.n - 1) }} else {{ greet twice 3 }}\n"
            ),
        ),
        (
            "b.nu",
            &format!(
                "{header}if $usage.args.n > 0 {{ ./a.nu ($usage.args.n - 1) }} else {{ greet twice 4 }}\n"
            ),
        ),
        ("caller.nu", "#!/usr/bin/env nus\n./a.nu 3\n"),
    ]);
    let Some(output) = nus_with(&dir, "caller.nu", &[], None, &vars) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "8");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(package).unwrap();
}

#[test]
fn nested_local_commands_and_explicit_externals_do_not_import_packages() {
    // A package of the wrong version must not stop a script that does not use it.
    let (package, vars) = number_package("1.3.0");
    let dir = scripts(&[
        (
            "leaf.nu",
            "#!/usr/bin/env nus\ndef 'greet twice' [n: int] { $n + 1 }\nif false { ^greet twice 2 }\ngreet twice 2\n",
        ),
        ("caller.nu", "#!/usr/bin/env nus\n./leaf.nu\n"),
    ]);
    let Some(output) = nus_with(&dir, "caller.nu", &[], None, &vars) else {
        return;
    };
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "3");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(package).unwrap();
}

#[cfg(unix)]
#[test]
fn standalone_scripts_support_shell_choices_run_and_complete_run() {
    let dir = scripts(&[
        (
            "choices.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#USAGE complete "id" run="printf 'alpha\nbeta\n'"
#USAGE flag "--target <target>" {
#USAGE   choices run="printf 'alpha\nbeta\n'"
#USAGE }
[$usage.args.id ($usage.flags.target | default "")] | to nuon
"#,
        ),
        (
            "nu-cmd-choices.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<item>" {
#USAGE   choices run="nu ./list.nu"
#USAGE }
$usage.args.item
"#,
        ),
        ("list.nu", "print \"one\\ntwo\"\n"),
    ]);
    let Some(ok) = nus(&dir, "choices.nu", &["novel", "--target", "beta"], None) else {
        return;
    };
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(stdout(&ok), "[novel, beta]");

    let bad = nus(&dir, "choices.nu", &["novel", "--target", "nope"], None).unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    let err = nusage::generate_with(&dir.join("choices.nu"), None, &[], None).unwrap_err();
    assert!(err.to_string().contains("dynamic choices"), "{err}");

    // `nus parse` stays offline and parses the argv without executing `choices run=`.
    let parsed = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "parse",
            &dir.join("choices.nu").to_string_lossy(),
            "--",
            "novel",
            "--target",
            "nope",
        ])
        .output()
        .unwrap();
    assert!(parsed.status.success(), "{parsed:?}");

    let nu_ok = nus(&dir, "nu-cmd-choices.nu", &["two"], None).unwrap();
    assert!(nu_ok.status.success(), "{nu_ok:?}");
    assert_eq!(stdout(&nu_ok), "two");

    let nu_bad = nus(&dir, "nu-cmd-choices.nu", &["three"], None).unwrap();
    assert_eq!(nu_bad.status.code(), Some(2), "{nu_bad:?}");

    std::fs::remove_dir_all(dir).unwrap();
}

fn mise_isolated_env(dir: &Path) -> Vec<(&'static str, String)> {
    let parent = dir.parent().unwrap_or(dir);
    let mise_cfg = dir.join(".mise-cfg");
    let xdg_cfg = dir.join(".xdg-cfg");
    vec![
        (
            "MISE_TRUSTED_CONFIG_PATHS",
            dir.to_string_lossy().into_owned(),
        ),
        ("MISE_CEILING_PATHS", parent.to_string_lossy().into_owned()),
        ("MISE_CONFIG_DIR", mise_cfg.to_string_lossy().into_owned()),
        (
            "MISE_GLOBAL_CONFIG_FILE",
            mise_cfg.join("config.toml").to_string_lossy().into_owned(),
        ),
        ("XDG_CONFIG_HOME", xdg_cfg.to_string_lossy().into_owned()),
    ]
}

#[test]
fn mise_transport_rejects_bad_inputs_without_echoing_them() {
    let dir = scripts(&[("host.nu", "#!/usr/bin/env nus\n$mise | to json --raw\n")]);
    let vars = [
        (
            "NUS_MISE",
            r#"{"env":{},"usage":{"ignored":"sensitive"},"config_source":"early","mise_env":null}"#
                .into(),
        ),
        (
            "NUS_MISE_VARS",
            r#"[["literal","$env.HOME"],["enabled",true]]"#.into(),
        ),
        ("MISE_GITHUB_TOKEN", "sensitive".into()),
        ("MISE_TASK_NAME", "status".into()),
    ];
    let Some(live) = nus_with(&dir, "host.nu", &[], None, &vars) else {
        return;
    };
    assert!(live.status.success(), "{live:?}");
    let value: serde_json::Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(value["task"]["name"], "status");
    assert_eq!(
        value["vars"],
        serde_json::json!({"literal":"$env.HOME","enabled":true})
    );
    assert!(!stdout(&live).contains("sensitive"));
    assert!(value.get("config_source").is_none());
    for (field, invalid) in [
        ("NUS_MISE", r#"{"env":{"PATH":"sensitive"}}"#),
        ("NUS_MISE", "malformed-sensitive"),
        (
            "NUS_MISE_VARS",
            r#"[["duplicate",1],["duplicate","sensitive"]]"#,
        ),
        ("NUS_MISE_VARS", r#"{"secret":"sensitive"}"#),
    ] {
        let mut bad = vars.clone();
        bad.iter_mut().find(|(k, _)| *k == field).unwrap().1 = invalid.into();
        let output = nus_with(&dir, "host.nu", &[], None, &bad).unwrap();
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && diagnostic.contains(field),
            "{output:?}"
        );
        assert!(!diagnostic.contains("sensitive"));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn task_context(name: &str) -> [(&'static str, String); 3] {
    [
        ("NUS_MISE", r#"{"env":{}}"#.into()),
        ("NUS_MISE_VARS", "[]".into()),
        ("MISE_TASK_NAME", name.into()),
    ]
}

/// Run the same script live and from its strict plan. Planning itself must never run the script.
fn assert_replay(source: &str, diagnostic: Option<&str>, writes: bool) {
    let dir = scripts(&[(
        "main.nu",
        &format!("#!/usr/bin/env nus\n#USAGE arg \"<subject>\"\n{source}\n"),
    )]);
    let vars = task_context("sample");
    let Some(live) = nus_with(&dir, "main.nu", &["abc"], None, &vars) else {
        return;
    };
    assert_eq!(
        live.status.success(),
        diagnostic.is_none(),
        "{source}: {live:?}"
    );
    if let Some(message) = diagnostic {
        assert!(
            String::from_utf8_lossy(&live.stderr).contains(message),
            "{live:?}"
        );
    }
    let mark = dir.join("mark.txt");
    let expected = writes.then(|| std::fs::read(&mark).unwrap());
    if writes {
        std::fs::remove_file(&mark).unwrap();
    }
    for closed in [false, true] {
        let mut plan = Command::new(env!("CARGO_BIN_EXE_nus"));
        plan.current_dir(&dir)
            .env_remove("NUS_MISE")
            .env_remove("NUS_MISE_VARS")
            .env_remove("MISE_TASK_NAME")
            .env_remove("MISE_TASK_FILE")
            .env_remove("MISE_TASK_DIR")
            .env_remove("MISE_TASK_MATRIX")
            .env_remove("MISE_TASK_LOCKS")
            .args(["plan", "--strict"]);
        if closed {
            plan.args([
                "--context-json",
                r#"{"env":{"MISE_TASK_NAME":"sample"},"vars":{}}"#,
            ]);
        }
        let output = plan.args(["main.nu", "--", "abc"]).output().unwrap();
        assert!(output.status.success(), "{source}: {output:?}");
        assert!(!mark.exists());
        let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&output.stdout).unwrap();
        let script = report.partial_eval.residual_script;
        let program = if closed {
            script
        } else {
            format!("let mise = {{task: {{name: sample}}}}\n{script}")
        };
        let replay = Command::new("nu")
            .current_dir(&dir)
            .args(["-n", "-c", &program])
            .output()
            .unwrap();
        assert_eq!(live.status, replay.status, "{program}: {replay:?}");
        assert_eq!(stdout(&live), stdout(&replay), "{program}");
        if let Some(message) = diagnostic {
            assert!(
                String::from_utf8_lossy(&replay.stderr).contains(message),
                "{replay:?}"
            );
        }
        assert_eq!(std::fs::read(&mark).ok(), expected, "{program}");
        if writes {
            std::fs::remove_file(&mark).unwrap();
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replay_keeps_writes_in_their_expression() {
    assert_replay(
        r#"{subject: ("ok" | save mark.txt; $usage.args.subject), task: $mise.task.name} | to json --raw"#,
        None,
        true,
    );
    assert_replay(
        r#"["before" ($usage.args.subject | save mark.txt; "after") $mise.task.name] | to json --raw"#,
        None,
        true,
    );
}

#[test]
fn replay_preserves_errors_before_a_known_value() {
    assert_replay(
        r#"{subject: (error make {msg: "deliberate failure"}; $usage.args.subject), task: $mise.task.name}"#,
        Some("deliberate failure"),
        false,
    );
    assert_replay(
        r#"$"($mise.task.name) (error make {msg: 'deliberate failure'}; $usage.args.subject)""#,
        Some("deliberate failure"),
        false,
    );
}

#[test]
fn replay_keeps_fallible_pipelines_even_without_a_write() {
    assert_replay(
        r#"{subject: ("oops" | into int; $usage.args.subject), task: $mise.task.name}"#,
        Some("oops"),
        false,
    );
}

#[test]
fn branch_results_survive_preceding_statements() {
    assert_replay(
        r#"if $mise.task.name == "sample" { let x = $mise.task.name; $x } else { "other" }"#,
        None,
        false,
    );
    assert_replay(
        r#"if $mise.task.name == "other" { "other" } else { "ok" | save mark.txt; $usage.args.subject }"#,
        None,
        true,
    );
}

#[test]
fn native_equality_controls_which_effects_survive() {
    assert_replay(
        r#"if 1 == 1.0 { "ok" | save mark.txt }
$mise.task.name"#,
        None,
        true,
    );
}

#[test]
fn replay_uses_nushell_arithmetic() {
    assert_replay(
        r#"{ratio: (3 / 2), fraction: (1.5 / 2), equal: (1 == 1.0), task: $mise.task.name} | to json --raw"#,
        None,
        false,
    );
}

#[test]
fn open_arithmetic_keeps_the_operand_boundaries() {
    assert_replay(
        r#"{n: ((1 + ($mise.task.name | str length)) * 2), task: $mise.task.name} | to json --raw"#,
        None,
        false,
    );
}

#[test]
fn planning_follows_the_command_selected_by_usage() {
    let dir = scripts(&[
        (
            "suite/mod.nu",
            "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n",
        ),
        (
            "suite/write.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<subject>"
#NUSAGE nusage-input ("record<x: int>")"event" framing="json" required=#true
{subject: $usage.args.subject, x: $in.x} | to json --raw | save mark.txt
"#,
        ),
    ]);
    let input = r#"{"x":42}"#;
    let Some(live) = nus(&dir, "suite/mod.nu", &["write", "abc"], Some(input)) else {
        return;
    };
    assert!(live.status.success(), "{live:?}");
    let path = dir.join("mark.txt");
    let expected = std::fs::read(&path).unwrap();
    let bound = r#"{"cmd":["write"],"args":{"subject":"abc"},"flags":{}}"#;
    for target in [
        &["suite/write.nu", "--", "abc"][..],
        &["suite/mod.nu", "--", "write", "abc"],
        &["--args-json", bound, "suite/mod.nu"],
        &["--args-json", bound, "suite/write.nu"],
    ] {
        std::fs::remove_file(&path).unwrap();
        let plan = |payload: &str| {
            Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(&dir)
                .args(["plan", "--strict", "--input-json", payload])
                .args(target)
                .output()
                .unwrap()
        };
        let output = plan(input);
        assert!(output.status.success(), "{target:?}: {output:?}");
        let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&output.stdout).unwrap();
        assert!(Path::new(&report.script).ends_with("suite/write.nu"));
        assert_eq!(report.partial_eval.concrete_writes, ["mark.txt"]);
        let bad = plan(r#"{"x":"42"}"#);
        assert!(!bad.status.success());
        assert!(String::from_utf8_lossy(&bad.stderr).contains("invalid pipeline input"));
        assert!(!path.exists());
        let replay = Command::new("nu")
            .current_dir(&dir)
            .args(["-n", "-c", &report.partial_eval.residual_script])
            .output()
            .unwrap();
        assert!(replay.status.success(), "{replay:?}");
        assert_eq!(std::fs::read(&path).unwrap(), expected);
    }
    for (script, message) in [
        ("suite/mod.nu", "unknown bound command"),
        ("suite/write.nu", "outside the requested command"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args([
                "plan",
                "--strict",
                "--args-json",
                r#"{"cmd":["other"],"args":{},"flags":{}}"#,
                script,
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

fn generate_example(dir: &Path, script: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(["generate", script, "--out", "example.nu"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
}

const ITEMS: &str = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" { alias "s"; arg (int)"<id>" }
#USAGE cmd "list"
"#;

#[test]
fn usage_dispatch_is_the_same_for_inline_and_reexported_handlers() {
    let inline = format!(
        "{ITEMS}{}",
        r#"def next [n] { $n + 1 }
export def show [usage] { next $usage.args.id }
export def list [usage] { $usage.cmd.0 }
"#
    );
    let split = format!("{ITEMS}export use show.nu\nexport def list [usage] {{ $usage.cmd.0 }}\n");
    let dir = scripts(&[
        ("inline.nu", &inline),
        ("items/mod.nu", &split),
        (
            "items/show.nu",
            "export def main [usage] { $usage.args.id + 1 }\n",
        ),
        ("caller.nu", "#!/usr/bin/env nus\n./inline.nu show 41\n"),
    ]);
    let Some(caller) = nus(&dir, "caller.nu", &[], None) else {
        return;
    };
    assert_eq!(stdout(&caller), "42", "{caller:?}");
    for (script, source, module) in [
        ("inline.nu", "inline.nu", "inline"),
        ("items/mod.nu", "items", "items"),
    ] {
        let check = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(["check", source])
            .output()
            .unwrap();
        assert!(check.status.success(), "{check:?}");
        for (args, expected) in [(&["s", "41"][..], "42"), (&["list"], "list")] {
            let live = nus(&dir, script, args, None).unwrap();
            assert_eq!(stdout(&live), expected, "{live:?}");
        }
        let native = generated_module(
            &dir,
            &[],
            &format!("use {source}; {module} show {{args: {{id: 41}}}}"),
        );
        assert_eq!(stdout(&native), "42", "{native:?}");
        generate_example(&dir, source);
        let generated = generated_module(&dir, &[], "use example.nu; example show 41");
        assert_eq!(stdout(&generated), "42", "{generated:?}");
    }
    let bound = r#"{"cmd":["show"],"args":{"id":41},"flags":{}}"#;
    let task = serde_json::json!({
        "name": "tools:items", "file": dir.join("inline.nu"), "dir": dir,
        "usage_spec": {
            "name": "tools:items", "bin": "tools:items",
            "cmd": {"name": "tools:items", "subcommand_required": true, "subcommands": {
                "show": {"name": "show", "args": [{"name": "id", "usage": "<id>", "required": true}]}
            }}
        }
    }).to_string();
    for (target, entrypoint) in [
        (&["inline.nu", "--", "s", "41"][..], "show"),
        (&["--args-json", bound, "inline.nu"], "show"),
        (&["items/mod.nu", "--", "show", "41"], "main"),
        (&["items/show.nu", "--", "41"], "main"),
        (&["--args-json", bound, "items/mod.nu"], "main"),
        (
            &[
                "--context-json",
                task.as_str(),
                "tools:items",
                "--",
                "show",
                "41",
            ],
            "show",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(["plan", "--strict"])
            .args(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "{target:?}: {output:?}");
        let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report.entrypoint, entrypoint);
        let replay = generated_module(&dir, &[], &report.partial_eval.residual_script);
        assert_eq!(stdout(&replay), "42", "{target:?}: {replay:?}");
    }
    let missing = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args([
            "plan",
            "--strict",
            "--args-json",
            r#"{"args":{},"flags":{}}"#,
            "inline.nu",
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success(), "{missing:?}");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("subcommand is required"));
    let child = dir.join("items/show.nu");
    std::fs::write(&child, "export def main [u] { $u.args.missing }\n").unwrap();
    let err = nusage::check_script(&child, &[]).unwrap_err();
    assert!(err.to_string().contains("$usage.args.missing"), "{err}");
    let edited = "export def main [u] {\n  let args = $u.args\n  $args.typo\n}\n";
    std::fs::write(&child, edited).unwrap();
    let err = nusage::check_script(&child, &[]).unwrap_err();
    assert_eq!(err.path, child);
    assert_eq!(err.line, Some(3));
    assert_eq!(&edited[err.span.unwrap()], "typo");
    std::fs::remove_dir_all(dir).unwrap();
}

const BINDING: &str = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" {
#USAGE     arg (int)"<id>"
#USAGE     flag "--id <alternate>"
#USAGE     flag "--env <env>" required=#true { choices "dev" "prod" }
#USAGE     flag "--Foo-Bar <value>" { choices "known" strict=#false }
#USAGE     flag "--format <fmt>" default="plain" env="NUSAGE_TEST_SHOW_FORMAT"
#USAGE }
"#;

fn strict_plan(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
    command.current_dir(dir).args(["plan", "--strict"]);
    command
}

#[test]
fn usage_keys_and_values_agree_across_public_calls_and_strict_plans() {
    let items = format!("{BINDING}export def show [usage] {{ $usage | to nuon }}\n");
    let call = "show 41 --id other --env_ dev --Foo-Bar custom";
    let caller = format!("#!/usr/bin/env nus\n./items.nu {call}\n");
    let dir = scripts(&[("items.nu", &items), ("caller.nu", &caller)]);
    let argv = [
        "show",
        "41",
        "--id",
        "other",
        "--env",
        "dev",
        "--Foo-Bar",
        "custom",
    ];
    let Some(live) = nus(&dir, "items.nu", &argv, None) else {
        return;
    };
    let mut expected = serde_json::json!({
        "cmd": ["show"], "args": {"id": 41},
        "flags": {"id": "other", "env": "dev", "foo_bar": "custom"}
    });
    let sparse = expected.to_string();
    expected["flags"]["format"] = "plain".into();
    let parse = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args(["parse", "items.nu", "--"])
        .args(argv)
        .output()
        .unwrap();
    generate_example(&dir, "items.nu");
    let generated = format!("use example.nu; example {call}");
    for (entry, output) in [
        ("parse", parse),
        ("live", live),
        ("nested", nus(&dir, "caller.nu", &[], None).unwrap()),
        ("generated", generated_module(&dir, &[], &generated)),
    ] {
        assert!(output.status.success(), "{entry}: {output:?}");
        let value = nuon::from_nuon(&stdout(&output), None).unwrap();
        assert_eq!(
            nusage_plugin::value::to_json(&value).unwrap(),
            expected,
            "{entry}"
        );
    }

    for output in [
        strict_plan(&dir)
            .args(["items.nu", "--"])
            .args(argv)
            .output()
            .unwrap(),
        strict_plan(&dir)
            .args(["--args-json", &sparse, "items.nu"])
            .env("NUSAGE_TEST_SHOW_FORMAT", "ambient")
            .output()
            .unwrap(),
    ] {
        assert!(output.status.success(), "{output:?}");
        let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(&report.call.bound_arguments, expected.as_object().unwrap());
    }
    let from_env = generated_module(
        &dir,
        &[("NUSAGE_TEST_SHOW_FORMAT", "ambient".into())],
        &format!("{generated} | from nuon | get flags.format"),
    );
    assert_eq!(stdout(&from_env), "ambient", "{from_env:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_usage_is_rejected_before_handlers_run() {
    let items = format!("{BINDING}export def show [usage] {{ 'ran' | save mark.txt }}\n");
    let dir = scripts(&[("items.nu", &items), ("caller.nu", "")]);
    let mark = dir.join("mark.txt");
    let Some(valid) = nus(&dir, "items.nu", &["show", "41", "--env", "dev"], None) else {
        return;
    };
    assert!(valid.status.success(), "{valid:?}");
    std::fs::remove_file(&mark).unwrap();
    generate_example(&dir, "items.nu");
    for (argv, call) in [
        (&["show", "41"][..], "show 41"),
        (&["show", "true", "--env", "dev"], "show true --env_ dev"),
        (
            &["show", "41", "--env", "invalid"],
            "show 41 --env_ invalid",
        ),
    ] {
        std::fs::write(
            dir.join("caller.nu"),
            format!("#!/usr/bin/env nus\n./items.nu {call}\n"),
        )
        .unwrap();
        for output in [
            nus(&dir, "items.nu", argv, None).unwrap(),
            generated_module(&dir, &[], &format!("use example.nu; example {call}")),
            nus(&dir, "caller.nu", &[], None).unwrap(),
            strict_plan(&dir)
                .args(["items.nu", "--"])
                .args(argv)
                .output()
                .unwrap(),
        ] {
            assert!(!output.status.success(), "{call}: {output:?}");
            assert!(!mark.exists(), "{call}: {output:?}");
        }
    }
    for bound in [
        r#"{"cmd":["show"],"args":{"id":41},"flags":{}}"#,
        r#"{"cmd":["show"],"args":{"id":41},"flags":{"env":"invalid"}}"#,
        r#"{"cmd":["show"],"args":{"id":"41"},"flags":{"env":"dev"}}"#,
        r#"{"cmd":["show"],"args":{"id":41},"flags":{"env":"dev","id":42}}"#,
        r#"{"cmd":["show"],"args":{"id":41},"flags":{"env":"dev","env_":"prod"}}"#,
        r#"{"cmd":["show"],"args":[41],"flags":{"env":"dev"}}"#,
        r#"{"cmd":["show"],"args":{"id":41},"flags":{"env":null}}"#,
    ] {
        let output = strict_plan(&dir)
            .args(["--args-json", bound, "items.nu"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{bound}: {output:?}");
    }
    // Calling the exported Nu definition directly supplies its record as-is.
    let native = generated_module(&dir, &[], "use items.nu; items show {}");
    assert!(native.status.success(), "{native:?}");
    assert!(mark.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Run the same simple words through Usage itself and each public entry point.
/// The test script records entry and returns the entire binding as NUON.
fn check_pack_call(
    dir: &Path,
    argv: &[&str],
    vars: &[(&str, String)],
    expected: Option<&serde_json::Value>,
) {
    let spec = nusage_spec::assemble(&dir.join("pack.nu")).unwrap().spec;
    let mut input = vec![spec.bin.clone()];
    input.extend(argv.iter().map(|word| word.to_string()));
    let parsed = usage::parse::Parser::new(&spec)
        .with_env(
            vars.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
        .parse(&input);
    assert_eq!(
        parsed.is_ok(),
        expected.is_some(),
        "Usage: {input:?} {vars:?}"
    );
    let Some(live) = nus_with(dir, "pack.nu", argv, None, vars) else {
        return;
    };
    let words = argv.join(" ");
    std::fs::write(
        dir.join("caller.nu"),
        format!("#!/usr/bin/env nus\n./pack.nu {words}\n"),
    )
    .unwrap();
    let parse = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(dir)
        .args(["parse", "pack.nu", "--"])
        .args(argv)
        .envs(vars.iter().cloned())
        .output()
        .unwrap();
    let generated = generated_module(dir, vars, &format!("use example.nu; example {words}"));
    let nested = nus_with(dir, "caller.nu", &[], None, vars).unwrap();
    for (entry, output) in [
        ("parse", parse),
        ("live", live),
        ("generated", generated),
        ("nested", nested),
    ] {
        assert_eq!(
            output.status.success(),
            parsed.is_ok(),
            "{entry}: {input:?} {vars:?} {output:?}"
        );
        if let Some(record) = expected {
            let value = nuon::from_nuon(&stdout(&output), None).unwrap();
            assert_eq!(
                &nusage_plugin::value::to_json(&value).unwrap(),
                record,
                "{entry}: {input:?}"
            );
        }
    }
    let plan = strict_plan(dir)
        .args(["pack.nu", "--"])
        .args(argv)
        .envs(vars.iter().cloned())
        .output()
        .unwrap();
    assert_eq!(
        plan.status.success(),
        parsed.is_ok(),
        "plan: {input:?} {vars:?} {plan:?}"
    );
    if let Some(record) = expected {
        let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&plan.stdout).unwrap();
        assert_eq!(&report.call.bound_arguments, record.as_object().unwrap());
        std::fs::remove_file(dir.join("mark.txt")).unwrap();
    } else {
        assert!(!dir.join("mark.txt").exists(), "{input:?} {vars:?}");
    }
}

fn replay_pack(dir: &Path, record: &serde_json::Value) -> Output {
    strict_plan(dir)
        .args(["--args-json", &record.to_string(), "pack.nu"])
        .output()
        .unwrap()
}

#[test]
fn groups_distinguish_supplied_values_from_defaults_before_binding() {
    let dir = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--format <format>" default="tar" env="NUSAGE_GROUP_FORMAT"
#USAGE flag "--zip"
#USAGE group "source" "--format" "--zip" required=#true
'ran' | save --force mark.txt
$usage | to nuon
"#,
        ),
        ("caller.nu", ""),
    ]);
    generate_example(&dir, "pack.nu");
    let mut record =
        serde_json::json!({"cmd": [], "args": {}, "flags": {"format": "tar", "zip": false}});
    check_pack_call(&dir, &[], &[], Some(&record));
    record["flags"]["zip"] = true.into();
    check_pack_call(&dir, &["--zip"], &[], Some(&record));
    check_pack_call(&dir, &["--format", "tar", "--zip"], &[], None);
    check_pack_call(
        &dir,
        &["--zip"],
        &[("NUSAGE_GROUP_FORMAT", "tar".into())],
        None,
    );
    // The effective record for --zip cannot say who supplied "tar".
    let replay = replay_pack(&dir, &record);
    assert!(replay.status.success(), "{replay:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn variadic_choices_match_usage_for_argv_and_bound_records() {
    let fixture = include_str!("../fixtures/variadic-choices/script.nu");
    let script = format!(
        "{}'ran' | save --force mark.txt\n$usage | to nuon\n",
        fixture.trim_end().strip_suffix("$usage").unwrap()
    );
    let dir = scripts(&[("pack.nu", &script), ("caller.nu", "")]);
    generate_example(&dir, "pack.nu");
    for format in ["zip", "bad"] {
        let record = serde_json::json!({
            "cmd": [], "args": {"file": ["a"]},
            "flags": {"tag": [], "verbose": 0, "format": format}
        });
        let valid = format == "zip";
        check_pack_call(
            &dir,
            &["a", "--format", format],
            &[],
            valid.then_some(&record),
        );
        let replay = replay_pack(&dir, &record);
        assert_eq!(replay.status.success(), valid, "{replay:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn choices_preserve_aliases_and_check_raw_and_typed_values_at_their_boundaries() {
    let dir = scripts(&[(
        "pack.nu",
        r#"#!/usr/bin/env nus
#USAGE flag "--id" env="NUSAGE_PACK_ID" { arg (int)"<id>"; choices "01" "02" }
#USAGE flag "--tag <tag>" var=#true required=#true var_max=2 {
#USAGE     choices ignore_case=#true { choice "always" { alias "yes" hide=#true } }
#USAGE }
$usage | to nuon
"#,
    )]);
    generate_example(&dir, "pack.nu");
    let vars = [("NUSAGE_PACK_ID", "01".to_string())];
    let Some(live) = nus_with(&dir, "pack.nu", &["--tag", "YES"], None, &vars) else {
        return;
    };
    assert!(live.status.success(), "{live:?}");
    let expected =
        nusage_plugin::value::to_json(&nuon::from_nuon(&stdout(&live), None).unwrap()).unwrap();
    assert_eq!(
        expected["flags"],
        serde_json::json!({"id": 1, "tag": ["YES"]})
    );
    let replay = replay_pack(&dir, &expected);
    assert!(replay.status.success(), "{replay:?}");
    let run = |args: &str, vars: &[(&str, String)]| {
        generated_module(&dir, vars, &format!("use example.nu; example {args}"))
    };
    for output in [run("--tag [YES]", &vars), run("--tag [YES] --id 1", &[])] {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(stdout(&output), stdout(&live));
    }
    let invalid = [("NUSAGE_PACK_ID", "1".into())];
    assert!(!run("--tag [YES]", &invalid).status.success());
    assert!(run("--tag [YES] --id 1", &invalid).status.success());
    for args in ["", "--tag []", "--tag [YES no]", "--tag [YES YES YES]"] {
        assert!(!run(args, &[]).status.success(), "{args}");
    }
    for tag in [
        serde_json::json!([]),
        serde_json::json!(["YES", "no"]),
        serde_json::json!(["YES", "YES", "YES"]),
    ] {
        let mut bad = expected.clone();
        bad["flags"]["tag"] = tag;
        assert!(!replay_pack(&dir, &bad).status.success(), "{bad}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generated_commands_report_rules_that_need_the_original_invocation() {
    let dir = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--json"
#USAGE flag "--style <style>" { default_if "--json" "pretty" }
'ran' | save --force mark.txt
$usage | to nuon
"#,
        ),
        (
            "validated.nu",
            r#"#!/usr/bin/env nus
#USAGE arg (int)"<port>" validate="int(value) >= 1 && int(value) <= 65535"
$usage
"#,
        ),
        ("caller.nu", ""),
    ]);
    // Declarative `default_if` now lowers cleanly to generated Nu.
    generate_example(&dir, "pack.nu");
    let expected_json =
        serde_json::json!({"cmd": [], "args": {}, "flags": {"json": true, "style": "pretty"}});
    check_pack_call(&dir, &["--json"], &[], Some(&expected_json));
    let expected_plain =
        serde_json::json!({"cmd": [], "args": {}, "flags": {"json": false, "style": null}});
    check_pack_call(&dir, &[], &[], Some(&expected_plain));

    // `--args-json` replay still requires the bound value of `default_if` when omitted.
    let mut record = serde_json::json!({"flags": {"json": true}});
    let missing = replay_pack(&dir, &record);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("conditional default"));
    record["flags"]["style"] = "pretty".into();
    let complete = replay_pack(&dir, &record);
    assert!(complete.status.success(), "{complete:?}");

    // Rules that genuinely need the original evaluator (`validate`) still require the Usage CLI in generated Nu.
    let err = nusage::generate_with(&dir.join("validated.nu"), None, &[], None).unwrap_err();
    assert!(err.to_string().contains("Usage CLI"), "{err}");

    // `--args-json` replay enforces `arg.validate` natively.
    let ok_val = strict_plan(&dir)
        .args(["--args-json", r#"{"args":{"port":8080}}"#, "validated.nu"])
        .output()
        .unwrap();
    assert!(ok_val.status.success(), "{ok_val:?}");
    let bad_val = strict_plan(&dir)
        .args(["--args-json", r#"{"args":{"port":70000}}"#, "validated.nu"])
        .output()
        .unwrap();
    assert!(!bad_val.status.success(), "{bad_val:?}");

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generated_nu_and_replay_enforce_conditional_rules_bool_value_and_clause_env() {
    // 1. conflicts, requires, requires_if, required_if, required_if_eq, required_if_eq_all,
    //    required_unless, required_unless_all, default_if, overrides, exclusive
    let dir = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--version" exclusive=#true
#USAGE flag "--a" conflicts="--b"
#USAGE flag "--b"
#USAGE flag "--mode <mode>" { requires_if "fast" "--threads" }
#USAGE flag (int)"--threads <n>"
#USAGE flag "--tls" requires="--cert"
#USAGE flag "--cert <path>"
#USAGE flag "--fmt <fmt>"
#USAGE flag "--indent <n>" { required_if_eq "--fmt" "json" }
#USAGE flag "--strict"
#USAGE flag "--audit" { required_if_eq_all "--fmt" "json" "--strict" "true" }
#USAGE flag "--stdin"
#USAGE flag "--file <file>" required_unless="--stdin"
#USAGE flag "--quiet" overrides="--loud"
#USAGE flag "--loud" env="NUSAGE_COND_LOUD"
#USAGE flag "--trace" default=#true bool_value=#true
'ran' | save --force mark.txt
$usage | to nuon
"#,
        ),
        ("caller.nu", ""),
    ]);
    generate_example(&dir, "pack.nu");

    // Exclusive flag escapes required_unless (`--file`/`--stdin`) and succeeds alone.
    let base_flags = || {
        serde_json::json!({
            "version": false, "a": false, "b": false, "mode": null, "threads": null,
            "tls": false, "cert": null, "fmt": null, "indent": null, "strict": false,
            "audit": false, "stdin": false, "file": null, "quiet": false, "loud": false,
            "trace": true
        })
    };
    let mut rec = serde_json::json!({"cmd": [], "args": {}, "flags": base_flags()});
    rec["flags"]["version"] = true.into();
    check_pack_call(&dir, &["--version"], &[], Some(&rec));
    assert!(replay_pack(&dir, &rec).status.success());

    // Exclusive flag rejects any companion.
    check_pack_call(&dir, &["--version", "--stdin"], &[], None);
    let mut bad_excl = rec.clone();
    bad_excl["flags"]["stdin"] = true.into();
    assert!(!replay_pack(&dir, &bad_excl).status.success());

    // Missing required_unless rejected.
    check_pack_call(&dir, &[], &[], None);
    let empty_rec = serde_json::json!({"cmd": [], "args": {}, "flags": base_flags()});
    assert!(!replay_pack(&dir, &empty_rec).status.success());

    // Satisfying `--stdin` works, and explicit `--trace=false` differs from omission (`default=#true`).
    let mut trace_off = serde_json::json!({"cmd": [], "args": {}, "flags": base_flags()});
    trace_off["flags"]["stdin"] = true.into();
    trace_off["flags"]["trace"] = false.into();
    check_pack_call(&dir, &["--stdin", "--trace=false"], &[], Some(&trace_off));
    assert!(replay_pack(&dir, &trace_off).status.success());

    // Conflicts rejected in both generated Nu and replay.
    check_pack_call(&dir, &["--stdin", "--a", "--b"], &[], None);
    let mut bad_conflict = trace_off.clone();
    bad_conflict["flags"]["a"] = true.into();
    bad_conflict["flags"]["b"] = true.into();
    assert!(!replay_pack(&dir, &bad_conflict).status.success());

    // `requires` and `requires_if` enforced in both generated Nu and replay.
    check_pack_call(&dir, &["--stdin", "--tls"], &[], None);
    check_pack_call(&dir, &["--stdin", "--mode", "fast"], &[], None);
    let mut ok_req = trace_off.clone();
    ok_req["flags"]["trace"] = true.into();
    ok_req["flags"]["tls"] = true.into();
    ok_req["flags"]["cert"] = "ca.pem".into();
    ok_req["flags"]["mode"] = "fast".into();
    ok_req["flags"]["threads"] = 4.into();
    check_pack_call(
        &dir,
        &[
            "--stdin",
            "--tls",
            "--cert",
            "ca.pem",
            "--mode",
            "fast",
            "--threads",
            "4",
        ],
        &[],
        Some(&ok_req),
    );
    assert!(replay_pack(&dir, &ok_req).status.success());
    let mut bad_req_if = ok_req.clone();
    bad_req_if["flags"]["threads"] = serde_json::Value::Null;
    assert!(!replay_pack(&dir, &bad_req_if).status.success());

    // `required_if_eq` & `required_if_eq_all` enforced in both generated Nu and replay.
    check_pack_call(&dir, &["--stdin", "--fmt", "json"], &[], None);
    check_pack_call(
        &dir,
        &["--stdin", "--fmt", "json", "--indent", "2", "--strict"],
        &[],
        None,
    );
    let mut ok_eq = serde_json::json!({"cmd": [], "args": {}, "flags": base_flags()});
    ok_eq["flags"]["stdin"] = true.into();
    ok_eq["flags"]["fmt"] = "json".into();
    ok_eq["flags"]["indent"] = "2".into();
    ok_eq["flags"]["strict"] = true.into();
    ok_eq["flags"]["audit"] = true.into();
    check_pack_call(
        &dir,
        &[
            "--stdin", "--fmt", "json", "--indent", "2", "--strict", "--audit",
        ],
        &[],
        Some(&ok_eq),
    );
    assert!(replay_pack(&dir, &ok_eq).status.success());

    // `overrides` suppresses overridden peer's env value!
    let mut ok_override = serde_json::json!({"cmd": [], "args": {}, "flags": base_flags()});
    ok_override["flags"]["stdin"] = true.into();
    ok_override["flags"]["quiet"] = true.into();
    check_pack_call(
        &dir,
        &["--stdin", "--quiet"],
        &[("NUSAGE_COND_LOUD", "true".into())],
        Some(&ok_override),
    );
    let mut bad_both_override = ok_override.clone();
    bad_both_override["flags"]["loud"] = true.into();
    assert!(!replay_pack(&dir, &bad_both_override).status.success());

    std::fs::remove_dir_all(dir).unwrap();

    // 2. Clause flag `env=` fallback works in generated Nu, flat keys do not match clause keys,
    //    and non-object `clauses` reports a clear error.
    let dir2 = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE clause "steps" {
#USAGE     arg "<name>"
#USAGE     flag "--mode <m>" env="NUSAGE_CLAUSE_MODE"
#USAGE }
$usage | to nuon
"#,
        ),
        ("caller.nu", ""),
    ]);
    let generated =
        nusage::generate_with(&dir2.join("pack.nu"), Some(&dir2.join("gen.nu")), &[], None)
            .unwrap();
    assert!(generated.contains("NUSAGE_CLAUSE_MODE"), "{generated}");
    std::fs::write(dir2.join("gen.nu"), &generated).unwrap();
    let out = std::process::Command::new("nu")
        .current_dir(&dir2)
        .env("NUSAGE_CLAUSE_MODE", "fast")
        .args([
            "-c",
            "use gen.nu; gen [{args: {name: 'a'}}] | from nuon | get clauses.steps.0.flags.mode",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fast");

    // Flat key `"mode"` must NOT match clause-scoped key `"mode"`.
    let flat_clause = replay_pack(&dir2, &serde_json::json!({"mode": "fast"}));
    assert!(!flat_clause.status.success());
    assert!(
        String::from_utf8_lossy(&flat_clause.stderr).contains("unknown binding `mode`"),
        "{}",
        String::from_utf8_lossy(&flat_clause.stderr)
    );

    // Non-object `clauses` reports `expected a record in $usage.clauses`.
    let bad_clauses = replay_pack(&dir2, &serde_json::json!({"clauses": 123}));
    assert!(!bad_clauses.status.success());
    assert!(
        String::from_utf8_lossy(&bad_clauses.stderr)
            .contains("expected a record in $usage.clauses"),
        "{}",
        String::from_utf8_lossy(&bad_clauses.stderr)
    );

    std::fs::remove_dir_all(dir2).unwrap();

    // 3. `--args-json` validates `groups`, `hidden_flags`, and ancestor params.
    let dir3 = scripts(&[(
        "pack.nu",
        r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE flag "--parent-tag <tag>" { choices "alpha" "beta" }
#USAGE cmd "sub" {
#USAGE     flag "--secret" hide=#true
#USAGE     flag "--x"
#USAGE     flag "--y"
#USAGE     group "xy" "--x" "--y" required=#true
#USAGE }
export def sub [usage] { $usage | to nuon }
"#,
    )]);
    let plan_sub = |json: serde_json::Value| {
        strict_plan(&dir3)
            .args(["--args-json", &json.to_string(), "pack.nu"])
            .output()
            .unwrap()
    };
    // Missing required group fails in replay.
    let missing_grp = plan_sub(
        serde_json::json!({"cmd": ["sub"], "args": {}, "flags": {"x": false, "y": false}}),
    );
    assert!(!missing_grp.status.success(), "{missing_grp:?}");
    // Both group members fail in replay.
    let both_grp =
        plan_sub(serde_json::json!({"cmd": ["sub"], "args": {}, "flags": {"x": true, "y": true}}));
    assert!(!both_grp.status.success(), "{both_grp:?}");
    // Wrong type on hidden switch flag fails in replay.
    let bad_hidden = plan_sub(
        serde_json::json!({"cmd": ["sub"], "args": {}, "flags": {"x": true, "y": false, "secret": "nope"}}),
    );
    assert!(!bad_hidden.status.success(), "{bad_hidden:?}");
    // Invalid choice on ancestor flag fails in replay.
    let bad_anc = plan_sub(
        serde_json::json!({"cmd": ["sub"], "args": {}, "flags": {"x": true, "y": false, "parent_tag": "gamma"}}),
    );
    assert!(!bad_anc.status.success(), "{bad_anc:?}");
    // Valid hidden + ancestor + group succeeds.
    let ok_all = plan_sub(
        serde_json::json!({"cmd": ["sub"], "args": {}, "flags": {"x": true, "y": false, "secret": true, "parent_tag": "alpha"}}),
    );
    assert!(ok_all.status.success(), "{ok_all:?}");

    std::fs::remove_dir_all(dir3).unwrap();
}

#[test]
fn supplied_false_satisfies_a_required_count() {
    let dir = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--verbose" count=#true required=#true env="NUSAGE_PACK_VERBOSE"
'ran' | save --force mark.txt
$usage | to nuon
"#,
        ),
        ("caller.nu", ""),
    ]);
    generate_example(&dir, "pack.nu");
    let record = serde_json::json!({"cmd": [], "args": {}, "flags": {"verbose": 0}});
    check_pack_call(&dir, &[], &[], None);
    check_pack_call(
        &dir,
        &[],
        &[("NUSAGE_PACK_VERBOSE", "false".into())],
        Some(&record),
    );
    let replay = replay_pack(&dir, &record);
    assert!(replay.status.success(), "{replay:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dispatch_checks_clause_rows_through_indices_projections_and_aliases() {
    let dir = scripts(&[]);
    let script = dir.join("items.nu");
    let declarations = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "tag" {
#USAGE     flag "--dry-run"
#USAGE     clause "lo-ras" {
#USAGE         arg "<lora>"
#USAGE         flag (float)"--strength <strength>" default="1.0"
#USAGE     }
#USAGE }
"#;
    let good = r#"export def tag [u] {
    let rows = $u.clauses.lo_ras
    let item = $rows.1
    let flags = $item.flags
    [$u.flags.dry_run $u.clauses.lo_ras.0.args.lora $rows.flags.strength $flags.strength]
}"#;
    std::fs::write(&script, format!("{declarations}{good}\n")).unwrap();
    nusage::check_script(&script, &[]).unwrap();
    for (body, path) in [
        ("$u.args.lora", "args.lora"),
        ("$u.flags.strength", "flags.strength"),
        (
            "$u.clauses.lo_ras.2.args.typo",
            "clauses.lo_ras.2.args.typo",
        ),
        (
            "let item = $u.clauses.lo_ras.0; $item.flags.bad",
            "clauses.lo_ras.0.flags.bad",
        ),
        (
            "$u.clauses.lo_ras.flags.other",
            "clauses.lo_ras.flags.other",
        ),
    ] {
        let source = format!("{declarations}export def tag [u] {{ {body} }}\n");
        std::fs::write(&script, &source).unwrap();
        let err = nusage::check_script(&script, &[]).unwrap_err();
        assert!(
            err.message
                .contains(&format!("undeclared field `$usage.{path}`")),
            "{err}"
        );
        // The CLI aggregates findings. The editor prelude retains the individual span.
        let diagnostic = nusage::prelude(&script).unwrap_err();
        assert_eq!(
            &source[diagnostic.span.unwrap()],
            path.rsplit('.').next().unwrap()
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dispatch_checks_every_handler_before_execution() {
    let dir = scripts(&[("show.nu", "export def main [usage] { $usage.args.id }\n")]);
    let good = "export def show [usage] { 'ran' | save mark.txt }\n";
    let list = "export def list [usage] { $usage.cmd }\n";
    for (body, expected) in [
        (good.to_owned(), "missing handler `list`"),
        (
            format!("{good}{list}export def stale [usage] {{ null }}"),
            "`stale` has no invocable",
        ),
        (
            format!("{good}{list}export use show.nu"),
            "duplicate handler `show`",
        ),
        (
            format!("{good}export def list [x: int] {{ $x }}"),
            "one required usage record",
        ),
        (
            format!(
                "export def show [u: record<args: record<id: string>>] {{ $u.args.id }}\n{list}"
            ),
            "but Usage supplies",
        ),
        (
            format!("{good}export def list [u] {{ $u.args.id }}"),
            "undeclared field `$usage.args.id`",
        ),
        (
            format!("{good}export def list [u] {{ $u.flags.typo }}"),
            "undeclared field `$usage.flags.typo`",
        ),
        (
            "match $usage.cmd { [show] => 1 }".into(),
            "invalid handler module",
        ),
    ] {
        std::fs::write(dir.join("items.nu"), format!("{ITEMS}{body}\n")).unwrap();
        for args in [&["check", "items.nu"][..], &["items.nu", "show", "41"]] {
            let output = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(&dir)
                .args(args)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{body}: {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "{body}: {output:?}"
            );
            assert!(!dir.join("mark.txt").exists());
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sidecar_dispatch_uses_canonical_paths_and_only_invocable_parents() {
    let dir = scripts(&[
        (
            ".tool.nu.usage.kdl",
            r#"default_subcommand "show"
default_subcommand_on_empty #true
cmd "show"
cmd "secret" hide=#true
cmd "repo" subcommand_required=#true { cmd "list2" }
"#,
        ),
        (
            "tool.nu",
            r#"#!/usr/bin/env nus
export def main [usage] { "root" }
export def show [usage] { "default" }
export def secret [usage] { "hidden" }
export def "repo list2" [usage] { $usage.cmd | str join " " }
"#,
        ),
    ]);
    for (args, expected) in [
        (&[][..], "default"),
        (&["--"], "root"),
        (&["secret"], "hidden"),
        (&["repo", "list2"], "repo list2"),
    ] {
        let Some(live) = nus(&dir, "tool.nu", args, None) else {
            return;
        };
        assert_eq!(stdout(&live), expected, "{args:?}: {live:?}");
    }
    generate_example(&dir, "tool.nu");
    assert!(
        !std::fs::read_to_string(dir.join("example.nu"))
            .unwrap()
            .contains("def secret")
    );
    let generated = generated_module(&dir, &[], "use example.nu; example repo list2");
    assert_eq!(stdout(&generated), "repo list2", "{generated:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn selected_handler_keeps_the_parents_input_contract_and_its_own_effects() {
    let dir = scripts(&[
        (
            "suite/.mod.nu.usage.kdl",
            r#"subcommand_required #true
cmd "write" {
    arg (int)"<id>"
    nusage-input ("record<x: int>")"event" framing="json" required=#true
}
cmd "other"
"#,
        ),
        (
            "suite/mod.nu",
            r#"#!/usr/bin/env nus
export use write.nu
export def other [usage] { "other" | save other.txt }
"#,
        ),
        (
            "suite/write.nu",
            "export def main [u] { ($u.args.id + $in.x) | into string | save sum.txt }\n",
        ),
    ]);
    let input = r#"{"x":40}"#;
    let Some(live) = nus(&dir, "suite/mod.nu", &["write", "2"], Some(input)) else {
        return;
    };
    assert!(live.status.success(), "{live:?}");
    let file = dir.join("sum.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "42");
    std::fs::remove_file(&file).unwrap();
    let plan = |payload: &str| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args([
                "plan",
                "--strict",
                "--input-json",
                payload,
                "suite/mod.nu",
                "--",
                "write",
                "2",
            ])
            .output()
            .unwrap()
    };
    let wrong = plan(r#"{"x":"40"}"#);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("invalid pipeline input"));
    let output = plan(input);
    assert!(output.status.success(), "{output:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.partial_eval.concrete_writes, ["sum.txt"]);
    assert!(!file.exists());
    let replay = generated_module(&dir, &[], &report.partial_eval.residual_script);
    assert!(replay.status.success(), "{replay:?}");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "42");
    assert!(!dir.join("other.txt").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_mounted_subtree_delegates_to_one_handler_among_static_siblings() {
    let dir = scripts(&[
        ("tasks.kdl", "cmd \"build\" { flag \"--release\" }\n"),
        (
            "tool.nu",
            r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show"
#USAGE cmd "tasks" { mount run="cat tasks.kdl" }
export def show [usage] { "info" }
export def tasks [usage] { $usage | to nuon }
"#,
        ),
    ]);
    let Some(live) = nus(&dir, "tool.nu", &["tasks", "build", "--release"], None) else {
        return;
    };
    assert_eq!(
        stdout(&live),
        "{cmd: [tasks, build], args: {}, flags: {release: true}}",
        "{live:?}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn generated_scripts_share_one_task_context_per_exported_call() {
    let dir = scripts(&[
        (
            "parent.nu",
            "#!/usr/bin/env nus\nwith-env {MISE_TASK_NAME: inner} { ./child.nu }\n",
        ),
        ("child.nu", "#!/usr/bin/env nus\n$mise.task.name\n"),
    ]);
    let vars = task_context("outer");
    let Some(live) = nus_with(&dir, "parent.nu", &[], None, &vars) else {
        return;
    };
    assert_eq!(stdout(&live), "outer", "{live:?}");
    generate_example(&dir, "parent.nu");
    let output = generated_module(
        &dir,
        &vars,
        "use example.nu; print (example); $env.MISE_TASK_NAME = 'another'; example",
    );
    assert_eq!(
        stdout(&output).lines().collect::<Vec<_>>(),
        ["outer", "another"]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn nested_mise_parameter_and_task_context_are_independent() {
    let dir = scripts(&[
        (
            "parent.nu",
            "#!/usr/bin/env nus\nwith-env {MISE_TASK_NAME: inner} { ./child.nu payload }\n",
        ),
        (
            "child.nu",
            "#!/usr/bin/env nus\n#USAGE arg \"<mise>\"\n[$usage.args.mise $mise.task.name] | to json --raw\n",
        ),
    ]);
    let vars = task_context("outer");
    let Some(live) = nus_with(&dir, "parent.nu", &[], None, &vars) else {
        return;
    };
    assert_eq!(stdout(&live), r#"["payload","outer"]"#, "{live:?}");
    generate_example(&dir, "parent.nu");
    let output = generated_module(&dir, &vars, "use example.nu; example");
    assert_eq!(stdout(&output), stdout(&live), "{output:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn capture_analysis_resolves_files_relative_to_the_caller() {
    for caller in ["run child.nu", "source child.nu"] {
        let dir = scripts(&[
            ("nested/main.nu", &format!("#!/usr/bin/env nus\n{caller}\n")),
            ("nested/child.nu", "#!/usr/bin/env nus\n$mise.task.name\n"),
            ("child.nu", "'wrong file'\n"),
        ]);
        let vars = task_context("sample");
        let Some(live) = nus_with(&dir, "nested/main.nu", &[], None, &vars) else {
            return;
        };
        assert_eq!(stdout(&live), "sample", "{live:?}");
        generate_example(&dir, "nested/main.nu");
        let output = generated_module(&dir, &vars, "use example.nu; example");
        assert_eq!(stdout(&output), stdout(&live), "{caller}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

fn generated_module(dir: &Path, vars: &[(&str, String)], code: &str) -> Output {
    // Resolve the project's pinned Nu before entering fixtures that deliberately
    // hide the user's Mise config. A shim there has no selected Nu version.
    static NU: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let out = Command::new("nu")
            .args(["-n", "-c", "$nu.current-exe"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        stdout(&out)
    });
    let exe = Path::new(env!("CARGO_BIN_EXE_nus")).parent().unwrap();
    let path = std::env::join_paths(
        std::iter::once(exe.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    Command::new(NU.as_str())
        .current_dir(dir)
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_TASK_FILE")
        .env_remove("MISE_TASK_DIR")
        .env_remove("MISE_TASK_COLOR")
        .env_remove("MISE_TASK_TIMINGS")
        .env_remove("MISE_TASK_MATRIX")
        .env_remove("MISE_TASK_LOCKS")
        .envs(vars.iter().map(|(k, v)| (*k, v)))
        .env("PATH", path)
        .args(["-n", "-c", code])
        .output()
        .unwrap()
}

#[test]
fn mise_binding_runtime_and_isolated_plan_agree() {
    let dir = scripts(&[
        ("mise-context", "error make {msg: 'unexpected script'}"),
        (
            "report.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<subject>"
#NUSAGE nusage-input ("record<x: int>")"event" framing="json" required=#true
def channel [] { $mise.vars.channel }
$"($mise.task.name) ($mise.project.root) (channel) ($usage.args.subject) ($in.x)"
"#,
        ),
        ("caller.nu", "#!/usr/bin/env nus\n./child.nu child\n"),
        (
            "child.nu",
            "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n$\"($mise.task.name) ($usage.args.who)\"\n",
        ),
        (
            "local.nu",
            "#!/usr/bin/env nus\nlet mise = 'local'\n$mise\n",
        ),
    ]);
    let vars = [
        (
            "NUS_MISE",
            r#"{"env":{},"vars":{},"mise_env":["work"]}"#.into(),
        ),
        (
            "NUS_MISE_VARS",
            r#"[["channel","preview"],["private","do-not-embed"]]"#.into(),
        ),
        ("MISE_TASK_NAME", "status".into()),
        ("MISE_PROJECT_ROOT", "/project".into()),
        ("MISE_GITHUB_TOKEN", "do-not-embed".into()),
    ];
    let input = r#"{"x":42}"#;
    let Some(live) = nus_with(&dir, "report.nu", &["007"], Some(input), &vars) else {
        return;
    };
    assert!(live.status.success(), "{live:?}");
    assert_eq!(stdout(&live), "status /project preview 007 42");
    let nested = nus_with(&dir, "caller.nu", &[], None, &vars).unwrap();
    assert_eq!(stdout(&nested), "status child", "{nested:?}");
    assert_eq!(stdout(&nus(&dir, "local.nu", &[], None).unwrap()), "local");
    // Generate under one task, then invoke the same module under another.
    for (script, module) in [
        ("report.nu", "reporter.nu"),
        ("caller.nu", "nested.nu"),
        ("local.nu", "standalone.nu"),
    ] {
        let generated = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(["generate", script, "--out", module])
            .envs(vars.iter().map(|(k, v)| (*k, v)))
            .output()
            .unwrap();
        assert!(generated.status.success(), "{generated:?}");
        let code = std::fs::read_to_string(dir.join(module)).unwrap();
        assert!(!code.contains("do-not-embed"), "{code}");
        if script == "local.nu" {
            assert!(!code.contains("mise-context"), "{code}");
        }
    }
    let generated = generated_module(
        &dir,
        &vars,
        r#"use reporter.nu; use nested.nu
{x: 42} | reporter '007' | print
$env.MISE_TASK_NAME = 'changed'
nested"#,
    );
    assert!(generated.status.success(), "{generated:?}");
    assert_eq!(
        stdout(&generated).lines().collect::<Vec<_>>(),
        [stdout(&live), "changed child".to_owned()]
    );
    let without_context = generated_module(&dir, &[], "use reporter.nu; {x: 42} | reporter '007'");
    assert!(!without_context.status.success(), "{without_context:?}");
    assert!(String::from_utf8_lossy(&without_context.stderr).contains("$mise"));
    let missing = nus(&dir, "report.nu", &["007"], Some(input)).unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("$mise"),
        "{missing:?}"
    );

    let script = dir.join("report.nu");
    nusage::check_script(&script, &[]).unwrap();
    let (line, _) = nusage::prelude(&script).unwrap();
    assert!(line.contains("let mise: record"));
    let context = serde_json::json!({
        "mise_env": ["work"], "vars": {"channel": "preview", "private": "do-not-embed"},
        "env": {"MISE_TASK_NAME": "status", "MISE_PROJECT_ROOT": "/project"}
    });
    let planned = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args([
            "plan",
            "--strict",
            "--input-json",
            input,
            "--context-json",
            &context.to_string(),
            "report.nu",
            "--",
            "007",
        ])
        .env("NUS_MISE", "must not be read")
        .env("NUS_MISE_VARS", "must not be read")
        .env("MISE_TASK_NAME", "unrelated")
        .env("PATH", &dir)
        .output()
        .unwrap();
    assert!(planned.status.success(), "{planned:?}");
    assert!(!stdout(&planned).contains("do-not-embed"));
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&planned.stdout).unwrap();
    assert_eq!(report.analysis.kind, nusage::AnalysisKind::Closed);
    assert!(
        report
            .static_audit
            .requirements
            .iter()
            .any(|r| r.capability == "task-context")
    );
    assert!(report.analysis.still_requires.is_empty());
    let replay = Command::new("nu")
        .args(["-n", "-c", &report.partial_eval.residual_script])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(stdout(&replay), stdout(&live), "{replay:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mise_binding_follows_the_dispatched_project_and_native_cache() {
    if Command::new("mise").arg("--version").output().is_err() {
        assert_ne!(
            std::env::var("CI").as_deref(),
            Ok("true"),
            "CI requires mise"
        );
        eprintln!("skipped: mise is not on PATH");
        return;
    }
    let dir = scripts(&[
        ("mise.toml", include_str!("mise/mise.toml")),
        ("shared.toml", include_str!("mise/shared.toml")),
        ("status.nu", include_str!("mise/status.nu")),
        (
            "agent/agy/mise.toml",
            include_str!("mise/agent/agy/mise.toml"),
        ),
        (
            "agent/agy/mise.preview.toml",
            include_str!("mise/agent/agy/mise.preview.toml"),
        ),
    ]);
    let child = dir.join("agent/agy");
    let path = std::env::join_paths(
        std::iter::once(
            Path::new(env!("CARGO_BIN_EXE_nus"))
                .parent()
                .unwrap()
                .to_owned(),
        )
        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = |project: &Path, task: &str, profile: &str, subject: &str, expected: &str| {
        let out = Command::new("mise")
            .current_dir(&dir)
            .env_clear()
            .envs(mise_isolated_env(&dir))
            .env("HOME", dir.join(".home"))
            .env("PATH", &path)
            .env("MISE_EXPERIMENTAL", "1")
            .env("MISE_OFFLINE", "1")
            .args([
                "-E",
                profile,
                "run",
                "-q",
                "--report-file",
                "run.json",
                task,
                subject,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{task}: {out:?}");
        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("run.json")).unwrap()).unwrap();
        assert_eq!(report["tasks"][0]["status"], expected, "{report}");
        let bytes = std::fs::read(project.join("status.json")).unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["task"], task);
        assert_eq!(result["project"], project.to_str().unwrap());
        assert_eq!(result["config"], project.to_str().unwrap());
        assert_eq!(result["workspace"], dir.to_str().unwrap());
        assert_eq!(result["profiles"], serde_json::json!([profile]));
        assert_eq!(result["runtime"], "system");
        assert_eq!(result["subject"], subject);
        result
    };
    assert_eq!(
        run(&dir, "//:status", "work", "007", "passed")["channel"],
        "stable"
    );
    let first = run(&child, "//agent/agy:status", "work", "007", "passed");
    assert_eq!(first["channel"], "experimental");
    assert!(first["usage_cli"].is_null());
    let preview = run(&child, "//agent/agy:status", "preview", "007", "passed");
    assert_eq!(preview["channel"], "preview");
    assert_eq!(preview["usage_cli"], "system");
    run(&child, "//agent/agy:status", "review", "007", "passed");
    run(&child, "//agent/agy:status", "review", "008", "passed");
    std::fs::remove_file(child.join("status.json")).unwrap();
    assert_eq!(
        run(&child, "//agent/agy:status", "work", "007", "cached"),
        first
    );

    // Replay the same file task with the known child inputs and no running Mise host.
    let script = dir.join("status.nu");
    nusage::check_script(&script, &[]).unwrap();
    let open = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&child)
        .env_clear()
        .env("PATH", &dir)
        .args(["plan", "--strict"])
        .arg(&script)
        .args(["--", "007"])
        .output()
        .unwrap();
    assert!(open.status.success(), "{open:?}");
    let open: nusage_nu::plan::PlanReport = serde_json::from_slice(&open.stdout).unwrap();
    assert_eq!(open.analysis.kind, nusage::AnalysisKind::Open);
    assert!(
        open.analysis
            .still_requires
            .iter()
            .any(|r| r.capability == "task-context")
    );
    let residual = &open.partial_eval.residual_script;
    assert!(residual.contains("$mise.task.name"), "{residual}");
    assert!(residual.contains("\"007\""), "{residual}");
    assert!(!residual.contains("$usage"), "{residual}");
    let context = serde_json::json!({
        "mise_env": ["work"],
        "tools": {"nu": {"version": "system"}},
        "vars": {"channel": "experimental"},
        "env": {
            "MISE_TASK_NAME": "//agent/agy:status",
            "MISE_CONFIG_ROOT": child,
            "MISE_PROJECT_ROOT": child,
            "MISE_MONOREPO_ROOT": dir
        }
    });
    let planned = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&child)
        .env_clear()
        .env("PATH", &dir)
        .args(["plan", "--strict", "--context-json", &context.to_string()])
        .arg(&script)
        .args(["--", "007"])
        .output()
        .unwrap();
    assert!(planned.status.success(), "{planned:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&planned.stdout).unwrap();
    assert_eq!(report.analysis.kind, nusage::AnalysisKind::Closed);
    let output = child.join("status.json");
    std::fs::remove_file(&output).unwrap();
    // Resolve Nu before entering the project so a PATH shim cannot reactivate Mise.
    let exe = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(exe.status.success(), "{exe:?}");
    let replay = Command::new(stdout(&exe))
        .current_dir(&child)
        .env_clear()
        .env("PATH", &dir)
        .args(["-n", "-c", &report.partial_eval.residual_script])
        .output()
        .unwrap();
    assert!(replay.status.success(), "{replay:?}");
    let replayed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
    assert_eq!(replayed, first);

    // The shared file is also an input when the child runs it.
    let revised = include_str!("mise/status.nu").replace("$mise.vars.channel", "'revised'");
    std::fs::write(script, revised).unwrap();
    assert_eq!(
        run(&child, "//agent/agy:status", "work", "007", "passed")["channel"],
        "revised"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn task_lookup_and_search_are_separate_and_offline_checks_do_not_execute_either() {
    if ["nu", "mise"]
        .iter()
        .any(|tool| Command::new(tool).arg("--version").output().is_err())
    {
        assert!(std::env::var("CI").as_deref() != Ok("true"));
        return;
    }
    let dir = scripts(&[
        ("mise.toml", "[tasks.\"demo:item\"]\nfile=\"items.nu\"\n"),
        (
            "items.nu",
            r#"#!/usr/bin/env nus
export def lookup [id: string]: nothing -> record<id: string, title: string, attrs: record<rank: int>> {
  $id | save --raw --append lookup-marker
  if $id == 'bad' { error make {msg: 'unknown item'} }
  if $id == 'wrong' { return {id: 'changed', title: 'stale', attrs: {rank: 1}} }
  if $id == 'malformed' { return ({id: $id, title: 'valid', attrs: {rank:'old'}} | to nuon | from nuon) }
  {id: $id, title: 'valid', attrs: {rank: 1}}
}
export def search [prefix: string]: nothing -> list<record<id: string, title: string>> {
  $prefix | save --raw --append search-marker
  if $prefix == 'invalid' { return ([{id: 'one', title: 'ok'} {id: 'two', title: 2}] | to nuon | from nuon) }
  [{id: 'page', title: $prefix}]
}
"#,
        ),
        (
            "select.nu",
            r#"#!/usr/bin/env nus
#USAGE arg (demo:item)"[item]..."
#USAGE flag (demo:item)"--also <item>"
def main [usage] {
  "ran" | save --raw --append handler-marker
  $usage | to json -r
}
"#,
        ),
    ]);
    let env = mise_isolated_env(&dir);
    let ctx =
        serde_json::json!({"task_types":{"demo:item":{"module":dir.join("items.nu")}}}).to_string();
    let invoke = |cmd: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .envs(env.iter().map(|(k, v)| (*k, v)))
            .args([cmd, "--context-json", &ctx])
            .args(args)
            .output()
            .unwrap()
    };
    let report = |args: &[&str]| {
        let out = invoke("explain", args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let valid = report(&["select.nu"]);
    assert_eq!(valid["valid"], true, "{valid}");
    let pending = report(&["select.nu", "--", "a", "a", "b"]);
    assert!(
        pending["valid"].is_null() && pending["usage"].is_null(),
        "{pending}"
    );
    assert!(
        pending["pending"].to_string().contains("$usage.args.item"),
        "{pending}"
    );
    for cmd in ["check", "model", "prelude"] {
        let out = invoke(cmd, &["select.nu"]);
        assert!(out.status.success(), "{cmd}: {out:?}");
    }
    let plan = invoke("plan", &["--strict", "select.nu", "--", "a"]);
    assert_eq!(plan.status.code(), Some(1), "{plan:?}");
    assert!(
        stdout(&plan).contains("requires a live provider"),
        "{plan:?}"
    );
    let replay = invoke(
        "plan",
        &[
            "--strict",
            "--args-json",
            r#"{"args":{"item":[{"id":"a","title":"saved","attrs":{"rank":1}}]}}"#,
            "select.nu",
        ],
    );
    assert_eq!(replay.status.code(), Some(1), "{replay:?}");
    assert!(
        stdout(&replay).contains("requires a live provider"),
        "{replay:?}"
    );
    for file in ["lookup-marker", "search-marker", "handler-marker"] {
        assert!(!dir.join(file).exists(), "{file}");
    }

    let suggestions = invoke("search", &["demo:item", "two words"]);
    assert!(suggestions.status.success(), "{suggestions:?}");
    assert!(stdout(&suggestions).contains("page"), "{suggestions:?}");
    assert!(!dir.join("lookup-marker").exists());
    let selected = nus_with(
        &dir,
        "select.nu",
        &["a", "a", "b", "--also", "b"],
        None,
        &env,
    )
    .unwrap();
    assert!(selected.status.success(), "{selected:?}");
    let values: serde_json::Value = serde_json::from_slice(&selected.stdout).unwrap();
    let ids = values["args"]["item"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["a", "a", "b"]);
    assert_eq!(values["flags"]["also"]["id"], "b");
    assert_eq!(
        std::fs::read_to_string(dir.join("lookup-marker")).unwrap(),
        "ab"
    );
    for id in ["bad", "wrong", "malformed"] {
        let refused = nus_with(&dir, "select.nu", &[id], None, &env).unwrap();
        assert!(!refused.status.success(), "{refused:?}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("handler-marker")).unwrap(),
        "ran"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("search-marker")).unwrap(),
        "two words"
    );
    let invalid = invoke("search", &["demo:item", "invalid"]);
    assert!(!invalid.status.success(), "{invalid:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn provider_metadata_cannot_substitute_for_a_callable_export() {
    let dir = scripts(&[(
        "typed.nu",
        "#!/usr/bin/env nus\n#USAGE arg (demo:item)\"<item>\"\n$usage\n",
    )]);
    let module = dir.join("items.nu");
    let test = |src: &str, output: &str| {
        std::fs::write(&module, src).unwrap();
        let ctx =
            serde_json::json!({"task_types":{"demo:item":{"module":module,"return_type":output}}})
                .to_string();
        let check = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(["check", "--context-json", &ctx, "typed.nu"])
            .output()
            .unwrap();
        assert!(!check.status.success(), "{src}: {check:?}");
        assert!(
            String::from_utf8_lossy(&check.stderr).contains("demo:item"),
            "{check:?}"
        );
    };
    for bad in [
        "def parse [id: string]: nothing -> string { $id }",
        "export def parse [id: int]: nothing -> string { 'a' }",
        "export def parse [id: string] { $id }",
        "export def parse [id: string]: nothing -> int { 1 }",
        "export def lookup [id: string]: nothing -> string { $id }",
        "export def parse [id: string]: nothing -> string { $id }\nexport def search [q: string]: nothing -> list<string> { [$q] }",
    ] {
        test(bad, "string");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn task_lookup_shares_results_across_clause_rows_flags_and_generated_calls() {
    if ["nu", "mise"]
        .iter()
        .any(|tool| Command::new(tool).arg("--version").output().is_err())
    {
        assert!(std::env::var("CI").as_deref() != Ok("true"));
        return;
    }
    let dir = scripts(&[
        ("mise.toml", "[tasks.\"demo:item\"]\nfile=\"items.nu\"\n"),
        (
            "items.nu",
            r#"#!/usr/bin/env nus
export def lookup [id: string]: nothing -> record<id: string, title: string> {
  $id | save --raw --append lookup-marker
  if $id == 'bad' { error make {msg: 'unknown item'} }
  {id: $id, title: $"item ($id)"}
}
"#,
        ),
        (
            "select.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (demo:item)"--also <item>"
#USAGE clause "lo-ras" {
#USAGE     arg (demo:item)"<lora>"
#USAGE     flag (float)"--strength <strength>" default="1.0"
#USAGE }
"ran" | save --raw --append handler-marker
$usage | to json -r
"#,
        ),
        (
            "caller.nu",
            r#"#!/usr/bin/env nus
./select.nu [{args: {lora: a}} {args: {lora: a}, flags: {strength: 0.6}} {args: {lora: b}, flags: {strength: 0.8}}] --also a
"#,
        ),
    ]);
    let vars = mise_isolated_env(&dir);
    let ctx =
        serde_json::json!({"task_types":{"demo:item":{"module":dir.join("items.nu")}}}).to_string();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .envs(vars.iter().map(|(k, v)| (*k, v)))
            .args(args)
            .output()
            .unwrap()
    };
    let report = run(&[
        "explain",
        "--context-json",
        &ctx,
        "select.nu",
        "--",
        "a",
        "a",
        "b",
    ]);
    assert!(report.status.success(), "{report:?}");
    let pending: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert!(
        pending["valid"].is_null() && pending["usage"].is_null(),
        "{pending}"
    );
    assert!(
        pending["pending"]
            .to_string()
            .contains("clauses.lo_ras.2.args.lora"),
        "{pending}"
    );
    let prelude = run(&["prelude", "--context-json", &ctx, "caller.nu"]);
    assert!(prelude.status.success(), "{prelude:?}");
    assert_eq!(stdout(&prelude).lines().count(), 1, "{prelude:?}");
    let generation = run(&["generate", "select.nu", "--out", "example.nu"]);
    assert!(generation.status.success(), "{generation:?}");
    let lookups = dir.join("lookup-marker");
    let effects = dir.join("handler-marker");
    assert!(!lookups.exists() && !effects.exists());
    let live = run(&[
        "select.nu",
        "--also",
        "a",
        "a",
        "--strength",
        "0.6",
        "a",
        "--strength",
        "0.8",
        "b",
    ]);
    assert!(live.status.success(), "{live:?}");
    let record: serde_json::Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(record["flags"]["also"]["id"], "a", "{record}");
    let rows = record["clauses"]["lo_ras"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (row, (id, weight)) in rows.iter().zip([("a", 1.0), ("a", 0.6), ("b", 0.8)]) {
        assert_eq!(row["args"]["lora"]["id"], id);
        assert_eq!(row["args"]["lora"]["title"], format!("item {id}"));
        assert_eq!(row["flags"]["strength"], weight);
    }
    let generated =
        |input: &str| generated_module(&dir, &vars, &format!("use example.nu; example {input}"));
    let shim = generated(
        "[{args: {lora: a}} {args: {lora: a}, flags: {strength: 0.6}} {args: {lora: b}, flags: {strength: 0.8}}] --also a",
    );
    for output in [shim, run(&["caller.nu"])] {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
            record
        );
    }
    assert_eq!(std::fs::read_to_string(&lookups).unwrap(), "ababab");
    let malformed = generated("[{args: {lora: a}} {args: {lora: {id: b, title: forged}}}]");
    assert!(!malformed.status.success(), "{malformed:?}");
    assert_eq!(std::fs::read_to_string(&lookups).unwrap(), "ababab");
    let missing = generated("[{args: {lora: a}} {args: {lora: bad}}]");
    assert!(!missing.status.success(), "{missing:?}");
    assert_eq!(std::fs::read_to_string(&effects).unwrap(), "ranranran");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn module_scripts_mise_extends_and_task_type_annotations_work_end_to_end() {
    if Command::new("mise").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI runs Mise integration tests, and mise is not on PATH"
        );
        eprintln!("skipped: mise is not on PATH");
        return;
    }
    let dir = scripts(&[
        ("mise.toml", ""),
        (
            ".config/mise/conf.d/core.toml",
            r#"
[task_templates.resource]
tags = ["node"]
usage = """
arg "<name>"
flag "--assert"
output (nothing)"assert" select="--assert"
"""

[task_templates.change]
tags = ["node"]
file = ".config/mise/lib/change.nu"
usage = """
arg "<id>"
flag "--assert"
"""

[tasks."demo:item"]
extends = "change"
usage = """
output ("record<kind: string, id: string>")"nuon" default=#true
"""
"#,
        ),
        (
            ".config/mise/lib/change.nu",
            r#"#!/usr/bin/env nus
export def parse [kind: string, raw: string]: nothing -> record<kind: string, id: string> {
  if ($raw | str starts-with "BAD") { error make --unspanned {msg: $"unknown ($kind): ($raw)"} }
  {kind: $kind, id: $raw}
}
export def render [node: record<kind: string, id: string>]: nothing -> string {
  $"\(($node.kind) ($node.id)\)"
}
def main [usage] { $usage }
"#,
        ),
        (
            ".config/mise/tasks/env/bin.nu",
            r#"#!/usr/bin/env nus
#MISE extends="resource"
#USAGE output (path)"nuon" default=#true

export def parse [raw: string]: nothing -> path {
  let found = (which $raw)
  if ($found | is-empty) { error make --unspanned {msg: $"executable not found: ($raw)"} }
  $found.0.path
}

export def render [p: path]: nothing -> string {
  $p | path basename
}

export def choices [prefix: string = ""]: nothing -> list<string> {
  ["nu"] | where {|x| $x | str starts-with $prefix }
}

def main [usage] {
  let resolved = (parse $usage.args.name)
  if not $usage.flags.assert { $resolved }
}
"#,
        ),
        (
            ".config/mise/tasks/app/open.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (env:bin)"--bin <name>" default="nu"
#USAGE flag ("oneof<demo:item, env:bin>")"--target <ref>"

def main [usage] {
  {bin_exists: ($usage.flags.bin | path exists), target: $usage.flags.target} | to nuon
}
"#,
        ),
    ]);
    let mise_env = mise_isolated_env(&dir);

    // 0. Untrusted Mise config must NOT be bypassed by private TOML discovery.
    // Require explicit trust even when Mise detects CI or inherits MISE_YES.
    let mut untrusted_env = mise_env.clone();
    untrusted_env.extend([
        ("MISE_PARANOID", "true".into()),
        ("MISE_TRUSTED_CONFIG_PATHS", String::new()),
    ]);
    let Some(untrusted) = nus_with(
        &dir,
        ".config/mise/tasks/env/bin.nu",
        &["nu"],
        None,
        &untrusted_env,
    ) else {
        return;
    };
    assert!(
        !untrusted.status.success(),
        "untrusted Mise workspace must fail through native Mise, got: {untrusted:?}"
    );
    let untrusted_err = String::from_utf8_lossy(&untrusted.stderr);
    assert!(
        untrusted_err.contains("not trusted"),
        "expected native Mise trust diagnostic, got: {untrusted_err}"
    );

    // 1. `#MISE extends="resource"` + `def main [usage]`: bare call resolves `nu`, `--assert` succeeds silently.
    let bin_ok = nus_with(
        &dir,
        ".config/mise/tasks/env/bin.nu",
        &["nu"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(bin_ok.status.success(), "{bin_ok:?}");
    assert!(stdout(&bin_ok).contains("nu"), "{bin_ok:?}");

    let bin_assert = nus_with(
        &dir,
        ".config/mise/tasks/env/bin.nu",
        &["nu", "--assert"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(bin_assert.status.success(), "{bin_assert:?}");
    assert_eq!(stdout(&bin_assert), "");

    // 2. Task-backed KDL type `(env:bin)` and union `oneof<demo:item, env:bin>` resolve in-process via native Mise.
    let open_ok = nus_with(
        &dir,
        ".config/mise/tasks/app/open.nu",
        &["--target", "ITEM-1"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(open_ok.status.success(), "{open_ok:?}");
    assert_eq!(
        stdout(&open_ok),
        "{bin_exists: true, target: {kind: \"demo:item\", id: \"ITEM-1\"}}"
    );

    // 3. Invalid `(env:bin)` fails before `open.nu` runs.
    let open_bad = nus_with(
        &dir,
        ".config/mise/tasks/app/open.nu",
        &["--bin", "definitely-not-a-real-binary-xyz"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(!open_bad.status.success(), "{open_bad:?}");
    let stderr = String::from_utf8_lossy(&open_bad.stderr);
    assert!(stderr.contains("executable not found"), "{stderr}");

    // 4. `nus prelude` types `$usage.flags.bin` as `path` and `$usage.flags.target` as `oneof<...>`.
    let mut prelude_cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    prelude_cmd
        .args([
            "prelude",
            "--context-json",
            &serde_json::json!({"task_types":{
                "env:bin":{"module":dir.join(".config/mise/tasks/env/bin.nu")},
                "demo:item":{"module":dir.join(".config/mise/lib/change.nu")}
            }})
            .to_string(),
            &dir.join(".config/mise/tasks/app/open.nu").to_string_lossy(),
        ])
        .envs(mise_env.iter().map(|(k, v)| (*k, v)));
    let prelude = prelude_cmd.output().unwrap();
    assert!(prelude.status.success(), "{prelude:?}");
    let prelude_line = stdout(&prelude);
    assert!(prelude_line.contains("bin: path"), "{prelude_line}");
    assert!(
        prelude_line.contains("record<kind: string, id: string>"),
        "{prelude_line}"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mise_active_vs_inactive_fragments_unavailable_mise_and_explicit_context() {
    if Command::new("mise").arg("--version").output().is_err()
        || Command::new("nu").arg("--version").output().is_err()
    {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI requires both mise and nu on PATH"
        );
        return;
    }
    let dir = scripts(&[
        (
            "mise.toml",
            r#"
[task_templates.change]
file = ".config/mise/lib/change.nu"
"#,
        ),
        (
            "mise.demo.toml",
            r#"
[task_templates.demo_tpl]
usage = """
flag (int)"--count <n>" default="3"
"""

[tasks."demo:only"]
extends = "change"
"#,
        ),
        (
            ".config/mise/lib/change.nu",
            r#"#!/usr/bin/env nus
export def parse [kind: string, raw: string]: nothing -> record<kind: string, id: string> {
  {kind: $kind, id: $raw}
}
def main [usage] { $usage }
"#,
        ),
        (
            ".config/mise/tasks/env/demo.nu",
            r#"#!/usr/bin/env nus
#MISE extends="demo_tpl"
#USAGE arg "<name>"
def main [usage] { {name: $usage.args.name, count: $usage.flags.count} | to nuon }
"#,
        ),
        (
            ".config/mise/tasks/app/use_demo.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (demo:only)"--item <id>" default="X-1"
def main [usage] { $usage.flags.item | to nuon }
"#,
        ),
        (
            "standalone.nu",
            r#"#!/usr/bin/env nus
#USAGE arg (int)"<n>"
def main [usage] { $usage.args.n + 1 }
"#,
        ),
    ]);

    let base_env = mise_isolated_env(&dir);
    let mut demo_env = base_env.clone();
    demo_env.push(("MISE_ENV", "demo".into()));

    // 1. Inactive `mise.demo.toml` (MISE_ENV unset): both `#MISE extends="demo_tpl"` and `(demo:only)` fail closed.
    let mut inactive_extends = Command::new(env!("CARGO_BIN_EXE_nus"));
    inactive_extends
        .arg(dir.join(".config/mise/tasks/env/demo.nu"))
        .arg("alpha")
        .env_remove("MISE_ENV")
        .envs(base_env.iter().map(|(k, v)| (*k, v)));
    let out = inactive_extends.output().unwrap();
    assert!(
        !out.status.success(),
        "inactive template must fail: {out:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("demo_tpl") && err.contains("not found"),
        "expected native Mise inactive-template diagnostic, got: {err}"
    );

    let mut inactive_task_type = Command::new(env!("CARGO_BIN_EXE_nus"));
    inactive_task_type
        .arg(dir.join(".config/mise/tasks/app/use_demo.nu"))
        .env_remove("MISE_ENV")
        .envs(base_env.iter().map(|(k, v)| (*k, v)));
    let out = inactive_task_type.output().unwrap();
    assert!(
        !out.status.success(),
        "inactive task type must fail: {out:?}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("demo:only"),
        "expected diagnostic naming `demo:only`, got: {err}"
    );

    // 2. Active `MISE_ENV=demo`: both `#MISE extends="demo_tpl"` (preserving KDL `(int)` type!) and `(demo:only)` succeed.
    let active_extends = nus_with(
        &dir,
        ".config/mise/tasks/env/demo.nu",
        &["alpha"],
        None,
        &demo_env,
    )
    .unwrap();
    assert!(active_extends.status.success(), "{active_extends:?}");
    assert_eq!(stdout(&active_extends), "{name: alpha, count: 3}");

    let active_task_type = nus_with(
        &dir,
        ".config/mise/tasks/app/use_demo.nu",
        &["--item", "D-7"],
        None,
        &demo_env,
    )
    .unwrap();
    assert!(active_task_type.status.success(), "{active_task_type:?}");
    assert_eq!(
        stdout(&active_task_type),
        "{kind: \"demo:only\", id: \"D-7\"}"
    );

    // 3. Unavailable `mise` on PATH: standalone script succeeds; Mise-dependent scripts fail with explicit diagnostics.
    let nu_bin = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    let nu_path = PathBuf::from(String::from_utf8_lossy(&nu_bin.stdout).trim());
    let no_mise_bin = dir.join(".no-mise-bin");
    std::fs::create_dir_all(&no_mise_bin).unwrap();
    std::os::unix::fs::symlink(&nu_path, no_mise_bin.join("nu")).unwrap();
    let no_mise_path = no_mise_bin.to_string_lossy().into_owned();

    let standalone_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg(dir.join("standalone.nu"))
        .arg("41")
        .env("PATH", &no_mise_path)
        .output()
        .unwrap();
    assert!(
        standalone_ok.status.success(),
        "standalone script must not need mise on PATH: {standalone_ok:?}"
    );
    assert_eq!(stdout(&standalone_ok), "42");

    let no_mise_extends = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "prelude",
            &dir.join(".config/mise/tasks/env/demo.nu").to_string_lossy(),
        ])
        .env("PATH", &no_mise_path)
        .output()
        .unwrap();
    assert!(!no_mise_extends.status.success(), "{no_mise_extends:?}");
    let err = String::from_utf8_lossy(&no_mise_extends.stderr);
    assert!(
        err.contains("demo_tpl") && err.contains("mise"),
        "expected unavailable-mise diagnostic for #MISE extends, got: {err}"
    );

    let no_mise_task_type = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "prelude",
            &dir.join(".config/mise/tasks/app/use_demo.nu")
                .to_string_lossy(),
        ])
        .env("PATH", &no_mise_path)
        .output()
        .unwrap();
    assert!(!no_mise_task_type.status.success(), "{no_mise_task_type:?}");
    let err = String::from_utf8_lossy(&no_mise_task_type.stderr);
    assert!(
        err.contains("demo:only") && err.contains("mise"),
        "expected unavailable-mise diagnostic for task type, got: {err}"
    );

    // 4. Explicit supplied facts (`SpecContext`) resolve both `#MISE extends` and `(demo:only)` without invoking Mise.
    let mut spec_ctx = nusage::SpecContext::default();
    spec_ctx.templates.insert(
        "demo_tpl".into(),
        nusage::SuppliedTemplate {
            usage: "flag (int)\"--count <n>\" default=\"9\"\n".into(),
            source_dir: Some(dir.clone()),
        },
    );
    spec_ctx.task_types.insert(
        "demo:only".into(),
        nusage::SuppliedTaskType {
            module: dir.join(".config/mise/lib/change.nu"),
            return_type: None,
            kind_arg: None,
        },
    );
    let parsed = nusage::parse_with_context(
        &dir.join(".config/mise/tasks/env/demo.nu"),
        &["beta".into()],
        Some(&spec_ctx),
    )
    .unwrap();
    match parsed {
        nusage::Parsed::Record(val) => {
            assert_eq!(
                nusage_nu::nuon(&val),
                "{cmd: [], args: {name: beta}, flags: {count: 9}}"
            );
        }
        _ => panic!("expected Parsed::Record"),
    }
    nusage::check_script_with_context(
        &dir.join(".config/mise/tasks/app/use_demo.nu"),
        &[],
        Some(&[]),
        Some(&spec_ctx),
    )
    .unwrap();

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mise_task_dir_different_from_config_root_and_inherited_includes() {
    if Command::new("mise").arg("--version").output().is_err()
        || Command::new("nu").arg("--version").output().is_err()
    {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI requires both mise and nu on PATH"
        );
        return;
    }
    let dir = scripts(&[
        (
            "mise.toml",
            r#"
[task_templates.tpl_inc]
usage = """
include file="../../conf.d/inc.kdl"
"""

[task_templates.tpl_tera]
usage = """
include file="{{config_root}}/.config/mise/conf.d/inc.kdl"
"""

[task_templates.change_in_sub]
file = ".config/mise/lib/change.nu"
dir = "sub"

[tasks."demo:sub_item"]
extends = "change_in_sub"
"#,
        ),
        (
            ".config/mise/conf.d/inc.kdl",
            "flag (int)\"--inc-n <n>\" default=\"7\"\n",
        ),
        (
            ".config/mise/lib/change.nu",
            r#"#!/usr/bin/env nus
export def parse [kind: string, raw: string]: nothing -> record<kind: string, id: string> {
  {kind: $kind, id: $raw}
}
def main [usage] { $usage }
"#,
        ),
        // Decoy files inside working directory `sub/` to prove `task.dir` is never confused with `config_root` or `spec_dir`.
        (
            "sub/.config/mise/conf.d/inc.kdl",
            "flag (int)\"--inc-n <n>\" default=\"999\"\n",
        ),
        (
            "sub/.config/mise/lib/change.nu",
            r#"#!/usr/bin/env nus
export def parse [kind: string, raw: string]: nothing -> record<kind: string, id: string> {
  {kind: "DECOY", id: $raw}
}
def main [usage] { $usage }
"#,
        ),
        (
            ".config/mise/tasks/env/rel_inc.nu",
            r#"#!/usr/bin/env nus
#MISE extends="tpl_inc"
#MISE dir="sub"
#USAGE arg "<name>"
def main [usage] { {name: $usage.args.name, inc_n: $usage.flags.inc_n, ty: ($usage.flags.inc_n | describe)} | to nuon }
"#,
        ),
        (
            ".config/mise/tasks/env/tera_inc.nu",
            r#"#!/usr/bin/env nus
#MISE extends="tpl_tera"
#MISE dir="sub"
#USAGE arg "<name>"
def main [usage] { {name: $usage.args.name, inc_n: $usage.flags.inc_n} | to nuon }
"#,
        ),
        (
            ".config/mise/tasks/app/use_sub_item.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (demo:sub_item)"--item <id>" default="S-1"
def main [usage] { $usage.flags.item | to nuon }
"#,
        ),
    ]);
    let mise_env = mise_isolated_env(&dir);

    // 1. Inherited relative `include` with `#MISE dir="sub"` resolves relative to the script's directory
    //    (matching native Mise, never `task.dir`), preserving KDL `(int)` type annotation.
    let rel_ok = nus_with(
        &dir,
        ".config/mise/tasks/env/rel_inc.nu",
        &["alpha"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(rel_ok.status.success(), "{rel_ok:?}");
    assert_eq!(stdout(&rel_ok), "{name: alpha, inc_n: 7, ty: int}");
    let rel_prelude = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "prelude",
            "--context-json",
            &serde_json::json!({"templates":{"tpl_inc":{
                "usage":"include file=\"../../conf.d/inc.kdl\"",
                "source_dir":dir.join(".config/mise/tasks/env")
            }}})
            .to_string(),
            &dir.join(".config/mise/tasks/env/rel_inc.nu")
                .to_string_lossy(),
        ])
        .envs(mise_env.iter().map(|(k, v)| (*k, v)))
        .output()
        .unwrap();
    assert!(rel_prelude.status.success(), "{rel_prelude:?}");
    assert!(
        stdout(&rel_prelude).contains("inc_n: int"),
        "{}",
        stdout(&rel_prelude)
    );

    // 2. Unexpanded `{{config_root}}` in `[task_templates.tpl_tera].usage` is NOT locally expanded
    //    (especially never substituted with `task.dir` = `sub/`!): fails closed with a diagnostic.
    let tera_fail = nus_with(
        &dir,
        ".config/mise/tasks/env/tera_inc.nu",
        &["alpha"],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(
        !tera_fail.status.success(),
        "unexpanded Tera in template usage must fail closed instead of locally expanding config_root: {tera_fail:?}"
    );
    let tera_err = String::from_utf8_lossy(&tera_fail.stderr);
    assert!(
        tera_err.contains("unexpanded Tera") && tera_err.contains("templates"),
        "expected explicit unexpanded-Tera diagnostic, got: {tera_err}"
    );

    // Valid control: explicit resolved `templates` facts resolve `tera_inc.nu` cleanly with KDL `(int)` preserved.
    let mut explicit_ctx = nusage::SpecContext::default();
    explicit_ctx.templates.insert(
        "tpl_tera".into(),
        nusage::SuppliedTemplate {
            usage: format!(
                "include file={:?}\n",
                dir.join(".config/mise/conf.d/inc.kdl").to_string_lossy()
            ),
            source_dir: Some(dir.clone()),
        },
    );
    match nusage::parse_with_context(
        &dir.join(".config/mise/tasks/env/tera_inc.nu"),
        &["alpha".into()],
        Some(&explicit_ctx),
    )
    .unwrap()
    {
        nusage::Parsed::Record(val) => {
            assert_eq!(
                nusage_nu::nuon(&val),
                "{cmd: [], args: {name: alpha}, flags: {inc_n: 7}}"
            );
        }
        _ => panic!("expected Parsed::Record"),
    }

    // The source config identifies the project. The execution dir contains a decoy.
    let item = nus_with(
        &dir,
        ".config/mise/tasks/app/use_sub_item.nu",
        &[],
        None,
        &mise_env,
    )
    .unwrap();
    assert!(item.status.success(), "{item:?}");
    assert_eq!(stdout(&item), r#"{kind: "demo:sub_item", id: "S-1"}"#);

    // Valid control: explicit `task_types` resolves `use_sub_item.nu` cleanly against the real module.
    explicit_ctx.task_types.insert(
        "demo:sub_item".into(),
        nusage::SuppliedTaskType {
            module: dir.join(".config/mise/lib/change.nu"),
            return_type: None,
            kind_arg: None,
        },
    );
    nusage::check_script_with_context(
        &dir.join(".config/mise/tasks/app/use_sub_item.nu"),
        &[],
        Some(&[]),
        Some(&explicit_ctx),
    )
    .unwrap();

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn script_output_schema_validates_runtime_outputs_and_shim_generation() {
    let schema = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "required": ["verdict", "score"],
  "additionalProperties": false,
  "properties": {
    "verdict": {"enum": ["pass", "escalate", "fail"]},
    "score": {"type": "number", "minimum": 0, "maximum": 1}
  }
}"#;
    let dir = scripts(&[
        ("report.schema.json", schema),
        (
            "audit.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--verdict <v>" default="pass"
#USAGE flag "--score <n>" default="0.9"
#USAGE flag "--as-record"
#USAGE output "json" framing="json" default=#true {
#USAGE   schema file="report.schema.json"
#USAGE }
let rec = {verdict: $usage.flags.verdict, score: ($usage.flags.score | into float)}
if $usage.flags.as_record {
  $rec
} else {
  $rec | to json --raw
}
"#,
        ),
        (
            "dual.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--json"
#USAGE flag "--bad"
#USAGE output "human" default=#true
#USAGE output "json" framing="json" select="--json" {
#USAGE   schema file="report.schema.json"
#USAGE }
if $usage.flags.json {
  if $usage.flags.bad {
    {verdict: "bogus", score: 2.0} | to json --raw
  } else {
    {verdict: "escalate", score: 0.55} | to json --raw
  }
} else {
  "human summary"
}
"#,
        ),
    ]);

    // 1. Valid JSON string output passes runtime schema validation.
    let Some(ok_json) = nus(&dir, "audit.nu", &[], None) else {
        return;
    };
    assert!(ok_json.status.success(), "{ok_json:?}");
    assert_eq!(stdout(&ok_json), r#"{"verdict":"pass","score":0.9}"#);

    // 2. Valid native Nushell record return value also passes runtime validation.
    let ok_rec = nus(&dir, "audit.nu", &["--as-record"], None).unwrap();
    assert!(ok_rec.status.success(), "{ok_rec:?}");

    // 3. Invalid enum / out-of-range float fails runtime schema validation.
    let bad_val = nus(
        &dir,
        "audit.nu",
        &["--verdict", "maybe", "--score", "1.5"],
        None,
    )
    .unwrap();
    assert!(!bad_val.status.success(), "{bad_val:?}");
    let bad_err = String::from_utf8_lossy(&bad_val.stderr);
    assert!(
        bad_err.contains("output does not match declared schema"),
        "{bad_err}"
    );

    // 4. Selectable `--json` output: human mode is unvalidated, `--json` validates.
    let human = nus(&dir, "dual.nu", &[], None).unwrap();
    assert!(human.status.success(), "{human:?}");
    assert_eq!(stdout(&human), "human summary");

    let dual_ok = nus(&dir, "dual.nu", &["--json"], None).unwrap();
    assert!(dual_ok.status.success(), "{dual_ok:?}");
    assert_eq!(stdout(&dual_ok), r#"{"verdict":"escalate","score":0.55}"#);

    let dual_bad = nus(&dir, "dual.nu", &["--json", "--bad"], None).unwrap();
    assert!(!dual_bad.status.success(), "{dual_bad:?}");
    let dual_err = String::from_utf8_lossy(&dual_bad.stderr);
    assert!(
        dual_err.contains("output does not match declared schema"),
        "{dual_err}"
    );

    // 5. `nus validate <script.nu> -` resolves the schema directly from the script header.
    let mut val_cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    val_cmd
        .args(["validate", dir.join("audit.nu").to_str().unwrap(), "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = val_cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"verdict":"pass","score":0.8}"#)
        .unwrap();
    let val_ok = child.wait_with_output().unwrap();
    assert!(val_ok.status.success(), "{val_ok:?}");

    // 6. `nus generate` produces a conforming shim typed from the JSON Schema and preserves `--json`.
    let generated = nusage::generate(&dir.join("audit.nu"), None).unwrap();
    assert!(
        generated.contains("nothing -> record<verdict: string, score: number>"),
        "{generated}"
    );
    let dual_generated = nusage::generate(&dir.join("dual.nu"), None).unwrap();
    assert!(dual_generated.contains("--json"), "{dual_generated}");

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn merge_kdl_cannot_be_shadowed_by_a_file_and_writes_only_on_success() {
    let dir = scripts(&[
        ("merge-kdl", "error make {msg: 'unexpected script'}"),
        ("base", "cmd show\n"),
        ("left", "cmd show\ncomplete foo run=\"a\"\n"),
        ("right", "cmd show\ncomplete bar run=\"b\"\n"),
        ("conflict", "cmd show\ncomplete foo run=\"c\"\n"),
        ("out", "original"),
    ]);
    let merge = |right: &str| {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args(["merge-kdl", "base", "left", right, "--out", "out"])
            .output()
            .unwrap()
    };
    for right in ["conflict", "missing"] {
        assert!(!merge(right).status.success());
        assert_eq!(
            std::fs::read_to_string(dir.join("out")).unwrap(),
            "original"
        );
    }
    let output = merge("right");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("out")).unwrap(),
        "cmd show\ncomplete foo run=\"a\"\ncomplete bar run=\"b\"\n"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn binary_completions_travel_with_the_module_and_include_overlays() {
    for tool in ["nu", "usage"] {
        if Command::new(tool).arg("--version").output().is_err() {
            assert!(std::env::var_os("CI").is_none(), "{tool} is required in CI");
            return;
        }
    }
    let dir = scripts(&[
        (
            "src/tool.usage.kdl",
            r#"name tool
bin tool
nusage-effect "read"
cmd show {
    arg "[name]"
    flag "--config <path>" require_equals=#true
    flag "--in <workspace>" require_equals=#true
    flag "--remote <repo>" var=#true
    flag "--state <state>" var=#true { choices stopped running }
}
"#,
        ),
        (
            "src/tool.overlay.kdl",
            r#"cmd show {
    complete name run="test {{ words[3] | shell_quote }} = 'two words' && echo 'one:First item'" descriptions=#true
    complete repo run="echo origin"
    complete workspace run="echo academy"
}
"#,
        ),
    ]);
    let generate = || {
        Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(&dir)
            .args([
                "generate",
                "src/tool.usage.kdl",
                "--overlay",
                "src/tool.overlay.kdl",
                "--out",
                "stage/tool.nu",
            ])
            .output()
            .unwrap()
    };
    std::fs::create_dir(dir.join("stage")).unwrap();
    let sidecar = dir.join("stage/tool.completions.kdl");
    std::fs::write(&sidecar, "handwritten").unwrap();
    assert!(!generate().status.success());
    assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "handwritten");
    std::fs::remove_file(&sidecar).unwrap();
    for _ in 0..2 {
        let output = generate();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let spec = std::fs::read_to_string(&sidecar).unwrap();
    assert!(!spec.contains("nusage-effect"));
    assert!(spec.contains("complete name"));
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    std::fs::rename(dir.join("stage"), dir.join("installed")).unwrap();

    let line = "tool show --remote [é, or";
    let output = Command::new("nu")
        .current_dir(&dir)
        .args([
            "-n",
            "-c",
            &format!(
                r#"
            use installed/tool.nu *
            let name = 'tool show --config "two words" o' | commandline complete --detailed | first
            let attached = 'tool show --config="two words" o' | commandline complete --detailed | first
            let remote = "{line}" | commandline complete --detailed | first
            let workspace = 'tool show --config "two words" --in_ ac' | commandline complete --detailed | first
            let state = 'tool show --state=[stopped ru' | commandline complete --detailed | first
            [$name.value $name.description $attached.value $remote.value $remote.span $workspace.value $state.value] | to json -r
        "#
            ),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!(["one", "First item", "one", "origin", {"start":line.len()-2, "end":line.len()}, "academy", "running"])
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_script_and_prelude_do_not_privately_discover_unactivated_mise_conf_d() {
    let dir = std::env::temp_dir().join(format!(
        "nusage-check-no-private-mise-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".config/mise/conf.d/ghost")).unwrap();
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(dir.join("mise.toml"), "").unwrap();
    let ghost_spec = dir.join(".config/mise/conf.d/ghost/ghost.usage.kdl");
    std::fs::write(
        &ghost_spec,
        "name \"ghost\"\nbin \"ghost\"\ncmd \"run\" {\n    nusage-error \"GhostFail\" code=2 channel=\"none\"\n}\n",
    )
    .unwrap();
    let script = dir.join("scripts/caller.nu");
    std::fs::write(&script, "#!/usr/bin/env nus\nghost run\n").unwrap();

    // Without supplying `--spec` (or active module import), `check_script` and `nus check` CLI
    // must NOT privately scan `.config/mise/conf.d/`.
    nusage::check_script(&script, &[]).expect(
        "check_script must not privately discover unactivated .config/mise/conf.d/*.usage.kdl",
    );
    let cli_ok = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["check", script.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        cli_ok.status.success(),
        "nus check must not privately discover unactivated .config/mise/conf.d/*.usage.kdl: {}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );

    // Valid control: when `ghost.usage.kdl` IS explicitly supplied, `check_script` and `nus check --spec` catch the unhandled error!
    let err = nusage::check_script(&script, std::slice::from_ref(&ghost_spec))
        .expect_err("explicitly supplied spec must still be enforced");
    assert!(err.message.contains("GhostFail"), "{err}");

    let cli_err = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "check",
            "--spec",
            ghost_spec.to_str().unwrap(),
            script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!cli_err.status.success());
    assert!(
        String::from_utf8_lossy(&cli_err.stderr).contains("GhostFail"),
        "{}",
        String::from_utf8_lossy(&cli_err.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn nu_with_nus_on_path(cwd: &Path, expr: &str) -> Option<Output> {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(std::env::var_os("CI").is_none(), "nu is required in CI");
        return None;
    }
    let nus_dir = PathBuf::from(env!("CARGO_BIN_EXE_nus"))
        .parent()
        .unwrap()
        .to_path_buf();
    let mut paths = vec![nus_dir];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let joined = std::env::join_paths(paths).unwrap();
    Some(
        Command::new("nu")
            .current_dir(cwd)
            .env("PATH", joined)
            .args(["-n", "-c", expr])
            .output()
            .unwrap(),
    )
}

#[cfg(unix)]
#[test]
fn typed_script_outputs_enforced_across_direct_nested_generated_and_static_checks() {
    let dir = scripts(&[
        (
            "mismatch.nu",
            "#!/usr/bin/env nus\n#USAGE output (\"record<n: int>\")\"nuon\" default=#true\n{n: \"bad\"}\n",
        ),
        (
            "call_mismatch.nu",
            "#!/usr/bin/env nus\n./mismatch.nu | get n | describe\n",
        ),
        (
            "bad_int.nu",
            "#!/usr/bin/env nus\n#USAGE output (int)\"result\" default=#true\n\"bad\"\n",
        ),
        ("call_bad_int.nu", "#!/usr/bin/env nus\n./bad_int.nu\n"),
        (
            "good_int.nu",
            "#!/usr/bin/env nus\n#USAGE output (int)\"result\" default=#true\n42\n",
        ),
        (
            "call_good_int.nu",
            "#!/usr/bin/env nus\nlet v = (./good_int.nu)\n[($v | describe) $v] | to nuon\n",
        ),
        (
            "null_nonnull.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--ok\"\n#USAGE output (int)\"nuon\" default=#true\nif $usage.flags.ok { 7 }\n",
        ),
        (
            "call_null_nonnull.nu",
            "#!/usr/bin/env nus\n./null_nonnull.nu\n",
        ),
        (
            "nullable.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--mode <m>\" default=\"some\"\n#USAGE output (\"oneof<record<n: int>, nothing>\")\"nuon\" default=#true\nmatch $usage.flags.mode {\n  \"some\" => { {n: 7} }\n  \"none\" => { null }\n  _ => { {n: \"bad\"} }\n}\n",
        ),
        (
            "call_nullable.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--mode <m>\" default=\"some\"\nlet v = (./nullable.nu --mode $usage.flags.mode)\n[($v | describe) $v] | to nuon\n",
        ),
        (
            "multi_oneof.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--mode <m>\" default=\"a\"\n#USAGE output (\"oneof<record<a: int>, record<b: string>>\")\"nuon\" default=#true\nmatch $usage.flags.mode {\n  \"a\" => { {a: 1} }\n  \"b\" => { {b: \"ok\"} }\n  _ => { {a: \"bad\"} }\n}\n",
        ),
        (
            "call_multi_oneof.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--mode <m>\" default=\"a\"\n./multi_oneof.nu --mode $usage.flags.mode | to nuon\n",
        ),
    ]);

    let nus_exe = env!("CARGO_BIN_EXE_nus");

    // 1. Static checks (`nus check`, `nus plan --strict`, LSP prelude analysis) reject provable mismatches.
    for (file, expected_code) in [
        ("mismatch.nu", "output_type_mismatch"),
        ("bad_int.nu", "output_type_mismatch"),
        ("null_nonnull.nu", "output_type_mismatch"),
    ] {
        let path = dir.join(file);
        let chk = Command::new(nus_exe)
            .args(["check"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            !chk.status.success(),
            "nus check must reject {file}: {chk:?}"
        );
        let chk_err = String::from_utf8_lossy(&chk.stderr);
        assert!(chk_err.contains(expected_code), "{file}: {chk_err}");

        let pln = Command::new(nus_exe)
            .args(["plan", "--strict"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            !pln.status.success(),
            "nus plan --strict must reject {file}: {pln:?}"
        );
        let rep: serde_json::Value = serde_json::from_slice(&pln.stdout).unwrap();
        assert!(
            rep["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["level"] == "error" && d["code"] == expected_code),
            "{file}: {rep}"
        );

        let src = std::fs::read_to_string(&path).unwrap();
        let analysis = nusage::check_script(&path, &[])
            .expect_err(&format!("check_script must reject {file}"));
        assert!(analysis.message.contains(expected_code), "{analysis}");
        let _ = src;
    }

    // Valid control passes `nus check` and `nus plan --strict`.
    assert!(
        Command::new(nus_exe)
            .args(["check"])
            .arg(dir.join("good_int.nu"))
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new(nus_exe)
            .args(["plan", "--strict"])
            .arg(dir.join("good_int.nu"))
            .output()
            .unwrap()
            .status
            .success()
    );

    // 2. Runtime enforcement across direct `^nus`, nested `./script.nu`, and generated modules.
    let Some(direct_mismatch) = nus(&dir, "mismatch.nu", &[], None) else {
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    assert!(!direct_mismatch.status.success(), "{direct_mismatch:?}");
    let nested_mismatch = nus(&dir, "call_mismatch.nu", &[], None).unwrap();
    assert!(!nested_mismatch.status.success(), "{nested_mismatch:?}");

    let mismatch_mod = dir.join("gen_mismatch.nu");
    std::fs::write(
        &mismatch_mod,
        nusage::generate(&dir.join("mismatch.nu"), Some(&mismatch_mod)).unwrap(),
    )
    .unwrap();
    let gen_mismatch = nu_with_nus_on_path(&dir, "use gen_mismatch.nu; gen_mismatch").unwrap();
    assert!(!gen_mismatch.status.success(), "{gen_mismatch:?}");

    // `bad_int.nu` fails direct, nested, and generated; `good_int.nu` succeeds with display stdout + native int in-process.
    assert!(!nus(&dir, "bad_int.nu", &[], None).unwrap().status.success());
    assert!(
        !nus(&dir, "call_bad_int.nu", &[], None)
            .unwrap()
            .status
            .success()
    );
    let bad_int_mod = dir.join("gen_bad_int.nu");
    std::fs::write(
        &bad_int_mod,
        nusage::generate(&dir.join("bad_int.nu"), Some(&bad_int_mod)).unwrap(),
    )
    .unwrap();
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_bad_int.nu; gen_bad_int")
            .unwrap()
            .status
            .success()
    );

    let good_direct = nus(&dir, "good_int.nu", &[], None).unwrap();
    assert!(good_direct.status.success(), "{good_direct:?}");
    assert_eq!(stdout(&good_direct), "42");
    let good_nested = nus(&dir, "call_good_int.nu", &[], None).unwrap();
    assert!(good_nested.status.success(), "{good_nested:?}");
    assert_eq!(stdout(&good_nested), "[int, 42]");

    // Non-nullable returning null fails direct, nested, and generated.
    assert!(
        !nus(&dir, "null_nonnull.nu", &[], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nus(&dir, "call_null_nonnull.nu", &[], None)
            .unwrap()
            .status
            .success()
    );
    let nonnull_mod = dir.join("gen_nonnull.nu");
    std::fs::write(
        &nonnull_mod,
        nusage::generate(&dir.join("null_nonnull.nu"), Some(&nonnull_mod)).unwrap(),
    )
    .unwrap();
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_nonnull.nu; gen_nonnull")
            .unwrap()
            .status
            .success()
    );

    // Nullable `oneof<record<n: int>, nothing>` accepts valid record and `null`, rejects `{n: "bad"}`.
    let nullable_mod = dir.join("gen_nullable.nu");
    std::fs::write(
        &nullable_mod,
        nusage::generate(&dir.join("nullable.nu"), Some(&nullable_mod)).unwrap(),
    )
    .unwrap();
    let null_ok_direct = nus(&dir, "nullable.nu", &["--mode", "none"], None).unwrap();
    assert!(null_ok_direct.status.success(), "{null_ok_direct:?}");
    assert_eq!(stdout(&null_ok_direct), "null");
    let some_ok_direct = nus(&dir, "nullable.nu", &["--mode", "some"], None).unwrap();
    assert!(some_ok_direct.status.success(), "{some_ok_direct:?}");
    assert_eq!(stdout(&some_ok_direct), "{n: 7}");
    assert!(
        !nus(&dir, "nullable.nu", &["--mode", "bad"], None)
            .unwrap()
            .status
            .success()
    );
    let null_ok_nested = nus(&dir, "call_nullable.nu", &["--mode", "none"], None).unwrap();
    assert!(null_ok_nested.status.success(), "{null_ok_nested:?}");
    assert_eq!(stdout(&null_ok_nested), "[nothing, null]");
    assert!(
        !nus(&dir, "call_nullable.nu", &["--mode", "bad"], None)
            .unwrap()
            .status
            .success()
    );
    let null_ok_gen = nu_with_nus_on_path(
        &dir,
        "use gen_nullable.nu; [(gen_nullable --mode none | describe) (gen_nullable --mode some).n] | to nuon",
    )
    .unwrap();
    assert!(null_ok_gen.status.success(), "{null_ok_gen:?}");
    assert_eq!(stdout(&null_ok_gen), "[nothing, 7]");
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_nullable.nu; gen_nullable --mode bad")
            .unwrap()
            .status
            .success()
    );

    // Multi-record `oneof<record<a: int>, record<b: string>>` defeats Nu's record-union collapse.
    let multi_mod = dir.join("gen_multi.nu");
    std::fs::write(
        &multi_mod,
        nusage::generate(&dir.join("multi_oneof.nu"), Some(&multi_mod)).unwrap(),
    )
    .unwrap();
    assert!(
        nus(&dir, "multi_oneof.nu", &["--mode", "a"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        nus(&dir, "multi_oneof.nu", &["--mode", "b"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nus(&dir, "multi_oneof.nu", &["--mode", "bad"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nus(&dir, "call_multi_oneof.nu", &["--mode", "bad"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_multi.nu; gen_multi --mode bad")
            .unwrap()
            .status
            .success()
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn schema_output_enforced_and_serialized_without_double_encoding_or_double_execution() {
    let schema = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "required": ["verdict", "score"],
  "additionalProperties": false,
  "properties": {
    "verdict": {"enum": ["pass", "escalate", "fail"]},
    "score": {"type": "number", "minimum": 0, "maximum": 1}
  }
}"#;
    let nullable_schema = r#"{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": ["object", "null"],
  "required": ["verdict", "score"],
  "additionalProperties": false,
  "properties": {
    "verdict": {"enum": ["pass", "escalate", "fail"]},
    "score": {"type": "number", "minimum": 0, "maximum": 1}
  }
}"#;
    let dir = scripts(&[
        ("report.schema.json", schema),
        ("nullable.schema.json", nullable_schema),
        (
            "audit.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--verdict <v>" default="pass"
#USAGE flag "--score <n>" default="0.9"
#USAGE flag "--as-record"
#USAGE flag "--return-null"
#USAGE flag "--counter <path>"
#USAGE output "json" framing="json" default=#true {
#USAGE   schema file="report.schema.json"
#USAGE }
if ($usage.flags.counter? | is-not-empty) {
  "x" | save --append $usage.flags.counter
}
if $usage.flags.return_null {
  null
} else {
  let rec = {verdict: $usage.flags.verdict, score: ($usage.flags.score | into float)}
  if $usage.flags.as_record {
    $rec
  } else {
    $rec | to json --raw
  }
}
"#,
        ),
        (
            "call_audit.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--score <n>" default="0.9"
#USAGE flag "--as-record"
#USAGE flag "--return-null"
#USAGE flag "--counter <path>"
let res = if ($usage.flags.counter? | is-not-empty) {
  if $usage.flags.return_null {
    ./audit.nu --return-null --counter $usage.flags.counter
  } else if $usage.flags.as_record {
    ./audit.nu --as-record --score $usage.flags.score --counter $usage.flags.counter
  } else {
    ./audit.nu --score $usage.flags.score --counter $usage.flags.counter
  }
} else {
  if $usage.flags.return_null {
    ./audit.nu --return-null
  } else if $usage.flags.as_record {
    ./audit.nu --as-record --score $usage.flags.score
  } else {
    ./audit.nu --score $usage.flags.score
  }
}
[($res | describe) $res.verdict $res.score] | to nuon
"#,
        ),
        (
            "nullable_audit.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--return-null"
#USAGE output "json" framing="json" default=#true {
#USAGE   schema file="nullable.schema.json"
#USAGE }
if $usage.flags.return_null { null } else { {verdict: "pass", score: 0.5} }
"#,
        ),
        (
            "events.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--mode <m>" default="rows"
#USAGE output "jsonl" framing="jsonl" default=#true {
#USAGE   schema file="report.schema.json"
#USAGE }
match $usage.flags.mode {
  "rows" => { [{verdict: "pass", score: 0.9} {verdict: "fail", score: 0.1}] }
  "empty" => { [] }
  "null" => { null }
  "null_elem" => { [{verdict: "pass", score: 0.9} null] }
  _ => { [{verdict: "pass", score: 1.5}] }
}
"#,
        ),
        (
            "call_events.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--mode <m>" default="rows"
let rows = (./events.nu --mode $usage.flags.mode)
[($rows | length) ($rows | describe)] | to nuon
"#,
        ),
        (
            "dual.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--json"
#USAGE flag "--bad"
#USAGE output "human" default=#true
#USAGE output "json" framing="json" select="--json" {
#USAGE   schema file="report.schema.json"
#USAGE }
if $usage.flags.json {
  if $usage.flags.bad {
    {verdict: "bogus", score: 2.0} | to json --raw
  } else {
    {verdict: "escalate", score: 0.55} | to json --raw
  }
} else {
  "human summary"
}
"#,
        ),
        (
            "call_dual.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--json"
#USAGE flag "--bad"
let v = if $usage.flags.json {
  if $usage.flags.bad { ./dual.nu --json --bad } else { ./dual.nu --json }
} else {
  ./dual.nu
}
[($v | describe) $v] | to nuon
"#,
        ),
    ]);

    let nus_exe = env!("CARGO_BIN_EXE_nus");
    let audit_mod = dir.join("gen_audit.nu");
    std::fs::write(
        &audit_mod,
        nusage::generate(&dir.join("audit.nu"), Some(&audit_mod)).unwrap(),
    )
    .unwrap();
    let dual_mod = dir.join("gen_dual.nu");
    std::fs::write(
        &dual_mod,
        nusage::generate(&dir.join("dual.nu"), Some(&dual_mod)).unwrap(),
    )
    .unwrap();

    // 1. `--as-record --score 1.5` rejected statically by `nus plan --strict` and at runtime across direct, nested, and generated.
    let plan_bad = Command::new(nus_exe)
        .args(["plan", "--strict"])
        .arg(dir.join("audit.nu"))
        .args(["--", "--as-record", "--score", "1.5"])
        .output()
        .unwrap();
    assert!(!plan_bad.status.success(), "{plan_bad:?}");
    let rep: serde_json::Value = serde_json::from_slice(&plan_bad.stdout).unwrap();
    assert!(
        rep["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["level"] == "error" && d["code"] == "output_schema_mismatch"),
        "{rep}"
    );

    let Some(direct_bad) = nus(&dir, "audit.nu", &["--as-record", "--score", "1.5"], None) else {
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    assert!(!direct_bad.status.success(), "{direct_bad:?}");
    assert!(
        !nus(
            &dir,
            "call_audit.nu",
            &["--as-record", "--score", "1.5"],
            None
        )
        .unwrap()
        .status
        .success()
    );
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_audit.nu; gen_audit --as-record --score 1.5")
            .unwrap()
            .status
            .success()
    );

    // 2. Valid `--as-record`: raw stdout is compact JSON (NOT table), nested/generated receive native record, handler runs ONCE.
    let counter = dir.join("count.txt");
    let direct_rec = nus(
        &dir,
        "audit.nu",
        &["--as-record", "--counter", counter.to_str().unwrap()],
        None,
    )
    .unwrap();
    assert!(direct_rec.status.success(), "{direct_rec:?}");
    assert_eq!(stdout(&direct_rec), r#"{"verdict":"pass","score":0.9}"#);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    let _ = std::fs::remove_file(&counter);
    let nested_rec = nus(
        &dir,
        "call_audit.nu",
        &["--as-record", "--counter", counter.to_str().unwrap()],
        None,
    )
    .unwrap();
    assert!(nested_rec.status.success(), "{nested_rec:?}");
    assert_eq!(
        stdout(&nested_rec),
        r#"["record<verdict: string, score: float>", pass, 0.9]"#
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    let _ = std::fs::remove_file(&counter);
    let gen_rec = nu_with_nus_on_path(
        &dir,
        &format!(
            "use gen_audit.nu; let r = (gen_audit --as-record --counter {:?}); [($r | describe) $r.verdict $r.score] | to nuon",
            counter.to_string_lossy()
        ),
    )
    .unwrap();
    assert!(gen_rec.status.success(), "{gen_rec:?}");
    assert_eq!(
        stdout(&gen_rec),
        r#"["record<verdict: string, score: float>", pass, 0.9]"#
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    // 3. Pre-encoded JSON string: direct stdout is NOT double-encoded; nested/generated decode to native record; runs ONCE.
    let _ = std::fs::remove_file(&counter);
    let direct_str = nus(
        &dir,
        "audit.nu",
        &["--counter", counter.to_str().unwrap()],
        None,
    )
    .unwrap();
    assert!(direct_str.status.success(), "{direct_str:?}");
    assert_eq!(stdout(&direct_str), r#"{"verdict":"pass","score":0.9}"#);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    let _ = std::fs::remove_file(&counter);
    let nested_str = nus(
        &dir,
        "call_audit.nu",
        &["--counter", counter.to_str().unwrap()],
        None,
    )
    .unwrap();
    assert!(nested_str.status.success(), "{nested_str:?}");
    assert_eq!(
        stdout(&nested_str),
        r#"["record<verdict: string, score: float>", pass, 0.9]"#
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    // 4. Non-nullable object schema rejects `null` across all paths; nullable object schema accepts `null`.
    assert!(
        !nus(&dir, "audit.nu", &["--return-null"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nus(&dir, "call_audit.nu", &["--return-null"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_audit.nu; gen_audit --return-null")
            .unwrap()
            .status
            .success()
    );
    let null_allowed = nus(&dir, "nullable_audit.nu", &["--return-null"], None).unwrap();
    assert!(null_allowed.status.success(), "{null_allowed:?}");
    assert_eq!(stdout(&null_allowed), "null");

    // 5. JSONL framing: valid rows emit compact JSONL; `[]` emits 0 bytes; `null` and `[null]` fail everywhere.
    let rows_direct = nus(&dir, "events.nu", &["--mode", "rows"], None).unwrap();
    assert!(rows_direct.status.success(), "{rows_direct:?}");
    assert_eq!(
        stdout(&rows_direct),
        "{\"verdict\":\"pass\",\"score\":0.9}\n{\"verdict\":\"fail\",\"score\":0.1}"
    );
    let empty_direct = nus(&dir, "events.nu", &["--mode", "empty"], None).unwrap();
    assert!(empty_direct.status.success(), "{empty_direct:?}");
    assert_eq!(String::from_utf8_lossy(&empty_direct.stdout), "");
    let empty_nested = nus(&dir, "call_events.nu", &["--mode", "empty"], None).unwrap();
    assert!(empty_nested.status.success(), "{empty_nested:?}");
    assert!(stdout(&empty_nested).starts_with("[0,"), "{empty_nested:?}");
    for bad_mode in ["null", "null_elem", "bad_score"] {
        assert!(
            !nus(&dir, "events.nu", &["--mode", bad_mode], None)
                .unwrap()
                .status
                .success(),
            "direct events.nu --mode {bad_mode} must fail"
        );
        assert!(
            !nus(&dir, "call_events.nu", &["--mode", bad_mode], None)
                .unwrap()
                .status
                .success(),
            "nested events.nu --mode {bad_mode} must fail"
        );
    }

    // 6. Selectable `--json` output in `dual.nu`: `--json --bad` fails across `plan --strict`, direct, nested, generated.
    assert!(
        !Command::new(nus_exe)
            .args(["plan", "--strict"])
            .arg(dir.join("dual.nu"))
            .args(["--", "--json", "--bad"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nus(&dir, "call_dual.nu", &["--json", "--bad"], None)
            .unwrap()
            .status
            .success()
    );
    assert!(
        !nu_with_nus_on_path(&dir, "use gen_dual.nu; gen_dual --json --bad")
            .unwrap()
            .status
            .success()
    );
    let dual_nested_ok = nus(&dir, "call_dual.nu", &["--json"], None).unwrap();
    assert!(dual_nested_ok.status.success(), "{dual_nested_ok:?}");
    assert!(
        stdout(&dual_nested_ok).contains("escalate"),
        "{dual_nested_ok:?}"
    );
    let dual_nested_human = nus(&dir, "call_dual.nu", &[], None).unwrap();
    assert!(dual_nested_human.status.success(), "{dual_nested_human:?}");
    assert_eq!(stdout(&dual_nested_human), "[string, \"human summary\"]");

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn process_boundary_serialization_handles_multi_format_single_handler_and_preserves_display_defaults()
 {
    // 1. Existing `script-calls/callee.nu` emits decodable NUON preserving `datetime`.
    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/script-calls");
    let Some(callee_out) = nus(&fixture_dir, "callee.nu", &["ana"], None) else {
        return;
    };
    assert!(callee_out.status.success(), "{callee_out:?}");
    let parsed = nuon::from_nuon(&stdout(&callee_out), None)
        .expect("callee.nu stdout must parse as valid NUON");
    let rec = parsed.as_record().unwrap();
    assert_eq!(rec["greeting"].as_str().unwrap(), "hello ana");
    assert_eq!(rec["times"].as_int().unwrap(), 1);
    assert!(
        rec["at"].as_date().is_ok(),
        "datetime must round-trip through NUON"
    );

    // 2. Single handler returning one native record without branching on `--format`.
    let dir = scripts(&[
        (
            "multi.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--format <fmt>" default="human"
#USAGE flag "--counter <path>"
#USAGE select "--format"
#USAGE output "human" default=#true
#USAGE output ("record<id: int, name: string>")"json"
#USAGE output ("record<id: int, name: string>")"nuon"
#USAGE output ("record<id: int, name: string>")"yaml"
if ($usage.flags.counter? | is-not-empty) {
  "x" | save --append $usage.flags.counter
}
print --stderr "note on stderr"
{id: 7, name: "ada"}
"#,
        ),
        (
            "call_multi.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--format <fmt>" default="human"
let v = (./multi.nu --format $usage.flags.format)
[($v | describe) $v.id $v.name] | to nuon
"#,
        ),
        (
            "opaque.nu",
            r#"#!/usr/bin/env nus
#USAGE output "json" media_type="application/octet-stream" default=#true
"raw display text"
"#,
        ),
        (
            "untyped_json.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--pre"
#USAGE output "json" default=#true
if $usage.flags.pre {
  '{"ok":true}'
} else {
  {ok: true}
}
"#,
        ),
    ]);

    let counter = dir.join("ran.txt");
    let json_out = nus(
        &dir,
        "multi.nu",
        &["--format", "json", "--counter", counter.to_str().unwrap()],
        None,
    )
    .unwrap();
    assert!(json_out.status.success(), "{json_out:?}");
    assert_eq!(stdout(&json_out), r#"{"id":7,"name":"ada"}"#);
    assert_eq!(
        String::from_utf8_lossy(&json_out.stderr).trim(),
        "note on stderr"
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");

    let nuon_out = nus(&dir, "multi.nu", &["--format", "nuon"], None).unwrap();
    assert!(nuon_out.status.success(), "{nuon_out:?}");
    assert_eq!(stdout(&nuon_out), "{id: 7, name: ada}");

    let yaml_out = nus(&dir, "multi.nu", &["--format", "yaml"], None).unwrap();
    assert!(yaml_out.status.success(), "{yaml_out:?}");
    let yaml_txt = String::from_utf8_lossy(&yaml_out.stdout);
    assert!(
        yaml_txt.contains("id: 7") && yaml_txt.contains("name: ada"),
        "{yaml_txt}"
    );
    assert!(
        !yaml_txt.ends_with("\n\n"),
        "must not emit trailing blank line: {yaml_txt:?}"
    );

    // Default `human` preserves display rendering (NOT JSON or NUON).
    let human_out = nus(&dir, "multi.nu", &[], None).unwrap();
    assert!(human_out.status.success(), "{human_out:?}");
    let human_txt = stdout(&human_out);
    assert!(
        !human_txt.starts_with('{'),
        "human mode must keep Nu table display: {human_txt}"
    );
    assert!(human_txt.contains("ada"), "{human_txt}");

    // In-process nested caller keeps native record regardless of `--format`.
    for fmt in ["human", "json", "nuon", "yaml"] {
        let nested = nus(&dir, "call_multi.nu", &["--format", fmt], None).unwrap();
        assert!(nested.status.success(), "{fmt}: {nested:?}");
        assert_eq!(
            stdout(&nested),
            r#"["record<id: int, name: string>", 7, ada]"#
        );
    }

    // Explicit non-decodable `media_type` suppresses bare-name fallback.
    let opaque_out = nus(&dir, "opaque.nu", &[], None).unwrap();
    assert!(opaque_out.status.success(), "{opaque_out:?}");
    assert_eq!(stdout(&opaque_out), "raw display text");

    // Untyped `output "json"` encodes native records, avoids double-encoding pre-encoded JSON strings, and emits `null` rather than empty bytes for native null.
    let untyped_rec = nus(&dir, "untyped_json.nu", &[], None).unwrap();
    assert!(untyped_rec.status.success(), "{untyped_rec:?}");
    assert_eq!(stdout(&untyped_rec), r#"{"ok":true}"#);
    let untyped_pre = nus(&dir, "untyped_json.nu", &["--pre"], None).unwrap();
    assert!(untyped_pre.status.success(), "{untyped_pre:?}");
    assert_eq!(stdout(&untyped_pre), r#"{"ok":true}"#);

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn review_regressions_list_datetime_nusage_args_bare_null_and_preencoded_conversions() {
    let dir = scripts(&[
        (
            "dates_nuon.nu",
            r#"#!/usr/bin/env nus
#USAGE output ("list<datetime>")"nuon" default=#true
[("2026-03-22T01:02:03Z" | into datetime)]
"#,
        ),
        (
            "call_dates.nu",
            r#"#!/usr/bin/env nus
let ds = (./dates_nuon.nu)
[($ds | length) ($ds.0 | describe)] | to nuon
"#,
        ),
        (
            "bare_null_json.nu",
            "#!/usr/bin/env nus\n#USAGE output \"json\" default=#true\nnull\n",
        ),
        (
            "nusage_args_out.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--machine"
#USAGE flag "--bad"
#USAGE output "human" default=#true
#USAGE output (int)"json" framing="json" {
#USAGE   nusage-args "--machine"
#USAGE }
if $usage.flags.machine {
  if $usage.flags.bad { "not-int" } else { 7 }
} else {
  "human display"
}
"#,
        ),
        (
            "call_nusage_args.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--machine"
#USAGE flag "--bad"
if $usage.flags.machine and $usage.flags.bad {
  ./nusage_args_out.nu --machine --bad
} else if $usage.flags.machine {
  ./nusage_args_out.nu --machine
} else {
  ./nusage_args_out.nu
}
"#,
        ),
        (
            "pre_dt.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--native"
#USAGE output ("record<at: datetime>")"json" framing="json" default=#true
if $usage.flags.native {
  {at: ("2026-03-22T01:02:03Z" | into datetime)}
} else {
  '{"at":"2026-03-22T01:02:03Z"}'
}
"#,
        ),
        (
            "call_pre_dt.nu",
            r#"#!/usr/bin/env nus
let r = (./pre_dt.nu)
($r.at | describe)
"#,
        ),
        (
            "static_pre_dt_ok.nu",
            "#!/usr/bin/env nus\n#USAGE output (\"record<at: datetime>\")\"json\" framing=\"json\" default=#true\n'{\"at\":\"2026-03-22T01:02:03Z\"}'\n",
        ),
        (
            "static_pre_dt_jsonl_ok.nu",
            "#!/usr/bin/env nus\n#USAGE output (\"table<at: datetime>\")\"jsonl\" framing=\"jsonl\" default=#true\n\"{\\\"at\\\":\\\"2026-03-22T01:02:03Z\\\"}\n{\\\"at\\\":\\\"2026-03-23T01:02:03Z\\\"}\"\n",
        ),
        (
            "static_pre_dt_bad.nu",
            "#!/usr/bin/env nus\n#USAGE output (\"record<at: datetime>\")\"json\" framing=\"json\" default=#true\n'{\"at\":\"not-a-date\"}'\n",
        ),
    ]);
    let Some(dates_direct) = nus(&dir, "dates_nuon.nu", &[], None) else {
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    // 1. `output ("list<datetime>")"nuon"` works across direct, nested, and generated paths.
    assert!(dates_direct.status.success(), "{dates_direct:?}");
    let decoded_dates = nuon::from_nuon(&stdout(&dates_direct), None).unwrap();
    assert_eq!(decoded_dates.as_list().unwrap().len(), 1);
    let dates_nested = nus(&dir, "call_dates.nu", &[], None).unwrap();
    assert!(dates_nested.status.success(), "{dates_nested:?}");
    assert_eq!(stdout(&dates_nested), "[1, datetime]");
    let dates_mod = dir.join("dates_mod.nu");
    std::fs::write(
        &dates_mod,
        nusage::generate(&dir.join("dates_nuon.nu"), Some(&dates_mod)).unwrap(),
    )
    .unwrap();
    let dates_gen = Command::new("nu")
        .args([
            "-n",
            "-c",
            &format!(
                "use {}; (dates_mod).0 | describe",
                nusage_nu::word(&dates_mod.to_string_lossy())
            ),
        ])
        .output()
        .unwrap();
    assert!(dates_gen.status.success(), "{dates_gen:?}");
    assert_eq!(stdout(&dates_gen), "datetime");

    // 2. Bare `output "json"` returning `null` serializes `"null"` rather than zero bytes.
    let null_json = nus(&dir, "bare_null_json.nu", &[], None).unwrap();
    assert!(null_json.status.success(), "{null_json:?}");
    assert_eq!(stdout(&null_json), "null");

    // 3. `nusage-args` selector is enforced across direct, nested, generated, and `nus plan --strict`.
    let nusage_exe = env!("CARGO_BIN_EXE_nus");
    let na_ok = nus(&dir, "call_nusage_args.nu", &["--machine"], None).unwrap();
    assert!(na_ok.status.success(), "{na_ok:?}");
    assert_eq!(stdout(&na_ok), "7");
    let na_bad = nus(&dir, "call_nusage_args.nu", &["--machine", "--bad"], None).unwrap();
    assert!(!na_bad.status.success(), "{na_bad:?}");
    let na_human = nus(&dir, "call_nusage_args.nu", &[], None).unwrap();
    assert!(na_human.status.success(), "{na_human:?}");
    assert_eq!(stdout(&na_human), "human display");

    let na_mod = dir.join("na_mod.nu");
    std::fs::write(
        &na_mod,
        nusage::generate(&dir.join("nusage_args_out.nu"), Some(&na_mod)).unwrap(),
    )
    .unwrap();
    let na_gen_bad = Command::new("nu")
        .args([
            "-n",
            "-c",
            &format!(
                "use {}; na_mod --machine --bad",
                nusage_nu::word(&na_mod.to_string_lossy())
            ),
        ])
        .output()
        .unwrap();
    assert!(!na_gen_bad.status.success(), "{na_gen_bad:?}");

    let na_plan_bad = Command::new(nusage_exe)
        .args([
            "plan",
            "--strict",
            "--args-json",
            r#"{"flags":{"machine":true,"bad":true}}"#,
        ])
        .arg(dir.join("nusage_args_out.nu"))
        .output()
        .unwrap();
    assert!(!na_plan_bad.status.success(), "{na_plan_bad:?}");
    let na_rep: serde_json::Value = serde_json::from_slice(&na_plan_bad.stdout).unwrap();
    assert!(
        na_rep["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "output_type_mismatch"),
        "{na_rep}"
    );

    // 4. Pre-encoded typed JSON restores native conversions at runtime (process + in-process) and statically (JSON + JSONL).
    let pre_proc = nus(&dir, "pre_dt.nu", &[], None).unwrap();
    assert!(pre_proc.status.success(), "{pre_proc:?}");
    assert_eq!(stdout(&pre_proc), r#"{"at":"2026-03-22T01:02:03Z"}"#);
    let pre_nested = nus(&dir, "call_pre_dt.nu", &[], None).unwrap();
    assert!(pre_nested.status.success(), "{pre_nested:?}");
    assert_eq!(stdout(&pre_nested), "datetime");

    for ok_script in ["static_pre_dt_ok.nu", "static_pre_dt_jsonl_ok.nu"] {
        let chk = Command::new(nusage_exe)
            .args(["check"])
            .arg(dir.join(ok_script))
            .output()
            .unwrap();
        assert!(
            chk.status.success(),
            "{ok_script}: {}",
            String::from_utf8_lossy(&chk.stderr)
        );
    }
    let bad_chk = Command::new(nusage_exe)
        .args(["check"])
        .arg(dir.join("static_pre_dt_bad.nu"))
        .output()
        .unwrap();
    assert!(!bad_chk.status.success(), "{bad_chk:?}");
    assert!(
        String::from_utf8_lossy(&bad_chk.stderr).contains("output_type_mismatch"),
        "{bad_chk:?}"
    );

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn validate_expressions_evaluate_at_runtime_and_check_syntax() {
    let dir = scripts(&[
        (
            "slug.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<slug>" validate="value matches '^[a-z0-9][a-z0-9-]*$'" validate_error="must be a kebab-case semantic identifier"
#USAGE flag "--port" default="8080" { arg (int)"<port>" validate="int(value) >= 1 && int(value) <= 65535" }
#USAGE flag "--tag" var=#true { arg "<tag>" validate="value startsWith 'v'" validate_error="tags must start with v" }
$usage | to nuon
"#,
        ),
        (
            "broken.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<port>" validate="int(value) >"
$usage
"#,
        ),
    ]);

    let script = dir.join("slug.nu");
    let broken = dir.join("broken.nu");

    // `nus check` and `nus spec` accept valid expressions and reject malformed ones.
    let nusage_exe = env!("CARGO_BIN_EXE_nus");
    for subcmd in ["check", "spec"] {
        let ok = Command::new(nusage_exe)
            .arg(subcmd)
            .arg(&script)
            .output()
            .unwrap();
        assert!(ok.status.success(), "{subcmd}: {ok:?}");

        let bad = Command::new(nusage_exe)
            .arg(subcmd)
            .arg(&broken)
            .output()
            .unwrap();
        assert!(!bad.status.success(), "{subcmd}: {bad:?}");
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            stderr.contains("usage rejects the header"),
            "{subcmd}: {stderr}"
        );
    }

    // Lowering to a pure Nu signature still refuses `validate=` rather than dropping it.
    let gen_err = nusage::generate_with(&script, None, &[], None).unwrap_err();
    assert!(gen_err.to_string().contains("validate"), "{gen_err}");

    // `nusage::parse` evaluates `validate` and `validate_error` without requiring `nu`.
    let parsed = nusage::parse(&script, &["valid-slug-1".into()]).unwrap();
    let nusage::Parsed::Record(record) = parsed else {
        panic!("expected valid slug to bind");
    };
    let rec = record.as_record().unwrap();
    assert_eq!(
        rec["args"].as_record().unwrap()["slug"].as_str().unwrap(),
        "valid-slug-1"
    );
    assert_eq!(
        rec["flags"].as_record().unwrap()["port"].as_int().unwrap(),
        8080
    );

    let rejected_slug = nusage::parse(&script, &["Bad_Slug".into()]).unwrap();
    let nusage::Parsed::Rejected(why) = rejected_slug else {
        panic!("expected invalid slug to be rejected");
    };
    assert!(
        why.contains("must be a kebab-case semantic identifier"),
        "{why}"
    );
    assert!(!why.contains("requires the `validation` feature"), "{why}");

    let rejected_port = nusage::parse(
        &script,
        &["valid-slug-1".into(), "--port".into(), "0".into()],
    )
    .unwrap();
    let nusage::Parsed::Rejected(why) = rejected_port else {
        panic!("expected out-of-range port to be rejected");
    };
    assert!(
        why.contains("does not satisfy the validation expression"),
        "{why}"
    );

    let rejected_tag = nusage::parse(
        &script,
        &[
            "valid-slug-1".into(),
            "--tag".into(),
            "v1".into(),
            "--tag".into(),
            "bad".into(),
        ],
    )
    .unwrap();
    let nusage::Parsed::Rejected(why) = rejected_tag else {
        panic!("expected invalid repeated flag item to be rejected");
    };
    assert!(why.contains("tags must start with v"), "{why}");

    // End-to-end runtime execution through `nus <script>`.
    if let Some(ok) = nus(
        &dir,
        "slug.nu",
        &[
            "valid-slug-1",
            "--port",
            "9229",
            "--tag",
            "v1",
            "--tag",
            "v2",
        ],
        None,
    ) {
        assert!(ok.status.success(), "{ok:?}");
        let value = nuon::from_nuon(&stdout(&ok), None).unwrap();
        let rec = value.as_record().unwrap();
        assert_eq!(
            rec["args"].as_record().unwrap()["slug"].as_str().unwrap(),
            "valid-slug-1"
        );
        let flags = rec["flags"].as_record().unwrap();
        assert_eq!(flags["port"].as_int().unwrap(), 9229);
        let tags: Vec<&str> = flags["tag"]
            .as_list()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(tags, ["v1", "v2"]);

        let bad_slug = nus(&dir, "slug.nu", &["Bad_Slug"], None).unwrap();
        assert_eq!(bad_slug.status.code(), Some(2), "{bad_slug:?}");
        let stderr = String::from_utf8_lossy(&bad_slug.stderr);
        assert!(
            stderr.contains("must be a kebab-case semantic identifier"),
            "{stderr}"
        );

        let bad_port = nus(&dir, "slug.nu", &["valid-slug-1", "--port", "0"], None).unwrap();
        assert_eq!(bad_port.status.code(), Some(2), "{bad_port:?}");
        let stderr = String::from_utf8_lossy(&bad_port.stderr);
        assert!(
            stderr.contains("does not satisfy the validation expression"),
            "{stderr}"
        );
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn help_version_custom_actions_and_rejected_dash_h() {
    let dir = scripts(&[
        (
            "mod.nu",
            r#"#!/usr/bin/env nus
#USAGE version "2.3.4"
#USAGE long_version "2.3.4 (long)"
#USAGE flag "--ver" action="version"
#USAGE flag "--usage-help" action="help"
$usage | to nuon
"#,
        ),
        (
            "sub.nu",
            r#"#!/usr/bin/env nus
#USAGE about "A subcommand"
$usage | to nuon
"#,
        ),
        (
            "req.nu",
            r#"#!/usr/bin/env nus
#USAGE flag "--required <r>" required=#true
#USAGE arg "<item>"
$usage | to nuon
"#,
        ),
        (
            "nohelp.nu",
            r#"#!/usr/bin/env nus
#USAGE disable_help_flag #true
#USAGE flag "-v --verbose"
$usage | to nuon
"#,
        ),
    ]);
    let root = dir.join("mod.nu");
    let req = dir.join("req.nu");
    let nohelp = dir.join("nohelp.nu");

    // --version, -V, custom action="version", custom action="help", and help subcommand
    // all dispatch as Parsed::Help (exit 0 on stdout).
    for (args, needle) in [
        (&["--version"][..], "2.3.4 (long)"),
        (&["-V"], "2.3.4"),
        (&["--ver"], "2.3.4"),
        (&["--usage-help"], "Usage:"),
        (&["help"], "Usage:"),
        (&["help", "sub"], "A subcommand"),
    ] {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let parsed = nusage::parse(&root, &owned).unwrap();
        let nusage::Parsed::Help(page) = parsed else {
            panic!("expected Parsed::Help for {args:?}");
        };
        assert!(page.contains(needle), "{args:?}: {page}");

        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg(&root)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(cli.status.code(), Some(0), "{args:?}: {cli:?}");
        assert!(
            String::from_utf8_lossy(&cli.stdout).contains(needle),
            "{args:?}: {cli:?}"
        );
        assert!(cli.stderr.is_empty(), "{args:?}: {cli:?}");
    }

    // Literal `-h` after `--` on an invalid invocation (`bad -- -h` or missing required flag)
    // is Rejected (exit 2 on stderr), never misclassified as Help.
    for (script_path, bad_args) in [(&root, &["bad", "--", "-h"][..]), (&req, &["--", "-h"][..])] {
        let owned: Vec<String> = bad_args.iter().map(|s| s.to_string()).collect();
        let bad_parsed = nusage::parse(script_path, &owned).unwrap();
        assert!(
            matches!(bad_parsed, nusage::Parsed::Rejected(_)),
            "expected Parsed::Rejected for {bad_args:?}"
        );
        let bad_cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg(script_path)
            .args(bad_args)
            .output()
            .unwrap();
        assert_eq!(bad_cli.status.code(), Some(2), "{bad_args:?}: {bad_cli:?}");
        assert!(bad_cli.stdout.is_empty(), "{bad_args:?}: {bad_cli:?}");
        assert!(!bad_cli.stderr.is_empty(), "{bad_args:?}: {bad_cli:?}");
    }

    // `disable_help_flag #true` rejects both `-h` and `--help` (exit 2 on stderr).
    for flag in ["-h", "--help"] {
        let parsed = nusage::parse(&nohelp, &[flag.to_string()]).unwrap();
        assert!(
            matches!(parsed, nusage::Parsed::Rejected(_)),
            "expected Parsed::Rejected for `{flag}` with disable_help_flag"
        );
        let cli = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg(&nohelp)
            .arg(flag)
            .output()
            .unwrap();
        assert_eq!(cli.status.code(), Some(2), "{flag}: {cli:?}");
        assert!(cli.stdout.is_empty(), "{flag}: {cli:?}");
        assert!(!cli.stderr.is_empty(), "{flag}: {cli:?}");
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ancestor_non_global_params_and_hidden_flags_keep_declared_kdl_types() {
    let dir = scripts(&[
        (
            "mod.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (int)"--port <p>"
#USAGE flag (duration)"--wait <d>"
#USAGE arg (int)"[target]" sigil="@"
#USAGE flag (int)"--secret <n>" hide=#true global=#true
$usage | to nuon
"#,
        ),
        (
            "sub.nu",
            r#"#!/usr/bin/env nus
#USAGE flag (int)"--hidden-count <c>" hide=#true
#USAGE flag "--hidden-nested" hide=#true { arg (filesize)"<size>" }
$usage | to nuon
"#,
        ),
    ]);
    let root = dir.join("mod.nu");
    let args: Vec<String> = [
        "--port",
        "8080",
        "--wait",
        "500ms",
        "@42",
        "sub",
        "--secret",
        "7",
        "--hidden-count",
        "9",
        "--hidden-nested",
        "8kB",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let parsed = nusage::parse(&root, &args).unwrap();
    let nusage::Parsed::Record(record) = parsed else {
        panic!("expected Parsed::Record");
    };
    let rec = record.as_record().unwrap();
    let bound_args = rec["args"].as_record().unwrap();
    let bound_flags = rec["flags"].as_record().unwrap();
    assert_eq!(bound_args["target"].as_int().unwrap(), 42);
    assert_eq!(bound_flags["port"].as_int().unwrap(), 8080);
    assert_eq!(bound_flags["wait"].as_duration().unwrap(), 500_000_000);
    assert_eq!(bound_flags["secret"].as_int().unwrap(), 7);
    assert_eq!(bound_flags["hidden_count"].as_int().unwrap(), 9);
    assert_eq!(
        bound_flags["hidden_nested"].as_filesize().unwrap().get(),
        8000
    );

    // `explain` must produce the exact same typed `$usage` record as `parse` and runtime.
    let explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args(["explain", "mod.nu", "--"])
        .args(&args)
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    let report: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
    assert_eq!(report["valid"], true, "{report}");
    let expected_json = nusage_plugin::value::to_json(&record).unwrap();
    assert_eq!(report["usage"], expected_json, "{report}");
    assert_eq!(report["usage"]["flags"]["port"], 8080);
    assert_eq!(report["usage"]["flags"]["hidden_count"], 9);

    let bad_explained = Command::new(env!("CARGO_BIN_EXE_nus"))
        .current_dir(&dir)
        .args(["explain", "mod.nu", "--", "--port", "nope", "sub"])
        .output()
        .unwrap();
    assert!(bad_explained.status.success(), "{bad_explained:?}");
    let bad_report: serde_json::Value = serde_json::from_slice(&bad_explained.stdout).unwrap();
    assert_eq!(bad_report["valid"], false, "{bad_report}");
    assert!(bad_report["usage"].is_null(), "{bad_report}");

    // Invalid types on ancestor non-global or hidden flags are rejected rather than passed as strings.
    for bad in [
        &["--port", "nope", "sub"][..],
        &["@nope", "sub"],
        &["sub", "--hidden-count", "nope"],
        &["sub", "--secret", "nope"],
    ] {
        let owned: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
        assert!(
            nusage::parse(&root, &owned).is_err(),
            "expected type error for {bad:?}"
        );
    }

    if let Some(out) = nus(
        &dir,
        "mod.nu",
        &[
            "--port",
            "8080",
            "--wait",
            "500ms",
            "@42",
            "sub",
            "--secret",
            "7",
            "--hidden-count",
            "9",
            "--hidden-nested",
            "8kB",
        ],
        None,
    ) {
        assert!(out.status.success(), "{out:?}");
        let val = nuon::from_nuon(&stdout(&out), None).unwrap();
        let rec = val.as_record().unwrap();
        assert_eq!(
            rec["args"].as_record().unwrap()["target"].as_int().unwrap(),
            42
        );
        let flags = rec["flags"].as_record().unwrap();
        assert_eq!(flags["port"].as_int().unwrap(), 8080);
        assert_eq!(flags["secret"].as_int().unwrap(), 7);
        assert_eq!(flags["hidden_count"].as_int().unwrap(), 9);
        assert_eq!(flags["hidden_nested"].as_filesize().unwrap().get(), 8000);
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn unix_socketpair_stdin_is_accepted_as_stream() {
    use std::net::Shutdown;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        return;
    }

    let dir = scripts(&[
        (
            "echo.nu",
            "#!/usr/bin/env nus\n$in | into string | str trim\n",
        ),
        (
            "typed.nu",
            "#!/usr/bin/env nus\n#NUSAGE nusage-input (int)\"n\" required=#true\n$in * 3\n",
        ),
    ]);
    let cache = dir.join(".cache");

    for (script, payload, expected) in [
        ("echo.nu", b"from-socket\n".as_slice(), "from-socket"),
        ("typed.nu", b"14\n".as_slice(), "42"),
    ] {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(payload).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        drop(writer);
        let fd: OwnedFd = reader.into();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .arg(dir.join(script))
            .current_dir(&dir)
            .env("XDG_CACHE_HOME", &cache)
            .stdin(Stdio::from(fd))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}: {out:?}");
        assert_eq!(stdout(&out), expected, "{script}");
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bool_value_bare_switch_default_if_provenance_and_external_materialization() {
    // 1. Bare-switch compatibility for generated `bool_value` flag (`--trace`, `--trace=false`, omitted).
    let dir1 = scripts(&[
        (
            "pack.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--trace\" bool_value=#true\n'ran' | save --force mark.txt\n$usage | to nuon\n",
        ),
        ("caller.nu", ""),
    ]);
    generate_example(&dir1, "pack.nu");
    let expected_bool =
        |val: bool| serde_json::json!({"cmd": [], "args": {}, "flags": {"trace": val}});
    check_pack_call(&dir1, &[], &[], Some(&expected_bool(false)));
    check_pack_call(&dir1, &["--trace"], &[], Some(&expected_bool(true)));
    check_pack_call(&dir1, &["--trace=true"], &[], Some(&expected_bool(true)));
    check_pack_call(&dir1, &["--trace=false"], &[], Some(&expected_bool(false)));
    std::fs::remove_dir_all(dir1).unwrap();

    // 2. Replay preserves `default_if` provenance: `--json` alone triggers `default_if` `"pretty"`
    //    without triggering `requires_if "pretty" "--indent"`, while explicit `"pretty"` still requires `--indent`.
    let dir2 = scripts(&[(
        "pack.nu",
        r#"#!/usr/bin/env nus
#USAGE flag "--json"
#USAGE flag "--style <style>" {
#USAGE     default_if "--json" "pretty"
#USAGE     requires_if "pretty" "--indent"
#USAGE }
#USAGE flag "--indent <n>"
$usage | to nuon
"#,
    )]);
    let parsed = nusage::parse(&dir2.join("pack.nu"), &["--json".into()]).unwrap();
    let nusage::Parsed::Record(rec) = parsed else {
        panic!("expected Parsed::Record for --json alone");
    };
    let rec_json = nusage_plugin::value::to_json(&rec).unwrap();
    assert_eq!(rec_json["flags"]["style"], "pretty");
    assert!(replay_pack(&dir2, &rec_json).status.success());

    let explicit_pretty = serde_json::json!({
        "cmd": [],
        "args": {},
        "flags": {"json": false, "style": "pretty", "indent": null}
    });
    assert!(!replay_pack(&dir2, &explicit_pretty).status.success());
    std::fs::remove_dir_all(dir2).unwrap();

    // 3. `external: []` is materialized consistently across interpretation, generation, and replay.
    let dir3 = scripts(&[
        (
            "pack.nu",
            r#"#!/usr/bin/env nus
#USAGE external_subcommand #true
#USAGE flag "--verbose"
'ran' | save --force mark.txt
$usage | to nuon
"#,
        ),
        ("caller.nu", ""),
    ]);
    generate_example(&dir3, "pack.nu");
    let expected_ext = serde_json::json!({
        "cmd": [],
        "args": {},
        "flags": {"verbose": false},
        "external": []
    });
    check_pack_call(&dir3, &[], &[], Some(&expected_ext));
    let replay_empty = replay_pack(
        &dir3,
        &serde_json::json!({"args": {}, "flags": {"verbose": false}}),
    );
    assert!(replay_empty.status.success(), "{replay_empty:?}");
    let report: nusage_nu::plan::PlanReport = serde_json::from_slice(&replay_empty.stdout).unwrap();
    assert!(
        report.partial_eval.residual_script.contains("external: []"),
        "{}",
        report.partial_eval.residual_script
    );
    std::fs::remove_dir_all(dir3).unwrap();
}

#[test]
fn a_command_wins_over_a_file_of_its_name() {
    let script = "#!/usr/bin/env nus\nprint ran\n";
    let dir = scripts(&[("proto", script), ("greet", script)]);
    let named = |name: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nus"));
        command.args([name, "--help"]).current_dir(&dir);
        stdout(&command.output().unwrap())
    };
    let help = named("proto");
    assert!(help.contains("encode"), "{help}");
    // The help of a script is its own, so the file was found by its bare name.
    let help = named("greet");
    assert!(!help.contains("encode"), "{help}");
    let Some(output) = nus(&dir, "greet", &[], None) else {
        return;
    };
    assert_eq!(stdout(&output).trim(), "ran");
}
