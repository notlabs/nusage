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
    // Offline probes, merge drivers and generated modules must never
    // interpret a same-named file in the caller's working directory.
    if let Some(first) = argv.get(1)
        && !matches!(
            first.as_str(),
            "merge-kdl"
                | "mise-context"
                | "mise-output"
                | "observe"
                | "explain"
                | "model"
                | "plan"
                | "check"
                | "inspect"
                | "spec"
        )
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
