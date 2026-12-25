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

/// What each call gives, or the exit code of its error, and what they printed to stderr.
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
            format!("(try {{ {{value: ({call})}} }} catch {{|e| {{exit: $e.exit_code?}} }})")
        })
        .collect();
    format!("[{}] | to json --raw", calls.join("\n"))
}

/// The only line in which nusage says that it can't read a declared result.
fn warning(stderr: &str) -> &str {
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("cannot read the declared result"))
        .collect();
    let [line] = lines[..] else {
        panic!("{lines:?} in {stderr}");
    };
    assert!(line.contains("so this call returns text: "), "{line}");
    for noise in ["mise ERROR", "Version: ", "--verbose"] {
        assert!(!line.contains(noise), "{line}");
    }
    line
}

/// One call that nusage can't look up: what it gives, the reason, and all of stderr.
fn unread(command: &mut Command) -> (Value, String, String) {
    let (mut results, stderr) = calls(command);
    let line = warning(&stderr).to_owned();
    (results.remove(0), line, stderr)
}

fn quiet(stderr: &str) {
    for warning in ["WARN", "ERROR", "nus", "not found"] {
        assert!(!stderr.contains(warning), "{stderr}");
    }
}

pub fn first_call_in_an_untrusted_project(root: &Path, start: Start) {
    let ok = json!({"value": {"ok": true}});
    for (name, task) in [("task", "rows"), ("dependency", "facade")] {
        let project = Project::new(&root.join(name), CONFIG);
        let call = format!("mise run {task}");
        assert!(!project.is_trusted());
        let (results, stderr) = calls(&mut start(&project, &code(&[&call, &call])));
        assert_eq!(results, [ok.clone(), ok.clone()], "{task}");
        quiet(&stderr);
        assert!(project.is_trusted());
        assert_eq!(project.runs(), 2, "{task}");
    }
}

/// Mise trusts no project by itself in paranoid mode, or for the help of a task.
pub fn refused_trust(root: &Path, start: Start) {
    for (name, call, paranoid) in [
        ("paranoid", "mise run rows", "1"),
        ("paranoid_facade", "mise run facade", "1"),
        ("help", "mise run rows --help", "0"),
    ] {
        let project = Project::new(&root.join(name), CONFIG);
        let (result, line, stderr) =
            unread(start(&project, &code(&[call])).env("MISE_PARANOID", paranoid));
        assert!(line.contains("are not trusted"), "{line}");
        assert!(line.contains("mise trust"), "{line}");
        assert!(stderr.contains("mise ERROR"), "{stderr}");
        assert_eq!(result, json!({"exit": 1}), "{stderr}");
        assert!(!project.is_trusted());
        assert_eq!(project.runs(), 0);
    }
}

/// The errors and exit codes of Mise come through when it can't run the task either.
pub fn failed_lookups(root: &Path, start: Start) {
    let project = Project::new(&root.join("project"), CONFIG);
    let (result, line, stderr) = unread(&mut start(&project, &code(&["mise run nope"])));
    assert_eq!(result, json!({"exit": 1}));
    assert!(line.contains("result of `nope`, so"), "{line}");
    assert!(line.contains("Task not found: nope"), "{line}");
    assert!(stderr.contains("mise ERROR no task nope found"), "{stderr}");

    let (result, line, stderr) = unread(&mut start(&project, &code(&["mise run broken_facade"])));
    assert_eq!(result, json!({"exit": 1}));
    assert!(line.contains("result of `broken_facade`"), "{line}");
    assert!(line.contains("its dependency `nowhere`"), "{line}");
    assert!(
        stderr.contains("mise ERROR task not found: nowhere"),
        "{stderr}"
    );

    let uncaught = start(&project, "mise run nope").output().unwrap();
    assert_eq!(uncaught.status.code(), Some(1), "{uncaught:?}");
    warning(&String::from_utf8_lossy(&uncaught.stderr));

    let broken = Project::new(&root.join("broken"), "[tasks.rows]\nrun = 1 2\n");
    let (result, line, stderr) = unread(&mut start(&broken, &code(&["mise run rows"])));
    assert_eq!(result, json!({"exit": 1}));
    assert!(line.contains("Invalid TOML"), "{line}");
    assert!(
        stderr.contains("× Invalid TOML in config file\n"),
        "{stderr}"
    );
}

/// Calls that work in plain Mise, although `mise tasks info` finds no task or prints something new.
pub fn calls_that_only_mise_understands(root: &Path, start: Start) {
    let project = Project::new(&root.join("project"), CONFIG);
    project.script("project/mise-tasks/fresh", "#!/bin/sh\necho fresh\n");
    fs::set_permissions(
        project.dir().join("mise-tasks/fresh"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let (result, line, _) = unread(&mut start(&project, &code(&["mise run -y fresh"])));
    assert_eq!(result, json!({"value": "fresh"}));
    assert!(line.contains("Task not found: fresh"), "{line}");

    // A Mise that prints JSON of a shape nobody knows yet.
    let newer = Project::new(&root.join("newer"), CONFIG);
    for (info, why) in [
        (
            json!({"name": "text", "run": 5}),
            "invalid `mise tasks info --json` output",
        ),
        (
            json!({"name": "text", "usage_spec": {"outputs": [{"name": "json", "framing": "cbor"}]}}),
            "cbor",
        ),
        (
            json!({"name": "text", "usage_spec": {"outputs": "json"}}),
            "outputs",
        ),
    ] {
        newer.script(
            "bin/mise",
            &format!("#!/bin/sh\nif [ \"$1\" = tasks ]; then echo '{info}'; exit; fi\nPATH=${{PATH#*:}} exec mise \"$@\"\n"),
        );
        let (result, line, _) = unread(&mut start(&newer, &code(&["mise run text"])));
        assert_eq!(result, json!({"value": "text"}), "{info}");
        assert!(line.contains(why), "{line}");
    }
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
    quiet(&stderr);
}

/// Mise's JSON has a dependency as one string while a template in it waits for the arguments of the task.
pub fn dependencies_with_arguments(root: &Path, start: Start) {
    let project = Project::new(
        root,
        r##"
[tasks.arg]
usage = '''
arg "<val>"
arg "[more]"
output ("record<val: string, more: string>")"json" default=#true
'''
run = '''printf '{"val":"%s","more":"%s"}' "$usage_val" "$usage_more"'''

[tasks.forward]
usage = 'arg "<val>"'
depends = ["arg {{ usage.val }}"]

[tasks.quoted]
usage = 'arg "<val>"'
depends = ["arg {{ usage.val }} 'two words'"]

[tasks.variable]
usage = 'arg "<val>"'
depends = ["LEVEL=1 arg \"{{ usage.val }}\""]

# Only Mise can fill this one in, but `free` declares the same result for any argument.
[tasks.filtered]
usage = 'arg "<val>"'
depends = ["free {{ usage.val | upper }}"]

[tasks.free]
usage = '''
arg "[val]"
output ("record<val: string>")"json" default=#true
'''
run = '''printf '{"val":"%s"}' "$usage_val"'''

[tasks.optional]
usage = 'arg "<val>"'
depends = [{ task = "arg {{ usage.val }}", optional = true }]
"##,
    );
    let (results, stderr) = calls(&mut start(
        &project,
        &code(&[
            "mise run forward hi",
            "mise run forward 'a b'",
            "mise run quoted hi",
            "mise run variable 'a b'",
            "mise run filtered hi",
            "mise run optional hi",
        ]),
    ));
    let expected = [
        json!({"val": "hi", "more": ""}),
        json!({"val": "a", "more": "b"}),
        json!({"val": "hi", "more": "two words"}),
        json!({"val": "a b", "more": ""}),
        json!({"val": "HI"}),
        json!({"val": "hi", "more": ""}),
    ]
    .map(|value| json!({ "value": value }));
    assert_eq!(results, expected, "{stderr}");
    quiet(&stderr);

    // Mise reports arguments that the task doesn't take.
    let (results, stderr) = calls(&mut start(&project, &code(&["mise run forward"])));
    assert_eq!(results, [json!({"exit": 1})], "{stderr}");
    assert!(!stderr.contains("cannot read"), "{stderr}");
}

/// Mise runs only the named task when a setting, its variable or `--skip-deps` says so, but not for `--no-deps`.
pub fn skipped_dependencies(root: &Path, start: Start) {
    let decoded = json!({"value": {"ok": true}});
    let nothing = json!({"value": ""});

    let project = Project::new(&root.join("project"), CONFIG);
    let (results, stderr) = calls(&mut start(
        &project,
        &code(&["mise run --no-deps facade", "mise run --skip-deps facade"]),
    ));
    assert_eq!(results, [decoded.clone(), nothing.clone()], "{stderr}");
    quiet(&stderr);

    let facades = code(&["mise run facade", "mise run broken_facade", "mise run rows"]);
    let expected = [nothing.clone(), nothing, decoded];
    let (results, stderr) = calls(start(&project, &facades).env("MISE_TASK_SKIP_DEPENDS", "1"));
    assert_eq!(results, expected, "{stderr}");
    quiet(&stderr);

    let config = format!("[settings.task]\nskip_depends = true\n{CONFIG}");
    let project = Project::new(&root.join("setting"), &config);
    let (results, stderr) = calls(&mut start(&project, &facades));
    assert_eq!(results, expected, "{stderr}");
    quiet(&stderr);
}

/// Mise ignores `-E` after the value of another flag, such as `-C sub`, so the lookup has to as well.
pub fn profiles(root: &Path, start: Start) {
    let project = Project::new(root, "[tasks.base]\nrun = \"echo base\"\n");
    fs::write(
        project.dir().join("mise.test.toml"),
        r##"
[tasks.base]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''echo '{"ok":true}' '''
"##,
    )
    .unwrap();
    let (results, stderr) = calls(&mut start(
        &project,
        &code(&[
            "mise run -E test base",
            "mise run --env=test -C . base",
            "mise run -q -E test -j 1 base",
            "mise run -C . -E test base",
            "mise run -j 1 --env=test base",
        ]),
    ));
    let decoded = json!({"value": {"ok": true}});
    let text = json!({"value": "base"});
    assert_eq!(
        results,
        [&decoded, &decoded, &decoded, &text, &text].map(Value::clone),
        "{stderr}"
    );
    quiet(&stderr);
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
                ("colon", "\":leaf\""),
                ("bare", "\"leaf\""),
                ("relative", "\"./:leaf\""),
                ("global", "\"everywhere\""),
                ("shadowed", "\"shared\""),
                ("optional", "{ task = \"everywhere\", optional = true }"),
                (
                    "optional_shadowed",
                    "{ task = \"shared\", optional = true }"
                ),
                ("absent", "{ task = \"nowhere\", optional = true }"),
                ("missing", "\"nowhere\""),
            ]
            .map(|(name, dependency)| format!("[tasks.{name}]\ndepends = [{dependency}]\n"))
            .concat()
        ),
    )
    .unwrap();
    fs::write(
        root.join("home/.config/mise/config.toml"),
        format!(
            "[tasks.everywhere]\n{leaf}\n[tasks.shared]\n{leaf}\n[tasks.global_facade]\ndepends = [\"shared\"]\n"
        ),
    )
    .unwrap();
    let decoded = [
        "//sub:colon",
        "//sub:bare",
        "//sub:relative",
        "//sub:global",
        "//sub:shadowed",
        "//sub:optional",
        "//sub:optional_shadowed",
        "global_facade",
    ]
    .map(|task| format!("mise run {task}"));
    let (results, stderr) = calls(&mut start(
        &project,
        &code(&decoded.each_ref().map(String::as_str)),
    ));
    for (result, call) in results.iter().zip(&decoded) {
        assert_eq!(*result, json!({"value": {"ok": true}}), "{call}: {stderr}");
    }
    quiet(&stderr);

    let (results, stderr) = calls(&mut start(&project, &code(&["mise run //sub:absent"])));
    assert_eq!(results, [json!({"value": ""})]);
    quiet(&stderr);

    let (result, line, _) = unread(&mut start(&project, &code(&["mise run //sub:missing"])));
    assert_eq!(result, json!({"exit": 1}));
    assert!(line.contains("its dependency `nowhere`"), "{line}");
}
