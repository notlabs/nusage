//! The secrets that Mise grants a task, in its plan and in the check of the script it runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

const NUS: &str = env!("CARGO_BIN_EXE_nus");

/// Reads the secret itself.
const DEPLOY: &str = "#!/usr/bin/env nus\n$env.DEPLOY_KEY | str length\n";

/// Takes the secret as a parameter, which other users of the machine can list.
const FLAG: &str = "#!/usr/bin/env nus\n#USAGE flag \"--key <key>\" env=\"DEPLOY_KEY\"\n$usage.flags.key? | default \"\" | str length\n";

struct Project(tempfile::TempDir);

impl Project {
    /// A trusted Mise project of `files`, or `None` where Mise is not installed, which it is in CI.
    fn new(files: &[(&str, &str)]) -> Option<Self> {
        if Command::new("mise").arg("--version").output().is_err() {
            assert_ne!(std::env::var("CI").as_deref(), Ok("true"), "missing mise");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            executable(&path);
        }
        Some(Self(dir))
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
        // The tests are a Mise task themselves, and `nus` would plan the script as part of that one.
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("MISE_TASK_") || name.starts_with("NUS_") {
                command.env_remove(&*name);
            }
        }
        command
    }

    /// The plan of a Mise task or of a script.
    fn plan(&self, args: &[&str]) -> Value {
        let out = self.command(&[&["plan"], args].concat()).output().unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|why| panic!("{args:?}: {why}: {}", stderr(&out)))
    }

    /// The capabilities that the plan says are still required.
    fn still_requires(&self, args: &[&str]) -> Vec<String> {
        let plan = self.plan(args);
        let entries = plan["analysis"]["still_requires"].as_array().unwrap();
        entries
            .iter()
            .map(|entry| entry["capability"].as_str().unwrap().to_string())
            .collect()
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

#[test]
fn a_plan_of_a_task_counts_its_secrets_and_a_plan_of_its_script_does_not() {
    let Some(project) = Project::new(&[
        (
            "mise.toml",
            r#"
[tasks.deploy]
file = "deploy.nu"
secrets = ["DEPLOY_KEY"]

[tasks.rooted]
file = "{{ config_root }}/deploy.nu"
secrets = ["DEPLOY_KEY"]

[tasks.outer]
file = "outer.nu"
secrets = ["DEPLOY_KEY"]

[tasks.other]
file = "deploy.nu"
secrets = ["OTHER_KEY"]

# Mise reads no `#MISE` line of a script that `file` names.
[tasks.header]
file = "header.nu"
"#,
        ),
        ("deploy.nu", DEPLOY),
        (
            "mise-tasks/ship.nu",
            "#!/usr/bin/env nus\n#MISE secrets=[\"DEPLOY_KEY\"]\n#USAGE arg \"<region>\"\n$env.DEPLOY_KEY | str length\n",
        ),
        (
            "header.nu",
            "#!/usr/bin/env nus\n#MISE secrets=[\"DEPLOY_KEY\"]\n$env.DEPLOY_KEY | str length\n",
        ),
        (
            "need.nu",
            "#!/usr/bin/env nus\n#NUSAGE nusage-require \"env:DEPLOY_KEY\" secret=#true\n#NUSAGE nusage-require \"credential:fleet\" env=\"DEPLOY_KEY\"\n$env.DEPLOY_KEY | str length\n",
        ),
        ("outer.nu", "#!/usr/bin/env nus\n./middle.nu\n"),
        ("middle.nu", "#!/usr/bin/env nus\n./need.nu\n"),
    ]) else {
        return;
    };
    let none: [&str; 0] = [];

    for task in [
        &["--mise", "deploy"][..],
        &["--mise", "rooted"],
        &["--mise", "ship", "eu"],
        &["--mise", "outer"],
    ] {
        assert_eq!(project.still_requires(task), none, "{task:?}");
    }
    assert_eq!(
        project.still_requires(&["--mise", "other"]),
        ["env:DEPLOY_KEY"]
    );
    assert_eq!(
        project.still_requires(&["--mise", "header"]),
        ["env:DEPLOY_KEY"]
    );

    // As a file, no task grants it anything.
    assert_eq!(project.still_requires(&["deploy.nu"]), ["env:DEPLOY_KEY"]);
    assert_eq!(
        project.still_requires(&["mise-tasks/ship.nu", "eu"]),
        ["env:DEPLOY_KEY"]
    );
    assert_eq!(
        project.still_requires(&["outer.nu"]),
        ["env:DEPLOY_KEY", "credential:fleet"]
    );

    // The report says which of the two it is about.
    let task = project.plan(&["--mise", "deploy"]);
    assert_eq!(task["call"]["public_task"], "deploy");
    assert_eq!(
        task["context"]["provided_capabilities"],
        json!(["env:DEPLOY_KEY", "task-context"])
    );
    let file = project.plan(&["deploy.nu"]);
    assert!(file["call"].get("public_task").is_none(), "{file}");
    assert!(
        file["context"].get("provided_capabilities").is_none(),
        "{file}"
    );
}

#[test]
fn a_grant_supplies_no_other_variable_of_the_same_capability() {
    let need = |key: &str| {
        format!(
            "#!/usr/bin/env nus\n#NUSAGE nusage-require \"credential:fleet\" env=\"{key}\" secret=#true\n1\n"
        )
    };
    let Some(project) = Project::new(&[
        (
            "mise.toml",
            "[tasks.both]\nfile = \"both.nu\"\nsecrets = [\"DEPLOY_KEY\"]\n",
        ),
        ("deploy.nu", &need("DEPLOY_KEY")),
        ("audit.nu", &need("AUDIT_KEY")),
        ("both.nu", "#!/usr/bin/env nus\n./deploy.nu\n./audit.nu\n"),
    ]) else {
        return;
    };
    let plan = project.plan(&["--mise", "both"]);
    let missing = plan["analysis"]["still_requires"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(missing[0]["env"], "AUDIT_KEY");
}

/// For `env = { DB = "{{ secrets.PASSWORD }}" }` Mise lists `PASSWORD`, and gives the task `DB`.
#[test]
fn a_task_gets_the_variable_composed_from_a_secret() {
    let Some(project) = Project::new(&[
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
    ]) else {
        return;
    };
    let plan = project.plan(&["--mise", "composed"]);
    let missing = plan["analysis"]["still_requires"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{missing:?}");
    assert_eq!(missing[0]["capability"], "env:PASSWORD");
    assert!(
        missing[0]["detail"]
            .as_str()
            .unwrap()
            .contains("--capability env:PASSWORD"),
        "{missing:?}"
    );
    let supplied = ["--capability", "env:PASSWORD", "--mise", "composed"];
    assert!(project.still_requires(&supplied).is_empty());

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
    let Some(project) = Project::new(&[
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
    ]) else {
        return;
    };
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
    let Some(project) = Project::new(&[
        ("mise.toml", &config("mod.nu", "DEPLOY_KEY")),
        ("tool/mod.nu", group),
        ("tool/up.nu", leaf),
        ("tool/down.nu", "#!/usr/bin/env nus\n1\n"),
    ]) else {
        return;
    };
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
    let Some(project) = Project::new(&[
        (
            "mise.toml",
            "[tasks.deploy]\nfile = \"deploy.nu\"\nsecrets = [\"DEPLOY_KEY\"]\n",
        ),
        ("deploy.nu", FLAG),
        ("reads.nu", DEPLOY),
    ]) else {
        return;
    };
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
    let Some(project) = Project::new(&[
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
    ]) else {
        return;
    };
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
