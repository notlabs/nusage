//! What `mise run` gives when Mise can't say what a task declares.
//! The wrapper asks the plugin or the `nus` program, and the tests of both crates hold it to the same answers.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

/// The setting in `[env]` is one that Mise loads only from a project it trusts.
const CONFIG: &str = r##"
[env]
NEEDS_TRUST = "yes"

[tasks.rows]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''echo x >> ran; echo '{"ok":true}' '''

[tasks.facade]
depends = ["rows"]

[tasks.broken_facade]
depends = ["nowhere"]

[tasks.optional_facade]
depends = [{ task = "nowhere", optional = true }]

[tasks.default]
run = "echo default"

[tasks.text]
run = "echo text"

[tasks."part:one"]
run = "echo one"

[tasks."part:two"]
run = "echo two"

[tasks.parallel]
run = [{ parallel = ["echo one", "echo two"] }]
"##;

/// A project of a user whose Mise has seen nothing yet.
pub struct Project {
    root: PathBuf,
}

impl Project {
    pub fn new(root: &Path, config: &str) -> Self {
        let project = Self {
            root: root.to_owned(),
        };
        fs::create_dir_all(project.dir()).unwrap();
        fs::create_dir_all(root.join("home/.config/mise")).unwrap();
        fs::write(project.dir().join("mise.toml"), config).unwrap();
        project
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join("project")
    }

    /// A command in the project without this process's environment, which can say that Mise is to trust everything, as `CI` does.
    pub fn command(&self, program: &str) -> Command {
        let nu = Command::new("nu")
            .args(["-n", "-c", "$nu.current-exe"])
            .output()
            .unwrap();
        assert!(nu.status.success(), "{nu:?}");
        let nu = String::from_utf8(nu.stdout).unwrap();
        let inherited = std::env::var_os("PATH").unwrap();
        let path = Path::new(program)
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .into_iter()
            .chain(Path::new(nu.trim()).parent())
            .map(Path::to_owned)
            .chain(std::env::split_paths(&inherited));
        let path = std::iter::once(self.root.join("bin")).chain(path);
        let mut command = Command::new(program);
        command
            .current_dir(self.dir())
            .env_clear()
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", self.root.join("home"))
            .env("MISE_STATE_DIR", self.root.join("state"))
            .env("MISE_CEILING_PATHS", &self.root);
        command
    }

    fn script(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn is_trusted(&self) -> bool {
        fs::read_dir(self.root.join("state/trusted-configs"))
            .is_ok_and(|mut records| records.next().is_some())
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.dir().join("ran")).map_or(0, |ran| ran.lines().count())
    }
}

/// Starts Nushell code that has the wrapper, in one of the two ways.
pub type Start = fn(&Project, &str) -> Command;

/// What each call gives, or the code and message of its error, and what they printed to stderr.
fn calls(command: &mut Command) -> (Vec<Value>, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&stderr).into_owned();
    assert!(status.success(), "{stderr}");
    (serde_json::from_slice(&stdout).unwrap(), stderr)
}

fn code(calls: &[&str]) -> String {
    let calls: Vec<String> = calls
        .iter()
        .map(|call| {
            format!(
                "(try {{ {{value: ({call})}} }} catch {{|e| {{code: $e.details?.code?, msg: $e.msg}} }})"
            )
        })
        .collect();
    format!("[{}] | to json --raw", calls.join("\n"))
}

/// The message of a call that ended before the task ran.
fn refusal(result: &Value) -> &str {
    assert_eq!(result["code"], "nus::mise::lookup", "{result}");
    let msg = result["msg"].as_str().unwrap();
    assert!(
        !msg.contains("not an existing script file") && !msg.starts_with("nus:"),
        "{msg}"
    );
    msg
}

pub fn first_call_in_an_untrusted_project(root: &Path, start: Start) {
    let ok = json!({"value": {"ok": true}});
    for (name, task) in [("task", "rows"), ("dependency", "facade")] {
        let project = Project::new(&root.join(name), CONFIG);
        let call = format!("mise run {task}");
        assert!(!project.is_trusted());
        let (results, _) = calls(&mut start(&project, &code(&[&call, &call])));
        assert_eq!(results, [ok.clone(), ok.clone()], "{task}");
        assert!(project.is_trusted());
        assert_eq!(project.runs(), 2, "{task}");
    }
}

/// Mise trusts no project by itself in paranoid mode, or for the help of a task.
pub fn refused_trust(root: &Path, start: Start) {
    let paranoid = Project::new(&root.join("paranoid"), CONFIG);
    let (results, _) = calls(
        start(&paranoid, &code(&["mise run rows", "mise run facade"])).env("MISE_PARANOID", "1"),
    );
    let help = Project::new(&root.join("help"), CONFIG);
    let (help_results, _) = calls(&mut start(&help, &code(&["mise run rows --help"])));
    for result in results.iter().chain(&help_results) {
        let msg = refusal(result);
        assert!(msg.contains("are not trusted"), "{msg}");
        assert!(msg.contains("mise trust"), "{msg}");
    }
    for project in [paranoid, help] {
        assert!(!project.is_trusted());
        assert_eq!(project.runs(), 0);
    }
}

pub fn failed_lookups(root: &Path, start: Start) {
    let project = Project::new(&root.join("project"), CONFIG);
    let (results, _) = calls(&mut start(
        &project,
        &code(&["mise run nope", "mise run broken_facade"]),
    ));
    for (result, task) in results.iter().zip(["nope", "nowhere"]) {
        let msg = refusal(result);
        assert!(msg.contains(&format!("Task not found: {task}")), "{msg}");
    }

    let uncaught = start(&project, "mise run nope").output().unwrap();
    assert!(!uncaught.status.success());
    let shown = String::from_utf8_lossy(&uncaught.stderr);
    assert_eq!(shown.matches("Task not found: nope").count(), 1, "{shown}");

    let broken = Project::new(&root.join("broken"), "[tasks.rows]\nrun = 1 2\n");
    let (results, _) = calls(&mut start(&broken, &code(&["mise run rows"])));
    let msg = refusal(&results[0]);
    assert!(msg.contains("Invalid TOML"), "{msg}");

    // A Mise whose answer nobody can read.
    let unreadable = Project::new(&root.join("unreadable"), CONFIG);
    unreadable.script(
        "bin/mise",
        "#!/bin/sh\nif [ \"$1\" = run ]; then echo x >> ran; else echo '{'; fi\n",
    );
    let (results, _) = calls(&mut start(&unreadable, &code(&["mise run rows"])));
    let msg = refusal(&results[0]);
    assert!(
        msg.starts_with("invalid `mise tasks info --json` output"),
        "{msg}"
    );
    assert_eq!(unreadable.runs(), 0);
}

/// `mise run` runs these, and none is a single task that declares something.
pub fn calls_without_a_lookup(root: &Path, start: Start) {
    let project = Project::new(root, CONFIG);
    project.script("project/loose.sh", "#!/bin/sh\necho loose \"$@\"\n");
    let absolute = format!(
        "mise run {}",
        project.dir().join("loose.sh").to_str().unwrap()
    );
    let (results, stderr) = calls(&mut start(
        &project,
        &code(&[
            "mise run text",
            "mise run ./loose.sh a",
            &absolute,
            "mise run -C .. ./project/loose.sh",
            "mise run -- text",
            "mise run optional_facade",
            "mise run 'part:*' | lines | str replace --regex '^.* ' '' | sort | str join ' '",
            "mise run parallel | lines | sort | str join ' '",
        ]),
    ));
    let texts = [
        "text",
        "loose a",
        "loose",
        "loose",
        "default text",
        "",
        "one two",
        "one two",
    ];
    assert_eq!(
        results,
        texts.map(|text| json!({ "value": text })),
        "{stderr}"
    );
    for warning in ["WARN", "ERROR", "nus", "not found"] {
        assert!(!stderr.contains(warning), "{stderr}");
    }
}

/// A dependency belongs to the project of the task that names it, not to the one of the current directory.
pub fn dependencies_in_a_monorepo(root: &Path, start: Start) {
    let project = Project::new(
        root,
        r##"
monorepo_root = true

[monorepo]
config_roots = ["sub"]

[tasks.leaf]
run = "echo the wrong leaf"

[tasks.shared]
run = "echo the wrong one"
"##,
    );
    let leaf = r#"usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''echo '{"ok":true}' '''"#;
    fs::create_dir(project.dir().join("sub")).unwrap();
    fs::write(
        project.dir().join("sub/mise.toml"),
        format!(
            "[tasks.leaf]\n{leaf}\n{}",
            [
                ("colon", ":leaf"),
                ("bare", "leaf"),
                ("relative", "./:leaf"),
                ("global", "everywhere"),
                ("shadowed", "shared"),
                ("missing", "nowhere"),
            ]
            .map(|(name, dependency)| format!("[tasks.{name}]\ndepends = [\"{dependency}\"]\n"))
            .concat()
        ),
    )
    .unwrap();
    fs::write(
        root.join("home/.config/mise/config.toml"),
        format!("[tasks.everywhere]\n{leaf}\n[tasks.shared]\nrun = \"echo shared\"\n"),
    )
    .unwrap();
    let (results, _) = calls(&mut start(
        &project,
        &code(
            &["colon", "bare", "relative", "global", "shadowed", "missing"]
                .map(|task| format!("mise run //sub:{task}"))
                .each_ref()
                .map(String::as_str),
        ),
    ));
    let ok = json!({"value": {"ok": true}});
    assert_eq!(results[..4], [ok.clone(), ok.clone(), ok.clone(), ok]);
    // Mise finds the global task, but `mise tasks info` only the other one of that name.
    assert_eq!(results[4], json!({"value": "shared"}));
    let msg = refusal(&results[5]);
    assert!(msg.contains("Task not found: //sub:nowhere"), "{msg}");
}
