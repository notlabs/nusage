//! End-to-end tests for installing a missing Nushell through Mise when `nus` finds none on PATH.
//! Every test runs the real `nus` and `mise` binaries in throwaway directories so the user's own Mise data is never touched.
//! Fixtures point Mise's `http:` backend at the already-installed `nu` binary over `file://` to avoid downloads while exercising Mise's real installer, locking, settings, and trust checks.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const STEP_TIMEOUT: Duration = Duration::from_secs(120);

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn missing_in_ci(tool: &str) -> Option<PathBuf> {
    assert_ne!(
        std::env::var("CI").as_deref(),
        Ok("true"),
        "CI requires {tool} on PATH"
    );
    eprintln!("skipped: {tool} is not on PATH");
    None
}

fn real_nu_exe() -> Option<&'static Path> {
    static NU: OnceLock<Option<PathBuf>> = OnceLock::new();
    NU.get_or_init(|| {
        let found = nusage::nu::real_nu();
        if found.parent().is_some_and(|p| !p.as_os_str().is_empty()) && found.is_file() {
            Some(fs::canonicalize(&found).unwrap_or(found))
        } else {
            missing_in_ci("nu")
        }
    })
    .as_deref()
}

fn real_mise_exe() -> Option<&'static Path> {
    static MISE: OnceLock<Option<PathBuf>> = OnceLock::new();
    MISE.get_or_init(|| {
        let name = exe("mise");
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
            .map(|dir| dir.join(&name))
            .find_map(|p| {
                let real = fs::canonicalize(&p).ok()?;
                let shim = real.parent().is_some_and(|d| {
                    d.ends_with("command-wrappers/bin")
                        || (d.ends_with("shims") && d.join(".mode").is_file())
                });
                (real.is_file() && !shim).then_some(real)
            })
            .or_else(|| missing_in_ci("mise"))
    })
    .as_deref()
}

fn tools() -> Option<(&'static Path, &'static Path)> {
    Some((real_nu_exe()?, real_mise_exe()?))
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let stripped = text.strip_prefix("//?/").unwrap_or(&text);
    let mut out = String::from(if stripped.starts_with('/') {
        "file://"
    } else {
        "file:///"
    });
    for byte in stripped.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn local_nu_version_config(file: &Path, version: &str) -> String {
    format!(
        "[tool_alias]\nnu = \"http:nu\"\n\n[tools.nu]\nversion = \"{version}\"\nurl = \"{}\"\nbin = \"{}\"\n",
        file_url(file),
        exe("nu"),
    )
}

fn local_nu_config(nu: &Path) -> String {
    local_nu_version_config(nu, "0.118.0")
}

fn link_executable(src: &Path, dst: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst).unwrap();
    #[cfg(not(unix))]
    if fs::hard_link(src, dst).is_err() {
        fs::copy(src, dst).unwrap();
    }
}

/// Loopback server for one JSON response that stops cleanly on drop and never hangs in `accept()`.
struct OneShotJsonServer {
    url: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OneShotJsonServer {
    fn start(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + STEP_TIMEOUT;
            while !stop_flag.load(Ordering::Relaxed) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(&mut stream);
                        let mut line = String::new();
                        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                            if line.trim().is_empty() {
                                break;
                            }
                            line.clear();
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for OneShotJsonServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Isolated Mise and nusage sandbox with throwaway HOME/MISE_* dirs and `mise` linked into its own bin dir.
struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    project: PathBuf,
    home: PathBuf,
    data: PathBuf,
    config: PathBuf,
    mise_dir: PathBuf,
    mise_bin: PathBuf,
}

impl Sandbox {
    fn new(mise: &Path) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("nusage-missing-nu-")
            .tempdir()
            .unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap_or_else(|_| tmp.path().to_path_buf());
        let [project, home, data, config, mise_dir] =
            ["project", "home", "mise-data", "mise-config", "mise-bin"].map(|name| {
                let dir = root.join(name);
                fs::create_dir_all(&dir).unwrap();
                dir
            });
        for extra in ["mise-state", "mise-cache", "mise-tmp"] {
            fs::create_dir_all(root.join(extra)).unwrap();
        }
        // Link `mise` into a directory of its own so setups where `mise` and `nu` share a bin dir never leak `nu` onto PATH.
        let mise_bin = mise_dir.join(exe("mise"));
        link_executable(mise, &mise_bin);
        Self {
            _tmp: tmp,
            root,
            project,
            home,
            data,
            config,
            mise_dir,
            mise_bin,
        }
    }

    fn write_project_config(&self, content: &str) {
        fs::write(self.project.join("mise.toml"), content).unwrap();
    }

    fn write_global_config(&self, content: &str) {
        fs::write(self.config.join("config.toml"), content).unwrap();
    }

    fn path_without_nu(&self, include_mise: bool, extra: &[&Path]) -> std::ffi::OsString {
        let (nu_name, mise_name) = (exe("nu"), exe("mise"));
        let mut dirs: Vec<PathBuf> = extra.iter().map(|p| p.to_path_buf()).collect();
        dirs.push(
            Path::new(env!("CARGO_BIN_EXE_nus"))
                .parent()
                .unwrap()
                .to_path_buf(),
        );
        if include_mise {
            dirs.push(self.mise_dir.clone());
        }
        if let Some(raw) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&raw) {
                if dir.join(&nu_name).is_file()
                    || (!include_mise && dir.join(&mise_name).is_file())
                    || dir.ends_with("shims")
                    || dir.ends_with("command-wrappers/bin")
                    || dirs.contains(&dir)
                {
                    continue;
                }
                dirs.push(dir);
            }
        }
        std::env::join_paths(dirs).unwrap()
    }

    fn prepare(&self, cmd: &mut Command, cwd: &Path, trusted: bool, path: std::ffi::OsString) {
        for (key, _) in std::env::vars_os() {
            let k = key.to_string_lossy();
            if k.starts_with("MISE_")
                || k.starts_with("__MISE_")
                || k.starts_with("NUS_")
                || k == "CI"
                || k == "GITHUB_ACTIONS"
            {
                cmd.env_remove(&key);
            }
        }
        cmd.current_dir(cwd)
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("XDG_CACHE_HOME", self.root.join("xdg-cache"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("LOCALAPPDATA", self.root.join("localappdata"))
            .env("MISE_DATA_DIR", &self.data)
            .env("MISE_STATE_DIR", self.root.join("mise-state"))
            .env("MISE_CACHE_DIR", self.root.join("mise-cache"))
            .env("MISE_CONFIG_DIR", &self.config)
            .env("MISE_GLOBAL_CONFIG_FILE", self.config.join("config.toml"))
            .env("MISE_TMP_DIR", self.root.join("mise-tmp"))
            .env("MISE_CEILING_PATHS", &self.root);
        if trusted {
            cmd.env("MISE_TRUSTED_CONFIG_PATHS", &self.project);
        }
    }

    fn cmd(&self, bin: impl AsRef<std::ffi::OsStr>, cwd: &Path, trusted: bool) -> Command {
        let mut cmd = Command::new(bin);
        self.prepare(&mut cmd, cwd, trusted, self.path_without_nu(true, &[]));
        cmd
    }

    fn nus(&self, trusted: bool) -> Command {
        self.cmd(env!("CARGO_BIN_EXE_nus"), &self.project, trusted)
    }

    fn nus_in(&self, cwd: &Path, trusted: bool) -> Command {
        self.cmd(env!("CARGO_BIN_EXE_nus"), cwd, trusted)
    }

    fn mise(&self, trusted: bool) -> Command {
        self.cmd(&self.mise_bin, &self.project, trusted)
    }

    fn run_nus(&self, trusted: bool, args: &[&str], label: &str) -> Output {
        run(self.nus(trusted).args(args), label)
    }

    fn installed_nu_dir(&self, version: &str) -> PathBuf {
        self.data.join("installs").join("nu").join(version)
    }

    fn assert_untrusted(&self, cwd: &Path, extra_trusted: Option<&Path>, label: &str) {
        let mut cmd = self.cmd(&self.mise_bin, cwd, false);
        if let Some(dir) = extra_trusted {
            cmd.env("MISE_TRUSTED_CONFIG_PATHS", dir);
        }
        let out = run(cmd.args(["trust", "--show"]), label);
        assert!(
            text(&out.stdout).contains("untrusted"),
            "{label}: expected untrusted config, got: {}",
            text(&out.stdout)
        );
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn drain_pipe(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    })
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_output(mut child: Child, timeout: Duration, label: &str) -> Output {
    let out_reader = drain_pipe(child.stdout.take());
    let err_reader = drain_pipe(child.stderr.take());
    let Some(status) = wait_exit(&mut child, timeout) else {
        panic!(
            "{label} timed out after {timeout:?}:\nstdout: {}\nstderr: {}",
            text(&out_reader.join().unwrap_or_default()),
            text(&err_reader.join().unwrap_or_default())
        );
    };
    Output {
        status,
        stdout: out_reader.join().unwrap(),
        stderr: err_reader.join().unwrap(),
    }
}

fn run(cmd: &mut Command, label: &str) -> Output {
    run_with_stdin(cmd, None, label)
}

fn run_with_stdin(cmd: &mut Command, stdin_bytes: Option<&[u8]>, label: &str) -> Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    match stdin_bytes {
        Some(bytes) => {
            cmd.stdin(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let data = bytes.to_vec();
            let writer = std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
            });
            let out = wait_output(child, STEP_TIMEOUT, label);
            let _ = writer.join();
            out
        }
        None => {
            cmd.stdin(Stdio::null());
            wait_output(cmd.spawn().unwrap(), STEP_TIMEOUT, label)
        }
    }
}

fn assert_install_error(out: &Output, version: &str, label: &str) {
    assert!(!out.status.success(), "{label}: {out:?}");
    assert!(text(&out.stdout).is_empty(), "{label}: {out:?}");
    let err = text(&out.stderr);
    assert!(
        err.contains(version),
        "{label}: missing version {version} in {err:?}"
    );
    assert!(
        err.contains("mise install nu"),
        "{label}: missing `mise install nu` in {err:?}"
    );
}

fn write_lsp_frame(writer: &mut impl Write, message: &Value) {
    let body = serde_json::to_string(message).unwrap();
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
    writer.flush().unwrap();
}

fn read_lsp_frame(reader: &mut BufReader<impl Read>) -> std::io::Result<Option<Value>> {
    let mut len = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return if len.is_none() {
                Ok(None)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF mid-LSP header",
                ))
            };
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            len = Some(
                rest.trim()
                    .parse::<usize>()
                    .map_err(std::io::Error::other)?,
            );
        } else if !trimmed.starts_with("Content-Type:") {
            return Err(std::io::Error::other(format!(
                "unexpected non-LSP line on stdout: {trimmed:?}"
            )));
        }
    }
    let mut body =
        vec![0u8; len.ok_or_else(|| std::io::Error::other("LSP response missing Content-Length"))?];
    reader.read_exact(&mut body)?;
    Ok(Some(
        serde_json::from_slice(&body).map_err(std::io::Error::other)?,
    ))
}

/// Included config with `[wrappers.nu]` and an older `nu` installed: raising the configured version installs the new `nu` and carries on.
#[test]
fn included_config_with_wrapper_installs_raised_nu_version() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    let old = sb.root.join("old-nu-standin");
    fs::write(&old, "#!/bin/sh\necho old\n").unwrap();
    let shared = sb.project.join("nusage.toml");
    let wrapper = "\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n";
    fs::write(
        &shared,
        format!("{}{wrapper}", local_nu_version_config(&old, "0.117.0")),
    )
    .unwrap();
    sb.write_project_config("include = [\"nusage.toml\"]\n");
    assert!(
        run(sb.mise(true).args(["install", "nu"]), "install 0.117")
            .status
            .success()
    );
    assert!(sb.installed_nu_dir("0.117.0").exists());

    fs::write(
        &shared,
        format!("{}{wrapper}", local_nu_version_config(nu, "0.118.0")),
    )
    .unwrap();
    assert!(!sb.installed_nu_dir("0.118.0").exists());

    #[cfg(unix)]
    let out = {
        assert!(run(sb.mise(true).arg("reshim"), "reshim").status.success());
        let wrappers = sb.data.join("command-wrappers/bin");
        let mut cmd = Command::new(wrappers.join("nu"));
        sb.prepare(
            &mut cmd,
            &sb.project,
            true,
            sb.path_without_nu(true, &[&wrappers]),
        );
        run(cmd.args(["-n", "-c", "1 + 2"]), "wrapper nu after bump")
    };
    #[cfg(not(unix))]
    let out = sb.run_nus(true, &["nu", "-n", "-c", "1 + 2"], "nus nu after bump");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(sb.installed_nu_dir("0.118.0").exists());
}

/// `nus nu` (`-c`, `--mcp`, `--lsp`) and `#!/usr/bin/env nus` piped scripts install missing `nu` through Mise without leaking anything to stdout.
#[test]
fn missing_nu_is_installed_for_nus_nu_forms_and_scripts() {
    let Some((nu, mise)) = tools() else { return };

    // Plain `nus nu -n -c` installs `nu`, and a second call reuses it via `mise which nu`.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let out = sb.run_nus(true, &["nu", "-n", "-c", "1 + 2"], "nus nu -c install");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "3");
        assert!(sb.installed_nu_dir("0.118.0").exists());

        let out2 = run(
            sb.nus(true)
                .env("MISE_AUTO_INSTALL", "0")
                .args(["nu", "-n", "-c", "3 + 4"]),
            "nus nu -c installed",
        );
        assert!(out2.status.success(), "{out2:?}");
        assert_eq!(text(&out2.stdout), "7");
    }

    // `#USAGE` script with `#!/usr/bin/env nus` and piped stdin keeps stdout clean.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let script = sb.project.join("pipe.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE arg \"<prefix>\"\nlet body = ($in | str trim)\n$\"($usage.args.prefix): ($body)\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        let mut cmd = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let mut c = sb.cmd(&script, &sb.project, true);
            c.arg("got");
            c
        };
        #[cfg(not(unix))]
        let mut cmd = {
            let mut c = sb.nus(true);
            c.arg(&script).arg("got");
            c
        };
        let out = run_with_stdin(&mut cmd, Some(b"payload\n"), "shebang pipe.nu");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "got: payload");
    }

    // `nus nu --mcp`: stdout speaks pure MCP JSON-RPC.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let mut child = sb
            .nus(true)
            .args(["nu", "--no-config-file", "--mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let err_reader = drain_pipe(child.stderr.take());
        let (tx, rx) = mpsc::channel();
        let out_reader = std::thread::spawn(move || {
            let mut line = String::new();
            let _ = tx.send(
                BufReader::new(stdout)
                    .read_line(&mut line)
                    .map(|n| (n, line)),
            );
        });
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"nusage-test","version":"0"}}})
        )
        .unwrap();
        stdin.flush().unwrap();
        let reply_res = rx.recv_timeout(STEP_TIMEOUT);
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = out_reader.join();
        let stderr = text(&err_reader.join().unwrap_or_default());
        let (n, line) = reply_res
            .unwrap_or_else(|e| panic!("nus nu --mcp timed out: {e}; stderr: {stderr}"))
            .unwrap();
        assert!(n > 0, "nu --mcp ended early; stderr: {stderr}");
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!("non-JSON on --mcp stdout: {line:?}: {e}; stderr: {stderr}")
        });
        assert_eq!(reply["id"], json!(1));
        assert!(reply["result"].is_object(), "{reply}");
    }

    // `nus nu --lsp`: stdout speaks pure LSP framing and exits cleanly after shutdown/exit.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let mut child = sb
            .nus(true)
            .args(["nu", "--lsp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let err_reader = drain_pipe(child.stderr.take());
        let (tx, rx) = mpsc::channel();
        let out_reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(frame)) = read_lsp_frame(&mut reader).map_err(|e| {
                let _ = tx.send(Err(e));
            }) {
                if tx.send(Ok(Some(frame))).is_err() {
                    break;
                }
            }
            let _ = tx.send(Ok(None));
        });
        let deadline = Instant::now() + STEP_TIMEOUT;
        let next_frame = |label: &str| -> Value {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("nus nu --lsp timed out on {label}: {e}"))
                .unwrap_or_else(|e| panic!("nus nu --lsp invalid frame on {label}: {e}"))
                .unwrap_or_else(|| panic!("nus nu --lsp EOF on {label}"))
        };

        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}),
        );
        let init_reply = next_frame("initialize");
        assert_eq!(init_reply["id"], json!(1));
        assert!(
            init_reply["result"]["capabilities"].is_object(),
            "{init_reply}"
        );
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        );
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
        );
        while next_frame("shutdown")["id"] != json!(2) {}
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc":"2.0","method":"exit","params":null}),
        );
        drop(stdin);

        let status = wait_exit(&mut child, Duration::from_secs(10));
        let _ = out_reader.join();
        let stderr = text(&err_reader.join().unwrap_or_default());
        assert!(
            status.is_some_and(|s| s.success()),
            "nus nu --lsp failed ({status:?}); stderr: {stderr}"
        );
    }
}

/// `nus mise-output --decode`, `nus search`, `nus observe --http` (`Prepared::ProtocolWrapper`), and `nus plugin register` install missing `nu` through Mise.
#[test]
fn missing_nu_is_installed_for_other_nus_commands() {
    let Some((nu, mise)) = tools() else { return };

    // `nus mise-output --decode` (`mise_output.rs`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let payload = json!({
            "format": "yaml",
            "text": "name: ada\ncount: 3\n",
            "schema": r#"{"type":"object","required":["name","count"],"properties":{"name":{"type":"string"},"count":{"type":"integer"}}}"#,
            "objects": false
        });
        let out = run_with_stdin(
            sb.nus(true).args(["mise-output", "--decode"]),
            Some(payload.to_string().as_bytes()),
            "nus mise-output --decode",
        );
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).contains("ada"), "{out:?}");
        assert!(sb.installed_nu_dir("0.118.0").exists());
    }

    // `nus search` (`interpret.rs::search_value_in`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let provider = sb.project.join("provider.nu");
        fs::write(
            &provider,
            "export def lookup [id: string]: nothing -> record<id: string, title: string> { {id: $id, title: \"item\"} }\nexport def search [prefix: string]: nothing -> list<record<id: string, title: string>> { [{id: $prefix, title: \"item\"}] }\n",
        )
        .unwrap();
        let ctx = json!({"task_types": {"demo:item": {"module": provider}}}).to_string();
        let out = sb.run_nus(
            true,
            &["search", "--context-json", &ctx, "demo:item", "abc"],
            "nus search",
        );
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).contains("abc"), "{out:?}");
        assert!(sb.installed_nu_dir("0.118.0").exists());
    }

    // `nus observe --http` (`observe.rs::Prepared::ProtocolWrapper`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let server = OneShotJsonServer::start(r#"[{"id":1,"name":"Fido"}]"#);
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/http-petstore");
        let out = run(
            sb.nus(true)
                .env("PETSTORE_URL", &server.url)
                .env("PETSTORE_TOKEN", "test-token")
                .args([
                    "observe",
                    "--http",
                    fixture.join("petstore.http.kdl").to_str().unwrap(),
                    fixture.join("petstore.usage.kdl").to_str().unwrap(),
                    "--",
                    "list-pets",
                    "--limit",
                    "1",
                ]),
            "nus observe --http",
        );
        assert!(out.status.success(), "{out:?}");
        let lines: Vec<Value> = text(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "started");
        assert_eq!(lines.last().unwrap()["exit_code"], 0, "{lines:?}");
        assert!(sb.installed_nu_dir("0.118.0").exists());
    }

    // `nus plugin register` (`plugin_cmd.rs`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let fake_plugin = sb.project.join(exe("nu_plugin_nus"));
        fs::write(&fake_plugin, "").unwrap();
        let out = sb.run_nus(
            true,
            &[
                "plugin",
                "register",
                "--path",
                fake_plugin.to_str().unwrap(),
                "--plugin-config",
                sb.project.join("plugins.msgpackz").to_str().unwrap(),
            ],
            "nus plugin register",
        );
        assert!(sb.installed_nu_dir("0.118.0").exists(), "{out:?}");
        assert!(text(&out.stderr).contains("failed to register"), "{out:?}");
    }
}

/// When Nushell is already on PATH, `nus` never spawns Mise.
#[cfg(unix)]
#[test]
fn found_nu_on_path_never_invokes_mise() {
    use std::os::unix::fs::PermissionsExt;
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    let canary_dir = sb.root.join("canary");
    let marker = sb.root.join("mise-was-called");
    fs::create_dir_all(&canary_dir).unwrap();
    let fake_mise = canary_dir.join("mise");
    fs::write(
        &fake_mise,
        format!("#!/bin/sh\necho called > {}\nexit 99\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&fake_mise, fs::Permissions::from_mode(0o755)).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    sb.prepare(
        &mut cmd,
        &sb.project,
        true,
        sb.path_without_nu(false, &[&canary_dir, nu.parent().unwrap()]),
    );
    let out = run(cmd.args(["nu", "-n", "-c", "1 + 2"]), "fast path");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(
        !marker.exists(),
        "mise must never be called when nu is on PATH"
    );
}

/// Two processes that need missing `nu` at the exact same moment both succeed.
#[test]
fn two_concurrent_processes_both_succeed() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    sb.write_project_config(&local_nu_config(nu));
    let spawn = |expr| {
        sb.nus(true)
            .args(["nu", "-n", "-c", expr])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (c1, c2) = (spawn("10 + 1"), spawn("20 + 2"));
    let (o1, o2) = (
        wait_output(c1, STEP_TIMEOUT, "concurrent p1"),
        wait_output(c2, STEP_TIMEOUT, "concurrent p2"),
    );
    assert!(o1.status.success() && o2.status.success(), "{o1:?}\n{o2:?}");
    assert_eq!(
        (text(&o1.stdout), text(&o2.stdout)),
        ("11".into(), "22".into())
    );
}

/// No loop occurs through `[wrappers.nu]` or a shim, including when Mise starts `nu` in a hook or template.
#[cfg(unix)]
#[test]
fn no_loop_through_wrapper_shim_hook_or_template() {
    let Some((nu, mise)) = tools() else { return };

    // `[wrappers.nu]` + `shims/nu` + `[hooks] preinstall = "nu -n -c '1 + 1'"`: inner hook fails fast and lets install finish.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!(
            "{}\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n\n[hooks]\npreinstall = \"nu -n -c '1 + 1'\"\n",
            local_nu_config(nu)
        ));
        assert!(run(sb.mise(true).arg("reshim"), "reshim").status.success());
        let (wrappers, shims) = (sb.data.join("command-wrappers/bin"), sb.data.join("shims"));
        fs::create_dir_all(&shims).unwrap();
        let _ = fs::remove_file(shims.join("nu"));
        std::os::unix::fs::symlink(&sb.mise_bin, shims.join("nu")).unwrap();

        let mut cmd = Command::new(wrappers.join("nu"));
        sb.prepare(
            &mut cmd,
            &sb.project,
            true,
            sb.path_without_nu(true, &[&wrappers, &shims]),
        );
        let out = run(cmd.args(["-n", "-c", "2 + 3"]), "wrapper+hook");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "5");
    }

    // `[wrappers.nu]` + `[vars]` template calling `nu`: fails fast with no loop.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!(
            "{}\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n\n[vars]\nPROBE = \"{{{{ exec(command='nu -n -c 1') }}}}\"\n",
            local_nu_config(nu)
        ));
        let wrappers = sb.data.join("command-wrappers/bin");
        fs::create_dir_all(&wrappers).unwrap();
        std::os::unix::fs::symlink(&sb.mise_bin, wrappers.join("nu")).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        sb.prepare(
            &mut cmd,
            &sb.project,
            true,
            sb.path_without_nu(true, &[&wrappers]),
        );
        let out = run(cmd.args(["nu", "-n", "-c", "1 + 2"]), "wrapper+vars");
        assert!(!out.status.success(), "broken template must fail: {out:?}");
        assert!(text(&out.stdout).is_empty(), "{out:?}");
    }
}

/// Auto-install disabled, offline, and unwritable data dir exit non-zero and name the missing version and `mise install nu`.
#[test]
fn errors_name_missing_version_and_command_when_install_cannot_run() {
    let Some((nu, mise)) = tools() else { return };

    // One case per auto-install branch: `auto_install = false` (must not blame `not_found_auto_install`) and `MISE_EXEC_AUTO_INSTALL=0`.
    for (label, extra_env, config_extra, forbid) in [
        (
            "settings.auto_install=false",
            None,
            "\n[settings]\nauto_install = false\n",
            Some("not_found_auto_install"),
        ),
        (
            "MISE_EXEC_AUTO_INSTALL=0",
            Some(("MISE_EXEC_AUTO_INSTALL", "0")),
            "",
            None,
        ),
    ] {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!("{}{}", local_nu_config(nu), config_extra));
        let mut cmd = sb.nus(true);
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        let out = run(cmd.args(["nu", "-n", "-c", "1 + 2"]), label);
        assert_install_error(&out, "0.118.0", label);
        if let Some(word) = forbid {
            assert!(!text(&out.stderr).contains(word), "{label}: {out:?}");
        }
        assert!(!sb.installed_nu_dir("0.118.0").exists(), "{label}");
    }

    for (version, config) in [
        ("0.118.0", "[tools]\nnu = \"0.118.0\"\n"),
        ("latest", "[tools]\nnu = \"latest\"\n"),
    ] {
        let sb = Sandbox::new(mise);
        sb.write_project_config(config);
        let out = run(
            sb.nus(true)
                .env("MISE_OFFLINE", "1")
                .args(["nu", "-n", "-c", "1 + 2"]),
            &format!("offline {version}"),
        );
        assert_install_error(&out, version, version);
    }

    let sb = Sandbox::new(mise);
    sb.write_project_config(&local_nu_config(nu));
    let blocker = sb.root.join("unwritable-data");
    fs::write(&blocker, "not a directory").unwrap();
    let out = run(
        sb.nus(true)
            .env("MISE_DATA_DIR", &blocker)
            .args(["nu", "-n", "-c", "1 + 2"]),
        "unwritable MISE_DATA_DIR",
    );
    assert_install_error(&out, "0.118.0", "unwritable MISE_DATA_DIR");
}

/// Without Mise, or without `nu` in Mise's config, the existing error message and behaviour stay unchanged.
#[test]
fn without_mise_or_without_nu_config_keeps_todays_behaviour() {
    let Some((_, mise)) = tools() else { return };
    for (include_mise, label) in [(false, "without mise"), (true, "without nu config")] {
        let sb = Sandbox::new(mise);
        if include_mise {
            sb.write_project_config("[tools]\n");
        }
        let script = sb.project.join("hello.nu");
        fs::write(&script, "#!/usr/bin/env nus\nprint 'hi'\n").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        sb.prepare(
            &mut cmd,
            &sb.project,
            true,
            sb.path_without_nu(include_mise, &[]),
        );
        let out = run(cmd.arg(&script), label);
        assert!(!out.status.success(), "{label}: {out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("cannot run the `nu` on PATH, which nusage runs scripts in:"),
            "{label}: {err:?}"
        );
        assert!(!err.contains("mise install"), "{label}: {err:?}");
    }
}

/// Untrusted plain `[tools]` configs never break global templates (`get_env()`), never drop a trusted child's `[settings]`, never get trusted, and never auto-install `nu` from an untrusted project.
#[test]
fn untrusted_plain_tools_keeps_global_templates_and_trusted_child_settings() {
    let Some((nu, mise)) = tools() else { return };

    // Global config with `get_env()` + untrusted project plain `[tools]` (exact version so Mise stays offline).
    {
        let sb = Sandbox::new(mise);
        sb.write_global_config(&format!(
            "{}\n[env]\nX = '{{{{ get_env(name=\"HOME\") }}}}'\n",
            local_nu_config(nu)
        ));
        sb.write_project_config("[tools]\nnode = \"24.0.0\"\n");
        let out = sb.run_nus(
            false,
            &["nu", "-n", "-c", "1 + 2"],
            "global get_env + untrusted plain [tools]",
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "3");
        sb.assert_untrusted(&sb.project, None, "trust after global get_env");
    }

    // Trusted child with `exec_auto_install = false` under an untrusted parent: child setting still blocks install and parent stays untrusted.
    {
        let sb = Sandbox::new(mise);
        let child = sb.project.join("child");
        fs::create_dir_all(&child).unwrap();
        sb.write_global_config(&local_nu_config(nu));
        sb.write_project_config("[tools]\nnode = \"24.0.0\"\n");
        fs::write(
            child.join("mise.toml"),
            "[settings]\nexec_auto_install = false\n",
        )
        .unwrap();
        let out = run(
            sb.nus_in(&child, false)
                .env("MISE_TRUSTED_CONFIG_PATHS", &child)
                .args(["nu", "-n", "-c", "1 + 2"]),
            "trusted child settings + untrusted parent",
        );
        assert_install_error(&out, "0.118.0", "trusted child exec_auto_install=false");
        assert!(!sb.installed_nu_dir("0.118.0").exists());
        sb.assert_untrusted(&child, Some(&child), "trust parent+child");
    }

    // Untrusted project that itself configures `nu` in plain `[tools]`: refuses to install without trusting.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config("[tools]\nnu = \"0.118.0\"\n");
        let out = sb.run_nus(
            false,
            &["nu", "-n", "-c", "1 + 2"],
            "untrusted project plain [tools] nu",
        );
        assert_install_error(&out, "0.118.0", "untrusted project nu");
        sb.assert_untrusted(&sb.project, None, "trust untrusted project nu");
    }
}

/// A trusted project with an unset required `[env]` variable still installs and runs `nu`.
#[test]
fn trusted_project_with_unset_required_env_still_resolves_nu() {
    let Some((nu, mise)) = tools() else { return };
    let sb = Sandbox::new(mise);
    sb.write_project_config(&format!(
        "{}\n[env]\nTOKEN = {{ required = true }}\n",
        local_nu_config(nu)
    ));
    let out = sb.run_nus(true, &["nu", "-n", "-c", "1 + 2"], "unset required [env]");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(sb.installed_nu_dir("0.118.0").exists());
}

/// In an untrusted project with `[env]`, installed global `nu` runs without a word and leaves the project untrusted; without global `nu`, it fails without trusting.
#[test]
fn untrusted_project_with_env_uses_global_nu_and_never_trusts() {
    let Some((nu, mise)) = tools() else { return };

    {
        let sb = Sandbox::new(mise);
        sb.write_global_config(&local_nu_config(nu));
        sb.write_project_config("[env]\nFOO = \"bar\"\n");
        assert!(
            run(
                sb.cmd(&sb.mise_bin, &sb.home, false)
                    .args(["install", "nu"]),
                "install global nu",
            )
            .status
            .success()
        );
        let out = sb.run_nus(
            false,
            &["nu", "-n", "-c", "1 + 2"],
            "untrusted [env] + installed global nu",
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "3");
        assert!(text(&out.stderr).is_empty(), "{out:?}");
        sb.assert_untrusted(&sb.project, None, "trust after installed global nu");
    }

    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!("[env]\nFOO = \"bar\"\n{}", local_nu_config(nu)));
        let out = run(
            sb.nus(false)
                .env("MISE_YES", "1")
                .args(["nu", "-n", "-c", "1 + 2"]),
            "untrusted [env] without global nu",
        );
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("not trusted") || err.contains("mise trust"),
            "{err:?}"
        );
        assert!(!sb.installed_nu_dir("0.118.0").exists());
        sb.assert_untrusted(&sb.project, None, "trust after untrusted [env]");
    }
}
