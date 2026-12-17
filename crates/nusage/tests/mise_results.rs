//! Exercise the real Mise dependency graph through the script prelude.

use std::fs;
use std::path::Path;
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

fn caller(dir: &Path) -> Command {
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
        format!("[task_config]\nshell = {shell}\n{PROJECT}"),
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
    for tool in ["nu", "mise"] {
        if Command::new(tool).arg("--version").output().is_err() {
            assert!(
                std::env::var("CI").as_deref() != Ok("true"),
                "missing {tool}"
            );
            eprintln!("skipped: {tool} unavailable");
            return;
        }
    }
    let dir = std::env::temp_dir().join(format!("nusage-mise-results-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    // The active alias has the same output declaration in inspection and execution.
    // Usage treats a presence-only switch as present even when spelled =false.
    let model = caller(&dir).args(["model", "items"]).output().unwrap();
    assert!(model.status.success(), "{model:?}");
    let model = nuon::from_nuon(&String::from_utf8_lossy(&model.stdout), None).unwrap();
    let model = nusage_plugin::value::to_json(&model).unwrap();
    assert_eq!(model["commands"][0]["usage"]["select"], "--format");
    assert_eq!(model["commands"][0]["structured"]["name"], "yaml");
    let explained = caller(&dir)
        .args(["explain", "items", "--", "--force=false"])
        .output()
        .unwrap();
    assert!(explained.status.success(), "{explained:?}");
    let explained: serde_json::Value = serde_json::from_slice(&explained.stdout).unwrap();
    assert_eq!(explained["usage"]["flags"]["force"], true, "{explained}");
    assert_eq!(explained["usage"]["flags"]["format"], "text");
    assert!(!dir.join("executions").exists());
    let mut command = caller(&dir);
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

    // A failing task's malformed stdout must not replace its failure.
    let raw = run("^mise run -q failed");
    let failed = run("mise run failed");
    assert!(!raw.status.success(), "{raw:?}");
    assert_eq!(failed.status.code(), raw.status.code(), "{failed:?}");
    for output in [raw, failed] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.matches("task failed on purpose").count(),
            1,
            "{output:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}
