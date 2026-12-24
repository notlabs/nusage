//! User-facing `nus plugin` subcommands for registering `nu_plugin_nus` with Nushell.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use usage_rs::{Args, Run, Subcommands};

/// Manage the companion `nu_plugin_nus` Nushell plugin
#[derive(Args)]
pub struct Plugin {
    #[usage(subcommand)]
    pub command: PluginCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum PluginCommands {
    Register(PluginRegister),
}

impl Run for Plugin {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        self.command.run()
    }
}

/// Locate `nu_plugin_nus` beside `nus` (or on PATH) and register it with Nushell via `plugin add`
#[derive(Debug, Clone, Default, Args)]
pub struct PluginRegister {
    /// Explicit path to the `nu_plugin_nus` executable (defaults to searching beside `nus`, then PATH)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    pub path: Option<PathBuf>,
    /// Nushell plugin registry file passed through to `nu --plugin-config <file>`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    pub plugin_config: Option<PathBuf>,
    /// Print the registration command without running `nu` or modifying any plugin registry
    #[usage(long, visible_alias = "dry-run")]
    pub print: bool,
}

impl PluginRegister {
    /// Resolve `nu_plugin_nus` and either print the registration command or run `nu` to register it.
    pub fn execute(&self) -> Result<(), String> {
        let current_exe = std::env::current_exe().ok();
        let path_env = std::env::var_os("PATH");
        let plugin_path = resolve_plugin_path(
            self.path.as_deref(),
            current_exe.as_deref(),
            path_env.as_deref(),
        )?;
        let nu_bin = if self.print {
            crate::nu::real_nu()
        } else {
            crate::nu::resolve_nu().map_err(|err| err.to_string())?
        };
        let argv = registration_argv(&plugin_path, self.plugin_config.as_deref());

        if self.print {
            println!("{}", format_dry_run(&nu_bin, &argv));
            return Ok(());
        }

        if let Some(parent) = self
            .plugin_config
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }

        let output = Command::new(&nu_bin)
            .args(&argv)
            .output()
            .map_err(|err| format!("failed to run `{}`: {err}", nu_bin.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!(
                "failed to register `{}` with `{}` (exit {}): {detail}",
                plugin_path.display(),
                nu_bin.display(),
                output.status
            ));
        }

        println!(
            "registered {}: run `{}` in Nushell to activate",
            plugin_path.display(),
            nu_use_snippet(self.plugin_config.as_deref())
        );
        Ok(())
    }
}

impl Run for PluginRegister {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        self.execute()
    }
}

/// Platform-appropriate filename for the companion Nushell plugin executable.
pub fn plugin_filename() -> String {
    format!("nu_plugin_nus{}", std::env::consts::EXE_SUFFIX)
}

/// Locate `nu_plugin_nus` from an explicit path, beside the running `nus` binary, or on `PATH`.
pub fn resolve_plugin_path(
    explicit: Option<&Path>,
    current_exe: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf, String> {
    let filename = plugin_filename();

    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(format!(
                "plugin executable not found at `{}`",
                path.display()
            ));
        }
        return Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    }

    if let Some(exe) = current_exe {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join(&filename);
            if sibling.is_file() {
                return Ok(std::fs::canonicalize(&sibling).unwrap_or(sibling));
            }
        }
        if let Ok(canon_exe) = std::fs::canonicalize(exe)
            && let Some(parent) = canon_exe.parent()
        {
            let sibling = parent.join(&filename);
            if sibling.is_file() {
                return Ok(std::fs::canonicalize(&sibling).unwrap_or(sibling));
            }
        }
    }

    if let Some(raw_path) = path_env {
        for dir in std::env::split_paths(raw_path) {
            let candidate = dir.join(&filename);
            if is_executable_file(&candidate) {
                return Ok(std::fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }

    let beside = current_exe
        .and_then(Path::parent)
        .map(|p| format!(" beside `{}`", p.display()))
        .unwrap_or_default();
    Err(format!(
        "could not locate `{filename}`{beside} or on PATH; install a release archive containing `{filename}` or pass `--path <file>`"
    ))
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Build the Nushell `plugin use` command printed after registration.
pub fn nu_use_snippet(plugin_config: Option<&Path>) -> String {
    match plugin_config {
        Some(cfg) => format!(
            "plugin use --plugin-config {} nus",
            nu_quote_string(&cfg.to_string_lossy())
        ),
        None => "plugin use nus".to_string(),
    }
}

/// Format a string as a Nushell double-quoted string literal (no `$` interpolation).
pub fn nu_quote_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Build the Nushell `-c` script snippet that registers `plugin_path`.
///
/// Nushell suppresses the implicit plugin registry under `--no-config-file`, so `plugin add` always receives an explicit `--plugin-config` target (either the caller's path or `$nu.plugin-path`).
pub fn nu_register_snippet(plugin_path: &Path, plugin_config: Option<&Path>) -> String {
    let plugin = nu_quote_string(&plugin_path.to_string_lossy());
    match plugin_config {
        Some(cfg) => format!(
            "plugin add --plugin-config {} {plugin}",
            nu_quote_string(&cfg.to_string_lossy())
        ),
        None => format!(
            "mkdir ($nu.plugin-path | path dirname); plugin add --plugin-config $nu.plugin-path {plugin}"
        ),
    }
}

/// Build the argv passed to `nu` when registering `plugin_path`.
pub fn registration_argv(plugin_path: &Path, plugin_config: Option<&Path>) -> Vec<String> {
    vec![
        "--no-config-file".to_string(),
        "-c".to_string(),
        nu_register_snippet(plugin_path, plugin_config),
    ]
}

/// Format a printable dry-run command line for `--print` / `--dry-run`.
pub fn format_dry_run(nu_bin: &Path, argv: &[String]) -> String {
    let mut parts = Vec::with_capacity(argv.len() + 1);
    parts.push(shell_display_word(&nu_bin.to_string_lossy()));
    for arg in argv {
        parts.push(shell_display_word(arg));
    }
    parts.join(" ")
}

fn shell_display_word(word: &str) -> String {
    if !word.is_empty()
        && word.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.' | b':' | b'=')
        })
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_sibling_before_path_and_respects_explicit_path() {
        let root = std::env::temp_dir().join(format!("nus-plugin-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin_dir = root.join("bin");
        let non_exec_path_dir = root.join("path-non-exec");
        let path_dir = root.join("path");
        let explicit_dir = root.join("explicit");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&non_exec_path_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&explicit_dir).unwrap();

        let filename = plugin_filename();
        let fake_nus = bin_dir.join(format!("nus{}", std::env::consts::EXE_SUFFIX));
        let sibling_plugin = bin_dir.join(&filename);
        let non_exec_path_plugin = non_exec_path_dir.join(&filename);
        let path_plugin = path_dir.join(&filename);
        let explicit_plugin = explicit_dir.join(&filename);
        std::fs::write(&fake_nus, b"").unwrap();
        std::fs::write(&non_exec_path_plugin, b"").unwrap();
        std::fs::write(&path_plugin, b"").unwrap();
        std::fs::write(&explicit_plugin, b"").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &non_exec_path_plugin,
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            std::fs::set_permissions(&path_plugin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path_env = if cfg!(unix) {
            std::env::join_paths([&non_exec_path_dir, &path_dir]).unwrap()
        } else {
            std::env::join_paths([&path_dir]).unwrap()
        };

        // Falls back to PATH when no sibling exists.
        let from_path =
            resolve_plugin_path(None, Some(&fake_nus), Some(path_env.as_os_str())).unwrap();
        assert_eq!(from_path, std::fs::canonicalize(&path_plugin).unwrap());

        // Prefers sibling beside running `nus` once present.
        std::fs::write(&sibling_plugin, b"").unwrap();
        let from_sibling =
            resolve_plugin_path(None, Some(&fake_nus), Some(path_env.as_os_str())).unwrap();
        assert_eq!(
            from_sibling,
            std::fs::canonicalize(&sibling_plugin).unwrap()
        );

        // Explicit `--path` overrides both sibling and PATH.
        let from_explicit = resolve_plugin_path(
            Some(&explicit_plugin),
            Some(&fake_nus),
            Some(path_env.as_os_str()),
        )
        .unwrap();
        assert_eq!(
            from_explicit,
            std::fs::canonicalize(&explicit_plugin).unwrap()
        );

        // Missing explicit path produces a clear error.
        let err = resolve_plugin_path(
            Some(&root.join("missing")),
            Some(&fake_nus),
            Some(path_env.as_os_str()),
        )
        .unwrap_err();
        assert!(err.contains("not found"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builds_registration_argv_and_dry_run_output() {
        let plugin = Path::new("/opt/nusage/bin/nu_plugin_nus");
        let cfg = Path::new("/tmp/my plugins/plugin.msgpackz");
        let argv = registration_argv(plugin, Some(cfg));
        assert_eq!(
            argv,
            vec![
                "--no-config-file",
                "-c",
                "plugin add --plugin-config \"/tmp/my plugins/plugin.msgpackz\" \"/opt/nusage/bin/nu_plugin_nus\"",
            ]
        );
        let printed = format_dry_run(Path::new("nu"), &argv);
        assert!(printed.starts_with("nu --no-config-file -c "), "{printed}");
        assert!(
            printed.contains(
                "plugin add --plugin-config \"/tmp/my plugins/plugin.msgpackz\" \"/opt/nusage/bin/nu_plugin_nus\""
            ),
            "{printed}"
        );

        let default_argv = registration_argv(plugin, None);
        assert_eq!(
            default_argv,
            vec![
                "--no-config-file",
                "-c",
                "mkdir ($nu.plugin-path | path dirname); plugin add --plugin-config $nu.plugin-path \"/opt/nusage/bin/nu_plugin_nus\"",
            ]
        );

        assert_eq!(nu_use_snippet(None), "plugin use nus");
        assert_eq!(
            nu_use_snippet(Some(cfg)),
            "plugin use --plugin-config \"/tmp/my plugins/plugin.msgpackz\" nus"
        );
    }

    #[test]
    fn escapes_windows_backslashes_and_quotes_in_nu_string() {
        assert_eq!(
            nu_quote_string(r#"C:\Program Files\nusage\nu_plugin_nus.exe"#),
            r#""C:\\Program Files\\nusage\\nu_plugin_nus.exe""#
        );
    }
}
