//! Exercise the real Mise dependency graph through the script prelude.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROJECT: &str = r##"
[tasks.catalog]
alias = "items"
usage = '''
flag "--format <format>" default="text"
flag "--force"
output "text" default=#true
output "yaml" media_type="application/yaml"
select "--format"
'''
depends = [{ task = "rows", args = ["--format={{ usage.format }}"] }]

[tasks.rows]
usage = 'flag "--format <format>" required=#true'
run = '''
"x" | save --append --raw executions
print --stderr "rows on stderr"
if $env.usage_format == "yaml" {
  print "---\nkind: setting\nid: 7\n---\nkind: style\nid: 8\n---\nkind: setting\nid: 7"
} else {
  print "human output"
}
'''

[tasks.plain]
usage = 'arg "<message>"'
run = 'print $env.usage_message'

# On Windows, Mise runs a file by the shell of `task_config` unless the task has its own.
[tasks.measure]
file = "measure.nu"
shell = "nus"

[tasks.packet]
file = "packet.nu"
shell = "nus"

[tasks.bytes]
file = "bytes.nu"
shell = "nus"

[tasks.dates]
file = "dates.nu"
shell = "nus"

[tasks.sale]
file = "sale.nu"
shell = "nus"

[tasks.report]
usage = '''
flag "--preview"
flag "--summary"
flag "--json" overrides="--preview" conflicts="--summary"
output "text" default=#true
output "json" framing="json" select="--json"
'''
run = '''
if $env.usage_json? == "true" { print '{"id":7}' } else { print "plain report" }
'''

[tasks.clock]
usage = '''
arg "<variant>"
output "json" framing="json" default=#true {
  schema #"{"type":"object","required":["at"],"properties":{"at":{"type":"integer","x-nu":{"type":"datetime","unit":"sec"}}}}"#
}
'''
run = '''
if $env.usage_variant == "valid" { print '{"at":0}' } else { print '{"at":"bad"}' }
'''

[tasks.malformed]
usage = 'output "yaml" media_type="application/yaml" default=#true'
run = 'print "["'

[tasks.failed]
usage = 'output "yaml" media_type="application/yaml" default=#true'
run = 'print "["; print --stderr "task failed on purpose"; exit 23'
"##;

fn caller(dir: &Path, project: &str) -> Command {
    let exe = Path::new(env!("CARGO_BIN_EXE_nus"));
    // The isolated project has no tools of its own. Use the actual Nu executable,
    // even when the parent project's PATH contains a Mise shim.
    let nu = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(nu.status.success(), "{nu:?}");
    let nu = String::from_utf8(nu.stdout).unwrap();
    let shell = serde_json::to_string(&format!(r#""{}" -n -c"#, nu.trim())).unwrap();
    fs::write(
        dir.join("mise.toml"),
        format!("[task_config]\nshell = {shell}\n{project}"),
    )
    .unwrap();
    let path = std::env::join_paths(
        [exe, Path::new(nu.trim())]
            .into_iter()
            .map(|file| file.parent().unwrap().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(exe);
    command
        .current_dir(dir)
        .env("PATH", path)
        // Mise writes to the home directory too, whatever its own directories are.
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("MISE_DATA_DIR", dir.join("data/mise"))
        .env("MISE_STATE_DIR", dir.join("state/mise"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("MISE_CONFIG_DIR", dir.join("config/mise"))
        .env(
            "MISE_GLOBAL_CONFIG_FILE",
            dir.join("config/mise/config.toml"),
        )
        .env("MISE_TRUSTED_CONFIG_PATHS", dir)
        .env("MISE_CEILING_PATHS", dir.parent().unwrap())
        .env_remove("MISE_TASK_NAME")
        .env_remove("MISE_ENV")
        .env_remove("__MISE_DIFF")
        .env_remove("__MISE_ORIG_PATH")
        .env_remove("__MISE_SESSION")
        .env_remove("NUS_MISE")
        .env_remove("NUS_MISE_VARS")
        .env_remove("NUS_MODULES")
        .env_remove("NUS_TOOLS");
    command
}

#[test]
fn mise_owns_execution_and_only_declared_results_are_decoded() {
    let dir = std::env::temp_dir().join(format!("nusage-mise-results-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    // Mise passes on the declared type only for a task that is a script.
    for (name, ty, format, value) in [
        (
            "measure",
            "record<at: datetime, size: filesize, elapsed: duration>",
            "json",
            "{at: 2024-01-01, size: 3kb, elapsed: 5sec}",
        ),
        (
            "packet",
            "record<at: datetime, body: binary>",
            "json",
            "{at: 2024-01-01, body: 0x[01 02]}",
        ),
        ("bytes", "record<body: binary>", "json", "{body: 0x[01 02]}"),
        (
            "dates",
            "table<made: datetime, sold: oneof<datetime, nothing>>",
            "csv",
            "[{made: 2024-01-01, sold: null}]",
        ),
        (
            "sale",
            "record<made: datetime, sold: oneof<datetime, nothing>>",
            "toml",
            "{made: 2024-01-01, sold: null}",
        ),
    ] {
        let script = dir.join(format!("{name}.nu"));
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env nus\n#USAGE output (\"{ty}\")\"{format}\" default=#true\n{value}\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    // The active alias has the same output declaration in inspection and execution.
    // Usage treats a presence-only switch as present even when spelled =false.
    let model = caller(&dir, PROJECT)
        .args(["model", "items"])
        .output()
        .unwrap();
    assert!(model.status.success(), "{model:?}");
    let model = nuon::from_nuon(&String::from_utf8_lossy(&model.stdout), None).unwrap();
    let model = nusage_plugin::value::to_json(&model).unwrap();
    assert_eq!(model["commands"][0]["usage"]["select"], "--format");
    assert_eq!(model["commands"][0]["structured"]["name"], "yaml");
    let explained = caller(&dir, PROJECT)
        .args(["explain", "items", "--", "--force=false"])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    let explained: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
    assert_eq!(explained["usage"]["flags"]["force"], true, "{explained}");
    assert_eq!(explained["usage"]["flags"]["format"], "text");
    assert!(!dir.join("executions").exists());
    let mut command = caller(&dir, PROJECT);
    command.arg("caller.nu");
    let mut run = |body: &str| {
        fs::write(
            dir.join("caller.nu"),
            format!("#!/usr/bin/env nus\n{body}\n"),
        )
        .unwrap();
        command.output().unwrap()
    };

    // A single leaf emits two identical rows and one other row. One invocation
    // must keep both copies and write exactly one marker.
    for (body, expected) in [
        ("^mise run -q catalog | str trim", "human output"),
        (
            "^mise run -q catalog --format=yaml | str contains 'kind: setting'",
            "true",
        ),
        (
            "mise run catalog | where kind == setting | get id | to json -r",
            "[7,7]",
        ),
        ("mise run items | get id | to json -r", "[7,8,7]"),
        (
            "mise run items --force=false | get id | to json -r",
            "[7,8,7]",
        ),
        (
            r#"mise run catalog --format="yaml" | get id | to json -r"#,
            "[7,8,7]",
        ),
        (
            "mise run catalog --format=yaml | get id | to json -r",
            "[7,8,7]",
        ),
        ("mise run catalog --format text | str trim", "human output"),
    ] {
        let out = run(body);
        assert!(out.status.success(), "{body}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected,
            "{body}: {out:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.matches("rows on stderr").count(),
            1,
            "{body}: {out:?}"
        );
        let marker = dir.join("executions");
        assert_eq!(fs::read(&marker).unwrap(), b"x", "{body}");
        fs::remove_file(marker).unwrap();
    }

    for (body, expected) in [
        ("(mise run measure) == (./measure.nu)", "true"),
        ("mise run packet | get body | to json -r", "[1,2]"),
        ("mise run packet | get at | describe", "datetime"),
        ("mise run bytes | get body | to json -r", "[1,2]"),
        ("mise run dates | get sold | to json -r", r#"[""]"#),
        ("mise run dates | get made.0 | describe", "datetime"),
        ("mise run sale | get sold", "<Nothing>"),
        ("mise run sale | get made | describe", "datetime"),
        ("mise run plain 'two words' | str trim", "two words"),
        ("mise run plain true | str trim", "true"),
        ("let n = 2; mise run plain $n | str trim", "2"),
        ("mise run report | get id", "7"),
        ("mise run report --preview | str trim", "plain report"),
        ("mise run report --summary | str trim", "plain report"),
    ] {
        let plain = run(body);
        assert!(plain.status.success(), "{body}: {plain:?}");
        assert_eq!(String::from_utf8_lossy(&plain.stdout).trim(), expected);
    }

    let clock = run("mise run clock valid | get at | describe --detailed | get type");
    assert!(clock.status.success(), "{clock:?}");
    assert_eq!(String::from_utf8_lossy(&clock.stdout).trim(), "datetime");
    let wrong = run("mise run clock invalid");
    assert!(!wrong.status.success(), "{wrong:?}");
    assert!(
        String::from_utf8_lossy(&wrong.stderr).contains("invalid task output"),
        "{wrong:?}"
    );

    let bad = run("mise run malformed");
    assert!(!bad.status.success(), "{bad:?}");
    assert!(
        String::from_utf8_lossy(&bad.stderr)
            .to_lowercase()
            .contains("yaml"),
        "{bad:?}"
    );

    // A failing task's malformed stdout must not replace its failure. Its text was shown while it
    // ran, and an uncaught error doesn't show it again.
    for body in ["^mise run -q failed", "mise run failed"] {
        let failed = run(body);
        assert_eq!(failed.status.code(), Some(23), "{failed:?}");
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert_eq!(
            stderr.matches("task failed on purpose").count(),
            1,
            "{failed:?}"
        );
        assert!(!stderr.to_lowercase().contains("yaml"), "{failed:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

const RUNS: &str = r##"
[settings]
experimental = true

[tasks.bad]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''print --stderr "disk is full"; exit 23'''

[tasks.after_bad]
depends = ["bad"]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''print "{\"ok\":true}"'''

[tasks.typed]
file = "typed.nu"

[tasks.dep]
usage = '''output ("record<dep: bool>")"json" default=#true'''
run = '''print --stderr "dep on stderr"; print "{\"dep\":true}"'''

[tasks.after_dep]
depends = ["dep"]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''print "{\"ok\":true}"'''

[tasks.quiet_dep]
silent = "stdout"
run = '''print "{\"dep\":true}"'''

[tasks.after_quiet_dep]
depends = ["quiet_dep"]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''print "{\"ok\":true}"'''

[tasks.fresh]
sources = ["input"]
outputs = ["fresh.out"]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''"x" | save --force fresh.out; print "{\"ok\":true}"'''

[tasks.fresh_rows]
sources = ["input"]
outputs = ["rows.out"]
usage = '''output ("record<ok: bool>")"rows" framing="jsonl" default=#true'''
run = '''"x" | save --force rows.out; print "{\"ok\":true}"'''

[tasks.fresh_after_dep]
depends = ["dep"]
sources = ["input"]
outputs = ["after.out"]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''"x" | save --force after.out; print "{\"ok\":true}"'''

[tasks.cached]
sources = ["input"]
outputs = ["cached.out"]
cache = { enabled = true }
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''"x" | save --force cached.out; print "{\"ok\":true}"'''

[tasks.facade]
depends = ["fresh"]

[tasks.no_rows]
sources = ["input"]
outputs = ["no_rows.out"]
cache = { enabled = true }
usage = '''output ("record<ok: bool>")"rows" framing="jsonl" default=#true'''
run = '''"x" | save --force no_rows.out'''

[tasks.wrong_shape]
depends = ["quiet_dep"]
usage = '''
output "json" default=#true {
  schema #"{"type":"object","properties":{"ok":{"type":"boolean"}}}"#
}
'''
run = '''print "{\"ok\":\"nope\"}"'''

[tasks.untyped]
run = '''print "untyped line"'''

[tasks.first_two]
raw = true
shell = "sh -c"
run = "head -n 2"

[tasks.nothing]
usage = '''output ("record<ok: bool>")"json" default=#true'''
run = '''print --stderr "no result"'''
"##;

/// Mise prints one stdout for all tasks of a run and nothing for a skipped one.
/// A typed call returns the result of the task it names, or an error that a script can read.
#[test]
fn a_typed_call_returns_its_own_result_or_says_why_not() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("input"), "1").unwrap();
    let typed = dir.join("typed.nu");
    fs::write(
        &typed,
        r#"#!/usr/bin/env nus
#USAGE output ("record<ok: bool>")"json" default=#true
#NUSAGE nusage-error ("record<id: int>")"NotFound"
print --stderr "typed is broken"
exit (if ($env.DECLARED? | is-empty) { 9 } else { print --stderr '{"_tag":"Err","error":{"_tag":"NotFound","id":7}}'; 3 })
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&typed, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = caller(dir, RUNS);
    command.arg("caller.nu");
    // Each call gives its value, or what its error says.
    let calls = |calls: &[&str]| {
        let list: Vec<String> = calls
            .iter()
            .map(|call| {
                format!(
                    "(try {{ {call} }} catch {{|e| $\"($e.details?.code? | default none)|($e.msg)|($e.details?.help?)\" }})"
                )
            })
            .collect();
        format!(
            "#!/usr/bin/env nus\n[{}] | to json --raw\n",
            list.join("\n")
        )
    };
    let mut run = |list: &[&str]| -> (Vec<serde_json::Value>, String) {
        fs::write(dir.join("caller.nu"), calls(list)).unwrap();
        let out = command.output().unwrap();
        assert!(out.status.success(), "{list:?}: {out:?}");
        (
            serde_json::from_slice(&out.stdout).unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let ok = serde_json::json!({"ok": true});
    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_string();

    // A failure has what the run printed to stderr, and its exit code.
    let (results, stderr) = run(&["mise run bad", "mise run after_bad"]);
    for result in &results {
        let result = text(result);
        assert!(result.starts_with("nus::exit::23|disk is full"), "{result}");
        assert!(result.ends_with("exited with code 23"), "{result}");
    }
    assert_eq!(stderr.matches("disk is full").count(), 2, "{stderr}");
    // A failure that a task with declared errors does not declare has them too.
    #[cfg(unix)]
    {
        let (results, stderr) = run(&[
            "mise run typed",
            "with-env {DECLARED: yes} { mise run typed }",
        ]);
        let result = text(&results[0]);
        assert!(
            result.starts_with("nus::exit::9|typed is broken"),
            "{result}"
        );
        assert_eq!(results[1]["error"]["id"], 7, "{results:?}");
        // The declared error is the value of the call, and only the other text shows.
        assert_eq!(stderr.matches("typed is broken").count(), 2, "{stderr}");
        assert!(!stderr.contains("NotFound"), "{stderr}");
    }

    // A dependency that prints makes the output unreadable, and the error says which one it was.
    let (results, stderr) = run(&[
        "mise run after_dep",
        "mise run after_quiet_dep",
        "mise run dep",
        "mise run wrong_shape",
    ]);
    let mixed = text(&results[0]);
    assert!(
        mixed.starts_with("nus::mise::unreadable|cannot read the result of `after_dep`"),
        "{mixed}"
    );
    assert!(mixed.contains("Mise also ran `dep`"), "{mixed}");
    assert_eq!(results[1], ok);
    assert_eq!(results[2], serde_json::json!({"dep": true}));
    assert_eq!(stderr.matches("dep on stderr").count(), 2, "{stderr}");
    let wrong = text(&results[3]);
    assert!(
        wrong.contains(r#""nope" is not of type "boolean""#),
        "{wrong}"
    );

    // The first run of each task gives its result.
    let (results, _) = run(&[
        "mise run fresh",
        "mise run cached",
        "mise run fresh_rows",
        "mise run no_rows",
    ]);
    assert_eq!(results[0], ok);
    assert_eq!(results[1], ok);
    assert_eq!(results[2], serde_json::json!([{"ok": true}]));
    assert_eq!(results[3], serde_json::json!([]));
    run(&["mise run fresh_after_dep"]);
    // Mise skips the second, and prints only the cached output again.
    let (results, _) = run(&[
        "mise run cached",
        "mise run fresh",
        "mise run facade",
        "mise run fresh_rows",
        "mise run fresh_after_dep",
        "mise run --report-file own.json fresh",
        "mise run --force fresh",
        "mise run nothing",
        "mise run no_rows",
    ]);
    assert_eq!(results[0], ok);
    for (result, task) in
        results[1..6]
            .iter()
            .zip(["fresh", "fresh", "fresh_rows", "fresh_after_dep", "fresh"])
    {
        let result = text(result);
        assert!(
            result.starts_with(&format!("nus::mise::skipped|Mise skipped `{task}`")),
            "{result}"
        );
    }
    assert!(dir.join("own.json").exists());
    assert_eq!(results[6], ok);
    assert!(text(&results[7]).starts_with("nus::mise::no_output|`nothing`"));
    assert_eq!(results[8], serde_json::json!([]));

    // At a prompt the task keeps the terminal, so the text is shown once and the error is Nushell's.
    let (results, stderr) = run(&[r#"
        ^nus mise-output --module | save wrapper.nu
        ^$nu.current-exe -n -i -c 'source wrapper.nu
            [(mise run dep) (try { mise run bad } catch {|e| $e.exit_code })] | to json --raw'
        | from json
    "#]);
    assert_eq!(results[0], serde_json::json!([{"dep": true}, 23]));
    assert_eq!(stderr.matches("disk is full").count(), 1, "{stderr}");

    // A task without a declared output prints wherever it is called, and reads its input as it comes.
    #[cfg(unix)]
    {
        fs::write(
            dir.join("caller.nu"),
            "#!/usr/bin/env nus\nmise run untyped\nprint after\n\"a\\nb\\nc\\n\" | mise run first_two\n^yes | mise run first_two\nprint end\n",
        )
        .unwrap();
        let out = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "untyped line\nafter\na\nb\ny\ny\nend\n",
            "{out:?}"
        );
    }
}

/// One declared error is enough to make a call return a result with `_tag`, and any number of them have to fit in it.
/// The errors of a task are only in its script, as Mise doesn't know `#NUSAGE`.
#[cfg(unix)]
#[test]
fn a_typed_call_returns_each_error_that_a_command_declares() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    for (name, script) in [
        (
            "item.nu",
            r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#USAGE output ("record<title: string>")"json" default=#true
#NUSAGE nusage-error ("record<id: string>")"NotFound"
#NUSAGE nusage-error ("record<owner: string>")"Forbidden"
match $usage.args.id {
  "a1" => { {_tag: "Ok", value: {title: "Lamp"}} }
  "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: {owner: "ann"}}} }
  "broken" => { print --stderr "disk is full"; exit 9 }
  "locked" => { print --stderr '{"_tag":"Err","error":{"_tag":"AuthRequired","data":null}}'; exit 3 }
  $id => { {_tag: "Err", error: {_tag: "NotFound", data: {id: $id}}} }
}
"#,
        ),
        (
            "items.nu",
            r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" {
#USAGE   arg "<id>"
#USAGE   output ("record<title: string>")"json" default=#true
#USAGE }
#USAGE cmd "count" { output ("record<all: int>")"json" default=#true }
#NUSAGE cmd "show" {
#NUSAGE   nusage-error ("record<id: string>")"NotFound"
#NUSAGE   nusage-error ("record<owner: string>")"Forbidden"
#NUSAGE }
export def show [usage] {
  match $usage.args.id {
    "a1" => { {_tag: "Ok", value: {title: "Lamp"}} }
    "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: {owner: "ann"}}} }
    "broken" => { print --stderr "disk is full"; exit 9 }
    "locked" => { print --stderr '{"_tag":"Err","error":{"_tag":"AuthRequired","data":null}}'; exit 3 }
    $id => { {_tag: "Err", error: {_tag: "NotFound", data: {id: $id}}} }
  }
}
export def count [usage] { {all: 2} }
"#,
        ),
        (
            "mistyped.nu",
            "#!/usr/bin/env nus\n#NUSAGE nusage-error (\"nonsense\")\"Broken\"\n{_tag: \"Ok\", value: 1}\n",
        ),
        (
            "duplicate.nu",
            "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n#NUSAGE nusage-error \"Missing\"\n#NUSAGE nusage-error \"Missing\"\n{_tag: \"Ok\", value: $usage.args.id}\n",
        ),
        (
            "only_not_found.nu",
            "#!/usr/bin/env nus\n#USAGE output (\"record<title: string>\")\"json\" default=#true\n#NUSAGE nusage-error (\"record<id: string>\")\"NotFound\"\n{_tag: \"Ok\", value: {title: \"Never\"}}\n",
        ),
    ] {
        let script_path = dir.join(name);
        fs::write(&script_path, script).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut project = ["item", "items", "mistyped", "duplicate"]
        .map(|name| format!("[tasks.{name}]\nfile = \"{name}.nu\"\n"))
        .concat();
    project.push_str(
        "[tasks.only_not_found]\nfile = \"only_not_found.nu\"\ndepends = [{ task = \"item\", args = [\"secret\"] }]\n",
    );

    for (task, path) in [("item", vec![]), ("items", vec!["show"])] {
        let model = caller(dir, &project)
            .args(["model", "--mise", "--json", task])
            .output()
            .unwrap();
        assert!(model.status.success(), "{model:?}");
        let model: serde_json::Value = serde_json::from_slice(&model.stdout).unwrap();
        let command = model["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|command| command["path"] == serde_json::json!(path))
            .unwrap_or_else(|| panic!("{model}"));
        let errors = command["errors"].as_array().unwrap();
        let tags: Vec<_> = errors.iter().map(|error| &error["tag"]).collect();
        assert_eq!(tags, ["NotFound", "Forbidden"]);
        assert!(errors.iter().all(|error| error.get("matcher").is_none()));
    }

    let mut command = caller(dir, &project);
    command.arg("caller.nu");
    let mut run = |calls: &[&str]| -> (Vec<serde_json::Value>, String) {
        let calls: Vec<String> = calls
            .iter()
            .map(|call| format!("(try {{ {call} }} catch {{|e| $e.details?.code? }})"))
            .collect();
        fs::write(
            dir.join("caller.nu"),
            format!(
                "#!/usr/bin/env nus\n[{}] | to json --raw\n",
                calls.join("\n")
            ),
        )
        .unwrap();
        let out = command.output().unwrap();
        assert!(out.status.success(), "{calls:?}: {out:?}");
        (
            serde_json::from_slice(&out.stdout).unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for task in ["item", "items show"] {
        let calls =
            ["a1", "secret", "nope", "broken", "locked"].map(|id| format!("mise run {task} {id}"));
        let (results, stderr) = run(&calls.each_ref().map(String::as_str));
        assert_eq!(
            results,
            [
                serde_json::json!({"_tag": "Ok", "value": {"title": "Lamp"}}),
                serde_json::json!({"_tag": "Err", "error": {"_tag": "Forbidden", "data": {"owner": "ann"}}}),
                serde_json::json!({"_tag": "Err", "error": {"_tag": "NotFound", "data": {"id": "nope"}}}),
                // No one declared this failure, so it is not a value.
                serde_json::json!("nus::exit::9"),
                // The script prints an error it does not declare, past the check of its result.
                serde_json::json!("nus::exit::3"),
            ],
            "{task}: {stderr}"
        );
        assert_eq!(stderr.matches("disk is full").count(), 1, "{stderr}");
        assert_eq!(stderr.matches("AuthRequired").count(), 1, "{stderr}");
        assert!(!stderr.contains("cannot read"), "{stderr}");
    }
    // The errors of one command don't change what another returns.
    let (results, _) = run(&["mise run items count"]);
    assert_eq!(results, [serde_json::json!({"all": 2})]);

    // An undeclared error envelope from a dependency raises exit 3 and stays on stderr.
    let (results, stderr) = run(&["mise run only_not_found"]);
    assert_eq!(results, [serde_json::json!("nus::exit::3")], "{stderr}");
    assert!(stderr.contains("\"Forbidden\""), "{stderr}");

    // A declaration that can't be read is reported, as the call can't return its errors then.
    let (_, stderr) = run(&["mise run mistyped"]);
    assert!(
        stderr.contains(
            "nus: cannot read the declared result of `mistyped`, so this call returns text: "
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("`nonsense` is not a Nushell type"),
        "{stderr}"
    );

    let (_, stderr) = run(&["mise run duplicate a1"]);
    assert!(
        stderr.contains(
            "nus: cannot read the declared result of `duplicate`, so this call returns text: "
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("error variant `Missing` declared more than once on the same command"),
        "{stderr}"
    );
}

/// Mise's task directory can have a `mod.nu` and other programs beside its scripts.
/// Nus runs none of them, so neither the errors of that tree nor a file in it that can't be read changes what they return.
#[cfg(unix)]
#[test]
fn a_program_beside_a_script_tree_takes_nothing_from_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let tasks = dir.join("tasks");
    fs::create_dir(&tasks).unwrap();
    let write = |name: &str, script: &str| {
        let path = tasks.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let version = "#!/usr/bin/env bash\n#USAGE output \"json\" framing=\"json\" default=#true\necho '{\"version\":\"1.2\"}'\n";
    write(
        "mod.nu",
        "#!/usr/bin/env nus\n#NUSAGE nusage-error \"NotFound\"\n",
    );
    write(
        "show.nu",
        "#!/usr/bin/env nus\n#USAGE arg \"<id>\"\n{_tag: \"Err\", error: {_tag: \"NotFound\", data: $usage.args.id}}\n",
    );
    write("version", version);
    // This one has the path of a command in the tree.
    write("show", version);
    write(
        "text",
        "#!/usr/bin/env bash\n#USAGE arg \"[x]\"\necho plain\n",
    );
    // Nushell runs this one, and it declares nothing.
    write("nu.nu", "#!/usr/bin/env nu\nprint plain\n");
    // A `#USAGE` line makes this one a command of the tree, but nus still doesn't run it.
    write(
        "nu_usage.nu",
        "#!/usr/bin/env nu\n#USAGE output \"json\" framing=\"json\" default=#true\nprint '{\"n\":1}'\n",
    );
    let project = [
        ("show", "show.nu"),
        ("version", "version"),
        ("twin", "show"),
        ("text", "text"),
        ("nu", "nu.nu"),
        ("nu_usage", "nu_usage.nu"),
    ]
    .map(|(task, file)| format!("[tasks.{task}]\nfile = \"tasks/{file}\"\n"))
    .concat();
    let run = |calls: &str| -> (serde_json::Value, String) {
        fs::write(
            dir.join("caller.nu"),
            format!("#!/usr/bin/env nus\n[{calls}] | to json --raw\n"),
        )
        .unwrap();
        let out = caller(dir, &project).arg("caller.nu").output().unwrap();
        assert!(out.status.success(), "{calls}: {out:?}");
        (
            serde_json::from_slice(&out.stdout).unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let programs =
        "(mise run version) (mise run twin) (mise run text) (mise run nu) (mise run nu_usage)";
    let results =
        serde_json::json!([{"version": "1.2"}, {"version": "1.2"}, "plain", "plain", {"n": 1}]);

    let (shown, stderr) = run("(mise run show a)");
    assert_eq!(
        shown,
        serde_json::json!([{"_tag": "Err", "error": {"_tag": "NotFound", "data": "a"}}]),
        "{stderr}"
    );
    let (printed, stderr) = run(programs);
    assert_eq!(printed, results, "{stderr}");

    write(
        "draft.nu",
        "#!/usr/bin/env nus\n#USAGE arg \"[a]\"\n#NUSAGE nusage-require \"net\"\n#USAGE arg \"[b]\"\n",
    );
    let (printed, stderr) = run(programs);
    assert_eq!(printed, results, "{stderr}");
    assert!(!stderr.contains("cannot read"), "{stderr}");
    // nus doesn't run a script of such a tree, and the call says why.
    let (shown, stderr) = run("(try { mise run show a } catch { \"failed\" })");
    assert_eq!(shown, serde_json::json!(["failed"]), "{stderr}");
    assert!(
        stderr.contains("nus: cannot read the declared result of `show`"),
        "{stderr}"
    );
    assert!(stderr.contains("draft.nu"), "{stderr}");
}

/// A module that implements a command of its parent needs no shebang, and neither does a script with a sidecar.
/// Both run with the errors of the parent, so a typed call returns them.
#[cfg(unix)]
#[test]
fn a_module_without_a_shebang_returns_the_errors_of_its_parent() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let tasks = dir.join("tasks");
    fs::create_dir(&tasks).unwrap();
    let output = r#"output "json" framing="json" default=#true"#;
    for (name, text) in [
        (
            "mod.nu",
            format!(
                "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"impl\" {{ {output}; }}\n#NUSAGE nusage-error \"NotFound\"\nexport use impl.nu\n"
            ),
        ),
        (
            "impl.nu",
            "export def main [usage] { {_tag: \"Err\", error: {_tag: \"NotFound\", data: \"impl\"}} }\n"
                .to_owned(),
        ),
        (
            "side.nu",
            "{_tag: \"Err\", error: {_tag: \"NotFound\", data: \"side\"}}\n".to_owned(),
        ),
        (".side.nu.usage.kdl", format!("{output}\n")),
    ] {
        let path = tasks.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Without the setting, `sh` runs a file that has no shebang.
    let project = ["impl", "side"]
        .map(|task| format!("[tasks.{task}]\nfile = \"tasks/{task}.nu\"\nshell = \"nus\"\n"))
        .concat()
        + "[settings]\nuse_file_shell_for_executable_tasks = true\n";
    fs::write(
        dir.join("caller.nu"),
        "#!/usr/bin/env nus\n[(mise run impl) (mise run side)] | to json --raw\n",
    )
    .unwrap();
    let out = caller(dir, &project).arg("caller.nu").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let results: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        results,
        serde_json::json!([
            {"_tag": "Err", "error": {"_tag": "NotFound", "data": "impl"}},
            {"_tag": "Err", "error": {"_tag": "NotFound", "data": "side"}},
        ]),
        "{out:?}"
    );
}

/// Typed and untyped declared errors keep the same types and JSON schemas in a Mise task's model as in its script's model.
#[cfg(unix)]
#[test]
fn mise_model_errors_match_script_model() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let script = dir.join("lookup.nu");
    fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE arg "<id>"
#NUSAGE nusage-error ("record<id: string>")"NotFound"
#NUSAGE nusage-error "Forbidden"
match $usage.args.id {
  "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: null}} }
  $id => { {_tag: "Err", error: {_tag: "NotFound", data: {id: $id}}} }
}
"#,
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let project = "[tasks.lookup]\nfile = \"lookup.nu\"\n";

    let script_out = caller(dir, project)
        .args(["model", "--json", script.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(script_out.status.success(), "{script_out:?}");
    let script_model: serde_json::Value = serde_json::from_slice(&script_out.stdout).unwrap();

    let task_out = caller(dir, project)
        .args(["model", "--mise", "--json", "lookup"])
        .output()
        .unwrap();
    assert!(task_out.status.success(), "{task_out:?}");
    let task_model: serde_json::Value = serde_json::from_slice(&task_out.stdout).unwrap();

    let script_errors = &script_model["commands"][0]["errors"];
    let task_errors = &task_model["commands"][0]["errors"];
    assert_eq!(task_errors, script_errors);
    assert_eq!(task_errors[1]["tag"], "Forbidden");
    assert_eq!(task_errors[1]["payload_type"], "any");
    assert_eq!(task_errors[1]["json_schema"], serde_json::json!({}));
}

/// `which` searches every directory of PATH for a command that is not loaded, which takes long where some are slow, as those of Windows are under WSL.
#[test]
fn no_nushell_code_searches_path_for_the_plugin() {
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut read = 0;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path
                .extension()
                .is_some_and(|ext| ext == "nu" || ext == "rs")
            {
                // Some of the code is in Rust strings, with its quotes escaped.
                let text = fs::read_to_string(&path).unwrap().replace('\\', "");
                assert!(!text.contains("which \"nus "), "{}", path.display());
                read += 1;
            }
        }
    }
    assert!(read > 50, "read only {read} files");
}

#[cfg(unix)]
#[test]
fn mise_depends_facade_with_bare_nuon_output_decodes_once() {
    let root = env::temp_dir().join(format!(
        "nusage-mise-facade-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let dir = root.join("proj");
    let duckdb = dir.join("lpg/duckdb");
    fs::create_dir_all(&duckdb).unwrap();
    let counter = dir.join("runs.txt");

    fs::write(
        dir.join("mise.toml"),
        r#"monorepo_root = true
[monorepo]
config_roots = ["lpg/duckdb"]

[tasks."lpg:query"]
depends = ["//lpg/duckdb:query"]

[tasks."lpg:query_declared"]
depends = ["//lpg/duckdb:query"]
usage = 'output ("list<record<id: int, label: string>>")"nuon" default=#true'

[tasks."lpg:query_text"]
depends = ["//lpg/duckdb:query"]
usage = 'output "text" default=#true'

[tasks."lpg:query_via_text"]
depends = ["//:lpg:query_text"]
"#,
    )
    .unwrap();
    fs::write(
        duckdb.join("mise.toml"),
        "[tasks.query]\nfile = \"query.nu\"\n",
    )
    .unwrap();
    let query_script = duckdb.join("query.nu");
    fs::write(
        &query_script,
        format!(
            "#!/usr/bin/env nus\n#USAGE output (\"list<record<id: int, label: string>>\")\"nuon\" default=#true\n\"x\" | save --append {}\n[{{id: 1, label: \"alpha\"}} {{id: 2, label: \"beta\"}}]\n",
            nusage_nu::word(&counter.to_string_lossy())
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(&query_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&query_script, perms).unwrap();

    let nu_exe = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
        .unwrap();
    assert!(nu_exe.status.success(), "{nu_exe:?}");
    let nu_dir = PathBuf::from(String::from_utf8(nu_exe.stdout).unwrap().trim())
        .parent()
        .unwrap()
        .to_path_buf();
    let mut paths = vec![
        PathBuf::from(env!("CARGO_BIN_EXE_nus"))
            .parent()
            .unwrap()
            .to_path_buf(),
        nu_dir,
    ];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(
            env::split_paths(&existing).filter(|p| !p.ends_with(Path::new("mise").join("shims"))),
        );
    }
    let path_env = env::join_paths(paths).unwrap();
    let base_cmd = |prog: &str| {
        let mut cmd = Command::new(prog);
        cmd.current_dir(&dir)
            .env("PATH", &path_env)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("MISE_DATA_DIR", root.join("mise-data"))
            .env("MISE_CEILING_PATHS", &root)
            .env("MISE_TRUSTED_CONFIG_PATHS", &dir)
            .env("MISE_CONFIG_DIR", root.join("cfg"))
            .env("MISE_GLOBAL_CONFIG_FILE", root.join("global.toml"))
            .env("MISE_YES", "1")
            .env_remove("MISE_ENV")
            .env_remove("MISE_TASK_NAME")
            .env_remove("NUS_MISE")
            .env_remove("NUS_MISE_VARS")
            .env_remove("NUS_MODULES")
            .env_remove("NUS_TOOLS");
        for (k, _) in env::vars() {
            if k.starts_with("__MISE_") {
                cmd.env_remove(k);
            }
        }
        cmd
    };

    // 1. Both the pure `depends` facade and the explicit bare-`nuon` facade select `format: "nuon"`.
    for task_name in [
        "//:lpg:query",
        "//:lpg:query_declared",
        "//lpg/duckdb:query",
    ] {
        let sel = base_cmd(env!("CARGO_BIN_EXE_nus"))
            .args(["mise-output", "--", task_name])
            .output()
            .unwrap();
        assert!(sel.status.success(), "{task_name}: {sel:?}");
        let info: serde_json::Value = serde_json::from_slice(&sel.stdout).unwrap();
        assert_eq!(info["format"], "nuon", "{task_name}: {info}");
        assert_eq!(info["objects"], false, "{task_name}: {info}");
    }

    // A facade declaring its own opaque/text output (or delegating through one) must NOT inherit the dependency's NUON decoder.
    for text_task in ["//:lpg:query_text", "//:lpg:query_via_text"] {
        let sel = base_cmd(env!("CARGO_BIN_EXE_nus"))
            .args(["mise-output", "--", text_task])
            .output()
            .unwrap();
        assert!(sel.status.success(), "{text_task}: {sel:?}");
        let info: serde_json::Value = serde_json::from_slice(&sel.stdout).unwrap();
        assert!(
            info.is_null(),
            "{text_task} declared text output and must stay null, got: {info}"
        );
    }

    // 2. Raw `^mise run -q //:lpg:query` emits decodable NUON on stdout and executes ONCE.
    let _ = fs::remove_file(&counter);
    let raw = base_cmd("mise")
        .args(["run", "-q", "//:lpg:query"])
        .output()
        .unwrap();
    assert!(raw.status.success(), "{raw:?}");
    let decoded = nuon::from_nuon(String::from_utf8_lossy(&raw.stdout).trim(), None)
        .expect("facade stdout must be decodable NUON");
    assert_eq!(decoded.as_list().unwrap().len(), 2);
    assert_eq!(fs::read_to_string(&counter).unwrap(), "x");

    // 3. `mise-run.nu` overlay wrapper returns native typed table/list and executes ONCE.
    let module_out = base_cmd(env!("CARGO_BIN_EXE_nus"))
        .args(["mise-output", "--module"])
        .output()
        .unwrap();
    assert!(module_out.status.success(), "{module_out:?}");
    let wrapper_file = root.join("mise-run.nu");
    fs::write(&wrapper_file, &module_out.stdout).unwrap();

    for task_name in ["//:lpg:query", "//:lpg:query_declared"] {
        let _ = fs::remove_file(&counter);
        let run = base_cmd("nu")
            .args([
                "-n",
                "-c",
                &format!(
                    "use {} *; let rows = (mise run {task_name}); [($rows | length) $rows.0.id $rows.1.label] | to nuon",
                    nusage_nu::word(&wrapper_file.to_string_lossy())
                ),
            ])
            .output()
            .unwrap();
        assert!(run.status.success(), "{task_name}: {run:?}");
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "[2, 1, beta]");
        assert_eq!(
            fs::read_to_string(&counter).unwrap(),
            "x",
            "{task_name} ran twice"
        );
    }

    fs::remove_dir_all(root).unwrap();
}
