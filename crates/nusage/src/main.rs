use std::process::ExitCode;

use nusage::cli::Nusage;
use usage_rs::Run;

fn exit(ran: Result<i32, impl std::fmt::Display>) -> ExitCode {
    match ran {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(err) => {
            eprintln!("nus: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    // `nus nu ...`: the arguments are Nushell's, flags and all, for no parser of ours.
    if argv.get(1).map(String::as_str) == Some("nu") {
        return exit(nusage::nu(&argv[2..]));
    }
    // A declared name, alias or option goes to Usage even where the working directory has a
    // file of that name. A same-named script remains addressable as ./name. Looking for the
    // file comes first, since it is cheaper than listing the names.
    if let Some(first) = argv.get(1)
        && !first.starts_with('-')
        && first != "help"
        && std::path::Path::new(first).is_file()
        && !Nusage::command()
            .subcommands
            .iter()
            .any(|cmd| cmd.name == first || cmd.aliases.contains(&first.as_str()))
    {
        return exit(nusage::interpret(std::path::Path::new(first), &argv[2..]));
    }
    exit(Nusage::parse().command.run().map(|()| 0))
}
