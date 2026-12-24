//! `nus nu`: `nu` with nusage in it ([`crate::cli::Nu`]), which a command wrapper may put in Nushell's place.
//! A command (`-c`) or a script file with something for nusage in it runs through [`crate::interpret`] under Nushell's flags, `--lsp` serves nusage's language server, and the rest is Nushell's.
//! An interactive shell has its packages from `nus activate nu`, as overlays that follow the working directory ([`crate::activate`]).
//! The arguments are read by Nushell's own command line, as a usage spec, so Nushell's flags are told from a script's.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use usage::parse::TokenRole;

/// Set for the `nu` a language server of nusage's starts: that one is Nushell's own.
pub const SERVING: &str = "NUS_LSP";

/// Set on the `nu` this runs, to this process's id.
/// Should that `nu` lead back here, through a shim or wrapper [`real_nu`] did not see for one, the `nus nu` it reaches is this same process, as a wrapper that execs on unix leaves it, and it stops instead of going round for ever.
/// A `nu` that Nushell starts in turn is a process of its own, and runs; a script nusage runs has the mark hidden, so it may also `exec` one.
pub(crate) const RAN: &str = "NUS_NU_PID";

/// Set on Mise processes started while resolving or installing Nushell, so a hook, template, shim, or wrapper that starts `nu` stops instead of calling Mise again.
const RESOLVING: &str = "NUS_NU_MISE";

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
    if std::env::var(RAN).is_ok_and(|ran| ran == std::process::id().to_string()) {
        return Err(io::Error::other(
            "the `nu` on PATH leads back to `nus nu`: there is no Nushell past it",
        ));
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
        None => replace_with(nushell()?.args(args)),
    }
}

/// Serve nusage's language server with Nushell's other arguments, behind kakehashi when it is on PATH.
fn serve(rest: &[String]) -> io::Result<i32> {
    let nusage = std::env::current_exe()?;
    match on_path("kakehashi") {
        Some(kakehashi) => {
            // Resolve or install Nushell before handing the process over to kakehashi.
            let _ = resolve_nu()?;
            let config = layer(&nusage, rest)?;
            replace_with(Command::new(kakehashi).arg("--config-file").arg(config))
        }
        None => crate::lsp::serve(rest),
    }
}

/// The [`resolve_nu`] to become, marked with [`RAN`].
pub(crate) fn nushell() -> io::Result<Command> {
    let mut nu = Command::new(resolve_nu()?);
    nu.env(RAN, std::process::id().to_string());
    Ok(nu)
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
/// A wrapper that takes its own directory off PATH for the command it starts leaves none to pass.
/// Should one that does not look so lead back here, [`RAN`] stops the loop.
pub fn real_nu() -> PathBuf {
    real_nu_from_path(None)
}

pub(crate) fn real_nu_from_path(path: Option<&str>) -> PathBuf {
    let raw = path
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    find_nu_on_path(raw.as_deref()).unwrap_or_else(|| PathBuf::from(nu_exe_name()))
}

/// The `nu` to run, asking Mise to locate or install a configured `nu` when none is on PATH.
/// When a real Nushell is already on PATH, Mise is never started.
/// Without Mise, or without `nu` in Mise's configuration, this falls back to the bare `nu` name so callers keep their existing errors and behaviour.
pub(crate) fn resolve_nu() -> io::Result<PathBuf> {
    resolve_nu_in(None, None)
}

/// [`resolve_nu`], in an explicit working directory and environment when supplied.
pub(crate) fn resolve_nu_in(
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
) -> io::Result<PathBuf> {
    // Match `real_nu_from_path`: an explicit environment without PATH falls back to this process's PATH.
    let path_env = env_var_os(env, "PATH").or_else(|| std::env::var_os("PATH"));
    if let Some(found) = find_nu_on_path(path_env.as_deref()) {
        return Ok(found);
    }
    if env_var_os(env, RESOLVING).is_some_and(|v| !v.is_empty()) {
        return Err(io::Error::other(
            "Nushell is not installed yet while Mise is resolving `nu`",
        ));
    }
    let Some(mise) = on_path_in("mise", path_env.as_deref()) else {
        return Ok(PathBuf::from(nu_exe_name()));
    };
    resolve_nu_via_mise(&mise, cwd, env, path_env.as_deref())
}

fn env_var_os(env: Option<&BTreeMap<String, String>>, key: &str) -> Option<OsString> {
    match env {
        Some(vars) => vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| OsString::from(v)),
        None => std::env::var_os(key),
    }
}

fn nu_exe_name() -> String {
    format!("nu{}", std::env::consts::EXE_SUFFIX)
}

fn is_real_nu(candidate: &Path, here: Option<&Path>) -> bool {
    let Ok(target) = std::fs::canonicalize(candidate) else {
        return false;
    };
    let nushell = target.file_stem().is_some_and(|stem| {
        if cfg!(windows) {
            stem.eq_ignore_ascii_case("nu")
        } else {
            stem == OsStr::new("nu")
        }
    });
    target.is_file() && nushell && Some(target.as_path()) != here && !mises(&target)
}

fn find_nu_on_path(path: Option<&OsStr>) -> Option<PathBuf> {
    let here = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let name = nu_exe_name();
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(&name))
        .find(|candidate| is_real_nu(candidate, here.as_deref()))
}

#[derive(serde::Deserialize)]
struct MiseStatus {
    #[serde(default)]
    config_files: Vec<MiseConfigFile>,
    #[serde(default)]
    tools: Vec<MiseStatusTool>,
}

#[derive(serde::Deserialize)]
struct MiseConfigFile {
    #[serde(default)]
    path: String,
    #[serde(default)]
    global: bool,
    #[serde(default)]
    loaded: bool,
    #[serde(default)]
    untrusted: Option<String>,
}

#[derive(serde::Deserialize)]
struct MiseStatusTool {
    name: String,
    #[serde(default)]
    request: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    source: String,
}

struct MiseCtx<'a> {
    mise: &'a Path,
    cwd: Option<&'a Path>,
    env: Option<&'a BTreeMap<String, String>>,
    path_fallback: Option<&'a OsStr>,
    ignored: Vec<PathBuf>,
}

impl<'a> MiseCtx<'a> {
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(self.mise);
        if let Some(dir) = self.cwd {
            cmd.current_dir(dir);
        }
        if let Some(vars) = self.env {
            cmd.env_clear().envs(vars);
            if !vars.keys().any(|k| k.eq_ignore_ascii_case("PATH"))
                && let Some(path) = self.path_fallback
            {
                cmd.env("PATH", path);
            }
        }
        // Never loop if Mise invokes `nu`, never prompt or auto-trust, never fail on unset `[env]`, and never consume caller stdin.
        cmd.env(RESOLVING, "1")
            .env("MISE_PROMPT", "0")
            .env("MISE_YES", "0")
            .env("MISE_NO_ENV", "1")
            .stdin(Stdio::null());
        if !self.ignored.is_empty() {
            let mut paths: Vec<PathBuf> = env_var_os(self.env, "MISE_IGNORED_CONFIG_PATHS")
                .as_deref()
                .map(|raw| std::env::split_paths(raw).collect())
                .unwrap_or_default();
            for path in &self.ignored {
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
            if let Ok(joined) = std::env::join_paths(&paths) {
                cmd.env("MISE_IGNORED_CONFIG_PATHS", joined);
            }
        }
        cmd
    }

    fn output(&self, args: &[&str]) -> io::Result<std::process::Output> {
        self.cmd()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
    }

    fn ignore_config(&mut self, raw: &str, norm: &Path) {
        for p in [PathBuf::from(raw), norm.to_path_buf()] {
            if !self.ignored.contains(&p) {
                self.ignored.push(p);
            }
        }
    }
}

fn resolve_nu_via_mise(
    mise: &Path,
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    path_fallback: Option<&OsStr>,
) -> io::Result<PathBuf> {
    let mut ctx = MiseCtx {
        mise,
        cwd,
        env,
        path_fallback,
        ignored: Vec::new(),
    };
    let here = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    // Single-call path when `nu` is already installed in Mise and just not on PATH.
    match ctx.output(&["which", "nu"]) {
        Ok(out) if out.status.success() => {
            let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if is_real_nu(&path, here.as_deref()) {
                return Ok(path);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(PathBuf::from(nu_exe_name()));
        }
        _ => {}
    }

    // `mise status --json` is read-only and offline: it reports active tools, installed state, and untrusted configs without trusting anything.
    let status_out = match ctx.output(&["status", "--json"]) {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(PathBuf::from(nu_exe_name()));
        }
        Err(err) => return Err(io::Error::other(format!("cannot run `mise`: {err}"))),
    };
    if !status_out.status.success() {
        let detail = concise_mise_error(&status_out.stderr);
        return Err(io::Error::other(if detail.is_empty() {
            format!("`mise status --json` failed ({})", status_out.status)
        } else {
            detail
        }));
    }
    let status: MiseStatus = serde_json::from_slice(&status_out.stdout)
        .map_err(|err| io::Error::other(format!("invalid `mise status --json` output: {err}")))?;
    let Some(tool) = status.tools.iter().find(|tool| tool.name == "nu") else {
        if let Some(untrusted) = status
            .config_files
            .iter()
            .find_map(|file| file.untrusted.as_deref())
        {
            return Err(io::Error::other(untrusted));
        }
        return Ok(PathBuf::from(nu_exe_name()));
    };
    let version = if !tool.version.is_empty() {
        tool.version.as_str()
    } else if !tool.request.is_empty() {
        tool.request.as_str()
    } else {
        "nu"
    };

    // Ignore untrusted project configs on follow-up Mise calls so global and trusted project configs keep working without ever trusting a config for the user.
    let home = home_dir(env);
    let untrusted_loaded =
        collect_untrusted_project_configs(&mut ctx, &status.config_files, home.as_deref());

    if tool.installed {
        let out = ctx.output(&["which", "nu"]).map_err(|err| {
            io::Error::other(format!(
                "Nushell {version} is configured in Mise but `mise which nu` could not start ({err}); run `mise install nu`"
            ))
        })?;
        if !out.status.success() {
            let detail = concise_mise_error(&out.stderr);
            return Err(io::Error::other(if detail.is_empty() {
                format!(
                    "Nushell {version} is configured in Mise but `mise which nu` did not find it; run `mise install nu`"
                )
            } else {
                format!(
                    "Nushell {version} is configured in Mise but `mise which nu` failed ({detail}); run `mise install nu`"
                )
            }));
        }
        return validate_mise_nu_path(&out.stdout, version, here.as_deref());
    }

    let source_norm = normalize_mise_path(&tool.source, home.as_deref());
    if !tool.source.is_empty() && untrusted_loaded.contains(&source_norm) {
        return Err(io::Error::other(format!(
            "Nushell {version} is configured in untrusted Mise config `{}`; trust it or run `mise install nu`",
            tool.source
        )));
    }

    // `mise exec` honors `auto_install`, `exec_auto_install`, and `auto_install_disable_tools` natively, but not `not_found_auto_install`, which governs shims and command wrappers.
    if ctx
        .output(&["settings", "get", "not_found_auto_install"])
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "false"
        })
    {
        return Err(io::Error::other(format!(
            "Nushell {version} is configured in Mise but not installed, and Mise auto-install is disabled; run `mise install nu`"
        )));
    }

    let out = ctx
        .cmd()
        .args(["exec", "--no-deps", "nu", "--"])
        .arg(mise)
        .args(["which", "nu"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|err| {
            io::Error::other(format!(
                "Nushell {version} is configured in Mise but `mise exec` could not start ({err}); run `mise install nu`"
            ))
        })?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "Nushell {version} is configured in Mise but could not be installed; run `mise install nu`"
        )));
    }
    validate_mise_nu_path(&out.stdout, version, here.as_deref())
}

fn home_dir(env: Option<&BTreeMap<String, String>>) -> Option<PathBuf> {
    env_var_os(env, "HOME")
        .or_else(|| env_var_os(env, "USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn normalize_mise_path(raw: &str, home: Option<&Path>) -> PathBuf {
    let expanded = match home {
        Some(h) if raw == "~" => h.to_path_buf(),
        Some(h) => match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            Some(rest) => h.join(rest),
            None => PathBuf::from(raw),
        },
        None => PathBuf::from(raw),
    };
    std::fs::canonicalize(&expanded).unwrap_or(expanded)
}

fn collect_untrusted_project_configs(
    ctx: &mut MiseCtx<'_>,
    config_files: &[MiseConfigFile],
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut untrusted_loaded = Vec::new();
    for file in config_files
        .iter()
        .filter(|f| !f.global && f.untrusted.is_some() && !f.path.is_empty())
    {
        let norm = normalize_mise_path(&file.path, home);
        ctx.ignore_config(&file.path, &norm);
    }
    let loaded_project: Vec<&MiseConfigFile> = config_files
        .iter()
        .filter(|f| !f.global && f.loaded && !f.path.is_empty())
        .collect();
    if loaded_project.is_empty() {
        return untrusted_loaded;
    }
    let trust_roots: Option<Vec<(PathBuf, bool)>> = ctx
        .output(&["trust", "--show"])
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter_map(|line| line.rsplit_once(": "))
                .map(|(dir, state)| (normalize_mise_path(dir, home), state == "trusted"))
                .collect()
        });
    for file in loaded_project {
        let norm = normalize_mise_path(&file.path, home);
        let trusted = trust_roots.as_ref().is_some_and(|roots| {
            roots
                .iter()
                .filter(|(root, _)| norm.starts_with(root))
                .max_by_key(|(root, _)| root.components().count())
                .is_some_and(|(_, trusted)| *trusted)
        });
        if !trusted {
            ctx.ignore_config(&file.path, &norm);
            untrusted_loaded.push(norm);
        }
    }
    untrusted_loaded
}

fn validate_mise_nu_path(stdout: &[u8], version: &str, here: Option<&Path>) -> io::Result<PathBuf> {
    let path = PathBuf::from(String::from_utf8_lossy(stdout).trim());
    if is_real_nu(&path, here) {
        Ok(path)
    } else {
        Err(io::Error::other(format!(
            "Mise resolved `nu` ({version}) to `{}`, which is not a Nushell executable; run `mise install nu`",
            path.display()
        )))
    }
}

fn concise_mise_error(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("mise ERROR Version:")
                && !line.starts_with("mise ERROR Run with --verbose")
        })
        .collect::<Vec<_>>()
        .join("\n")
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
    on_path_in(program, std::env::var_os("PATH").as_deref())
}

fn on_path_in(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(&name))
        .find(|candidate| crate::plugin_cmd::is_executable_file(candidate))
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

    #[test]
    fn mise_error_formatting_drops_version_boilerplate() {
        let err = concise_mise_error(
            b"mise ERROR Config files in /proj/mise.toml are not trusted.\nTrust them with `mise trust`.\nmise ERROR Version: 2026.12.16 linux-x64\nmise ERROR Run with --verbose or MISE_VERBOSE=1 for more information\n",
        );
        assert!(err.contains("not trusted"), "{err}");
        assert!(err.contains("mise trust"), "{err}");
        assert!(!err.contains("Version:"), "{err}");
        assert!(!err.contains("--verbose"), "{err}");
    }

    #[test]
    fn resolving_guard_stops_nested_mise_lookup() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), String::new());
        env.insert(RESOLVING.to_string(), "1".to_string());
        let err = resolve_nu_in(None, Some(&env)).unwrap_err();
        assert!(err.to_string().contains("Mise is resolving"), "{err}");
    }

    #[test]
    fn resolve_nu_in_without_path_falls_back_to_process_path() {
        let env = BTreeMap::new();
        let expected = real_nu();
        if expected.is_file() {
            assert_eq!(resolve_nu_in(None, Some(&env)).unwrap(), expected);
        }
    }

    #[test]
    fn normalize_mise_path_expands_home_tilde() {
        let temp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(temp.path()).unwrap();
        let proj = home.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let file = proj.join("mise.toml");
        std::fs::write(&file, "").unwrap();
        assert_eq!(normalize_mise_path("~", Some(&home)), home);
        assert_eq!(normalize_mise_path("~/proj", Some(&home)), proj);
        assert_eq!(normalize_mise_path("~/proj/mise.toml", Some(&home)), file);
    }
}
