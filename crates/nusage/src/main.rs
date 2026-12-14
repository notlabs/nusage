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
    // `nus <script> [args...]`, the shebang form: the first argument names a file.
    // A JJ merge must never interpret a repository file named `merge-kdl`.
    // A script of that name remains callable by path (`./merge-kdl`).
    if let Some(first) = argv.get(1)
        && first != "merge-kdl"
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
