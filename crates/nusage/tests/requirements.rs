//! `nusage-require` across a script's own run, the scripts and modules that call it, and their plans.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const NUS: &str = env!("CARGO_BIN_EXE_nus");

/// The variable every script here needs, set for no other reason in a developer's shell or in CI.
const TOKEN: &str = "NUSAGE_TEST_TOKEN";

const NEED: &str = r#"#!/usr/bin/env nus
#USAGE arg "[name]" default="world"
#NUSAGE nusage-require "credential:test" env="NUSAGE_TEST_TOKEN" help="a test token"
$"hello ($usage.args.name)"
"#;

const MISSING: &str =
    "missing requirement `credential:test`: set `NUSAGE_TEST_TOKEN` (a test token)";

struct Scripts(PathBuf);

impl Scripts {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir =
            std::env::temp_dir().join(format!("nusage-require-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (file, text) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            executable(&path);
        }
        Self(dir)
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        let bin = Path::new(NUS).parent().unwrap().to_path_buf();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&path)));
        command
            .args(args)
            .current_dir(&self.0)
            .env("PATH", path.unwrap())
            .env_remove(TOKEN)
            .stdin(Stdio::null());
        command
    }

    fn nus(&self, args: &[&str]) -> Output {
        self.command(NUS, args).output().unwrap()
    }

    fn nus_with_token(&self, args: &[&str]) -> Output {
        let mut command = self.command(NUS, args);
        command.env(TOKEN, "secret").output().unwrap()
    }

    /// What the plan of `args` says is still required, as capability and source.
    fn still_requires(&self, args: &[&str]) -> Vec<(String, String)> {
        let out = self.nus(&[&["plan"], args].concat());
        let report: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|why| panic!("{why}: {}", stderr(&out)));
        report["analysis"]["still_requires"]
            .as_array()
            .unwrap()
            .iter()
            .map(|req| {
                let text = |key: &str| req[key].as_str().unwrap_or_default().to_string();
                (text("capability"), text("source"))
            })
            .collect()
    }
}

impl Drop for Scripts {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

fn need(source: &str) -> (String, String) {
    ("credential:test".into(), source.into())
}

#[test]
fn a_script_does_not_start_without_what_it_requires() {
    let scripts = Scripts::new("run", &[("need.nu", NEED)]);

    let out = scripts.nus(&["need.nu"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(
        (stdout(&out), stderr(&out)),
        (String::new(), MISSING.into())
    );

    let out = scripts.nus_with_token(&["need.nu", "nu"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hello nu");
}

#[test]
fn help_and_argument_errors_come_before_requirements() {
    let scripts = Scripts::new("help", &[("need.nu", NEED)]);

    let out = scripts.nus(&["need.nu", "--help"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("[name]"), "{}", stdout(&out));

    let out = scripts.nus(&["need.nu", "one", "two"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!stderr(&out).contains("requirement"), "{}", stderr(&out));
}

#[test]
fn only_a_requirement_with_a_variable_is_checked_at_run_time() {
    let scripts = Scripts::new(
        "kinds",
        &[
            (
                "named.nu",
                "#!/usr/bin/env nus\n#NUSAGE nusage-require \"network\"\n\"ran\"\n",
            ),
            (
                "env.nu",
                "#!/usr/bin/env nus\n#NUSAGE nusage-require \"env:NUSAGE_TEST_TOKEN\"\n\"ran\"\n",
            ),
        ],
    );
    let out = scripts.nus(&["named.nu"]);
    assert_eq!((out.status.code(), stdout(&out)), (Some(0), "ran".into()));

    let out = scripts.nus(&["env.nu"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        stderr(&out),
        "missing requirement `env:NUSAGE_TEST_TOKEN`: set `NUSAGE_TEST_TOKEN`"
    );
}

#[test]
fn a_subcommand_requires_what_its_group_does() {
    let scripts = Scripts::new(
        "tree",
        &[
            (
                "tool/mod.nu",
                "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#NUSAGE nusage-require \"credential:test\" env=\"NUSAGE_TEST_TOKEN\" help=\"a test token\"\n",
            ),
            ("tool/show.nu", "#!/usr/bin/env nus\n\"shown\"\n"),
            ("call.nu", "#!/usr/bin/env nus\n./tool/mod.nu show\n"),
        ],
    );
    let out = scripts.nus(&["tool/mod.nu", "show"]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert_eq!(stderr(&out), MISSING);
    let out = scripts.nus_with_token(&["tool/mod.nu", "show"]);
    assert_eq!(stdout(&out), "shown", "{}", stderr(&out));

    assert_eq!(
        scripts.still_requires(&["call.nu"]),
        [need("script:./tool/mod.nu show")]
    );
}

#[test]
fn a_nested_call_stops_before_the_called_script_starts() {
    let scripts = Scripts::new(
        "nested",
        &[
            ("need.nu", NEED),
            (
                "call.nu",
                "#!/usr/bin/env nus\nprint before\n./need.nu nested\n",
            ),
            (
                "catch.nu",
                "#!/usr/bin/env nus\ntry { ./need.nu } catch {|err| $err.msg }\n",
            ),
        ],
    );
    let out = scripts.nus(&["call.nu"]);
    assert_ne!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "before");
    // Nushell wraps a long message at the width of its error display.
    let shown: String = stderr(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        shown.contains("missing requirement `credential:test`"),
        "{shown}"
    );

    let out = scripts.nus(&["catch.nu"]);
    assert_eq!(stdout(&out), MISSING, "{}", stderr(&out));

    let out = scripts.nus_with_token(&["call.nu"]);
    assert_eq!(stdout(&out), "before\nhello nested", "{}", stderr(&out));
}

#[test]
fn a_required_script_still_reads_its_pipeline_input() {
    let scripts = Scripts::new(
        "input",
        &[
            (
                "sum.nu",
                "#!/usr/bin/env nus\n#NUSAGE nusage-require \"env:NUSAGE_TEST_TOKEN\"\n$in | math sum\n",
            ),
            (
                "typed.nu",
                "#!/usr/bin/env nus\n#NUSAGE nusage-require \"env:NUSAGE_TEST_TOKEN\"\n#NUSAGE nusage-input (\"list<int>\")\"numbers\" framing=\"json\" required=#true\n$in | math sum\n",
            ),
            ("call.nu", "#!/usr/bin/env nus\n[1 2 3] | ./sum.nu\n"),
            (
                "call-typed.nu",
                "#!/usr/bin/env nus\n[1 2 3] | ./typed.nu\n",
            ),
        ],
    );
    for caller in ["call.nu", "call-typed.nu"] {
        let out = scripts.nus_with_token(&[caller]);
        assert_eq!(stdout(&out), "6", "{caller}: {}", stderr(&out));
    }
}

#[test]
fn a_generated_module_checks_requirements() {
    let scripts = Scripts::new("module", &[("need.nu", NEED)]);
    let out = scripts.nus(&["generate", "need.nu", "-o", "need-module.nu"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let source = "use need-module.nu; try { need-module module } catch {|err| $err.msg }";
    let run = |token: bool| {
        let mut command = scripts.command("nu", &["-n", "-c", source]);
        if token {
            command.env(TOKEN, "secret");
        }
        command.output().unwrap()
    };
    let out = run(false);
    assert_eq!(stdout(&out), MISSING, "{}", stderr(&out));
    let out = run(true);
    assert_eq!(stdout(&out), "hello module", "{}", stderr(&out));
}

#[test]
fn a_plan_lists_what_called_scripts_require() {
    let scripts = Scripts::new(
        "plan",
        &[
            ("need.nu", NEED),
            ("call.nu", "#!/usr/bin/env nus\n./need.nu\n"),
            ("outer.nu", "#!/usr/bin/env nus\n./call.nu\n"),
            (
                "maybe.nu",
                "#!/usr/bin/env nus\n#USAGE flag \"--deploy\"\nif $usage.flags.deploy { ./need.nu }\n",
            ),
        ],
    );
    assert_eq!(
        scripts.still_requires(&["need.nu"]),
        [need("nusage-require")]
    );
    assert_eq!(
        scripts.still_requires(&["call.nu"]),
        [need("script:./need.nu")]
    );
    assert_eq!(
        scripts.still_requires(&["outer.nu"]),
        [need("script:./need.nu")]
    );

    // Either the variable or the capability satisfies it, through every level of calls.
    for script in ["need.nu", "call.nu", "outer.nu"] {
        for supplied in [
            ["--var", "NUSAGE_TEST_TOKEN=secret"],
            ["--capability", "credential:test"],
        ] {
            let args = [&supplied[..], &[script]].concat();
            assert_eq!(scripts.still_requires(&args), [], "{args:?}");
        }
    }

    // The report covers every call of a script, so the arguments don't matter.
    for flags in [&[][..], &["--deploy"]] {
        assert_eq!(
            scripts.still_requires(&[&["maybe.nu", "--"], flags].concat()),
            [need("script:./need.nu")],
            "{flags:?}"
        );
    }
}
