//! A saved Usage record and the original words must yield the same typed Nu result.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use nu_protocol::Value;
use serde_json::{Value as Json, json};

const WHEN: &str = "2026-03-22T01:02:03.123456789-03:30";

fn nus(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    cmd.current_dir(dir);
    cmd
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn round_trip(dir: &Path, script: &str, args: &[&str], check: impl Fn(&Value)) -> Json {
    let explain = success(
        nus(dir)
            .args(["explain", script, "--"])
            .args(args)
            .output()
            .unwrap(),
    );
    let report: Json = serde_json::from_str(&explain).unwrap();
    assert_eq!(report["valid"], true, "{report}");
    let usage = &report["usage"];
    let saved = usage.to_string();
    for words in [
        [&[script, "--"][..], args].concat(),
        vec!["--args-json", &saved, script],
    ] {
        let out = success(
            nus(dir)
                .args(["plan", "--strict"])
                .args(words)
                .output()
                .unwrap(),
        );
        let plan: nusage_nu::plan::PlanReport = serde_json::from_str(&out).unwrap();
        assert_eq!(&plan.call.bound_arguments, usage.as_object().unwrap());
        let code = format!("do {{ {} }} | to nuon", plan.partial_eval.residual_script);
        let run = match Command::new("nu")
            .current_dir(dir)
            .args(["-n", "-c", &code])
            .output()
        {
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && std::env::var("CI").as_deref() != Ok("true") =>
            {
                continue;
            }
            result => result.unwrap(),
        };
        check(&nuon::from_nuon(success(run).trim(), None).unwrap());
    }
    usage.clone()
}

#[test]
fn migration_dates_retain_the_default_or_explicit_offset_and_precision() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/subcommands/mycli");
    let base = ["db", "migrate", "outside"];
    for (extra, expected) in [
        (&[][..], "2026-01-01T00:00:00+00:00"),
        (&["--since", WHEN], WHEN),
    ] {
        let args = [&base[..], extra].concat();
        let usage = round_trip(&dir, "mod.nu", &args, |result| {
            let flags = result.as_record().unwrap()["flags"].as_record().unwrap();
            assert_eq!(flags["since"].as_date().unwrap().to_rfc3339(), expected);
        });
        assert_eq!(usage["flags"]["since"], expected);
    }
}

#[test]
fn handlers_restore_declared_types_without_guessing_from_string_contents() {
    let dir = std::env::temp_dir().join(format!("nusage-typed-replay-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("tool.nu"),
        r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "report" {
#USAGE   arg "<label>"
#USAGE   flag "--at" var=#true { arg (datetime)"<at>" }
#USAGE   flag "--took" { arg (duration)"<took>" }
#USAGE   flag "--size" { arg (filesize)"<size>" }
#USAGE }
export def report [usage] {
    {
        label: $usage.args.label
        times: $usage.flags.at
        took: $usage.flags.took
        size: $usage.flags.size
        message: $"took ($usage.flags.took)"
    }
}
"#,
    )
    .unwrap();
    let other = "2024-01-01T00:00:00+00:00";
    let args = [
        "report", WHEN, "--at", WHEN, "--at", other, "--took", "12ms", "--size", "2KiB",
    ];
    let mut usage = round_trip(&dir, "tool.nu", &args, |result| {
        let row = result.as_record().unwrap();
        assert_eq!(row["label"].as_str().unwrap(), WHEN);
        let times = row["times"].as_list().unwrap();
        assert_eq!(times[0].as_date().unwrap().to_rfc3339(), WHEN);
        assert_eq!(times[1].as_date().unwrap().to_rfc3339(), other);
        assert_eq!(row["took"].as_duration().unwrap(), 12_000_000);
        assert_eq!(row["size"].as_filesize().unwrap().get(), 2048);
        assert_eq!(row["message"].as_str().unwrap(), "took 12ms");
    });
    assert_eq!(
        usage["flags"],
        json!({"at": [WHEN, other], "took": 12_000_000, "size": 2048})
    );
    usage["flags"]["at"][1] = json!("not a date");
    let bad = nus(&dir)
        .args([
            "plan",
            "--strict",
            "--args-json",
            &usage.to_string(),
            "tool.nu",
        ])
        .output()
        .unwrap();
    assert!(
        !bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("$usage.flags.at"),
        "{bad:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}
