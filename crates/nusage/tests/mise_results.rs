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

#[cfg(unix)]
#[test]
fn mise_depends_facade_with_bare_nuon_output_decodes_once() {
    if Command::new("mise").arg("--version").output().is_err()
        || Command::new("nu").arg("--version").output().is_err()
    {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "CI requires both mise and nu on PATH"
        );
        return;
    }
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
