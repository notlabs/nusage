//! The secrets that Mise grants a task, in the check of the script it runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const NUS: &str = env!("CARGO_BIN_EXE_nus");

/// Reads the secret itself.
const DEPLOY: &str = "#!/usr/bin/env nus\n$env.DEPLOY_KEY | str length\n";

/// Takes the secret as a parameter, which other users of the machine can list.
const FLAG: &str = "#!/usr/bin/env nus\n#USAGE flag \"--key <key>\" env=\"DEPLOY_KEY\"\n$usage.flags.key? | default \"\" | str length\n";

struct Project(tempfile::TempDir);

impl Project {
    /// A trusted Mise project of `files`.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            executable(&path);
        }
        Self(dir)
    }

    fn command(&self, args: &[&str]) -> Command {
        let dir = self.0.path();
        let mut command = Command::new(NUS);
        command
            .args(args)
            .current_dir(dir)
            .env("MISE_TRUSTED_CONFIG_PATHS", dir)
            .env("MISE_CONFIG_DIR", dir.join(".mise-config"))
            .env(
                "MISE_GLOBAL_CONFIG_FILE",
                dir.join(".mise-config/config.toml"),
            )
            .env("MISE_STATE_DIR", dir.join(".mise-state"))
            .env("MISE_CEILING_PATHS", dir.parent().unwrap())
            .env_remove("MISE_ENV")
            .env_remove("DEPLOY_KEY")
            .stdin(Stdio::null());
        // The tests are a Mise task themselves, and `nus` would take the script as part of that one.
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("MISE_TASK_") || name.starts_with("NUS_") {
                command.env_remove(&*name);
            }
        }
        command
    }

    fn check(&self, target: &str) -> Output {
        self.command(&["check", target]).output().unwrap()
    }

    /// The check of `target` fails, and says all of `expected`.
    fn refuses(&self, target: &str, expected: &[&str]) {
        let out = self.check(target);
        let said = stderr(&out);
        assert!(!out.status.success(), "{target} passed");
        for text in expected {
            assert!(said.contains(text), "{target}: no {text:?} in: {said}");
        }
    }

    /// The check of `target` passes, and says nothing.
    fn accepts(&self, target: &str) {
        let out = self.check(target);
        assert!(out.status.success(), "{target}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{target}");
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

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

/// For `env = { DB = "{{ secrets.PASSWORD }}" }` Mise lists `PASSWORD`, and gives the task `DB`.
#[test]
fn a_task_gets_the_variable_composed_from_a_secret() {
    let project = Project::new(&[
        (
            "mise.toml",
            r#"
[tasks.composed]
file = "composed.nu"
env = { DB = "postgres://app:{{ secrets.PASSWORD }}@db" }
"#,
        ),
        (
            "composed.nu",
            "#!/usr/bin/env nus\n[$env.DB $env.PASSWORD] | str join\n",
        ),
        (
            "flag.nu",
            "#!/usr/bin/env nus\n#USAGE flag \"--db <url>\" env=\"DB\"\n$usage.flags.db? | default \"\" | str length\n",
        ),
    ]);
    project.accepts("flag.nu");
    std::fs::write(
        project.0.path().join("mise.toml"),
        "[tasks.flag]\nfile = \"flag.nu\"\nenv = { DB = \"postgres://app:{{ secrets.PASSWORD }}@db\" }\n",
    )
    .unwrap();
    project.refuses("flag.nu", &["--db <url>", "`DB`", "`flag`"]);
}

#[test]
fn a_check_refuses_a_parameter_with_a_secret_from_mise_toml() {
    let project = Project::new(&[
        (
            "mise.toml",
            r#"
[tasks.deploy]
file = "deploy.nu"
secrets = ["DEPLOY_KEY"]

[tasks.staging]
file = "{{config_root}}/deploy.nu"
secrets = ["DEPLOY_KEY", "STAGING_KEY"]

[tasks.preview]
file = "deploy.nu"

[tasks.reads]
file = "reads.nu"
secrets = ["DEPLOY_KEY"]

[tasks.other]
file = "other.nu"
secrets = ["OTHER_KEY"]
"#,
        ),
        ("deploy.nu", FLAG),
        ("other.nu", FLAG),
        ("free.nu", FLAG),
        ("reads.nu", DEPLOY),
    ]);
    project.refuses(
        "deploy.nu",
        &[
            "deploy.nu:2: `--key <key>` takes the secret in `DEPLOY_KEY`",
            "which Mise grants to `deploy`, `staging`,",
            "$env.DEPLOY_KEY",
        ],
    );
    // A task has to run the script, and to get the variable that the parameter reads.
    for script in ["other.nu", "free.nu", "reads.nu"] {
        project.accepts(script);
    }
    // Supplied facts stand for the host.
    let out = project
        .command(&[
            "check",
            "--context-json",
            r#"{"usage_env": {}}"#,
            "deploy.nu",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn a_grant_reaches_the_commands_the_script_runs() {
    let group = "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE flag \"--token <t>\" env=\"SHARED\" global=#true\n#USAGE flag \"--own <t>\" env=\"OWN\"\n";
    let leaf = "#!/usr/bin/env nus\n#USAGE flag \"--key <key>\" env=\"DEPLOY_KEY\"\n$usage.flags.key? | default \"\" | str length\n";
    let config = |file: &str, key: &str| {
        format!("[tasks.tool]\nfile = \"tool/{file}\"\nsecrets = [\"{key}\"]\n")
    };
    let project = Project::new(&[
        ("mise.toml", &config("mod.nu", "DEPLOY_KEY")),
        ("tool/mod.nu", group),
        ("tool/up.nu", leaf),
        ("tool/down.nu", "#!/usr/bin/env nus\n1\n"),
    ]);
    let grant = |file: &str, key: &str| {
        std::fs::write(project.0.path().join("mise.toml"), config(file, key)).unwrap();
    };
    // The task runs the group, so its secrets are there for every command.
    for target in ["tool", "tool/mod.nu", "tool/up.nu"] {
        project.refuses(target, &["up.nu:2: `up`: `--key <key>`", "`tool`"]);
    }
    project.accepts("tool/down.nu");

    // One command's secrets are not there for another.
    grant("down.nu", "DEPLOY_KEY");
    project.accepts("tool");
    // A command takes the global flags of its group, and not the others.
    grant("down.nu", "OWN");
    project.accepts("tool");
    grant("down.nu", "SHARED");
    project.refuses("tool", &["mod.nu:3: `--token <t>`", "`tool`"]);
}

#[test]
fn a_check_does_not_need_mise() {
    let project = Project::new(&[
        (
            "mise.toml",
            "[tasks.deploy]\nfile = \"deploy.nu\"\nsecrets = [\"DEPLOY_KEY\"]\n",
        ),
        ("deploy.nu", FLAG),
        ("reads.nu", DEPLOY),
    ]);
    let nowhere: PathBuf = project.0.path().join("no-tools");
    let out = project
        .command(&["check", "deploy.nu"])
        .env("PATH", &nowhere)
        .output()
        .unwrap();
    assert_eq!((out.status.code(), stderr(&out)), (Some(0), String::new()));

    // Where Mise won't read the config, the check passes and says what it left out.
    let untrusted = |target: &str| {
        project
            .command(&["check", target])
            .env_remove("MISE_TRUSTED_CONFIG_PATHS")
            .env_remove("MISE_YES")
            .env("MISE_PARANOID", "1")
            .output()
            .unwrap()
    };
    let out = untrusted("deploy.nu");
    let said = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(
        said.starts_with("warning: ") && said.contains("not trusted"),
        "{said}"
    );
    // A script whose parameters read no variable is checked without asking Mise at all.
    let out = untrusted("reads.nu");
    assert_eq!((out.status.code(), stderr(&out)), (Some(0), String::new()));
}

#[test]
fn a_check_refuses_a_secret_parameter_inherited_from_a_template() {
    let project = Project::new(&[
        (
            "mise.toml",
            r#"
[task_templates.base]
usage = 'flag "--token <t>" env="SECRET_KEY"'

[tasks.secret_task]
file = "secret_task.nu"
extends = "base"
secrets = ["SECRET_KEY"]

[tasks.plain_task]
file = "plain_task.nu"
extends = "base"
"#,
        ),
        (
            "secret_task.nu",
            "#!/usr/bin/env nus\n#MISE extends=\"base\"\n$usage.flags.token? | default \"\" | str length\n",
        ),
        (
            "plain_task.nu",
            "#!/usr/bin/env nus\n#MISE extends=\"base\"\n$usage.flags.token? | default \"\" | str length\n",
        ),
    ]);
    let dir = project.0.path();
    let home = dir.join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let check_isolated = |target: &str| {
        project
            .command(&["check", target])
            .env("HOME", &home)
            .env("MISE_DATA_DIR", dir.join(".mise-data"))
            .env("MISE_CACHE_DIR", dir.join(".mise-cache"))
            .env_remove("SECRET_KEY")
            .output()
            .unwrap()
    };

    let refused = check_isolated("secret_task.nu");
    let refused_err = stderr(&refused);
    assert!(
        !refused.status.success(),
        "secret parameter inherited from template must be refused"
    );
    for expected in [
        "--token <t>",
        "`SECRET_KEY`",
        "`secret_task`",
        "$env.SECRET_KEY",
    ] {
        assert!(
            refused_err.contains(expected),
            "expected {expected:?} in: {refused_err}"
        );
    }

    let accepted = check_isolated("plain_task.nu");
    assert!(
        accepted.status.success(),
        "task extending template without SECRET_KEY grant must pass: {}",
        stderr(&accepted)
    );
}
