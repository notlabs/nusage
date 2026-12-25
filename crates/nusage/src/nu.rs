//! `nus nu`: `nu` with nusage in it ([`crate::cli::Nu`]), which a command wrapper may put in Nushell's place.
//! A command (`-c`) or a script file with something for nusage in it runs through [`crate::interpret`] under Nushell's flags, `--lsp` serves nusage's language server, and the rest is Nushell's.
//! An interactive shell has its packages from `nus activate nu`, as overlays that follow the working directory ([`crate::activate`]).
//! The arguments are read by Nushell's own command line, as a usage spec, so Nushell's flags are told from a script's.

use std::ffi::OsStr;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use usage::parse::TokenRole;

/// Set for the `nu` a language server of nusage's starts: that one is Nushell's own.
pub const SERVING: &str = "NUS_LSP";

/// Set on the `nu` this runs, to the [`Mark`] of the run, by which a `nu` on PATH that leads back to `nus nu` is noticed.
/// A `nu` that Nushell starts in turn is a process of its own, and a script nusage runs has the mark hidden.
pub(crate) const RAN: &str = "NUS_NU_PID";

/// A process that comes back to `nus nu` this often in a row, each time within [`SOON`], goes round in a loop.
/// `exec nu` typed at a prompt, and commands that `exec` one another, also come back, but not like that.
const ROUNDS: u32 = 20;
const SOON: Duration = Duration::from_secs(2);

/// What `nus nu` last ran as this process.
struct Mark {
    /// How often in a row the process came back to `nus nu` soon.
    round: u32,
    /// When it ran, as the time since 1970.
    at: Duration,
    /// The hash of arguments that may come back once: [`real_nu`] found no Nushell on PATH, and the bare `nu` can be a command wrapper.
    /// They then go straight on to `nu`, so Mise's shim skips the active wrapper and installs a missing Nushell.
    pass: Option<u64>,
}

impl Mark {
    /// The mark of this process, if `nus nu` already ran a `nu` as it.
    fn read() -> Option<Self> {
        let text = std::env::var(RAN).ok()?;
        let mut parts = text.split(':');
        if parts.next()?.parse() != Ok(std::process::id()) {
            return None;
        }
        Some(Self {
            round: parts.next()?.parse().ok()?,
            at: Duration::from_millis(parts.next()?.parse().ok()?),
            pass: parts.next()?.parse().ok(),
        })
    }

    /// The mark of a run now, after this one.
    fn next(last: Option<&Self>) -> Self {
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            round: last
                .filter(|last| at.saturating_sub(last.at) < SOON)
                .map_or(0, |last| last.round.saturating_add(1)),
            at,
            pass: None,
        }
    }

    fn put_on(&self, nu: &mut Command) {
        let pass = self.pass.map(|hash| hash.to_string()).unwrap_or_default();
        let at = self.at.as_millis();
        nu.env(
            RAN,
            format!("{}:{}:{at}:{pass}", std::process::id(), self.round),
        );
    }
}

fn hash(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> u64 {
    let mut hash = DefaultHasher::new();
    for arg in args {
        arg.as_ref().hash(&mut hash);
    }
    hash.finish()
}

/// nusage's layer for kakehashi: the queries it adds, by path under the layer.
const LAYER: &[(&str, &str)] = &[
    (
        "queries/nu/injections.scm",
        include_str!("kakehashi/queries/nu/injections.scm"),
    ),
    (
        "queries/kdl/injections.scm",
        include_str!("kakehashi/queries/kdl/injections.scm"),
    ),
];

/// Run as `nu` with these arguments; the exit code is what ran's.
pub fn run(args: &[String]) -> io::Result<i32> {
    if let Some(last) = Mark::read() {
        let mark = Mark::next(Some(&last));
        if mark.round >= ROUNDS {
            return Err(io::Error::other(
                "the `nu` on PATH leads back to `nus nu`: there is no Nushell past it",
            ));
        }
        if last.pass == Some(hash(args)) {
            let mut nu = nushell();
            mark.put_on(&mut nu);
            return replace_with(nu.args(args));
        }
    }
    let failed = |why: crate::Diagnostic| io::Error::other(why.to_string());
    let ran = match asked(args) {
        Asked::Lsp(rest) if std::env::var_os(SERVING).is_none() => return serve(&rest),
        Asked::Commands {
            flags,
            script,
            args,
        } => crate::interpret::interpret_inline_as_nu(&script, args, &flags).map_err(failed)?,
        Asked::Script {
            flags,
            script,
            args,
        } if script.is_file() => {
            crate::interpret::interpret_as_nu(script, args, &flags).map_err(failed)?
        }
        _ => None,
    };
    match ran {
        Some(code) => Ok(code),
        None => become_nushell(nushell().args(args)),
    }
}

/// Serve nusage's language server with Nushell's other arguments, behind kakehashi when it is on PATH.
fn serve(rest: &[String]) -> io::Result<i32> {
    let nusage = std::env::current_exe()?;
    match on_path("kakehashi") {
        Some(kakehashi) => {
            let config = layer(&nusage, rest)?;
            replace_with(Command::new(kakehashi).arg("--config-file").arg(config))
        }
        None => crate::lsp::serve(rest),
    }
}

/// The [`real_nu`] to become with [`become_nushell`], once it has its arguments.
pub(crate) fn nushell() -> Command {
    Command::new(real_nu())
}

/// Become this [`nushell`], marked with [`RAN`].
pub(crate) fn become_nushell(nu: &mut Command) -> io::Result<i32> {
    let mut mark = Mark::next(Mark::read().as_ref());
    if !Path::new(nu.get_program()).is_absolute() {
        mark.pass = Some(hash(nu.get_args()));
    }
    mark.put_on(nu);
    replace_with(nu)
}

/// Nushell's own command line, as a usage spec.
const SPEC: &str = include_str!("nu.usage.kdl");

/// What `nu` is asked for by its arguments.
#[derive(Debug, PartialEq)]
enum Asked<'a> {
    /// The language server, `--lsp`, with the rest of the arguments.
    Lsp(Vec<String>),
    /// `-c <script> [args...]`, after these flags.
    Commands {
        flags: Vec<String>,
        script: String,
        args: &'a [String],
    },
    /// `<script> [args...]`, after these flags.
    Script {
        flags: Vec<String>,
        script: &'a Path,
        args: &'a [String],
    },
    /// Anything else, arguments Nushell refuses included: a prompt, `--help`, `--version`, another server.
    Nushell,
}

/// Read Nushell's arguments by its spec.
/// Its flags, `--lsp` among them, end where `-c`'s script or a script file is named, and what follows is that script's own; one `--` after `-c`'s script only parts the two.
fn asked(args: &[String]) -> Asked<'_> {
    static PARSED_SPEC: std::sync::OnceLock<usage::Spec> = std::sync::OnceLock::new();
    let spec = PARSED_SPEC.get_or_init(|| {
        let mut spec: usage::Spec = SPEC.parse().expect("Nushell's spec reads");
        // Nushell's own CLI parser takes the next word as a valued flag's argument even
        // when it starts with `-` (e.g. `nu -c "--lsp" --lsp`).
        for flag in &mut spec.cmd.flags {
            if let Some(arg) = &mut flag.arg {
                arg.double_dash = usage::SpecDoubleDashChoices::Automatic;
            }
        }
        spec
    });
    let argv: Vec<String> = std::iter::once("nu".to_string())
        .chain(args.iter().cloned())
        .collect();
    // A line usage refuses is still read up to the word it refuses.
    let parser = usage::parse::Parser::new(spec).without_running_commands();
    let (tokens, whole) = match parser.explain_refused(&argv) {
        Ok(out) => {
            let whole = out.errors.is_empty() && out.flag_awaiting_value.is_empty();
            (out.tokens, whole)
        }
        Err(tokens) => (tokens, false),
    };
    let named = |role: &TokenRole, name: &str| matches!(role, TokenRole::Flag { flag, .. } if flag.name == name);
    // Where a script is named, all before it read as Nushell's.
    let script = tokens.iter().position(|token| {
        token.roles.iter().any(|role| match role {
            TokenRole::Value { flag, .. } => flag.name == "commands",
            role => matches!(role, TokenRole::Arg { .. }),
        })
    });
    let lsp: Vec<usize> = tokens[..script.unwrap_or(tokens.len())]
        .iter()
        // `--lsp=true` is Nushell's to refuse.
        .filter(|token| token.word == "--lsp" && token.roles.iter().any(|role| named(role, "lsp")))
        .map(|token| token.index)
        .collect();
    if (whole || script.is_some()) && !lsp.is_empty() {
        let rest = args
            .iter()
            .enumerate()
            .filter(|(i, _)| !lsp.contains(&(i + 1)))
            .map(|(_, word)| word.clone())
            .collect();
        return Asked::Lsp(rest);
    }
    let mut flags = Vec::new();
    'words: for token in tokens.iter().filter(|token| token.index > 0) {
        let after = &args[token.index..];
        // In `-nc`, `-n` is still a flag of Nushell's.
        let bundled = token.roles.iter().any(|role| named(role, "commands"));
        for role in &token.roles {
            match role {
                TokenRole::Flag { flag, .. } if elsewhere(&flag.name) => return Asked::Nushell,
                TokenRole::Flag { flag, spelling, .. } if bundled && flag.name != "commands" => {
                    flags.push(spelling.clone());
                }
                TokenRole::Value { flag, values, .. } if flag.name == "commands" => {
                    return Asked::Commands {
                        flags,
                        script: values.concat(),
                        args: after.strip_prefix(&["--".to_string()]).unwrap_or(after),
                    };
                }
                TokenRole::Arg { .. } => {
                    return Asked::Script {
                        flags,
                        script: Path::new(&args[token.index - 1]),
                        args: after,
                    };
                }
                TokenRole::Separator => continue 'words,
                TokenRole::Flag { .. } | TokenRole::Value { .. } => {}
                _ => return Asked::Nushell,
            }
        }
        if !bundled {
            flags.push(token.word.clone());
        }
    }
    Asked::Nushell
}

/// Whether a flag of Nushell's has it do something other than run a script it is also given.
fn elsewhere(flag: &str) -> bool {
    matches!(flag, "help" | "version" | "lsp" | "dap" | "mcp") || flag.starts_with("ide-")
}

/// The `nu` to run: the first on PATH that is Nushell, a file named `nu` once its links are followed, and neither this program nor [`mises`].
/// A shim or wrapper is a link to another program, such as a version manager's, and may lead back here, so it is passed over.
/// With no Nushell on PATH it is the bare `nu`, which can be Mise's shim and install the one that is missing.
/// Should it lead back here, [`RAN`] tells what to do.
pub fn real_nu() -> PathBuf {
    real_nu_from_path(None)
}

pub(crate) fn real_nu_from_path(path: Option<&str>) -> PathBuf {
    let here = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let name = format!("nu{}", std::env::consts::EXE_SUFFIX);
    let raw = path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    raw.iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(&name))
        .find(|candidate| {
            let Ok(target) = std::fs::canonicalize(candidate) else {
                return false;
            };
            let nushell = target.file_stem() == Some(OsStr::new("nu"));
            target.is_file() && nushell && Some(&target) != here.as_ref() && !mises(&target)
        })
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Whether a program is a wrapper or shim of mise's that no link gives away.
/// On Windows they are copies of one launcher, or hard links to mise, named for the command they stand for.
/// So their directory tells, as it tells mise: the one it keeps for `[wrappers]`, or a `shims` with the `.mode` that it writes beside the shims there.
pub(crate) fn mises(program: &Path) -> bool {
    program.parent().is_some_and(|dir| {
        dir.ends_with("command-wrappers/bin")
            || (dir.ends_with("shims") && dir.join(".mode").is_file())
    })
}

/// A program on PATH.
fn on_path(program: &str) -> Option<PathBuf> {
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(&name))
        .find(|candidate| candidate.is_file())
}

/// Write nusage's layer for kakehashi where it can be read, and return its configuration file: the queries that inject a script's header and its `run=` scripts, and the configuration that bridges a script to `nus lsp` with Nushell's other arguments.
/// The layer is named by what it holds, so one written for other arguments stands beside it.
fn layer(nusage: &Path, args: &[String]) -> io::Result<PathBuf> {
    let config = config(nusage, args);
    let mut files: Vec<(&str, String)> = LAYER
        .iter()
        .map(|(path, text)| (*path, text.to_string()))
        .collect();
    files.push(("kakehashi.toml", config));
    let dir = crate::common::cache_dir()
        .join("nusage")
        .join("kakehashi")
        .join(digest(&files));
    for (path, text) in &files {
        let file = dir.join(path);
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text) {
            std::fs::create_dir_all(file.parent().expect("a file in the layer"))?;
            std::fs::write(&file, text)?;
        }
    }
    Ok(dir.join("kakehashi.toml"))
}

/// kakehashi's configuration in nusage's layer.
/// Its queries come first and kakehashi's data after, which holds the parsers and queries it installs; this kakehashi serves Nushell documents alone, so what the layer adds to KDL is for headers.
/// A script, under either language id an editor gives Nushell, is bridged to `nus lsp` as itself; the scripts its header's `run=` names are not, being a word each.
/// `sh` is read with bash's parser.
fn config(nusage: &Path, args: &[String]) -> String {
    let quoted = |text: &str| serde_json::to_string(text).expect("a string");
    let mut cmd = vec![
        quoted(&nusage.to_string_lossy()),
        quoted("lsp"),
        quoted("--"),
    ];
    cmd.extend(args.iter().map(|arg| quoted(arg)));
    format!(
        r#"# nusage's layer for kakehashi, written by `nus nu --lsp`.
searchPaths = [".", "${{KAKEHASHI_DATA_DIR}}"]

[languages.nushell]
base = "nu"

[languages.sh]
base = "bash"

[languages.nu.bridge._self]
enabled = true

[languages.nu.bridge.nu]
enabled = false

[languages.nushell.bridge._self]
enabled = true

[languages.nushell.bridge.nu]
enabled = false

[languageServers.nus]
cmd = [{}]
languages = ["nu", "nushell"]
"#,
        cmd.join(", ")
    )
}

/// A name for the layer's contents, the same from one build of nusage to the next, so the layers in the cache are as many as the contents they have had.
fn digest(files: &[(&str, String)]) -> String {
    crate::common::fnv1a(
        files
            .iter()
            .flat_map(|(path, text)| path.bytes().chain([0]).chain(text.bytes()).chain([0])),
    )
}

/// Become the command, as a wrapper should: on unix the process is replaced, so signals, the terminal and the exit status are the command's own; elsewhere it runs to its end.
pub(crate) fn replace_with(command: &mut Command) -> io::Result<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec())
    }
    #[cfg(not(unix))]
    {
        Ok(command.status()?.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn lsp_requested(args: &[String]) -> Option<Vec<String>> {
        match asked(args) {
            Asked::Lsp(rest) => Some(rest),
            _ => None,
        }
    }

    #[test]
    fn only_quick_returns_in_a_row_are_a_loop() {
        let mut mark = Mark::next(None);
        assert_eq!(mark.round, 0);
        for round in 1..=ROUNDS {
            mark = Mark::next(Some(&mark));
            assert_eq!(mark.round, round);
        }
        mark.at -= SOON;
        assert_eq!(Mark::next(Some(&mark)).round, 0);
    }

    #[test]
    fn lsp_is_asked_for_among_nushells_own_flags() {
        assert_eq!(lsp_requested(&words("--lsp")), Some(vec![]));
        assert_eq!(
            lsp_requested(&words("--config x.nu --lsp -n")),
            Some(words("--config x.nu -n"))
        );
        assert_eq!(
            lsp_requested(&words("--lsp --config x.nu")),
            Some(words("--config x.nu"))
        );
        // A script's own flag, and a command's.
        for line in [
            "script.nu --lsp",
            "-c foo --lsp",
            "--commands=foo --lsp",
            "-n -c foo -- --lsp",
            "-c --lsp --lsp",
            "-c --lsp -n --lsp",
        ] {
            assert_eq!(lsp_requested(&words(line)), None, "{line}");
        }
        // What follows a script does not keep an `--lsp` before it from being Nushell's.
        assert_eq!(
            lsp_requested(&words("--lsp -c foo --no-such-flag --lsp")),
            Some(words("-c foo --no-such-flag --lsp"))
        );
        assert_eq!(lsp_requested(&words("--ide-check 10 x.nu")), None);
        assert_eq!(lsp_requested(&words("--mcp")), None);
        // A flag's value that reads as `--lsp` is the value.
        assert_eq!(lsp_requested(&words("-c --lsp")), None);
        assert_eq!(lsp_requested(&words("--config --lsp")), None);
        assert_eq!(
            lsp_requested(&words("--lsp -c --lsp")),
            Some(words("-c --lsp"))
        );
        assert_eq!(
            lsp_requested(&words("--config --lsp --lsp -n")),
            Some(words("--config --lsp -n"))
        );
        assert_eq!(
            lsp_requested(&words("--lsp -- script.nu --lsp")),
            Some(words("-- script.nu --lsp"))
        );
        assert_eq!(lsp_requested(&words("-- --lsp")), None);
        // Nushell rejects `--lsp=true` itself; forward it to `nu` to refuse.
        assert_eq!(lsp_requested(&words("--lsp=true")), None);
        assert_eq!(
            lsp_requested(&words("--plugins a --plugins b --lsp")),
            Some(words("--plugins a --plugins b"))
        );
        // A flag Nushell does not have is Nushell's to refuse.
        assert_eq!(lsp_requested(&words("--no-such-flag --lsp")), None);
    }

    #[test]
    fn a_command_or_a_script_is_told_from_nushells_flags() {
        let commands = |line: &str| match asked(&words(line)) {
            Asked::Commands {
                flags,
                script,
                args,
            } => Some((flags.join(" "), script, args.join(" "))),
            _ => None,
        };
        let script = |line: &str| match asked(&words(line)) {
            Asked::Script {
                flags,
                script,
                args,
            } => Some((
                flags.join(" "),
                script.display().to_string(),
                args.join(" "),
            )),
            _ => None,
        };
        for (line, flags, args) in [
            ("-c x", "", ""),
            ("-n -c x", "-n", ""),
            ("-nc x", "-n", ""),
            ("--commands x", "", ""),
            ("-n --commands=x a", "-n", "a"),
            (
                "-I lib --stdin --config=c.nu --plugins a --plugins b -c x",
                "-I lib --stdin --config=c.nu --plugins a --plugins b",
                "",
            ),
            // What follows the script is its own, as Nushell has it, flags of Nushell's too.
            ("-c x a --times 4", "", "a --times 4"),
            ("-c x --times 4", "", "--times 4"),
            ("-c x -n --help", "", "-n --help"),
            ("-c x -c y", "", "-c y"),
            ("-c x --lsp", "", "--lsp"),
            // One `--` only parts the two.
            ("-c x -- --version", "", "--version"),
            ("-c x -- -- -a", "", "-- -a"),
            ("-c x a -- -b", "", "a -- -b"),
        ] {
            let expected = (flags.to_string(), "x".to_string(), args.to_string());
            assert_eq!(commands(line), Some(expected), "{line}");
        }
        // The script may read as a flag.
        assert_eq!(
            commands("-c -n"),
            Some((String::new(), "-n".into(), String::new()))
        );
        for (line, flags, args) in [
            ("x.nu", "", ""),
            ("-n -I lib x.nu -n -c y --lsp", "-n -I lib", "-n -c y --lsp"),
            ("-n -- x.nu --help", "-n", "--help"),
            ("x.nu -- a", "", "-- a"),
        ] {
            let expected = (flags.to_string(), "x.nu".to_string(), args.to_string());
            assert_eq!(script(line), Some(expected), "{line}");
        }
        for line in [
            "",
            "-n",
            "-i",
            "-e x",
            "--help",
            "-h -c x",
            "-v x.nu",
            "--mcp",
            "--ide-check 10 x.nu",
            "-c",
            "--config",
            "--no-such-flag -c x",
            "--no-such-flag x.nu",
        ] {
            assert_eq!(asked(&words(line)), Asked::Nushell, "{line}");
        }
    }

    #[test]
    fn a_copy_that_mise_made_is_not_nushell() {
        let temp = tempfile::tempdir().unwrap();
        let nu = |dir: &str| {
            let dir = temp.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let nu = dir.join(format!("nu{}", std::env::consts::EXE_SUFFIX));
            std::fs::write(&nu, "").unwrap();
            nu
        };
        let first = |programs: &[&PathBuf]| {
            let dirs = programs.iter().map(|program| program.parent().unwrap());
            real_nu_from_path(std::env::join_paths(dirs).unwrap().to_str())
        };
        let wrapper = nu("mise/command-wrappers/bin");
        let shim = nu("mise/shims");
        std::fs::write(shim.with_file_name(".mode"), "exe").unwrap();
        let nushell = nu("mise/installs/nu/0.118.0");
        assert_eq!(first(&[&wrapper, &shim, &nushell]), nushell);
        // Another version manager's shims, or a directory that is only called that.
        let other = nu("other/shims");
        assert_eq!(first(&[&wrapper, &other, &nushell]), other);
    }

    /// The spec is the Nushell nusage is built against: its version is that of the Nushell crates in Cargo.lock, and where the `nu` on PATH is that version, its flags are the ones `nu --help` lists, each taking a value as it does there.
    #[test]
    fn the_spec_is_nushells_own() {
        let spec: usage::Spec = SPEC.parse().unwrap();
        let lock =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"))
                .unwrap();
        let crates = lock
            .split("[[package]]")
            .find(|package| package.contains("name = \"nu-protocol\""))
            .and_then(|package| {
                package.lines().find_map(|line| {
                    Some(
                        line.strip_prefix("version = \"")?
                            .strip_suffix('"')?
                            .to_string(),
                    )
                })
            })
            .expect("nu-protocol in Cargo.lock");
        assert_eq!(spec.version.as_deref(), Some(crates.as_str()));
        let version = Command::new(real_nu()).arg("--version").output();
        let Ok(version) = version else {
            return;
        };
        if String::from_utf8_lossy(&version.stdout).trim() != crates {
            return;
        }
        let help = Command::new(real_nu()).arg("--help").output().unwrap();
        let listed: std::collections::BTreeMap<String, bool> =
            String::from_utf8_lossy(&help.stdout)
                .lines()
                .filter_map(|line| {
                    let line = line.trim_start();
                    // `-c, --commands <string>`, `--stdin`: the long name, and a value when
                    // one is named.
                    let long = line.strip_prefix('-')?.rsplit(", ").next()?;
                    let (name, value) = match long.split_once(' ') {
                        Some((name, _)) => (name, true),
                        None => (long, false),
                    };
                    Some((name.trim_start_matches('-').to_string(), value))
                })
                .collect();
        let declared: std::collections::BTreeMap<String, bool> = spec
            .cmd
            .flags
            .iter()
            .filter_map(|flag| Some((flag.long.first()?.clone(), flag.arg.is_some())))
            .collect();
        assert_eq!(declared, listed);
    }

    #[test]
    fn the_layers_name_is_its_contents() {
        let files = |text: &str| vec![("a", text.to_string())];
        assert_eq!(digest(&files("x")), digest(&files("x")));
        assert_ne!(digest(&files("x")), digest(&files("y")));
        // FNV-1a's own value for the empty input, so the name holds across builds.
        assert_eq!(digest(&[]), "cbf29ce484222325");
    }

    #[test]
    fn the_layer_bridges_a_script_to_nusage_with_nushells_arguments() {
        let config = config(Path::new("/bin/nus"), &words("--config x.nu"));
        assert!(
            config.contains(r#"cmd = ["/bin/nus", "lsp", "--", "--config", "x.nu"]"#),
            "{config}"
        );
        assert!(config.contains(r#"searchPaths = [".", "${KAKEHASHI_DATA_DIR}"]"#));
    }
}
