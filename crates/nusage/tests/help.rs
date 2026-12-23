//! What `nus --help` lists, and that every name `nus` has had still works.

use std::process::{Command, Output, Stdio};

fn nus(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(args)
        .env("COLUMNS", "100")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The sections of the short help, each with the commands under it.
fn sections() -> Vec<(String, Vec<String>)> {
    let out = nus(&["-h"]);
    assert!(out.status.success(), "{out:?}");
    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        if let Some(title) = line.strip_suffix(':')
            && !line.starts_with(' ')
        {
            sections.push((title.to_owned(), Vec::new()));
        } else if let Some(row) = line.strip_prefix("  ")
            && !row.starts_with(' ')
            && let Some((_, commands)) = sections.last_mut()
        {
            commands.push(row.split_whitespace().next().unwrap().to_owned());
        }
    }
    sections
}

#[test]
fn help_lists_each_command_under_what_it_is_for() {
    let sections = sections();
    let listed: Vec<(&str, Vec<&str>)> = sections
        .iter()
        .map(|(title, commands)| {
            (
                title.as_str(),
                commands.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("Run a script", vec!["nu", "observe"]),
            ("About a script", vec!["model", "check", "inspect"]),
            (
                "About one call of a script",
                vec!["explain", "plan", "search"]
            ),
            (
                "Call another service",
                vec!["mcp", "grpc", "proto", "rpc", "ws"]
            ),
            (
                "Make typed commands from a spec",
                vec![
                    "extract",
                    "generate",
                    "merge-kdl",
                    "overlay",
                    "spec",
                    "validate"
                ]
            ),
            (
                "Set up a shell or editor",
                vec!["activate", "lsp", "plugin"]
            ),
            ("Help", vec!["help"]),
            ("Flags", vec!["-h,", "-V,"]),
        ]
    );
}

/// A summary that runs on is how the list stopped saying what each command does.
#[test]
fn each_listed_command_has_a_section_and_a_short_summary() {
    let spec: usage::Spec = nusage::cli::Nusage::to_kdl().parse().unwrap();
    for (name, command) in spec.cmd.subcommands.iter().filter(|(_, cmd)| !cmd.hide) {
        assert!(command.help_heading.is_some(), "`{name}` has no section");
        let summary = command.help.as_deref().unwrap_or_default();
        assert!(
            (1..=90).contains(&summary.chars().count()),
            "`{name}`: {summary}"
        );
    }
}

/// Generated modules, extracted specs, saved shell and tool configuration and running daemons
/// call these by name, and a new `nus` meets the ones an older one wrote.
/// `nu` is not here: its `--help` is Nushell's own.
#[test]
fn every_name_nus_has_had_still_runs() {
    for name in [
        "activate",
        "bridge",
        "check",
        "explain",
        "extract",
        "generate",
        "grpc",
        "inspect",
        "lsp",
        "mcp",
        "merge-kdl",
        "mise-context",
        "mise-output",
        "model",
        "modules",
        "observe",
        "overlay",
        "parse",
        "plan",
        "plugin",
        "prelude",
        "proto",
        "rpc",
        "schema-value",
        "search",
        "spec",
        "validate",
        "ws",
    ] {
        let out = nus(&[name, "--help"]);
        let page = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && page.contains(&format!("Usage: nus {name}")),
            "`nus {name}`: {out:?}"
        );
    }
}
