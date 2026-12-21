use std::process::ExitCode;

use nusage::cli::Nusage;
use usage_rs::Run;

enum InlineArgs<'a> {
    Run { script: &'a str, args: &'a [String] },
    Missing(&'a str),
}

/// Match `nus -c <script> [--] [args...]` and `nus --commands[=<script>] [--] [args...]`.
/// Only inspects the leading flag after `argv[0]`, so `-c` after a script path or subcommand passes through untouched.
fn parse_inline_args(argv: &[String]) -> Option<InlineArgs<'_>> {
    let first = argv.get(1)?.as_str();
    let (script, rest) = if matches!(first, "-c" | "--commands") {
        let Some(script) = argv.get(2) else {
            return Some(InlineArgs::Missing(first));
        };
        (script.as_str(), &argv[3..])
    } else {
        let script = first.strip_prefix("--commands=")?;
        (script, &argv[2..])
    };
    let args = rest
        .split_first()
        .filter(|(head, _)| head.as_str() == "--")
        .map_or(rest, |(_, tail)| tail);
    Some(InlineArgs::Run { script, args })
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    // `nus nu ...`: the arguments are Nushell's, flags and all, for no parser of ours.
    let as_nu = (argv.get(1).map(String::as_str) == Some("nu")).then_some(2);
    if let Some(from) = as_nu {
        return match nusage::nu(&argv[from..]) {
            Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
            Err(err) => {
                eprintln!("nus: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(inline) = parse_inline_args(&argv) {
        return match inline {
            InlineArgs::Missing(flag) => {
                eprintln!("nus: missing script argument for `{flag}`");
                ExitCode::from(2)
            }
            InlineArgs::Run { script, args } => match nusage::interpret_inline(script, args) {
                Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
                Err(err) => {
                    eprintln!("nus: {err}");
                    ExitCode::FAILURE
                }
            },
        };
    }
    // Let Usage handle every declared name, alias and option before probing the
    // working directory. A same-named script remains addressable as ./name.
    if let Some(first) = argv.get(1)
        && !first.starts_with('-')
        && first != "help"
        && !Nusage::command()
            .subcommands
            .iter()
            .any(|cmd| cmd.name == first || cmd.aliases.contains(&first.as_str()))
        && std::path::Path::new(first).is_file()
    {
        return match nusage::interpret(std::path::Path::new(first), &argv[2..]) {
            Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
            Err(err) => {
                eprintln!("nus: {err}");
                ExitCode::FAILURE
            }
        };
    }
    match Nusage::parse().command.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("nus: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_inline_forms_and_optional_separator() {
        let argv = words(&["nus", "-c", "1 + 2"]);
        match parse_inline_args(&argv) {
            Some(InlineArgs::Run { script, args }) => {
                assert_eq!(script, "1 + 2");
                assert!(args.is_empty());
            }
            _ => panic!("expected InlineArgs::Run"),
        }

        let argv = words(&["nus", "-c", "script", "--", "arg1", "--flag", "val"]);
        match parse_inline_args(&argv) {
            Some(InlineArgs::Run { script, args }) => {
                assert_eq!(script, "script");
                assert_eq!(args, &["arg1", "--flag", "val"]);
            }
            _ => panic!("expected InlineArgs::Run"),
        }

        let argv = words(&["nus", "--commands", "script", "arg1", "--flag", "val"]);
        match parse_inline_args(&argv) {
            Some(InlineArgs::Run { script, args }) => {
                assert_eq!(script, "script");
                assert_eq!(args, &["arg1", "--flag", "val"]);
            }
            _ => panic!("expected InlineArgs::Run"),
        }

        let argv = words(&["nus", "--commands=script", "--", "--help"]);
        match parse_inline_args(&argv) {
            Some(InlineArgs::Run { script, args }) => {
                assert_eq!(script, "script");
                assert_eq!(args, &["--help"]);
            }
            _ => panic!("expected InlineArgs::Run"),
        }

        // Double `--` strips only the CLI delimiter and leaves the second `--` for Usage.
        let argv = words(&["nus", "-c", "script", "--", "--", "-literal"]);
        match parse_inline_args(&argv) {
            Some(InlineArgs::Run { script, args }) => {
                assert_eq!(script, "script");
                assert_eq!(args, &["--", "-literal"]);
            }
            _ => panic!("expected InlineArgs::Run"),
        }
    }

    #[test]
    fn reports_missing_script_and_ignores_non_leading_c() {
        let missing_short = words(&["nus", "-c"]);
        assert!(matches!(
            parse_inline_args(&missing_short),
            Some(InlineArgs::Missing("-c"))
        ));

        let missing_long = words(&["nus", "--commands"]);
        assert!(matches!(
            parse_inline_args(&missing_long),
            Some(InlineArgs::Missing("--commands"))
        ));

        assert!(parse_inline_args(&words(&["nus", "script.nu", "-c", "foo"])).is_none());
        assert!(parse_inline_args(&words(&["nus", "explain", "-c", "foo"])).is_none());
        assert!(parse_inline_args(&words(&["nus", "--help"])).is_none());
        assert!(parse_inline_args(&words(&["nus"])).is_none());
    }
}
