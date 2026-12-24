//! End-to-end tests for installing a missing Nushell through Mise when `nus` finds none on PATH.
//! Every test runs the real `nus` and `mise` binaries against throwaway directories so the user's own Mise data is never touched.
//! Installable fixtures point Mise's `http:` backend at the already-installed `nu` binary over `file://` (or loopback HTTP for safe-mode tests), avoiding external downloads while exercising Mise's real installer, locking, settings, and trust checks.
//! Every subprocess wait and protocol read has an explicit deadline so a hang fails promptly with diagnostics.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const STEP_TIMEOUT: Duration = Duration::from_secs(120);

fn nu_exe_name() -> String {
    format!("nu{}", std::env::consts::EXE_SUFFIX)
}

fn mise_exe_name() -> String {
    format!("mise{}", std::env::consts::EXE_SUFFIX)
}

fn is_mise_shim_or_wrapper(path: &Path) -> bool {
    path.parent().is_some_and(|dir| {
        dir.ends_with("command-wrappers/bin")
            || (dir.ends_with("shims") && dir.join(".mode").is_file())
    })
}

fn real_nu_exe() -> Option<&'static Path> {
    static NU: OnceLock<Option<PathBuf>> = OnceLock::new();
    NU.get_or_init(|| {
        let name = nu_exe_name();
        let found = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
            .map(|dir| dir.join(&name))
            .find_map(|candidate| {
                let target = fs::canonicalize(&candidate).ok()?;
                let stem_ok = target.file_stem().is_some_and(|stem| {
                    if cfg!(windows) {
                        stem.eq_ignore_ascii_case("nu")
                    } else {
                        stem == std::ffi::OsStr::new("nu")
                    }
                });
                (target.is_file() && stem_ok && !is_mise_shim_or_wrapper(&target)).then_some(target)
            });
        if found.is_none() {
            assert_ne!(
                std::env::var("CI").as_deref(),
                Ok("true"),
                "CI requires nu on PATH"
            );
            eprintln!("skipped: nu is not on PATH");
        }
        found
    })
    .as_deref()
}

fn real_mise_exe() -> Option<&'static Path> {
    static MISE: OnceLock<Option<PathBuf>> = OnceLock::new();
    MISE.get_or_init(|| {
        let name = mise_exe_name();
        let found = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
            .map(|dir| dir.join(&name))
            .find_map(|candidate| {
                let target = fs::canonicalize(&candidate).ok()?;
                (target.is_file() && !is_mise_shim_or_wrapper(&target)).then_some(target)
            });
        if found.is_none() {
            assert_ne!(
                std::env::var("CI").as_deref(),
                Ok("true"),
                "CI requires mise on PATH"
            );
            eprintln!("skipped: mise is not on PATH");
        }
        found
    })
    .as_deref()
}

fn tools() -> Option<(&'static Path, &'static Path)> {
    Some((real_nu_exe()?, real_mise_exe()?))
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let stripped = text.strip_prefix("//?/").unwrap_or(&text);
    let mut out = String::from("file://");
    if !stripped.starts_with('/') {
        out.push('/');
    }
    for byte in stripped.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A Mise config fragment that installs the real local `nu` binary offline as `nu@0.118.0`.
fn local_nu_config(nu: &Path) -> String {
    nu_url_config(&file_url(nu))
}

fn nu_url_config(url: &str) -> String {
    let bin = nu_exe_name();
    format!(
        "[tool_alias]\nnu = \"http:nu\"\n\n[tools.nu]\nversion = \"0.118.0\"\nurl = \"{url}\"\nbin = \"{bin}\"\n"
    )
}

/// Serve `file` once over loopback HTTP so Mise's `http:` backend can install it in safe mode without touching the network.
fn serve_file_once(file: &Path) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let bytes = fs::read(file).unwrap();
    let url = format!("http://{addr}/{}", nu_exe_name());
    let handle = std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut req = [0u8; 4096];
        let _ = stream.read(&mut req);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    });
    (url, handle)
}

/// An isolated Mise and nusage sandbox with throwaway HOME and MISE_* directories.
struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    project: PathBuf,
    home: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    config: PathBuf,
    tmp_dir: PathBuf,
    mise_bin: PathBuf,
}

impl Sandbox {
    fn new(mise: &Path) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("nusage-missing-nu-")
            .tempdir()
            .unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap_or_else(|_| tmp.path().to_path_buf());
        let project = root.join("project");
        let home = root.join("home");
        let data = root.join("mise-data");
        let state = root.join("mise-state");
        let cache = root.join("mise-cache");
        let config = root.join("mise-config");
        let tmp_dir = root.join("mise-tmp");
        for dir in [&project, &home, &data, &state, &cache, &config, &tmp_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        Self {
            _tmp: tmp,
            root,
            project,
            home,
            data,
            state,
            cache,
            config,
            tmp_dir,
            mise_bin: mise.to_path_buf(),
        }
    }

    fn write_project_config(&self, content: &str) {
        fs::write(self.project.join("mise.toml"), content).unwrap();
    }

    fn write_global_config(&self, content: &str) {
        fs::write(self.config.join("config.toml"), content).unwrap();
    }

    /// PATH with `nus`, optionally `mise`, any `extra` dirs first, and system dirs that do not contain `nu`.
    fn path_without_nu(&self, include_mise: bool, extra: &[&Path]) -> std::ffi::OsString {
        let nu_name = nu_exe_name();
        let mise_name = mise_exe_name();
        let nus_dir = Path::new(env!("CARGO_BIN_EXE_nus")).parent().unwrap();
        let mut dirs: Vec<PathBuf> = extra.iter().map(|p| p.to_path_buf()).collect();
        dirs.push(nus_dir.to_path_buf());
        if include_mise {
            dirs.push(self.mise_bin.parent().unwrap().to_path_buf());
        }
        // Keep system utility dirs (sh, cmd, etc.) while excluding any directory containing a real `nu` or another `mise`.
        if let Some(raw) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&raw) {
                let has_nu = dir.join(&nu_name).is_file();
                let has_mise = dir.join(&mise_name).is_file();
                if has_nu || (!include_mise && has_mise) {
                    continue;
                }
                if dir.ends_with("shims") || dir.ends_with("command-wrappers/bin") {
                    continue;
                }
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        std::env::join_paths(dirs).unwrap()
    }

    fn prepare(&self, cmd: &mut Command, cwd: &Path, trusted: bool, path: std::ffi::OsString) {
        // Clear ambient Mise, nusage, and CI variables so host or CI settings (such as MISE_LOCKED or CI=true) never leak into the fixture.
        for (key, _) in std::env::vars_os() {
            let key_str = key.to_string_lossy();
            if key_str.starts_with("MISE_")
                || key_str.starts_with("__MISE_")
                || key_str.starts_with("NUS_")
                || key_str == "CI"
                || key_str == "GITHUB_ACTIONS"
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
            .env("MISE_STATE_DIR", &self.state)
            .env("MISE_CACHE_DIR", &self.cache)
            .env("MISE_CONFIG_DIR", &self.config)
            .env("MISE_GLOBAL_CONFIG_FILE", self.config.join("config.toml"))
            .env("MISE_TMP_DIR", &self.tmp_dir)
            .env("MISE_CEILING_PATHS", &self.root);
        if trusted {
            cmd.env("MISE_TRUSTED_CONFIG_PATHS", &self.project);
        }
    }

    fn nus(&self, trusted: bool) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        let path = self.path_without_nu(true, &[]);
        self.prepare(&mut cmd, &self.project, trusted, path);
        cmd
    }

    fn mise(&self, trusted: bool) -> Command {
        let mut cmd = Command::new(&self.mise_bin);
        let path = self.path_without_nu(true, &[]);
        self.prepare(&mut cmd, &self.project, trusted, path);
        cmd
    }

    fn installed_nu_dir(&self) -> PathBuf {
        self.data.join("installs").join("nu").join("0.118.0")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Drain stdout and stderr concurrently while waiting up to `timeout` for `child` to finish.
fn wait_output_with_timeout(mut child: Child, timeout: Duration, label: &str) -> Output {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let out = out_reader.join().unwrap_or_default();
            let err = err_reader.join().unwrap_or_default();
            panic!(
                "{label} timed out after {timeout:?}:\nstdout: {}\nstderr: {}",
                text(&out),
                text(&err)
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = out_reader.join().unwrap();
    let stderr = err_reader.join().unwrap();
    Output {
        status,
        stdout,
        stderr,
    }
}

fn run_with_timeout(cmd: &mut Command, stdin_bytes: Option<&[u8]>, label: &str) -> Output {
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
            let out = wait_output_with_timeout(child, STEP_TIMEOUT, label);
            let _ = writer.join();
            out
        }
        None => {
            cmd.stdin(Stdio::null());
            let child = cmd.spawn().unwrap();
            wait_output_with_timeout(child, STEP_TIMEOUT, label)
        }
    }
}

fn write_lsp_frame(writer: &mut impl Write, message: &Value) {
    let body = serde_json::to_string(message).unwrap();
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
    writer.flush().unwrap();
}

fn read_lsp_frame(reader: &mut BufReader<impl Read>) -> std::io::Result<Option<Value>> {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return if content_length.is_none() {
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
            content_length = Some(
                rest.trim()
                    .parse::<usize>()
                    .map_err(std::io::Error::other)?,
            );
        } else if trimmed.starts_with("Content-Type:") {
            // Standard optional LSP header.
        } else {
            return Err(std::io::Error::other(format!(
                "unexpected non-LSP line on stdout: {trimmed:?}"
            )));
        }
    }
    let len = content_length
        .ok_or_else(|| std::io::Error::other("LSP response missing Content-Length header"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value = serde_json::from_slice(&body).map_err(std::io::Error::other)?;
    Ok(Some(value))
}

/// `nus nu` in every form (prompt, `-c`, script, `--mcp`, `--lsp`), `#!/usr/bin/env nus` scripts, and piped scripts install missing `nu` through Mise without leaking anything to stdout.
#[test]
fn missing_nu_is_installed_for_nus_nu_forms_and_scripts() {
    let Some((nu, mise)) = tools() else {
        return;
    };

    // 1a. Plain `nus nu -n -c` installs `nu` on first use and writes only the command result to stdout; a second call reuses the installed `nu` via `mise which`.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        assert!(!sb.installed_nu_dir().exists());
        let mut cmd = sb.nus(true);
        cmd.args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "nus nu -n -c (install)");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "3");
        assert!(sb.installed_nu_dir().exists());

        // Second call with `nu` still off PATH finds the already-installed `nu` without reinstalling.
        let mut cmd2 = sb.nus(true);
        cmd2.env("MISE_AUTO_INSTALL", "0")
            .args(["nu", "-n", "-c", "3 + 4"]);
        let out2 = run_with_timeout(&mut cmd2, None, "nus nu -n -c (installed)");
        assert!(out2.status.success(), "{out2:?}");
        assert_eq!(text(&out2.stdout), "7");
    }

    // 1b. `nus nu` with `#USAGE` inline `-c` command.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let mut cmd = sb.nus(true);
        cmd.args([
            "nu",
            "-n",
            "-c",
            "#USAGE arg \"<who>\"\n$\"hi ($usage.args.who)\"",
            "ada",
        ]);
        let out = run_with_timeout(&mut cmd, None, "nus nu -c #USAGE");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "hi ada");
    }

    // 1c. `nus nu` prompt/direct passthrough form (`--version` and plain `nus nu` with EOF stdin).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let mut cmd = sb.nus(true);
        cmd.args(["nu", "--version"]);
        let out = run_with_timeout(&mut cmd, None, "nus nu --version");
        assert!(out.status.success(), "{out:?}");
        assert!(!text(&out.stdout).is_empty());
        assert_eq!(
            text(&out.stdout).lines().count(),
            1,
            "stdout must only contain nu's version: {:?}",
            text(&out.stdout)
        );
    }

    // 1d. `nus nu script.nu` (plain and `#USAGE`) and `nus script.nu` (piped stdin + `#!/usr/bin/env nus`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let script = sb.project.join("pipe.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE arg \"<prefix>\"\nlet body = ($in | str trim)\n$\"($usage.args.prefix): ($body)\"\n",
        )
        .unwrap();
        let mut cmd = sb.nus(true);
        cmd.arg(&script).arg("got");
        let out = run_with_timeout(&mut cmd, Some(b"payload\n"), "nus pipe.nu");
        assert!(out.status.success(), "{out:?}");
        // Piped script stdout contains only script output, never Mise install output.
        assert_eq!(text(&out.stdout), "got: payload");

        let plain = sb.project.join("plain.nu");
        fs::write(&plain, "print (6 * 7)\n").unwrap();
        let mut cmd_plain = sb.nus(true);
        cmd_plain.args(["nu", "-n"]).arg(&plain);
        let out_plain = run_with_timeout(&mut cmd_plain, None, "nus nu plain.nu");
        assert!(out_plain.status.success(), "{out_plain:?}");
        assert_eq!(text(&out_plain.stdout), "42");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sb2 = Sandbox::new(mise);
            sb2.write_project_config(&local_nu_config(nu));
            let shebang = sb2.project.join("shebang.nu");
            fs::write(
                &shebang,
                "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\n$\"hello ($usage.args.name)\"\n",
            )
            .unwrap();
            fs::set_permissions(&shebang, fs::Permissions::from_mode(0o755)).unwrap();
            let mut cmd = Command::new(&shebang);
            let path = sb2.path_without_nu(true, &[]);
            sb2.prepare(&mut cmd, &sb2.project, true, path);
            cmd.arg("world");
            let out = run_with_timeout(&mut cmd, None, "shebang.nu");
            assert!(out.status.success(), "{out:?}");
            assert_eq!(text(&out.stdout), "hello world");
        }
    }

    // 1e. `nus nu --mcp`: stdout must speak pure MCP JSON-RPC with nothing extra from Mise.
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
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let err_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut s = stderr;
            let _ = s.read_to_end(&mut buf);
            buf
        });
        let (tx, rx) = mpsc::channel();
        let out_reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|n| (n, line));
            let _ = tx.send(res);
        });
        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "nusage-test", "version": "0"}
            }
        });
        writeln!(stdin, "{init}").unwrap();
        stdin.flush().unwrap();
        let reply_res = rx.recv_timeout(STEP_TIMEOUT);
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = out_reader.join();
        let stderr_bytes = err_reader.join().unwrap_or_default();
        let (n, line) = reply_res
            .unwrap_or_else(|e| {
                panic!(
                    "nus nu --mcp timed out: {e}; stderr: {}",
                    text(&stderr_bytes)
                )
            })
            .unwrap();
        assert!(
            n > 0,
            "nu --mcp ended early; stderr: {}",
            text(&stderr_bytes)
        );
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!(
                "non-JSON on --mcp stdout: {line:?}: {e}; stderr: {}",
                text(&stderr_bytes)
            )
        });
        assert_eq!(reply["id"], json!(1));
        assert!(reply["result"].is_object(), "{reply}");
    }

    // 1f. `nus nu --lsp`: stdout must speak pure LSP framing with nothing extra from Mise.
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
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let err_reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut s = stderr;
            let _ = s.read_to_end(&mut buf);
            buf
        });
        let (tx, rx) = mpsc::channel();
        let out_reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let frame = read_lsp_frame(&mut reader);
                let done = !matches!(frame, Ok(Some(_)));
                if tx.send(frame).is_err() || done {
                    break;
                }
            }
        });

        let deadline = Instant::now() + STEP_TIMEOUT;
        let next_frame = |label: &str| -> Value {
            let remaining = deadline.saturating_duration_since(Instant::now());
            rx.recv_timeout(remaining)
                .unwrap_or_else(|e| panic!("nus nu --lsp timed out waiting for {label}: {e}"))
                .unwrap_or_else(|e| panic!("nus nu --lsp invalid frame on {label}: {e}"))
                .unwrap_or_else(|| panic!("nus nu --lsp EOF waiting for {label}"))
        };

        write_lsp_frame(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"processId": null, "rootUri": null, "capabilities": {}}
            }),
        );
        let init_reply = next_frame("initialize");
        assert_eq!(init_reply["id"], json!(1));
        assert!(
            init_reply["result"]["capabilities"].is_object(),
            "{init_reply}"
        );

        // LSP requires `initialized` before `shutdown`.
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        );
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
        );
        let shutdown_reply = loop {
            let msg = next_frame("shutdown");
            if msg["id"] == json!(2) {
                break msg;
            }
        };
        assert_eq!(shutdown_reply["id"], json!(2));
        write_lsp_frame(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
        );
        drop(stdin);

        let wait_deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= wait_deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let err = err_reader.join().unwrap_or_default();
                panic!(
                    "nus nu --lsp did not exit after exit notification; stderr: {}",
                    text(&err)
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let _ = out_reader.join();
        let err = err_reader.join().unwrap_or_default();
        assert!(
            status.success(),
            "nus nu --lsp failed ({status}); stderr: {}",
            text(&err)
        );
    }
}

/// `nus mise-output --decode`, `nus search`, `nus observe`, and `nus plugin register` also install missing `nu` through Mise.
#[test]
fn missing_nu_is_installed_for_other_nus_commands() {
    let Some((nu, mise)) = tools() else {
        return;
    };

    // `nus mise-output --decode` (YAML decoding runs Nushell in `mise_output.rs`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let payload = json!({
            "format": "yaml",
            "text": "name: ada\ncount: 3\n",
            "schema": r#"{"type":"object","required":["name","count"],"properties":{"name":{"type":"string"},"count":{"type":"integer"}}}"#,
            "objects": false
        });
        let mut cmd = sb.nus(true);
        cmd.args(["mise-output", "--decode"]);
        let out = run_with_timeout(
            &mut cmd,
            Some(payload.to_string().as_bytes()),
            "nus mise-output --decode",
        );
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).contains("ada"), "{out:?}");
        assert!(sb.installed_nu_dir().exists());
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
        let context = json!({
            "task_types": {
                "demo:item": {
                    "module": provider
                }
            }
        });
        let mut cmd = sb.nus(true);
        cmd.args([
            "search",
            "--context-json",
            &context.to_string(),
            "demo:item",
            "abc",
        ]);
        let out = run_with_timeout(&mut cmd, None, "nus search");
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).contains("abc"), "{out:?}");
        assert!(sb.installed_nu_dir().exists());
    }

    // `nus observe` (`observe.rs`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let script = sb.project.join("run.nu");
        fs::write(&script, "#!/usr/bin/env nus\nprint 'observed'\n").unwrap();
        let mut cmd = sb.nus(true);
        cmd.args(["observe", script.to_str().unwrap()]);
        let out = run_with_timeout(&mut cmd, None, "nus observe");
        assert!(out.status.success(), "{out:?}");
        let lines: Vec<Value> = text(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "started");
        assert_eq!(lines.last().unwrap()["event"], "finished");
        assert!(sb.installed_nu_dir().exists());
    }

    // `nus plugin register` (`plugin_cmd.rs`).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let fake_plugin = sb
            .project
            .join(format!("nu_plugin_nus{}", std::env::consts::EXE_SUFFIX));
        fs::write(&fake_plugin, "").unwrap();
        let plugin_config = sb.project.join("plugins.msgpackz");
        let mut cmd = sb.nus(true);
        cmd.args([
            "plugin",
            "register",
            "--path",
            fake_plugin.to_str().unwrap(),
            "--plugin-config",
            plugin_config.to_str().unwrap(),
        ]);
        let out = run_with_timeout(&mut cmd, None, "nus plugin register");
        // Registration itself fails because `fake_plugin` is not a real plugin, but `nu` must have been installed and run to attempt it.
        assert!(sb.installed_nu_dir().exists(), "{out:?}");
        assert!(
            text(&out.stderr).contains("failed to register"),
            "expected nu to run plugin registration after install: {out:?}"
        );
    }
}

/// When Nushell is already on PATH, `nus` never spawns Mise.
#[cfg(unix)]
#[test]
fn found_nu_on_path_never_invokes_mise() {
    use std::os::unix::fs::PermissionsExt;
    let Some((nu, mise)) = tools() else {
        return;
    };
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

    let nu_dir = nu.parent().unwrap();
    let path = sb.path_without_nu(false, &[&canary_dir, nu_dir]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
    sb.prepare(&mut cmd, &sb.project, true, path);
    cmd.args(["nu", "-n", "-c", "1 + 2"]);
    let out = run_with_timeout(&mut cmd, None, "fast path nus nu");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(text(&out.stdout), "3");
    assert!(
        !marker.exists(),
        "mise must never be called when real nu is on PATH"
    );
}

/// Two processes that need missing `nu` at the exact same moment both succeed.
#[test]
fn two_concurrent_processes_both_succeed() {
    let Some((nu, mise)) = tools() else {
        return;
    };
    let sb = Sandbox::new(mise);
    sb.write_project_config(&local_nu_config(nu));

    let c1 = sb
        .nus(true)
        .args(["nu", "-n", "-c", "10 + 1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let c2 = sb
        .nus(true)
        .args(["nu", "-n", "-c", "20 + 2"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let o1 = wait_output_with_timeout(c1, STEP_TIMEOUT, "concurrent p1");
    let o2 = wait_output_with_timeout(c2, STEP_TIMEOUT, "concurrent p2");
    assert!(o1.status.success(), "p1 failed: {o1:?}");
    assert!(o2.status.success(), "p2 failed: {o2:?}");
    assert_eq!(text(&o1.stdout), "11");
    assert_eq!(text(&o2.stdout), "22");
}

/// No loop occurs through `[wrappers.nu]` or a shim, including when Mise starts `nu` in a hook or template.
#[cfg(unix)]
#[test]
fn no_loop_through_wrapper_shim_hook_or_template() {
    let Some((nu, mise)) = tools() else {
        return;
    };

    // 4a. `[wrappers.nu]` + `shims/nu` + `[hooks] preinstall = "nu -n -c '1 + 1'"`:
    // The preinstall hook invokes `nu` through the wrapper while `nu` is being installed; it must fail fast without looping and let the install finish.
    {
        let sb = Sandbox::new(mise);
        let cfg = format!(
            "{}\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n\n[hooks]\npreinstall = \"nu -n -c '1 + 1'\"\n",
            local_nu_config(nu)
        );
        sb.write_project_config(&cfg);
        let mut reshim = sb.mise(true);
        reshim.arg("reshim");
        let reshim_out = run_with_timeout(&mut reshim, None, "mise reshim");
        assert!(reshim_out.status.success(), "{reshim_out:?}");
        let wrappers_dir = sb.data.join("command-wrappers/bin");
        let shims_dir = sb.data.join("shims");
        fs::create_dir_all(&shims_dir).unwrap();
        let shim_nu = shims_dir.join("nu");
        let _ = fs::remove_file(&shim_nu);
        std::os::unix::fs::symlink(&sb.mise_bin, &shim_nu).unwrap();

        let wrapper_nu = wrappers_dir.join("nu");
        assert!(wrapper_nu.exists(), "mise reshim must create wrapper");
        let path = sb.path_without_nu(true, &[&wrappers_dir, &shims_dir]);
        let mut cmd = Command::new(&wrapper_nu);
        sb.prepare(&mut cmd, &sb.project, true, path);
        cmd.args(["-n", "-c", "2 + 3"]);
        let out = run_with_timeout(&mut cmd, None, "wrapper + shim + preinstall hook");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "5");
    }

    // 4b. `[wrappers.nu]` + `[env]` template calling `nu`: must terminate promptly with non-zero exit and no loop.
    {
        let sb = Sandbox::new(mise);
        let cfg = format!(
            "{}\n[wrappers.nu]\ncommand = \"nus\"\nargs = [\"nu\"]\n\n[env]\nPROBE = \"{{{{ exec(command='nu -n -c 1') }}}}\"\n",
            local_nu_config(nu)
        );
        sb.write_project_config(&cfg);
        let wrappers_dir = sb.data.join("command-wrappers/bin");
        fs::create_dir_all(&wrappers_dir).unwrap();
        std::os::unix::fs::symlink(&sb.mise_bin, wrappers_dir.join("nu")).unwrap();
        let path = sb.path_without_nu(true, &[&wrappers_dir]);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        sb.prepare(&mut cmd, &sb.project, true, path);
        cmd.args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "wrapper + env template");
        assert!(!out.status.success(), "broken template must fail: {out:?}");
        assert!(text(&out.stdout).is_empty(), "{out:?}");
    }
}

/// Auto-install disabled, offline, unwritable data dir, and failing install all exit non-zero and name the missing version and `mise install nu`.
#[test]
fn errors_name_missing_version_and_command_when_install_cannot_run() {
    let Some((nu, mise)) = tools() else {
        return;
    };

    // 6a. Auto-install off via `MISE_AUTO_INSTALL=0`, `MISE_EXEC_AUTO_INSTALL=0`, `MISE_NOT_FOUND_AUTO_INSTALL=0`, `MISE_AUTO_INSTALL_DISABLE_TOOLS=nu`, and `[settings] auto_install = false`.
    for (label, extra_env, config_extra) in [
        ("MISE_AUTO_INSTALL=0", Some(("MISE_AUTO_INSTALL", "0")), ""),
        (
            "MISE_EXEC_AUTO_INSTALL=0",
            Some(("MISE_EXEC_AUTO_INSTALL", "0")),
            "",
        ),
        (
            "MISE_NOT_FOUND_AUTO_INSTALL=0",
            Some(("MISE_NOT_FOUND_AUTO_INSTALL", "0")),
            "",
        ),
        (
            "MISE_AUTO_INSTALL_DISABLE_TOOLS=nu",
            Some(("MISE_AUTO_INSTALL_DISABLE_TOOLS", "nu")),
            "",
        ),
        (
            "settings.auto_install=false",
            None,
            "\n[settings]\nauto_install = false\n",
        ),
    ] {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!("{}{}", local_nu_config(nu), config_extra));
        let mut cmd = sb.nus(true);
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        cmd.args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, label);
        assert!(!out.status.success(), "{label}: {out:?}");
        assert!(text(&out.stdout).is_empty(), "{label}: {out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("0.118.0"),
            "{label}: missing version in {err:?}"
        );
        assert!(
            err.contains("mise install nu"),
            "{label}: missing command in {err:?}"
        );
        assert!(!sb.installed_nu_dir().exists(), "{label}: must not install");
    }

    // 6b. Offline mode with default aqua `nu = "0.118.0"` and with `nu = "latest"`.
    for (version, config) in [
        ("0.118.0", "[tools]\nnu = \"0.118.0\"\n"),
        ("latest", "[tools]\nnu = \"latest\"\n"),
    ] {
        let sb = Sandbox::new(mise);
        sb.write_project_config(config);
        let mut cmd = sb.nus(true);
        cmd.env("MISE_OFFLINE", "1")
            .args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, &format!("offline {version}"));
        assert!(!out.status.success(), "{version}: {out:?}");
        assert!(text(&out.stdout).is_empty(), "{version}: {out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains(version),
            "missing version {version} in {err:?}"
        );
        assert!(
            err.contains("mise install nu"),
            "missing command in {err:?}"
        );
    }

    // 6c. Unwritable / sandboxed Mise data dir (a regular file blocks `create_dir_all` on every OS, including root and Windows).
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&local_nu_config(nu));
        let blocker = sb.root.join("unwritable-data");
        fs::write(&blocker, "not a directory").unwrap();
        let mut cmd = sb.nus(true);
        cmd.env("MISE_DATA_DIR", &blocker)
            .args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "unwritable MISE_DATA_DIR");
        assert!(!out.status.success(), "{out:?}");
        assert!(text(&out.stdout).is_empty(), "{out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("0.118.0"), "missing version in {err:?}");
        assert!(
            err.contains("mise install nu"),
            "missing command in {err:?}"
        );
    }

    // 6d. Install failure (missing artifact).
    {
        let sb = Sandbox::new(mise);
        let missing = sb.root.join("does-not-exist");
        sb.write_project_config(&local_nu_config(&missing));
        let mut cmd = sb.nus(true);
        cmd.args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "failing artifact install");
        assert!(!out.status.success(), "{out:?}");
        assert!(text(&out.stdout).is_empty(), "{out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("0.118.0"), "missing version in {err:?}");
        assert!(
            err.contains("mise install nu"),
            "missing command in {err:?}"
        );
    }
}

/// Without Mise, or without `nu` in Mise's config, the existing error message and behaviour stay unchanged.
#[test]
fn without_mise_or_without_nu_config_keeps_todays_behaviour() {
    let Some((_, mise)) = tools() else {
        return;
    };

    // 7a. No `mise` on PATH, no `nu` on PATH.
    {
        let sb = Sandbox::new(mise);
        let script = sb.project.join("hello.nu");
        fs::write(&script, "#!/usr/bin/env nus\nprint 'hi'\n").unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        let path = sb.path_without_nu(false, &[]);
        sb.prepare(&mut cmd, &sb.project, true, path);
        cmd.arg(&script);
        let out = run_with_timeout(&mut cmd, None, "without mise");
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("cannot run the `nu` on PATH, which nusage runs scripts in:"),
            "{err:?}"
        );
        assert!(!err.contains("mise install"), "{err:?}");
    }

    // 7b. `mise` is on PATH, but no `nu` is configured in Mise.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config("[tools]\n");
        let script = sb.project.join("hello.nu");
        fs::write(&script, "#!/usr/bin/env nus\nprint 'hi'\n").unwrap();
        let mut cmd = sb.nus(true);
        cmd.arg(&script);
        let out = run_with_timeout(&mut cmd, None, "without nu in mise config");
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("cannot run the `nu` on PATH, which nusage runs scripts in:"),
            "{err:?}"
        );
        assert!(!err.contains("mise install"), "{err:?}");
    }
}

/// Mise's trust rules are respected and `nus` never trusts a config file for the user.
#[test]
fn never_trusts_untrusted_config_files() {
    let Some((nu, mise)) = tools() else {
        return;
    };

    // 8a. Untrusted project config that requires trust (`[env]`) fails even with `MISE_YES=1`, and remains untrusted.
    {
        let sb = Sandbox::new(mise);
        sb.write_project_config(&format!("[env]\nFOO = \"bar\"\n{}", local_nu_config(nu)));
        let mut cmd = sb.nus(false);
        cmd.env("MISE_YES", "1").args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "untrusted project [env]");
        assert!(!out.status.success(), "{out:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("not trusted") || err.contains("mise trust"),
            "expected untrusted-config error: {err:?}"
        );
        assert!(!sb.installed_nu_dir().exists(), "must not install");
        let mut trust_cmd = sb.mise(false);
        trust_cmd.args(["trust", "--show"]);
        let trust = run_with_timeout(&mut trust_cmd, None, "trust --show after 8a");
        assert!(
            text(&trust.stdout).contains("untrusted"),
            "project must remain untrusted: {}",
            text(&trust.stdout)
        );
    }

    // 8b. Untrusted project with plain `[tools]` (loads without trust) while global config configures `nu`:
    // `nu` installs from global config via loopback HTTP in safe mode, and the project directory MUST stay untrusted.
    {
        let sb = Sandbox::new(mise);
        let (url, server) = serve_file_once(nu);
        sb.write_global_config(&nu_url_config(&url));
        sb.write_project_config("[tools]\nnode = \"24\"\n");
        let mut cmd = sb.nus(false);
        cmd.args(["nu", "-n", "-c", "1 + 2"]);
        let out = run_with_timeout(&mut cmd, None, "untrusted plain [tools] + global nu");
        let _ = server.join();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(text(&out.stdout), "3");
        let mut trust_cmd = sb.mise(false);
        trust_cmd.args(["trust", "--show"]);
        let trust = run_with_timeout(&mut trust_cmd, None, "trust --show after 8b");
        assert!(
            text(&trust.stdout).contains("untrusted"),
            "project must stay untrusted after install: {}",
            text(&trust.stdout)
        );
    }
}
