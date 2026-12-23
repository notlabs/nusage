use nusage::cli::Nusage;
use usage_rs::Run;

/// The status the system can report for `code`.
/// Windows reports all of it, and a program that crashes there has a negative one.
/// Elsewhere eight bits are left, and what does not fit them must not read as a success.
fn status(code: i32) -> i32 {
    if cfg!(windows) {
        code
    } else {
        u8::try_from(code).unwrap_or(u8::MAX).into()
    }
}

fn exit(ran: Result<i32, impl std::fmt::Display>) -> ! {
    std::process::exit(match ran {
        Ok(code) => status(code),
        Err(err) => {
            eprintln!("nus: {err}");
            1
        }
    })
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    #[cfg(unix)]
    if argv.first().map(String::as_str) == Some(nusage::WITNESS) {
        exit(nusage::witness());
    }
    // `nus nu ...`: the arguments are Nushell's, flags and all, for no parser of ours.
    if argv.get(1).map(String::as_str) == Some("nu") {
        exit(nusage::nu(&argv[2..]));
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
        exit(nusage::interpret(std::path::Path::new(first), &argv[2..]));
    }
    exit(Nusage::parse().command.run().map(|()| 0))
}

#[cfg(test)]
mod tests {
    use super::status;

    #[test]
    fn a_failure_never_reads_as_a_success() {
        assert_eq!(status(0), 0);
        assert_eq!(status(3), 3);
        // The second is an access violation, which Windows ends a program with.
        for code in [-1, -1_073_741_819, 256, 300] {
            let expected = if cfg!(windows) { code } else { 255 };
            assert_eq!(status(code), expected);
        }
    }
}
