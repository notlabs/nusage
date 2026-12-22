//! The usage spec of a binary whose interface is the clap command its crate builds.
//!
//! A binary built with clap often describes itself nowhere else: no spec ships with it and nothing prints one.
//! When its crate is also a library that builds the command, the spec can be read there, at the binary's version, with nothing in the binary's source changed.
//! An extractor, a binary crate that depends on that library, hands its command to [`main`].
//!
//! usage converts the command.
//! This crate names the binary and its version, which a library's command does not carry, and holds the printed spec to usage's reading of it.

use std::process::ExitCode;

pub use usage::SpecComplete;

/// The spec of `command` as the binary `bin` at `version`, as KDL.
///
/// clap's name for a command need not be the binary's, and the version is the binary's `main` to add.
/// The text must read back through usage as the spec it was printed from: a generator reads the file, not the command, and should see what clap said.
pub fn spec(command: clap::Command, bin: &str, version: &str) -> Result<String, String> {
    spec_with(command, bin, version, &|_| None)
}

fn spec_with(
    command: clap::Command,
    bin: &str,
    version: &str,
    provider: &impl Fn(&clap::Arg) -> Option<usage::SpecComplete>,
) -> Result<String, String> {
    let command = command.bin_name(bin).version(version.to_owned());
    let mut spec = usage::Spec::from(&command);
    attach_providers(&command, &mut spec.cmd, provider);
    let text = spec.to_string();
    let read: usage::Spec = text
        .parse()
        .map_err(|err| format!("usage cannot read the spec it printed: {err}"))?;
    let again = read.to_string();
    if again != text {
        let same = text
            .lines()
            .zip(again.lines())
            .take_while(|(printed, read)| printed == read)
            .count();
        return Err(format!(
            "usage reads line {} of the spec it printed as something else:\n  printed: {}\n  read:    {}",
            same + 1,
            text.lines().nth(same).unwrap_or_default(),
            again.lines().nth(same).unwrap_or_default(),
        ));
    }
    Ok(text)
}

// Match each clap argument to its converted usage entry by name/flag spelling rather than
// positional index zipping, while consuming matched slots in order so two positionals sharing
// the same placeholder (e.g. NAME for both a new and an existing resource) still pair cleanly.
fn attach_providers(
    command: &clap::Command,
    spec: &mut usage::SpecCommand,
    provider: &impl Fn(&clap::Arg) -> Option<usage::SpecComplete>,
) {
    let mut matched_args = vec![false; spec.args.len()];
    let mut matched_flags = vec![false; spec.flags.len()];
    for arg in command.get_arguments() {
        let value = if arg.is_positional() {
            let expected = usage::SpecArg::from(arg);
            let id = arg.get_id().as_str();
            let idx = spec
                .args
                .iter()
                .enumerate()
                .find(|(i, a)| !matched_args[*i] && (a.name == expected.name || a.name == id))
                .map(|(i, _)| i);
            idx.map(|i| {
                matched_args[i] = true;
                &mut spec.args[i]
            })
        } else {
            let idx = find_matching_flag(arg, &spec.flags, &matched_flags);
            idx.and_then(|i| {
                matched_flags[i] = true;
                spec.flags[i].arg.as_mut()
            })
        };
        if let Some(value) = value
            && value.choices.is_none()
            && value.complete.is_none()
        {
            value.complete = provider(arg);
        }
    }
    for child in command.get_subcommands() {
        if let Some(sub) = spec.subcommands.get_mut(child.get_name()) {
            attach_providers(child, sub, provider);
        }
    }
}

fn find_matching_flag(
    arg: &clap::Arg,
    flags: &[usage::SpecFlag],
    matched: &[bool],
) -> Option<usize> {
    let long = arg.get_long();
    let short = arg.get_short();
    let expected = usage::SpecFlag::from(arg);
    let id = arg.get_id().as_str();
    let negated = long.map(|l| format!("--{l}"));
    flags
        .iter()
        .enumerate()
        .find(|(i, flag)| {
            if matched[*i] {
                return false;
            }
            if let Some(l) = long
                && (flag.long.iter().any(|fl| fl == l)
                    || flag.negate.as_deref() == negated.as_deref())
            {
                return true;
            }
            if long.is_none()
                && let Some(s) = short
                && flag.short.contains(&s)
            {
                return true;
            }
            !expected.name.is_empty() && flag.name == expected.name || flag.name == id
        })
        .map(|(i, _)| i)
}

/// An extractor's `main`: prints the spec of `command` for the binary and version its arguments name, `<bin> <version>`.
pub fn main(command: clap::Command) -> ExitCode {
    main_with(command, |_| None)
}

/// Like [`main`], for binaries which expose dynamic completion through clap argument extensions.
pub fn main_with(
    command: clap::Command,
    provider: impl Fn(&clap::Arg) -> Option<usage::SpecComplete>,
) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [bin, version] = args.as_slice() else {
        eprintln!("usage: extractor <bin> <version>");
        return ExitCode::from(2);
    };
    match spec_with(command, bin, version, &provider) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{bin} {version}: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::{Arg, ArgAction, Command};

    use super::spec;

    /// The shapes a clap CLI is made of: a global flag, a subcommand with an alias, choices, a count, a default and a variadic positional.
    fn command() -> Command {
        Command::new("example")
            .about("An example")
            .arg(
                Arg::new("repository")
                    .long("repository")
                    .short('R')
                    .global(true)
                    .help("Where to work"),
            )
            .subcommand(
                Command::new("show")
                    .visible_alias("s")
                    .about("Show things")
                    .arg(
                        Arg::new("format")
                            .long("format")
                            .value_parser(["text", "json"])
                            .default_value("text"),
                    )
                    .arg(Arg::new("verbose").short('v').action(ArgAction::Count))
                    .arg(Arg::new("paths").num_args(1..).action(ArgAction::Append)),
            )
    }

    #[test]
    fn providers_follow_the_argument_even_when_value_names_are_shared() {
        let command = Command::new("example").subcommand(
            Command::new("rename")
                .arg(Arg::new("old").value_name("NAME").required(true))
                .arg(Arg::new("new").value_name("NAME").required(true))
                .arg(Arg::new("remote").long("remote").value_name("NAME"))
                .arg(Arg::new("color").long("color").value_parser(["yes", "no"])),
        );
        let text = super::spec_with(command, "ex", "1.2.3", &|arg| {
            let id = arg.get_id().as_str();
            (id != "new").then(|| usage::SpecComplete::new(id).run(format!("list-{id}")))
        })
        .unwrap();
        let read: usage::Spec = text.parse().unwrap();
        let rename = &read.cmd.subcommands["rename"];
        let run = |arg: &usage::SpecArg| arg.complete.as_ref().and_then(|c| c.run.clone());
        assert_eq!(run(&rename.args[0]).as_deref(), Some("list-old"));
        assert_eq!(run(&rename.args[1]), None);
        assert_eq!(
            run(rename.flags[0].arg.as_ref().unwrap()).as_deref(),
            Some("list-remote")
        );
        assert_eq!(run(rename.flags[1].arg.as_ref().unwrap()), None);
    }

    #[test]
    fn names_the_binary_and_its_version() {
        let text = spec(command(), "ex", "1.2.3").unwrap();
        assert!(text.contains("bin ex"), "{text}");
        assert!(text.contains(r#"version "1.2.3""#), "{text}");
    }

    #[test]
    fn says_what_clap_says() {
        let read: usage::Spec = spec(command(), "ex", "1.2.3").unwrap().parse().unwrap();
        let repository = read
            .cmd
            .flags
            .iter()
            .find(|f| f.name == "repository")
            .unwrap();
        assert!(repository.global);
        let show = &read.cmd.subcommands["show"];
        assert_eq!(show.aliases, ["s"]);
        let format = show.flags.iter().find(|f| f.name == "format").unwrap();
        assert_eq!(format.default, ["text"]);
        let choices = format.arg.as_ref().unwrap().choices.as_ref().unwrap();
        assert_eq!(choices.choices, ["text", "json"]);
        assert!(show.flags.iter().any(|f| f.short == ['v'] && f.count));
        assert!(show.args.iter().any(|a| a.name == "paths" && a.var));
    }

    #[test]
    fn attach_providers_handles_reordered_or_missing_spec_entries_without_panicking() {
        let command = Command::new("example")
            .arg(Arg::new("alpha").long("alpha"))
            .arg(Arg::new("beta").long("beta"))
            .subcommand(Command::new("present").arg(Arg::new("item").long("item")))
            .subcommand(Command::new("skipped"));

        let mut spec = usage::Spec::from(&command);
        // Simulate a spec where flags were reordered and a subcommand was omitted.
        spec.cmd.flags.reverse();
        spec.cmd.subcommands.shift_remove("skipped");

        super::attach_providers(&command, &mut spec.cmd, &|arg| {
            let id = arg.get_id().as_str();
            Some(usage::SpecComplete::new(id).run(format!("complete-{id}")))
        });

        let alpha = spec.cmd.flags.iter().find(|f| f.name == "alpha").unwrap();
        let beta = spec.cmd.flags.iter().find(|f| f.name == "beta").unwrap();
        assert_eq!(
            alpha
                .arg
                .as_ref()
                .unwrap()
                .complete
                .as_ref()
                .and_then(|c| c.run.as_deref()),
            Some("complete-alpha")
        );
        assert_eq!(
            beta.arg
                .as_ref()
                .unwrap()
                .complete
                .as_ref()
                .and_then(|c| c.run.as_deref()),
            Some("complete-beta")
        );
        let item = &spec.cmd.subcommands["present"].flags[0];
        assert_eq!(
            item.arg
                .as_ref()
                .unwrap()
                .complete
                .as_ref()
                .and_then(|c| c.run.as_deref()),
            Some("complete-item")
        );
    }
}
