//! End-to-end tests for installing a missing Nushell through Mise's shim and `[wrappers.nu]`.
//! Every test uses the real `nus` and `mise` binaries in throwaway directories with no network access.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const NUS: &str = env!("CARGO_BIN_EXE_nus");
const TIMEOUT: Duration = Duration::from_secs(120);

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn real_tool(name: &str) -> Option<PathBuf> {
    let file = exe(name);
    let found = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
        .find_map(|dir| {
            let real = fs::canonicalize(dir.join(&file)).ok()?;
            let ok = real
                .file_stem()
                .is_some_and(|s| s.eq_ignore_ascii_case(name));
            let shim = real.parent().is_some_and(|d| {
                d.ends_with("command-wrappers/bin")
                    || (d.ends_with("shims") && d.join(".mode").is_file())
            });
            (real.is_file() && ok && !shim).then_some(real)
        });
    if found.is_none() {
        assert_ne!(
            std::env::var("CI").as_deref(),
            Ok("true"),
            "CI needs {name}"
        );
        eprintln!("skipped: {name} is not on PATH");
    }
    found
}

fn tools() -> Option<(&'static Path, &'static Path)> {
    static TOOLS: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    let (nu, mise) = TOOLS
        .get_or_init(|| Some((real_tool("nu")?, real_tool("mise")?)))
        .as_ref()?;
    Some((nu, mise))
}

fn nu_config(file: &Path, version: &str) -> String {
    let raw = file.to_string_lossy().replace('\\', "/");
    let path = raw.strip_prefix("//?/").unwrap_or(&raw);
    let prefix = if path.starts_with('/') {
        "file://"
    } else {
        "file:///"
    };
    let url: String = path.bytes().fold(prefix.into(), |mut acc, b| {
        if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) {
            acc.push(b as char);
        } else {
            acc.push_str(&format!("%{b:02X}"));
        }
        acc
    });
    let nu = exe("nu");
    format!(
        "[tool_alias]\nnu = \"http:nu\"\n[tools.nu]\nversion = \"{version}\"\nurl = \"{url}\"\nbin = \"{nu}\"\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n"
    )
}

fn link_exe(src: &Path, dst: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst).unwrap();
    #[cfg(not(unix))]
    if fs::hard_link(src, dst).is_err() {
        fs::copy(src, dst).unwrap();
    }
}

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    mise_bin: PathBuf,
}

impl Sandbox {
    fn new(mise: &Path) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("nusage-nu-")
            .tempdir()
            .unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap_or_else(|_| tmp.path().to_path_buf());
        for d in ["project", "home", "config", "mise-bin"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        let mise_bin = root.join("mise-bin").join(exe("mise"));
        link_exe(mise, &mise_bin);
        #[cfg(windows)]
        if let Some(s) = mise
            .parent()
            .map(|d| d.join("mise-shim.exe"))
            .filter(|p| p.is_file())
        {
            link_exe(&s, &root.join("mise-bin/mise-shim.exe"));
        }
        Self {
            _tmp: tmp,
            root,
            mise_bin,
        }
    }

    fn with_project_nu(mise: &Path, nu: &Path, version: &str) -> Self {
        let sb = Self::new(mise);
        fs::write(sb.root.join("project/mise.toml"), nu_config(nu, version)).unwrap();
        assert!(
            run(
                sb.cmd(&sb.mise_bin, "project", true).arg("reshim"),
                "reshim"
            )
            .status
            .success()
        );
        sb
    }

    fn path(&self) -> OsString {
        let nu = exe("nu");
        let mut dirs = vec![
            self.root.join("data/command-wrappers/bin"),
            self.root.join("data/shims"),
            Path::new(NUS).parent().unwrap().to_path_buf(),
            self.root.join("mise-bin"),
        ];
        for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if !d.join(&nu).is_file()
                && !d.ends_with("shims")
                && !d.ends_with("command-wrappers/bin")
                && !dirs.contains(&d)
            {
                dirs.push(d);
            }
        }
        std::env::join_paths(dirs).unwrap()
    }

    fn cmd(&self, bin: impl AsRef<OsStr>, cwd: &str, trusted: bool) -> Command {
        let mut c = Command::new(bin);
        for (k, _) in std::env::vars_os() {
            let s = k.to_string_lossy();
            if matches!(s.as_ref(), "CI" | "GITHUB_ACTIONS")
                || ["MISE_", "__MISE_", "NUS_", "OTEL_"]
                    .iter()
                    .any(|p| s.starts_with(p))
            {
                c.env_remove(&k);
            }
        }
        c.current_dir(self.root.join(cwd)).env("PATH", self.path());
        for (k, v) in [
            ("HOME", "home"),
            ("USERPROFILE", "home"),
            ("LOCALAPPDATA", "localappdata"),
            ("XDG_CACHE_HOME", "xdg-cache"),
            ("MISE_DATA_DIR", "data"),
            ("MISE_STATE_DIR", "state"),
            ("MISE_CACHE_DIR", "cache"),
            ("MISE_CONFIG_DIR", "config"),
            ("MISE_GLOBAL_CONFIG_FILE", "config/config.toml"),
            ("MISE_TMP_DIR", "tmp"),
        ] {
            c.env(k, self.root.join(v));
        }
        c.env("MISE_CEILING_PATHS", &self.root);
        if trusted {
            c.env("MISE_TRUSTED_CONFIG_PATHS", self.root.join("project"));
        }
        c
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn run(cmd: &mut Command, label: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    };
    let out = drain(Box::new(child.stdout.take().unwrap()));
    let err = drain(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{label} timed out after {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Output {
        status,
        stdout: out.join().unwrap(),
        stderr: err.join().unwrap(),
    }
}

/// `nus nu -c` and a `#!/usr/bin/env nus` script install a missing `nu` through Mise's shim with exact stdout.
#[test]
fn nus_nu_and_shebang_script_install_missing_nu() {
    let Some((nu, mise)) = tools() else { return };

    let sb = Sandbox::with_project_nu(mise, nu, "0.118.0");
    let out = run(
        sb.cmd(NUS, "project", true)
            .args(["nu", "-n", "-c", "1 + 2"]),
        "nus nu -c",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(sb.root.join("data/installs/nu/0.118.0").exists());

    let sb = Sandbox::with_project_nu(mise, nu, "0.118.0");
    let script = sb.root.join("project/hello.nu");
    fs::write(
        &script,
        "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n$\"hi ($usage.args.who)\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    let mut cmd = {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut c = sb.cmd(&script, "project", true);
        c.arg("ada");
        c
    };
    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = sb.cmd(NUS, "project", true);
        c.arg(&script).arg("ada");
        c
    };
    let out = run(&mut cmd, "shebang");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "hi ada");
    assert!(sb.root.join("data/installs/nu/0.118.0").exists());
}

/// The pass that lets Mise's shim install `nu` is for that call alone: the installed Nushell can't `exec` a `nus nu` that skips nusage.
#[cfg(unix)]
#[test]
fn an_installed_nu_does_not_keep_the_pass() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::with_project_nu(mise, nu, "0.118.0");
    fs::write(
        sb.root.join("project/required.nu"),
        "#USAGE arg \"<who>\"\nprint \"body ran\"\n",
    )
    .unwrap();
    let out = run(
        sb.cmd("nu", "project", true)
            .args(["-n", "-c", "exec nus nu -n required.nu"]),
        "exec from the installed nu",
    );
    assert!(sb.root.join("data/installs/nu/0.118.0").exists());
    assert!(!text(&out.stdout).contains("body ran"), "{out:?}");
    assert!(!out.status.success(), "{out:?}");
}

/// Raising the configured `nu` version while an older version is installed installs the new version and runs it.
#[test]
fn raised_nu_version_installs_over_older_installed_version() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    let old = sb.root.join("old-nu-standin");
    fs::write(&old, "#!/bin/sh\necho old\n").unwrap();
    fs::write(
        sb.root.join("project/mise.toml"),
        nu_config(&old, "0.117.0"),
    )
    .unwrap();
    assert!(
        run(
            sb.cmd(&sb.mise_bin, "project", true)
                .args(["install", "nu"]),
            "install"
        )
        .status
        .success()
    );
    assert!(
        run(
            sb.cmd(&sb.mise_bin, "project", true).arg("reshim"),
            "reshim"
        )
        .status
        .success()
    );

    fs::write(sb.root.join("project/mise.toml"), nu_config(nu, "0.118.0")).unwrap();
    let out = run(
        sb.cmd(NUS, "project", true)
            .args(["nu", "-n", "-c", "1 + 2"]),
        "bump",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(sb.root.join("data/installs/nu/0.118.0").exists());
}

/// With auto-install disabled, `nus nu` exits non-zero, names the missing version on stderr, and writes nothing to stdout.
#[test]
fn auto_install_disabled_reports_missing_version_without_stdout() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::with_project_nu(mise, nu, "0.118.0");
    let mut cmd = sb.cmd(NUS, "project", true);
    cmd.env("MISE_AUTO_INSTALL", "0")
        .args(["nu", "-n", "-c", "1 + 2"]);
    let out = run(&mut cmd, "auto_install off");
    assert!(!out.status.success(), "{out:?}");
    assert!(text(&out.stdout).is_empty(), "{out:?}");
    assert!(text(&out.stderr).contains("0.118.0"), "{out:?}");
    assert!(!sb.root.join("data/installs/nu/0.118.0").exists());
}

/// Installing global `nu` inside an untrusted plain `[tools]` project leaves that project untrusted.
#[test]
fn untrusted_plain_project_stays_untrusted() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    fs::write(sb.root.join("config/config.toml"), nu_config(nu, "0.118.0")).unwrap();
    fs::write(
        sb.root.join("project/mise.toml"),
        "[tools]\nnode = \"24.0.0\"\n",
    )
    .unwrap();
    assert!(
        run(sb.cmd(&sb.mise_bin, "home", false).arg("reshim"), "reshim")
            .status
            .success()
    );
    let out = run(
        sb.cmd(NUS, "project", false)
            .args(["nu", "-n", "-c", "1 + 2"]),
        "untrusted",
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    let trust = run(
        sb.cmd(&sb.mise_bin, "project", false)
            .args(["trust", "--show"]),
        "trust",
    );
    assert!(text(&trust.stdout).contains("untrusted"), "{trust:?}");
}
