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

#[cfg(unix)]
#[test]
fn module_scripts_mise_extends_and_task_type_annotations_work_end_to_end() {
    let dir = scripts(&[
        (
            ".config/mise/conf.d/core.toml",
            r#"
[task_templates.resource]
tags = ["node"]
usage = """
arg "<name>"
flag "--assert"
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

    // 1. `#MISE extends="resource"` + `def main [usage]`: bare call resolves `nu`, `--assert` succeeds silently.
    let Some(bin_ok) = nus(&dir, ".config/mise/tasks/env/bin.nu", &["nu"], None) else {
        return;
    };
    assert!(bin_ok.status.success(), "{bin_ok:?}");
    assert!(stdout(&bin_ok).contains("nu"), "{bin_ok:?}");

    let bin_assert = nus(
        &dir,
        ".config/mise/tasks/env/bin.nu",
        &["nu", "--assert"],
        None,
    )
    .unwrap();
    assert!(bin_assert.status.success(), "{bin_assert:?}");
    assert_eq!(stdout(&bin_assert), "");

    // 2. Task-backed KDL type `(env:bin)` and union `oneof<demo:item, env:bin>` resolve in-process.
    let open_ok = nus(
        &dir,
        ".config/mise/tasks/app/open.nu",
        &["--target", "ITEM-1"],
        None,
    )
    .unwrap();
    assert!(open_ok.status.success(), "{open_ok:?}");
    assert_eq!(
        stdout(&open_ok),
        "{bin_exists: true, target: {kind: \"demo:item\", id: \"ITEM-1\"}}"
    );

    // 3. Invalid `(env:bin)` fails before `open.nu` runs.
    let open_bad = nus(
        &dir,
        ".config/mise/tasks/app/open.nu",
        &["--bin", "definitely-not-a-real-binary-xyz"],
        None,
    )
    .unwrap();
    assert!(!open_bad.status.success(), "{open_bad:?}");
    let stderr = String::from_utf8_lossy(&open_bad.stderr);
    assert!(stderr.contains("executable not found"), "{stderr}");

    // 4. `nus prelude` types `$usage.flags.bin` as `path` and `$usage.flags.target` as `oneof<...>`.
    let prelude = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "prelude",
            &dir.join(".config/mise/tasks/app/open.nu").to_string_lossy(),
        ])
        .output()
        .unwrap();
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
        generated.contains("nothing -> record<verdict: string, score: float>"),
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
