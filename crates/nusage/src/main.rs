use std::process::ExitCode;

use nusage::cli::Nusage;
use usage_rs::Run;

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
