//! Moving a handler changes its source and Nu entrypoint, preserving the public call.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

const SPEC: &str = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" {
#USAGE     alias "s"
#USAGE     arg (int)"<id>"
#USAGE     flag "--env <env>" required=#true { choices "dev" "prod" }
#USAGE }
"#;

fn record(stdout: &str) -> serde_json::Value {
    let value = nuon::from_nuon(stdout.trim(), None).unwrap();
    nusage_plugin::value::to_json(&value).unwrap()
}

#[test]
fn moving_an_aliased_handler_preserves_its_binding_without_mise() {
    let Ok(shell) = Command::new("nu")
        .args(["-n", "-c", "$nu.current-exe"])
        .output()
    else {
        assert_ne!(std::env::var("CI").as_deref(), Ok("true"), "CI requires nu");
        eprintln!("skipped: nu is not on PATH");
        return;
    };
    assert!(shell.status.success(), "{shell:?}");
    let dir = std::env::temp_dir().join(format!("nusage-layouts-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let nu = dir.join("nu");
    symlink(String::from_utf8(shell.stdout).unwrap().trim(), &nu).unwrap();
    let nus = Path::new(env!("CARGO_BIN_EXE_nus"));
    let run = |program: &Path, args: &[&str]| {
        let out = Command::new(program)
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", &dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{program:?} {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let expected = serde_json::json!({"cmd":["show"], "args":{"id":41}, "flags":{"env":"dev"}});
    let facts = r#"{"templates":{"project":{"usage":"flag \"--remote\"\n"}}}"#;
    for (layout, file, entrypoint) in [("inline", "mod.nu", "show"), ("split", "show.nu", "main")] {
        let root = dir.join(layout);
        fs::create_dir(&root).unwrap();
        let script = format!("{layout}/mod.nu");
        let handler = format!("export def {entrypoint} [usage] {{ $usage | to nuon }}\n");
        if file == "mod.nu" {
            fs::write(root.join(file), format!("{SPEC}{handler}")).unwrap();
        } else {
            fs::write(dir.join(&script), format!("{SPEC}export use show.nu\n")).unwrap();
            fs::write(root.join(file), handler).unwrap();
        }

        // Generating the whole module needs a complete tree.
        run(nus, &["generate", layout, "--out", "api.nu"]);
        fs::write(
            root.join("hosted.nu"),
            "#!/usr/bin/env nus\n#MISE extends=\"project\"\n$usage\n",
        )
        .unwrap();
        fs::write(
            dir.join("caller.nu"),
            format!("#!/usr/bin/env nus\n./{script} show 41 --env_ dev\n"),
        )
        .unwrap();
        assert_eq!(
            record(&run(nus, &["caller.nu"])),
            expected,
            "{layout} nested"
        );

        run(nus, &["check", "caller.nu"]);
        let native = format!(
            "use {layout}; {layout} show {{cmd: [show], args: {{id: 41}}, flags: {{env: dev}}}}"
        );
        assert_eq!(
            record(&run(&nu, &["-n", "-c", &native])),
            expected,
            "{layout} native"
        );
        assert_eq!(
            record(&run(
                &nu,
                &["-n", "-c", "use api.nu; api show 41 --env_ dev"]
            )),
            expected,
            "{layout} generated"
        );
        assert_eq!(
            record(&run(nus, &[&script, "s", "41", "--env", "dev"])),
            expected,
            "{layout} argv"
        );

        for context in [&[][..], &["--context-json", facts]] {
            let argv = &[script.as_str(), "--", "s", "41", "--env", "dev"];
            let parse = run(nus, &[&["parse"][..], context, argv].concat());
            assert_eq!(record(&parse), expected, "{layout} parse {context:?}");
            let explanation = run(nus, &[&["explain"][..], context, argv].concat());
            let explanation: serde_json::Value = serde_json::from_str(&explanation).unwrap();
            assert_eq!(explanation["usage"], expected);
            assert_eq!(explanation["command"], serde_json::json!(["show"]));
            let plan = run(nus, &[&["plan", "--strict"][..], context, argv].concat());
            let report: nusage_nu::plan::PlanReport = serde_json::from_str(&plan).unwrap();
            assert_eq!(&report.call.bound_arguments, expected.as_object().unwrap());
            assert_eq!(Path::new(&report.script), root.join(file));
            assert_eq!(report.entrypoint, entrypoint);
        }
    }

    // Calling a local file directly fixes its prefix before looking up any hosted sibling.
    fs::write(
        dir.join("split/local.nu"),
        "#!/usr/bin/env nus\n#USAGE arg (int)\"<id>\"\n$usage | to nuon\n",
    )
    .unwrap();
    fs::write(
        dir.join("caller.nu"),
        "#!/usr/bin/env nus\n./split/local.nu 41\n",
    )
    .unwrap();
    assert_eq!(
        record(&run(nus, &["caller.nu"])),
        serde_json::json!({"cmd":["local"], "args":{"id":41}, "flags":{}})
    );
    fs::remove_dir_all(dir).unwrap();
}
