//! `nus lsp` in front of the pinned `nu --lsp`: requests are sent together, then answers are read through the shutdown acknowledgment before exit, draining all complete frames.

use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};

fn caller() -> PathBuf {
    // Not `canonicalize`, whose `\\?\` paths on Windows are not what an editor sends.
    std::path::absolute(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/script-calls/script.nu"),
    )
    .unwrap()
}

fn uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Where a word first stands in the text, as a position, a few characters into it.
fn at(text: &str, word: &str, into: usize) -> Json {
    let (line, found) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(word))
        .expect("the word is in the text");
    json!({"line": line, "character": found.find(word).unwrap() + into})
}

/// The answers to a session: each request's result by id, and the diagnostics last published for the document.
fn session(open: &str, change: Option<&str>, requests: &[(&str, Json)]) -> (Vec<Json>, Vec<Json>) {
    session_with(&["lsp"], &[], open, change, requests)
}

/// [`session`], with the server started as `nus` and these arguments, in this environment.
fn session_with(
    server: &[&str],
    vars: &[(&str, String)],
    open: &str,
    change: Option<&str>,
    requests: &[(&str, Json)],
) -> (Vec<Json>, Vec<Json>) {
    exchange_session(
        server,
        vars,
        open,
        change,
        requests,
        Duration::from_secs(30),
    )
    .expect("a complete LSP session")
}

fn exchange_session(
    server: &[&str],
    vars: &[(&str, String)],
    open: &str,
    change: Option<&str>,
    requests: &[(&str, Json)],
    timeout: Duration,
) -> io::Result<(Vec<Json>, Vec<Json>)> {
    exchange_documents(server, vars, open, change, requests, &[], timeout)
}

/// A session with other open documents, whose unsaved text the caller's analysis sees.
fn exchange_documents(
    server: &[&str],
    vars: &[(&str, String)],
    open: &str,
    change: Option<&str>,
    requests: &[(&str, Json)],
    documents: &[(&Path, &str)],
    timeout: Duration,
) -> io::Result<(Vec<Json>, Vec<Json>)> {
    let script = caller();
    let document = uri(&script);
    let mut messages = vec![
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    ];
    for (path, text) in documents {
        messages.push(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": uri(path), "languageId": "nushell", "version": 1, "text": text}}}));
    }
    messages.push(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": document, "languageId": "nushell", "version": 1, "text": open}}}));
    for (id, (method, params)) in requests.iter().enumerate() {
        let mut params = params.clone();
        params["textDocument"] = json!({"uri": document});
        messages.push(json!({"jsonrpc": "2.0", "id": id + 1, "method": method, "params": params}));
    }
    if let Some(text) = change {
        messages.push(json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": document, "version": 2}, "contentChanges": [{"text": text}]}}));
    }
    messages.push(json!({"jsonrpc": "2.0", "id": 999, "method": "shutdown"}));
    let mut input = Vec::new();
    for message in &messages {
        let body = serde_json::to_vec(message).unwrap();
        write!(input, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        input.extend(body);
    }

    // Nushell's own files go to a home of the session's; sessions run side by side.
    static SESSIONS: AtomicUsize = AtomicUsize::new(0);
    let home = std::env::temp_dir().join(format!(
        "nus-lsp-{}-{}",
        std::process::id(),
        SESSIONS.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&home).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(server)
        .envs(vars.iter().map(|(name, value)| (*name, value)))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = Some(server.stdin.take().unwrap());
    let stdout = server.stdout.take().unwrap();
    let (sent, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        loop {
            let message = response(&mut stdout);
            let ended = !matches!(message, Ok(Some(_)));
            if sent.send(message).is_err() || ended {
                break;
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let session = (|| -> io::Result<_> {
        stdin.as_mut().unwrap().write_all(&input)?;
        let mut results = vec![Json::Null; requests.len()];
        let mut diagnostics = Vec::new();
        let mut shutdown = false;
        loop {
            let body = received
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|err| match err {
                    mpsc::RecvTimeoutError::Timeout => {
                        io::Error::new(io::ErrorKind::TimedOut, "LSP response deadline exceeded")
                    }
                    mpsc::RecvTimeoutError::Disconnected => {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "LSP response reader stopped")
                    }
                })??;
            let Some(body) = body else {
                if shutdown {
                    break;
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "no shutdown response",
                ));
            };
            if body["id"] == 999 {
                if body.get("result") != Some(&Json::Null) {
                    return Err(io::Error::other(format!("shutdown failed: {body}")));
                }
                // Only the complete acknowledgment permits exit; Nu may otherwise stop
                // before its output thread has finished writing earlier responses.
                let exit = br#"{"jsonrpc":"2.0","method":"exit"}"#;
                let mut input = stdin.take().unwrap();
                write!(input, "Content-Length: {}\r\n\r\n", exit.len())?;
                input.write_all(exit)?;
                shutdown = true;
            } else if body["method"] == "textDocument/publishDiagnostics"
                && body["params"]["uri"] == document
            {
                diagnostics = body["params"]["diagnostics"]
                    .as_array()
                    .ok_or_else(|| io::Error::other("diagnostics are not an array"))?
                    .clone();
            } else if let Some(id) = body["id"].as_u64()
                && (1..=requests.len() as u64).contains(&id)
            {
                results[id as usize - 1] = body["result"].clone();
            }
        }
        Ok((results, diagnostics))
    })();
    // EOF lets nusage clean up its own Nu child. Bound that grace period too, then reap.
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(status) = server.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            server.kill()?;
            break server.wait()?;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    reader.join().expect("the response reader");
    std::fs::remove_dir_all(&home)?;
    let result = session?;
    if !status.success() {
        return Err(io::Error::other(format!("LSP server exited: {status}")));
    }
    Ok(result)
}

/// A complete LSP frame; EOF is valid only between frames.
fn response(stdout: &mut impl BufRead) -> io::Result<Option<Json>> {
    let mut header = String::new();
    if stdout.read_line(&mut header)? == 0 {
        return Ok(None);
    }
    let mut length = None;
    while header != "\r\n" {
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = Some(value.trim().parse::<usize>().map_err(io::Error::other)?);
        }
        header.clear();
        if stdout.read_line(&mut header)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "incomplete LSP header",
            ));
        }
    }
    let length = length.ok_or_else(|| io::Error::other("no Content-Length"))?;
    let mut bytes = vec![0; length];
    stdout.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
}

fn said(diagnostics: &[Json]) -> Vec<(u64, String)> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            (
                diagnostic["range"]["start"]["line"].as_u64().unwrap(),
                diagnostic["message"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_server_that_exits_early_or_never_answers_cannot_stall_the_session() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("nus-lsp-unresponsive-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let nu = dir.join("nu");
    let vars = [("PATH", dir.to_string_lossy().into_owned())];
    for script in [
        "#!/bin/sh\nexit 9\n",
        "#!/bin/sh\nexec /bin/cat > /dev/null\n",
    ] {
        std::fs::write(&nu, script).unwrap();
        std::fs::set_permissions(&nu, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let error = exchange_session(
            &["lsp"],
            &vars,
            "let a = 1\n",
            None,
            &[],
            Duration::from_millis(250),
        )
        .unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
            ),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "{error}");
        if script.contains("cat") {
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn mise_is_visible_without_claiming_the_usage_header() {
    let text = "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n[$mise.task.name $usage.args.who]\n";
    let requests = [
        (
            "textDocument/hover",
            json!({"position": at(text, "$mise", 1)}),
        ),
        (
            "textDocument/definition",
            json!({"position": at(text, "$mise", 1)}),
        ),
        (
            "textDocument/definition",
            json!({"position": at(text, "$usage", 1)}),
        ),
    ];
    let (results, diagnostics) = session(text, None, &requests);
    assert!(said(&diagnostics).is_empty(), "{diagnostics:?}");
    assert!(
        results[0]["contents"]["value"]
            .as_str()
            .is_some_and(|s| s.contains("record")),
        "{results:?}"
    );
    assert!(
        results[1].is_null() || results[1] == json!([]),
        "{results:?}"
    );
    assert_eq!(results[2][0]["range"]["start"]["line"], json!(1));
}

#[test]
fn a_script_is_checked_as_nusage_runs_it() {
    let text = std::fs::read_to_string(caller()).unwrap();
    let broken = text.replace("--times 2 --chatty", "--times two --bogus") + "run ./callee.nu\n";
    let requests = [
        (
            "textDocument/hover",
            json!({"position": at(&text, "$usage.args.who", 1)}),
        ),
        (
            "textDocument/definition",
            json!({"position": at(&text, "./callee.nu", 2)}),
        ),
        (
            "textDocument/definition",
            json!({"position": at(&text, "$usage.args.who", 1)}),
        ),
        (
            "textDocument/hover",
            json!({"position": {"line": 0, "character": 3}}),
        ),
        ("textDocument/documentSymbol", json!({})),
    ];
    let (results, diagnostics) = session(&text, Some(&broken), &requests);
    // `$usage` has the header's type.
    let hover = results[0]["contents"]["value"].as_str().unwrap();
    assert!(hover.contains("args: record<who: string>"), "{hover}");
    // A shadow leads to its script, and `$usage` to the header.
    let callee = caller().with_file_name("callee.nu");
    assert_eq!(results[1][0]["uri"], json!(uri(&callee)));
    assert_eq!(results[2][0]["uri"], json!(uri(&caller())));
    assert_eq!(results[2][0]["range"]["start"]["line"], json!(1));
    // Line 0 is the editor's, and the prelude's symbols are not.
    assert_eq!(results[3], Json::Null);
    for symbol in results[4].as_array().unwrap() {
        assert_ne!(symbol["range"]["start"]["line"], json!(0), "{symbol}");
    }
    // After the change: Nushell holds the call to the callee's header, and nusage says what a
    // `run` of it does.
    let said = said(&diagnostics);
    let call = at(&broken, "--times two", 0)["line"].as_u64().unwrap();
    let run = at(&broken, "run ./callee.nu", 0)["line"].as_u64().unwrap();
    assert!(
        said.iter()
            .any(|(line, message)| *line == call && message.contains("expected int")),
        "{said:?}"
    );
    assert!(
        said.iter()
            .any(|(line, message)| *line == call && message.contains("flag `bogus`")),
        "{said:?}"
    );
    assert!(
        said.iter()
            .any(|(line, message)| *line == run && message.starts_with("`run ./callee.nu`")),
        "{said:?}"
    );
    assert!(said.iter().all(|(line, _)| *line != 0), "{said:?}");
}

#[test]
fn a_header_that_does_not_read_is_said_and_the_script_still_checks() {
    let text = std::fs::read_to_string(caller())
        .unwrap()
        .replace("#USAGE arg \"<who>\"", "#USAGE arg \"<who>\" {");
    let (_, diagnostics) = session(&text, None, &[]);
    let said = said(&diagnostics);
    assert!(
        said.iter()
            .any(|(_, message)| message.starts_with("header is not valid KDL")),
        "{said:?}"
    );
    // `$usage` is still bound, without its type.
    assert!(
        said.iter()
            .all(|(_, message)| !message.contains("Variable not found")),
        "{said:?}"
    );
}

#[test]
fn a_script_nusage_does_not_run_passes_as_it_is() {
    let text = std::fs::read_to_string(caller())
        .unwrap()
        .replace("#!/usr/bin/env nus", "#!/usr/bin/env nu");
    let (_, diagnostics) = session(&text, None, &[]);
    // Nushell sees no `$usage` in a script it runs itself.
    let said = said(&diagnostics);
    assert!(
        said.iter()
            .any(|(_, message)| message.contains("Variable not found")),
        "{said:?}"
    );
}

#[test]
fn a_shebang_typed_or_taken_away_changes_what_nushell_sees() {
    let text = std::fs::read_to_string(caller()).unwrap();
    let plain = text.replace("#!/usr/bin/env nus", "#!/usr/bin/env nu");
    let unknown = |diagnostics: &[Json]| {
        said(diagnostics)
            .iter()
            .any(|(_, message)| message.contains("Variable not found"))
    };
    // Typed: from the change on, Nushell knows `$usage`.
    let (_, typed) = session(&plain, Some(&text), &[]);
    assert!(!unknown(&typed), "{:?}", said(&typed));
    // Taken away: Nushell sees the script as it is, with no `$usage` in it.
    let (_, taken) = session(&text, Some(&plain), &[]);
    assert!(unknown(&taken), "{:?}", said(&taken));
}

#[test]
fn an_editor_that_goes_without_saying_exit_ends_the_session() {
    // Nushell's own server would wait for `exit` with its input closed, and so would the
    // server in front of it.
    let document = uri(&caller());
    let mut input = Vec::new();
    for message in [
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": document, "languageId": "nushell", "version": 1, "text": "let a = 1\n"}}}),
    ] {
        let body = serde_json::to_vec(&message).unwrap();
        write!(input, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        input.extend(body);
    }
    let home = std::env::temp_dir().join(format!("nus-lsp-gone-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["lsp", "--", "-n"])
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    server.stdin.take().unwrap().write_all(&input).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            server.kill().unwrap();
            panic!("the server is still waiting for `exit`");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    std::fs::remove_dir_all(&home).unwrap();
    // The protocol's code for a server that ends unasked.
    assert_eq!(status.code(), Some(1));
}

/// PATH without kakehashi on it.
fn without_kakehashi() -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path)
        .filter(|dir| !dir.join("kakehashi").is_file() && !dir.join("kakehashi.exe").is_file());
    std::env::join_paths(dirs)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

#[test]
fn nu_lsp_is_nusages_server_when_kakehashi_is_not_there() {
    let text = std::fs::read_to_string(caller()).unwrap();
    let requests = [(
        "textDocument/hover",
        json!({"position": at(&text, "$usage.args.who", 1)}),
    )];
    let vars = [("PATH", without_kakehashi())];
    let (results, _) = session_with(&["nu", "--lsp"], &vars, &text, None, &requests);
    let hover = results[0]["contents"]["value"].as_str().unwrap();
    assert!(hover.contains("args: record<who: string>"), "{hover}");
}

#[test]
fn the_nu_a_server_of_nusages_starts_is_nushells_own() {
    let text = std::fs::read_to_string(caller()).unwrap();
    let requests = [(
        "textDocument/hover",
        json!({"position": at(&text, "$usage.args.who", 1)}),
    )];
    let vars = [("NUS_LSP", "1".to_string())];
    // `-n`: a Nushell of a home of its own says so on standard output as it writes its
    // configuration files.
    let server = ["nu", "--lsp", "-n"];
    let (results, _) = session_with(&server, &vars, &text, None, &requests);
    // Nushell's own server, which knows no `$usage`.
    let hover = results[0]["contents"]["value"].as_str().unwrap();
    assert!(!hover.contains("record<"), "{hover}");
}

#[test]
fn a_command_runs_in_nu() {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["nu", "-n", "-c", "print ([a b] | str join)"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ab");
}

/// A `nu` first on PATH that runs `nus nu` again, as a wrapper of mise's would that nusage cannot tell for one: after some rounds, the process stops.
#[cfg(unix)]
#[test]
fn a_nu_that_leads_back_here_stops() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("nusage-nu-loop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let nu = dir.join("nu");
    // The same arguments come back, or one more each time.
    // Nushell's own command, and one nusage runs.
    for (added, script) in ["", "-n"].into_iter().flat_map(|added| {
        ["print hi", "#USAGE flag \"-x\"\nprint hi"].map(|script| (added, script))
    }) {
        std::fs::write(
            &nu,
            format!("#!/bin/sh\nexec \"$NUS_UNDER_TEST\" nu {added} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&nu, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["nu", "-c", script])
            .env("PATH", &dir)
            .env("NUS_UNDER_TEST", env!("CARGO_BIN_EXE_nus"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("`nus nu` is still going round");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("leads back to `nus nu`"),
            "{output:?}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_nu_another_one_ran_runs() {
    // The mark of a `nus nu` that ran this process's parent, as a `nu` Nushell starts has.
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["nu", "-n", "-c", "print inner"])
        .env("NUS_NU_PID", "1:100:")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "inner");

    // One that `exec`s `nus nu` stays the same process, and its script is still read for `#USAGE`.
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hello.nu");
        std::fs::write(&script, "#USAGE arg \"<who>\"\n$\"hi ($usage.args.who)\"\n").unwrap();
        let cmd = format!(
            "exec '{}' nu -n '{}' ada",
            env!("CARGO_BIN_EXE_nus"),
            script.display()
        );
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["nu", "-n", "-c", &cmd])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi ada");

        // Also with the same arguments, as `exec nu` typed at a prompt has.
        let script = dir.path().join("again.nu");
        std::fs::write(
            &script,
            "if AGAIN in $env { print done } else { $env.AGAIN = 1; exec $env.NUS nu -n again.nu }\n",
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args(["nu", "-n", "again.nu"])
            .current_dir(dir.path())
            .env("NUS", env!("CARGO_BIN_EXE_nus"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    }
}

/// A package of its own for a test: the module `greet`, typed, and its record.
fn package(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nus-lsp-package-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("greet")).unwrap();
    std::fs::write(
        dir.join("greet/mod.nu"),
        "export def \"greet twice\" [n: int]: nothing -> int { [($n * 2)] | first }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("package.nuon"),
        "{name: greet, version: \"0.1.0\", module: greet, tool: {name: greeter, bin: greet, version: \"1.2.0\"}}\n",
    )
    .unwrap();
    dir
}

/// The editor checks a script with the modules its calls get, as the interpreter runs it: a call that does not fit the module's signature is said, where without the module it is an external Nushell takes as it is.
/// A tool of the wrong version is said on the first line.
#[test]
fn a_call_is_checked_against_the_module_its_word_names() {
    let root = package("calls");
    let text = "#!/usr/bin/env nus\ngreet twice abc\n";
    let (_, diagnostics) = session(text, None, &[]);
    let without = said(&diagnostics);
    assert!(without.iter().all(|(line, _)| *line != 1), "{without:?}");
    let modules = (
        "NUS_MODULES",
        format!("{{greet: '{}'}}", root.join("greet").display()),
    );
    let vars = [
        modules.clone(),
        ("NUS_TOOLS", "{greeter: '1.2.0'}".to_string()),
    ];
    let (_, diagnostics) = session_with(&["lsp"], &vars, text, None, &[]);
    let with = said(&diagnostics);
    assert!(
        with.iter()
            .any(|(line, message)| *line == 1 && message.contains("int")),
        "{with:?}"
    );
    let vars = [modules, ("NUS_TOOLS", "{greeter: '1.3.0'}".to_string())];
    let (_, diagnostics) = session_with(&["lsp"], &vars, text, None, &[]);
    let other = said(&diagnostics);
    assert!(
        other
            .iter()
            .any(|(line, message)| *line == 0 && message.contains("greeter 1.3.0")),
        "{other:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The module `greet` calls `first`: Nushell's own, also for a script that has a `first`, as the module is loaded before the script in a run.
#[test]
fn a_script_with_its_own_first_leaves_the_module_nushells() {
    let root = package("first");
    let vars = [
        (
            "NUS_MODULES",
            format!("{{greet: '{}'}}", root.join("greet").display()),
        ),
        ("NUS_TOOLS", "{greeter: '1.2.0'}".to_string()),
    ];
    let script = root.join("script.nu");
    let helper = root.join("helper.nu");
    std::fs::write(&helper, "#!/usr/bin/env nus\nprint (greet twice 4)\n").unwrap();
    let calls = [
        "print (greet twice 3)\n".to_string(),
        // Here only the called script's definition imports the module.
        format!("nu {}\n", helper.display()),
    ];
    for call in calls {
        let text = format!("#!/usr/bin/env nus\ndef first [a: string] {{ $a }}\n{call}");
        std::fs::write(&script, &text).unwrap();
        for args in [&[][..], &["check"], &["plan", "--strict"]] {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_nus"))
                .args(args)
                .arg(&script)
                .envs(vars.iter().map(|(key, value)| (key, value)))
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            assert!(
                !said.contains("Missing required"),
                "{args:?} {call}: {said}"
            );
            assert!(
                out.status.success() || args.contains(&"plan"),
                "{args:?} {call}: {said}"
            );
        }
    }
    // An error where the module ends and the script begins is the module's.
    let module = root.join("greet/mod.nu");
    let good = std::fs::read_to_string(&module).unwrap();
    std::fs::write(&module, format!("{good}export def z []")).unwrap();
    std::fs::write(&script, "#!/usr/bin/env nus\nprint (greet twice 3)\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("check")
        .arg(&script)
        .envs(vars.iter().map(|(key, value)| (key, value)))
        .output()
        .unwrap();
    let checked = String::from_utf8_lossy(&out.stderr);
    assert!(
        checked.contains("mod.nu:2: Missing required positional argument"),
        "{checked}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The line that nusage puts before a script uses Nushell's commands, whatever the script defines.
#[test]
fn a_script_can_define_commands_that_the_prelude_uses() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.nu");
    for own in [
        "def \"do\" [a: string] { $a }",
        "def default [a: string, b: string] { $a }",
        "def \"into string\" [a: int] { $a }",
    ] {
        let text = format!("#!/usr/bin/env nus\n{own}\nwith-span step {{ print hi }}\n");
        std::fs::write(&script, text).unwrap();
        for args in [&[][..], &["check"], &["plan", "--strict"]] {
            let out = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args(args)
                .arg(&script)
                .output()
                .unwrap();
            assert!(out.status.success(), "{own} {args:?}: {out:?}");
        }
    }
}

/// `nu` knows where it looks for modules and plugins when it reads a script.
#[test]
fn check_knows_the_search_directories() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.nu");
    let modules = dir.path().join("modules");
    std::fs::create_dir(&modules).unwrap();
    std::fs::write(modules.join("tool.nu"), "export def hi [] { 'hi' }\n").unwrap();
    // The directories of the environment come first, also one that doesn't exist.
    let dirs = std::env::join_paths([&dir.path().join("none"), &modules]).unwrap();
    for text in [
        "const tool = ($NU_LIB_DIRS.1 | path join tool.nu)\nuse $tool\nprint (tool hi) $NU_PLUGIN_DIRS",
        "const home = $nu.home-dir\nuse tool.nu\nprint (tool hi) $home",
    ] {
        std::fs::write(&script, format!("#!/usr/bin/env nus\n{text}\n")).unwrap();
        for args in [&[][..], &["check"]] {
            let out = Command::new(env!("CARGO_BIN_EXE_nus"))
                .args(args)
                .arg(&script)
                .env("NU_LIB_DIRS", &dirs)
                .output()
                .unwrap();
            assert!(out.status.success(), "{text} {args:?}: {out:?}");
        }
    }
}

/// Nushell wraps a script that reads `$in` at its top level.
#[test]
fn check_finds_an_undeclared_field_in_a_script_that_reads_its_input() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.nu");
    let text = "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nlet i = $in\nprint $usage.args.nme\n";
    std::fs::write(&script, text).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("check")
        .arg(&script)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("line 4 [undeclared_usage_field]"), "{said}");
}

/// An error at the end of a script is where the module that it imports begins, but not the module's.
#[test]
fn an_error_at_the_end_of_a_script_is_not_its_modules() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.nu");
    std::fs::write(dir.path().join("good.nu"), "export def one [] { 1 }\n").unwrap();
    std::fs::write(&script, "#!/usr/bin/env nus\nuse good.nu\nprint (").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("check")
        .arg(&script)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("line 3 [nu_parse_error]"), "{said}");
    assert!(!said.contains("good.nu"), "{said}");
}

#[test]
fn the_editor_checks_modules_used_only_by_a_called_script() {
    let root = package("nested");
    let helper = root.join("helper.nu");
    std::fs::write(&helper, "#!/usr/bin/env nus\ngreet twice abc\n").unwrap();
    let text = format!("#!/usr/bin/env nus\nnu {}\n", helper.display());
    let (_, without) = session(&text, None, &[]);
    assert!(said(&without).is_empty(), "{without:?}");
    let vars = [
        (
            "NUS_MODULES",
            format!("{{greet: '{}'}}", root.join("greet").display()),
        ),
        ("NUS_TOOLS", "{greeter: '1.2.0'}".to_string()),
    ];
    let (_, diagnostics) = session_with(&["lsp"], &vars, &text, None, &[]);
    let messages = said(&diagnostics);
    assert!(
        messages.iter().any(|(_, message)| message.contains("int")),
        "{messages:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unsaved_callee_can_add_a_package_dependency() {
    let root = package("unsaved");
    let helper = root.join("helper.nu");
    std::fs::write(&helper, "#!/usr/bin/env nus\n0\n").unwrap();
    let text = format!("#!/usr/bin/env nus\nnu {}\n", helper.display());
    let vars = [
        (
            "NUS_MODULES",
            format!("{{greet: '{}'}}", root.join("greet").display()),
        ),
        ("NUS_TOOLS", "{greeter: '1.3.0'}".to_string()),
    ];
    let (_, saved) = session_with(&["lsp"], &vars, &text, None, &[]);
    assert!(said(&saved).is_empty(), "{saved:?}");
    let (_, diagnostics) = exchange_documents(
        &["lsp"],
        &vars,
        &text,
        None,
        &[],
        &[(&helper, "#!/usr/bin/env nus\ngreet twice 3\n")],
        Duration::from_secs(30),
    )
    .unwrap();
    let messages = said(&diagnostics);
    assert!(
        messages
            .iter()
            .any(|(_, message)| message.contains("helper.nu")
                && message.contains("greeter 1.2.0")
                && message.contains("greeter 1.3.0")),
        "{messages:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn lsp_reports_each_undeclared_usage_field_at_its_original_line() {
    let text =
        "#!/usr/bin/env nus\n#USAGE arg \"<name>\"\nprint $usage.args.nme\nprint $usage.args.nme\n";
    let (_, diagnostics) = session(text, None, &[]);
    let lines: Vec<_> = diagnostics
        .iter()
        .filter(|d| d["code"] == "undeclared_usage_field" && d["severity"] == 1)
        .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, [2, 3], "{diagnostics:?}");
}

#[test]
fn lsp_publishes_non_exhaustive_typed_error_diagnostic() {
    let dir = std::env::temp_dir().join(format!("nusage-lsp-errors-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("gate.usage.kdl");
    std::fs::write(
        &spec_path,
        r#"name "gate"
bin "gate"
cmd "check" {
    nusage-error "Missing" code=2 channel="none"
}
"#,
    )
    .unwrap();
    let mod_path = dir.join("gate.nu");
    let generated = nusage::generate_with(&spec_path, Some(&mod_path), &[], None).unwrap();
    std::fs::write(&mod_path, generated).unwrap();

    let text = format!(
        "#!/usr/bin/env nus\nuse {:?} *\nmatch (gate check) {{\n    {{ _tag: \"Ok\", value: $v }} => $v\n}}\n",
        mod_path.to_string_lossy()
    );
    let (_, diagnostics) = session(&text, None, &[]);
    let messages = said(&diagnostics);
    assert!(
        messages.iter().any(|(line, msg)| *line == 2
            && msg.contains("non-exhaustive match")
            && msg.contains("Missing")),
        "{messages:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn nu_lsp_strips_only_the_parsed_flag_token_not_flag_values() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let fake_kakehashi = dir.path().join("kakehashi");
    std::fs::write(
        &fake_kakehashi,
        "#!/bin/sh\n# Print the generated kakehashi.toml config\ncat \"$2\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_kakehashi, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", dir.path().join(".cache"))
        .env_remove("NUS_LSP")
        .args(["nu", "--lsp", "-c", "--lsp"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let config = String::from_utf8_lossy(&out.stdout);
    assert!(
        config.contains(r#""lsp", "--", "-c", "--lsp"]"#),
        "expected `-c --lsp` to be preserved in kakehashi cmd:\n{config}"
    );
}

#[test]
fn lsp_spec_flag_code_actions_hover_and_cross_file_sync_work_end_to_end() {
    let dir = std::env::temp_dir().join(format!("nusage-lsp-e2e-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("gate.usage.kdl");
    std::fs::write(
        &spec_path,
        "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Missing\" code=2 channel=\"none\"\n}\n",
    )
    .unwrap();

    // 1. `--spec`, `codeAction`, and handler/header `hover` end-to-end against real `nu --lsp`.
    let text = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" { arg (int)"<id>" help="Item id" }
export def show [request] {
    let _ = $request.args.id
    match (gate check) {
        { _tag: "Ok", value: $v } => $v
    }
}
"#;
    let spec_arg = spec_path.to_string_lossy().into_owned();
    let requests = [
        (
            "textDocument/codeAction",
            json!({
                "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 10}},
                "context": {"diagnostics": []}
            }),
        ),
        (
            "textDocument/hover",
            json!({"position": at(text, "$request.args.id", "$request.args.".len())}),
        ),
        (
            "textDocument/hover",
            json!({"position": at(text, "cmd \"show\"", 1)}),
        ),
    ];
    let (results, diagnostics) =
        session_with(&["lsp", "--spec", &spec_arg], &[], text, None, &requests);

    assert!(
        said(&diagnostics)
            .iter()
            .any(|(_, m)| m.contains("non-exhaustive match") && m.contains("Missing")),
        "expected --spec diagnostic: {diagnostics:?}"
    );
    let actions = results[0].as_array().unwrap();
    assert!(
        actions.iter().any(|a| a["title"]
            .as_str()
            .is_some_and(|t| t.contains("Insert missing match arms"))),
        "expected match arm quickfix: {actions:?}"
    );
    let field_hover = results[1]["contents"]["value"].as_str().unwrap();
    assert!(
        field_hover.contains("$usage.args.id: int") && field_hover.contains("Item id"),
        "{field_hover}"
    );
    let header_hover = results[2]["contents"]["value"].as_str().unwrap();
    assert!(header_hover.contains("cmd \"show\""), "{header_hover}");

    // 2. Cross-file edit on open `callee.nu` sends synthetic `didChange` to real `nu --lsp`,
    // updating Nu type diagnostics on open `caller.nu` immediately!
    let callee = dir.join("callee.nu");
    let caller_file = dir.join("caller.nu");
    let callee_v1 = "#!/usr/bin/env nus\n#USAGE flag (int)\"--times <n>\"\n$usage.flags.times\n";
    let callee_v2 = "#!/usr/bin/env nus\n#USAGE flag (int)\"--count <n>\"\n$usage.flags.count\n";
    let caller_text = "#!/usr/bin/env nus\n./callee.nu --times 2\n";
    std::fs::write(&callee, callee_v1).unwrap();
    std::fs::write(&caller_file, caller_text).unwrap();

    let callee_uri = uri(&callee);
    let caller_uri = uri(&caller_file);
    let messages = [
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": callee_uri, "languageId": "nushell", "version": 1, "text": callee_v1}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": caller_uri, "languageId": "nushell", "version": 1, "text": caller_text}}}),
        json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": callee_uri, "version": 2}, "contentChanges": [{"text": callee_v2}]}}),
        json!({"jsonrpc": "2.0", "id": 999, "method": "shutdown"}),
    ];
    let mut input = Vec::new();
    for message in &messages {
        let body = serde_json::to_vec(message).unwrap();
        write!(input, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        input.extend(body);
    }
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_nus"))
        .arg("lsp")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = Some(server.stdin.take().unwrap());
    let stdout = server.stdout.take().unwrap();
    let (sent, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        loop {
            let message = response(&mut stdout);
            let ended = !matches!(message, Ok(Some(_)));
            if sent.send(message).is_err() || ended {
                break;
            }
        }
    });
    stdin.as_mut().unwrap().write_all(&input).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut caller_diags = Vec::new();
    let mut shutdown = false;
    loop {
        let body = received
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("cross-file LSP response timed out")
            .expect("valid LSP frame");
        let Some(body) = body else {
            assert!(shutdown, "LSP stream closed before shutdown response");
            break;
        };
        if body["id"] == 999 {
            let exit = br#"{"jsonrpc":"2.0","method":"exit"}"#;
            let mut s = stdin.take().unwrap();
            write!(s, "Content-Length: {}\r\n\r\n", exit.len()).unwrap();
            s.write_all(exit).unwrap();
            shutdown = true;
        } else if body["method"] == "textDocument/publishDiagnostics"
            && body["params"]["uri"] == caller_uri
        {
            caller_diags = body["params"]["diagnostics"].as_array().unwrap().clone();
        }
    }
    drop(stdin);
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= wait_deadline {
            server.kill().unwrap();
            panic!("LSP server did not exit within grace period");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    reader.join().expect("response reader thread");
    assert!(status.success(), "server exited {status}");
    let caller_said = said(&caller_diags);
    assert!(
        caller_said
            .iter()
            .any(|(line, msg)| *line == 1 && msg.contains("flag `times`")),
        "expected synthetic didChange to make nu --lsp diagnose stale --times flag on caller.nu: {caller_said:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
