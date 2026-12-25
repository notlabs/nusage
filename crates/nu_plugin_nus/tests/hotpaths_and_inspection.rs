//! In-process and binary plugin integration tests for `nu_plugin_nus` hot-path (`schema-value`, `mise-output`, `mise-context`) and inspection (`explain`, `plan`, `model`, `parse`, `inspect`, `search`) commands.

use std::path::PathBuf;

use nu_plugin_nus::NusagePlugin;
use nusage_plugin::nu_protocol::{Span, Type, Value};
use nusage_plugin::test::{harness, value};
use serde_json::json;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nu-plugin-nus-hotpaths-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn registers_all_hotpath_and_inspection_commands_with_contract_types() {
    let plugin = NusagePlugin::new().unwrap();
    let test = harness("nus", plugin).unwrap();
    let state = test.engine_state();

    for cmd in [
        "nus validate",
        "nus schema-value",
        "nus mise-output",
        "nus mise-context",
        "nus explain",
        "nus plan",
        "nus model",
        "nus parse",
        "nus inspect",
        "nus search",
    ] {
        assert!(
            state.find_decl(cmd.as_bytes(), &[]).is_some(),
            "missing plugin command `{cmd}`"
        );
    }

    let sig = |cmd: &str| {
        state
            .get_decl(state.find_decl(cmd.as_bytes(), &[]).unwrap())
            .signature()
    };

    // Derived output contracts from `Nusage::to_kdl()` schemas:
    assert!(matches!(
        sig("nus explain").input_output_types[0].1,
        Type::Record(_)
    ));
    assert!(matches!(
        sig("nus inspect").input_output_types[0].1,
        Type::Record(_)
    ));
    assert!(matches!(
        sig("nus plan").input_output_types[0].1,
        Type::OneOf(_)
    ));
    assert_eq!(sig("nus parse").input_output_types[0].1, Type::Any);
    assert_eq!(sig("nus model").input_output_types[0].1, Type::Any);
    assert_eq!(sig("nus search").input_output_types[0].1, Type::Any);
    assert_eq!(sig("nus mise-context").input_output_types[0].1, Type::Any);

    // Public selector flags must not be stripped by `nusage_plugin::commands`.
    assert!(sig("nus plan").named.iter().any(|f| f.long == "residual"));
    assert!(sig("nus model").named.iter().any(|f| f.long == "json"));
    assert!(
        sig("nus mise-output")
            .named
            .iter()
            .any(|f| f.long == "decode")
    );
    assert!(
        sig("nus mise-output")
            .named
            .iter()
            .any(|f| f.long == "module")
    );
}

#[test]
fn schema_value_operates_on_native_nu_values_in_process() {
    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let schema = r#"{
        "type": "object",
        "required": ["at", "took", "size", "blob"],
        "additionalProperties": false,
        "properties": {
            "at": {"type": "string", "format": "date-time"},
            "took": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
            "size": {"type": "integer", "x-nu": {"type": "filesize", "unit": "kB"}},
            "blob": {"type": "string", "contentEncoding": "base64"},
            "note": {"type": "string"}
        }
    }"#;
    let schema_lit = format!("r#'{schema}'#");

    // Native Nu value -> validated and decoded back to native Nu value with optional fill!
    let roundtrip = value(
        &mut test,
        &format!(
            "{{at: 2026-03-22T01:02:03Z, took: 250ms, size: 4kB, blob: 0x[010203]}} | nus schema-value --schema-json {schema_lit} --emit nuon"
        ),
    )
    .unwrap();
    let rec = roundtrip.as_record().unwrap();
    assert!(rec["at"].as_date().is_ok());
    assert_eq!(rec["took"].as_duration().unwrap(), 250_000_000);
    assert_eq!(rec["size"].as_filesize().unwrap().get(), 4000);
    assert_eq!(rec["blob"].as_binary().unwrap(), &[1, 2, 3]);
    assert!(rec["note"].is_nothing(), "optional field filled with null");

    // `--emit json` encodes native Nu value to wire JSON text directly!
    let wire = value(
        &mut test,
        &format!(
            "{{at: 2026-03-22T01:02:03Z, took: 250ms, size: 4kB, blob: 0x[010203]}} | nus schema-value --schema-json {schema_lit} --emit json"
        ),
    )
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(wire.as_str().unwrap()).unwrap();
    assert_eq!(parsed["took"], 250);
    assert_eq!(parsed["size"], 4);
    assert_eq!(parsed["blob"], "AQID");

    // `--from-json` validates wire JSON text and returns native Nu value!
    let from_json = value(
        &mut test,
        &format!(
            r#"'{{"at":"2026-03-22T01:02:03Z","took":50,"size":2,"blob":"AQID"}}' | nus schema-value --schema-json {schema_lit} --from-json --emit nuon"#
        ),
    )
    .unwrap();
    assert_eq!(
        from_json
            .as_record()
            .unwrap()
            .get("took")
            .unwrap()
            .as_duration()
            .unwrap(),
        50_000_000
    );

    // Schema violations return labeled error carrying `--label`.
    let err = value(
        &mut test,
        &format!(
            "{{at: 2026-03-22T01:02:03Z, took: 50ms, size: 2kB, blob: 0x[01], extra: 1}} | nus schema-value --schema-json {schema_lit} --label input"
        ),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("input does not match declared schema"),
        "{err}"
    );
}

#[test]
fn mise_context_reads_caller_env_into_native_record() {
    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let missing = value(&mut test, "nus mise-context").unwrap_err();
    assert!(missing.to_string().contains("NUS_MISE_VARS"), "{missing}");

    test.engine_state_mut().add_env_var(
        "NUS_MISE".into(),
        Value::string(
            r#"{"config_root":"/work/repo","tools":{"nu":"0.117.0"}}"#,
            Span::test_data(),
        ),
    );
    test.engine_state_mut().add_env_var(
        "NUS_MISE_VARS".into(),
        Value::string(
            r#"[["region","eu-west-1"],["retries",3]]"#,
            Span::test_data(),
        ),
    );
    test.engine_state_mut().add_env_var(
        "MISE_TASK_NAME".into(),
        Value::string("deploy", Span::test_data()),
    );

    let ctx = value(&mut test, "nus mise-context").unwrap();
    let rec = ctx.as_record().unwrap();
    assert_eq!(
        rec["vars"].as_record().unwrap()["region"].as_str().unwrap(),
        "eu-west-1"
    );
    assert_eq!(
        rec["vars"].as_record().unwrap()["retries"]
            .as_int()
            .unwrap(),
        3
    );
    assert_eq!(
        rec["task"].as_record().unwrap()["name"].as_str().unwrap(),
        "deploy"
    );
}

#[test]
fn mise_output_module_and_decode_return_native_values() {
    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let module = value(&mut test, "nus mise-output --module").unwrap();
    assert!(
        module
            .as_str()
            .unwrap()
            .contains("export def --wrapped \"mise run\"")
    );

    // `--decode` takes a native Nu record and restores `x-nu` datetime directly as `Value::Date`!
    let schema = r#"{"type":"object","required":["at"],"properties":{"at":{"type":"integer","x-nu":{"type":"datetime","unit":"sec"}}}}"#;
    let decoded = value(
        &mut test,
        &format!(
            "{{schema: r#'{schema}'#, format: 'json', lines: false, text: '{{\"at\": 0}}'}} | nus mise-output --decode"
        ),
    )
    .unwrap();
    assert!(
        decoded.as_record().unwrap()["at"].as_date().is_ok(),
        "expected native datetime, got {decoded:?}"
    );

    // Selection (`nus mise-output -- <task>`) honors the plugin caller's `PWD` and `env`
    // (distinct from the plugin process's own cwd/env) when resolving a Mise task.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mise-output-cwd");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_mise = bin.join("mise");
        std::fs::write(
            &fake_mise,
            r#"#!/bin/sh
if [ "$1" = "tasks" ] && [ "$2" = "info" ]; then
  if [ "$MISE_ENV" = "custom" ]; then
    printf '{"name":"demo","aliases":[],"usage":"output \"json\" framing=\"json\" default=#true","usage_spec":{"cmd":{"name":"demo","outputs":[{"name":"json","framing":"json","default":true}]}}}\n'
  else
    printf '{"name":"demo","aliases":[],"usage":"","usage_spec":{}}\n'
  fi
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake_mise, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut path_vals = vec![Value::string(bin.to_string_lossy(), Span::test_data())];
        if let Some(existing) = std::env::var_os("PATH") {
            for p in std::env::split_paths(&existing) {
                path_vals.push(Value::string(p.to_string_lossy(), Span::test_data()));
            }
        }
        test.engine_state_mut().add_env_var(
            "PWD".into(),
            Value::string(dir.to_string_lossy(), Span::test_data()),
        );
        test.engine_state_mut()
            .add_env_var("PATH".into(), Value::list(path_vals, Span::test_data()));
        test.engine_state_mut().add_env_var(
            "MISE_ENV".into(),
            Value::string("custom", Span::test_data()),
        );

        let plan = value(&mut test, "nus mise-output -- demo").unwrap();
        let rec = plan.as_record().unwrap();
        assert_eq!(rec["format"].as_str().unwrap(), "json");
        assert!(!rec["objects"].as_bool().unwrap());
        let argv: Vec<String> = rec["argv"]
            .as_list()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(argv, vec!["--quiet", "demo"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn parse_explain_plan_model_inspect_and_search_return_native_nu_values() {
    let dir = scratch("inspect");
    let script = dir.join("typed.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE arg (datetime)"<at>"
#USAGE flag "--wait" { arg (duration)"<dur>" }
#USAGE flag "--limit" { arg (filesize)"<sz>" }
#USAGE flag "--count" default="2" { arg (int)"<n>" }
#USAGE output (int)"nuon" default=#true
$usage.flags.count + 1
"#,
    )
    .unwrap();

    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    test.engine_state_mut().add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::test_data()),
    );

    // 1. `nus parse`: preserves native datetime, duration, filesize, int directly!
    let parsed = value(
        &mut test,
        "nus parse typed.nu -- 2026-03-22T01:02:03Z --wait 5sec --limit 2kB --count 7",
    )
    .unwrap();
    let rec = parsed.as_record().unwrap();
    assert!(rec["args"].as_record().unwrap()["at"].as_date().is_ok());
    assert_eq!(
        rec["flags"].as_record().unwrap()["wait"]
            .as_duration()
            .unwrap(),
        5_000_000_000
    );
    assert_eq!(
        rec["flags"].as_record().unwrap()["limit"]
            .as_filesize()
            .unwrap()
            .get(),
        2000
    );
    assert_eq!(
        rec["flags"].as_record().unwrap()["count"].as_int().unwrap(),
        7
    );

    // 2. `nus explain`: returns native Nu record directly!
    let explained = value(
        &mut test,
        "nus explain typed.nu -- 2026-03-22T01:02:03Z --count 9",
    )
    .unwrap();
    let exp = explained.as_record().unwrap();
    assert!(exp["valid"].as_bool().unwrap());
    assert_eq!(
        exp["usage"].as_record().unwrap()["flags"]
            .as_record()
            .unwrap()["count"]
            .as_int()
            .unwrap(),
        9
    );

    // 3. `nus plan` & `nus plan --residual`: returns native Nu record / residual string!
    let planned = value(
        &mut test,
        "nus plan typed.nu -- 2026-03-22T01:02:03Z --count 41",
    )
    .unwrap();
    let plan_rec = planned.as_record().unwrap();
    assert_eq!(
        plan_rec["partial_eval"].as_record().unwrap()["residual_script"]
            .as_str()
            .unwrap()
            .trim(),
        "42"
    );
    let residual = value(
        &mut test,
        "nus plan --residual typed.nu -- 2026-03-22T01:02:03Z --count 41",
    )
    .unwrap();
    assert_eq!(residual.as_str().unwrap().trim(), "42");

    // 4. `nus model`: returns native Nu record directly!
    let model = value(&mut test, "nus model typed.nu").unwrap();
    let model_rec = model.as_record().unwrap();
    assert_eq!(model_rec["bin"].as_str().unwrap(), "typed");
    assert_eq!(model_rec["commands"].as_list().unwrap().len(), 1);

    // 5. `nus inspect`: returns native Nu record directly!
    let inspected = value(&mut test, "nus inspect typed.nu").unwrap();
    let insp_rec = inspected.as_record().unwrap();
    assert!(insp_rec["script"].as_str().unwrap().ends_with("typed.nu"));
    assert!(insp_rec["findings"].as_list().unwrap().is_empty());

    // 6. `nus search`: returns native Nu table/list directly!
    if std::process::Command::new("nu")
        .arg("--version")
        .output()
        .is_ok()
    {
        let provider = dir.join("env_bin.nu");
        std::fs::write(
            &provider,
            r#"
export def lookup [id: string]: nothing -> record<id: string, label: string> {
    {id: $id, label: $"bin:($id)"}
}
export def search [prefix: string]: nothing -> table<id: string, label: string> {
    [{id: "rg", label: "ripgrep"}, {id: "nu", label: "nushell"}] | where ($it.id | str starts-with $prefix)
}
"#,
        )
        .unwrap();
        let ctx = json!({
            "task_types": {
                "env:bin": {
                    "module": provider.to_string_lossy(),
                    "return_type": "record<id: string, label: string>"
                }
            }
        });
        let searched = value(
            &mut test,
            &format!("nus search --context-json r#'{ctx}'# env:bin r"),
        )
        .unwrap();
        let rows = searched.into_list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].as_record().unwrap()["id"].as_str().unwrap(), "rg");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Real `nu -n --plugins [nu_plugin_nus]` with NO external `nus` on `PATH`: proves generated helpers (`nus decoded`, `nus decoded-strict`, `nus encoded-strict`), `nus schema-value`, and `nus mise-context` run purely in-process through the plugin with zero temp files or forks.
#[cfg(unix)]
#[test]
fn binary_plugin_serves_hotpaths_and_helpers_without_nus_on_path() {
    if std::process::Command::new("nu")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = scratch("binary-helpers");
    let plugin = env!("CARGO_BIN_EXE_nu_plugin_nus");
    let spec_path = dir.join("svc.usage.kdl");
    std::fs::write(
        &spec_path,
        r##"name "svc"
bin "svc"
cmd "check" {
    nusage-input "json" framing="json" required=#true {
        schema #"{"type":"object","required":["n"],"properties":{"n":{"type":"integer","minimum":1}}}"#
    }
    output "json" framing="json" default=#true {
        schema #"{"type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}}"#
    }
    nusage-error "Fail" code=2 channel="none"
}
"##,
    )
    .unwrap();
    let mod_path = dir.join("svc.nu");
    let module_src = nusage::generate_with(&spec_path, Some(&mod_path), &[], None).unwrap();
    assert!(!module_src.contains("mktemp"), "{module_src}");
    std::fs::write(&mod_path, &module_src).unwrap();

    // Fake `svc` binary on PATH, with ALL directories containing `nus` stripped from PATH!
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_svc = bin_dir.join("svc");
    std::fs::write(
        &fake_svc,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":true}\\n'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_svc, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let clean_paths: Vec<PathBuf> = std::iter::once(bin_dir)
        .chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|p| !p.join("nus").is_file() && !p.join("nus.exe").is_file()),
        )
        .collect();
    let path_env = std::env::join_paths(clean_paths).unwrap();

    let code = format!(
        r#"
use {:?} *
let ok_res = ({{n: 5}} | svc check)
let bad_in = (try {{ ({{n: 0}} | svc check); "unexpected" }} catch {{|e| $e.msg }})
let ctx = (with-env {{NUS_MISE: '{{"config_root":"/r"}}', NUS_MISE_VARS: '[["k","v"]]'}} {{ nus mise-context }})
let parsed_val = ({{n: 3}} | nus schema-value --schema-json '{{"type":"object","required":["n"],"properties":{{"n":{{"type":"integer"}}}}}}' --emit nuon)
{{ok_res: $ok_res, bad_in: $bad_in, ctx_k: $ctx.vars.k, parsed_n: $parsed_val.n}} | to json -r
"#,
        mod_path.to_string_lossy()
    );
    let output = std::process::Command::new("nu")
        .args(["-n", "--plugins", &format!("[{plugin:?}]"), "-c", &code])
        .env("PATH", path_env)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(val["ok_res"], json!({"_tag": "Ok", "value": {"ok": true}}));
    assert!(
        val["bad_in"]
            .as_str()
            .unwrap()
            .contains("input does not match declared schema"),
        "{val}"
    );
    assert_eq!(val["ctx_k"], "v");
    assert_eq!(val["parsed_n"], 3);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn plugin_inspection_threads_caller_env_and_cwd_without_overriding_workspace_root() {
    let dir = scratch("caller-env-cwd");
    let other_cwd = dir.join("other-cwd");
    let ws = dir.join("workspace");
    std::fs::create_dir_all(&other_cwd).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let script = ws.join("envflag.nu");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env nus
#USAGE flag "--mode <mode>" env="NUSAGE_PLUGIN_MODE" default="fallback"
#USAGE output (string)"nuon" default=#true
$usage.flags.mode
"#,
    )
    .unwrap();

    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    test.engine_state_mut().add_env_var(
        "PWD".into(),
        Value::string(ws.to_string_lossy(), Span::test_data()),
    );
    test.engine_state_mut().add_env_var(
        "NUSAGE_PLUGIN_MODE".into(),
        Value::string("from-caller", Span::test_data()),
    );
    test.engine_state_mut().add_env_var(
        "MISE_ENV".into(),
        Value::string("staging,local", Span::test_data()),
    );

    // 1. `nus parse`, `nus explain`, and `nus plan` all see caller env for Usage env-backed flags.
    let parsed = value(&mut test, "nus parse envflag.nu").unwrap();
    assert_eq!(
        parsed.as_record().unwrap()["flags"].as_record().unwrap()["mode"]
            .as_str()
            .unwrap(),
        "from-caller"
    );

    let explained = value(&mut test, "nus explain envflag.nu").unwrap();
    assert_eq!(
        explained.as_record().unwrap()["usage"].as_record().unwrap()["flags"]
            .as_record()
            .unwrap()["mode"]
            .as_str()
            .unwrap(),
        "from-caller"
    );

    let planned = value(&mut test, "nus plan envflag.nu").unwrap();
    let plan_rec = planned.as_record().unwrap();
    assert_eq!(
        plan_rec["partial_eval"].as_record().unwrap()["residual_script"]
            .as_str()
            .unwrap()
            .trim(),
        r#""from-caller""#
    );
    let profiles: Vec<String> = plan_rec["context"].as_record().unwrap()["active_profiles"]
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(profiles, vec!["staging", "local"]);

    // 2. Caller cwd must NOT override an explicit `workspace_root` in `--context-json`.
    let rel_task_script = ws.join("task_body.nu");
    std::fs::write(&rel_task_script, "#!/usr/bin/env nus\n42\n").unwrap();
    test.engine_state_mut().add_env_var(
        "PWD".into(),
        Value::string(other_cwd.to_string_lossy(), Span::test_data()),
    );
    let explicit_ctx = json!({
        "workspace_root": ws.to_string_lossy(),
        "task": {
            "name": "demo:run",
            "file": "task_body.nu"
        }
    });
    let task_plan = value(
        &mut test,
        &format!("nus plan --context-json r#'{explicit_ctx}'# demo:run"),
    )
    .unwrap();
    assert_eq!(
        task_plan.as_record().unwrap()["partial_eval"]
            .as_record()
            .unwrap()["residual_script"]
            .as_str()
            .unwrap()
            .trim(),
        "42"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mise_output_threads_caller_env_to_usage_and_facades_without_process_path_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let dir = scratch("mise-output-env-facade");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_mise = bin.join("mise");
    std::fs::write(
        &fake_mise,
        r#"#!/bin/sh
if [ "$1" = "tasks" ] && [ "$2" = "info" ]; then
  task="$5"
  case "$task" in
    facade)
      printf '{"name":"facade","aliases":[],"depends":["leaf"],"usage":"","usage_spec":{"cmd":{"name":"facade"}}}\n'
      ;;
    leaf)
      printf '{"name":"leaf","aliases":[],"usage":"","usage_spec":{"cmd":{"name":"leaf","select":"--format","flags":[{"name":"format","long":["format"],"arg":{"name":"fmt","required":true},"env":"DEMO_FMT","default":["text"]}],"outputs":[{"name":"text","default":true},{"name":"json","framing":"json"}]}}}\n'
      ;;
  esac
fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake_mise, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Without PATH in caller env, plugin must NOT fall back to the plugin process's PATH.
    let mut empty_test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    empty_test.engine_state_mut().add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::test_data()),
    );
    let no_path = value(&mut empty_test, "nus mise-output -- facade").unwrap();
    assert!(
        no_path.as_record().unwrap()["warning"]
            .as_str()
            .unwrap()
            .contains("`mise` is not available on PATH"),
        "expected no `mise` when caller PATH is absent, got {no_path:?}"
    );

    // 2. With caller PATH + DEMO_FMT=json, facade resolution evaluates leaf's env-backed flag via caller env.
    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let path_vals = vec![
        Value::string(bin.to_string_lossy(), Span::test_data()),
        Value::string("/bin", Span::test_data()),
        Value::string("/usr/bin", Span::test_data()),
    ];
    test.engine_state_mut().add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::test_data()),
    );
    test.engine_state_mut()
        .add_env_var("PATH".into(), Value::list(path_vals, Span::test_data()));
    test.engine_state_mut()
        .add_env_var("DEMO_FMT".into(), Value::string("json", Span::test_data()));

    let plan = value(&mut test, "nus mise-output -- facade").unwrap();
    let rec = plan.as_record().unwrap();
    assert_eq!(rec["format"].as_str().unwrap(), "json");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn mise_run_wrapper_preserves_glob_expansion_with_plugin() {
    use std::os::unix::fs::PermissionsExt;

    if std::process::Command::new("nu")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }

    let dir = scratch("mise-run-glob");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(dir.join("a.toml"), "a = 1\n").unwrap();
    std::fs::write(dir.join("b.toml"), "b = 2\n").unwrap();

    let fake_mise = bin.join("mise");
    std::fs::write(
        &fake_mise,
        r#"#!/bin/sh
if [ "$1" = "tasks" ] && [ "$2" = "info" ]; then
  printf '{"name":"echo-args","aliases":[],"usage":"","usage_spec":{"cmd":{"name":"echo-args","args":[{"name":"items","var":true}],"outputs":[{"name":"json","framing":"json","default":true}]}}}\n'
  exit 0
fi
if [ "$1" = "run" ]; then
  shift
  if [ "$1" = "--quiet" ]; then shift; fi
  shift # task name
  printf '['
  first=1
  for a in "$@"; do
    if [ "$first" = 0 ]; then printf ','; fi
    first=0
    printf '"%s"' "$a"
  done
  printf ']\n'
  exit 0
fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake_mise, std::fs::Permissions::from_mode(0o755)).unwrap();

    let plugin = env!("CARGO_BIN_EXE_nu_plugin_nus");
    let wrapper = dir.join("mise-run.nu");
    let mod_out = std::process::Command::new("nu")
        .args([
            "-n",
            "--plugins",
            &format!("[{plugin:?}]"),
            "-c",
            "nus mise-output --module",
        ])
        .output()
        .unwrap();
    assert!(mod_out.status.success(), "{mod_out:?}");
    std::fs::write(&wrapper, &mod_out.stdout).unwrap();

    let mut paths = vec![bin];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path_env = std::env::join_paths(paths).unwrap();
    let code = format!(
        r#"use {:?} *; mise run echo-args *.toml '*.toml' | to json -r"#,
        wrapper.to_string_lossy()
    );
    let out = std::process::Command::new("nu")
        .current_dir(&dir)
        .args(["-n", "--plugins", &format!("[{plugin:?}]"), "-c", &code])
        .env("PATH", path_env)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let args: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(args, vec!["a.toml", "b.toml", "*.toml"]);

    std::fs::remove_dir_all(&dir).unwrap();
}
