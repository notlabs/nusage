//! What a fresh `nus` does with a bridge that is already running, and without one.
#![cfg(unix)]

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use nusage_client::jsonrpc::{Framing, Target as RpcTarget};
use nusage_client::mcp::McpTarget;
use nusage_client::pitchfork::BridgeSpec;
use serde_json::{Value, json};

/// Answers each request with how many it has had, so that a session shows.
const COUNTER: &str = r#"n=0
while read -r line; do
    id=${line#*'"id":'}
    id=${id%%[,\}]*}
    n=$((n + 1))
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$n"
done"#;

/// An MCP server with one resource.
const SHELF: &str = r#"while read -r line; do
    id=${line#*'"id":'}
    id=${id%%[,\}]*}
    case "$line" in
    *'"method":"initialize"'*) result='{"protocolVersion":"2025-03-26","capabilities":{"resources":{}},"serverInfo":{"name":"shelf","version":"1"}}' ;;
    *'"method":"resources/read"'*) result='{"contents":[{"uri":"book://a","text":"{\"title\":\"Ērgļi\\n\"}"}]}' ;;
    *) continue ;;
    esac
    printf '%s\n' "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
done"#;

/// A state directory and an upstream script of its own.
/// No `pitchfork` is on the path of the `nus` it runs, so a call that asks for one fails.
struct Stage {
    dir: PathBuf,
    _temp: tempfile::TempDir,
    kind: &'static str,
    args: String,
    bridge: Option<Child>,
}

impl Stage {
    fn new(kind: &'static str, script: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let endpoints = dir.join("state/endpoints");
        std::fs::create_dir_all(&endpoints).unwrap();
        for private in [dir.join("state"), endpoints] {
            std::fs::set_permissions(private, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let args = json!(["-c", script]).to_string();
        Self {
            dir,
            _temp: temp,
            kind,
            args,
            bridge: None,
        }
    }

    fn endpoint_file(&self) -> PathBuf {
        let command = "/bin/sh".to_owned();
        let args = serde_json::from_str(&self.args).unwrap();
        let cwd = Some(self.dir.clone());
        let spec = match self.kind {
            "mcp" => BridgeSpec::Mcp {
                target: McpTarget::Stdio { command, args },
                name: None,
                cwd,
            },
            _ => BridgeSpec::Rpc {
                target: RpcTarget::Stdio {
                    command,
                    args,
                    framing: Framing::Ndjson,
                },
                cwd,
            },
        };
        let name = format!("state/endpoints/{}.json", spec.daemon_name());
        self.dir.join(name)
    }

    fn nus(&self, supervisor: &str) -> Command {
        let mut nus = Command::new(env!("CARGO_BIN_EXE_nus"));
        nus.current_dir(&self.dir)
            .env("PATH", "")
            .env("NUSAGE_SUPERVISOR", supervisor)
            .env("NUSAGE_BRIDGE_DIR", self.dir.join("state"));
        nus
    }

    fn start_bridge(&mut self) {
        let endpoint = self.endpoint_file();
        let bridge = self
            .nus("inprocess")
            .args(["bridge", "--kind", self.kind, "--transport", "stdio"])
            .args(["--target", "/bin/sh", "--args-json", &self.args])
            .arg("--endpoint-file")
            .arg(&endpoint)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        self.bridge = Some(bridge);
        wait_for(&endpoint);
    }

    /// Kill the bridge, so that its endpoint file stays.
    fn kill_bridge(&mut self) {
        if let Some(mut bridge) = self.bridge.take() {
            bridge.kill().unwrap();
            bridge.wait().unwrap();
        }
    }

    /// Run a client command against the upstream of this stage.
    fn call(&self, supervisor: &str, words: &[&str], flags: &[&str]) -> Output {
        let mut child = self
            .nus(supervisor)
            .args(words)
            .args(["--transport", "stdio", "--target", "/bin/sh"])
            .args(["--args-json", &self.args])
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads no input may have ended by now.
        let _ = child.stdin.take().unwrap().write_all(b"{}");
        child.wait_with_output().unwrap()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.kill_bridge();
    }
}

fn wait_for(file: &Path) {
    let since = Instant::now();
    while !file.exists() {
        assert!(since.elapsed() < Duration::from_secs(20), "no {file:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn printed(output: &Output) -> &str {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    std::str::from_utf8(&output.stdout).unwrap()
}

#[test]
fn a_running_bridge_serves_without_pitchfork() {
    let mut stage = Stage::new("rpc", COUNTER);
    stage.start_bridge();
    for expected in ["1\n", "2\n"] {
        let output = stage.call("pitchfork", &["rpc", "call"], &["--method", "count"]);
        assert_eq!(printed(&output), expected);
    }
}

#[test]
fn the_endpoint_of_a_killed_bridge_is_passed_over() {
    let mut stage = Stage::new("rpc", COUNTER);
    stage.start_bridge();
    stage.kill_bridge();
    assert!(stage.endpoint_file().exists());
    let count = ["--method", "count"];
    // Without Pitchfork, `nus` runs the upstream itself, in a session that ends with it.
    for _ in 0..2 {
        let output = stage.call("auto", &["rpc", "call"], &count);
        assert_eq!(printed(&output), "1\n");
    }
    let output = stage.call("pitchfork", &["rpc", "call"], &count);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`pitchfork supervisor status` is not running"),
        "{stderr}"
    );
}

#[test]
fn raw_output_is_the_resource_as_the_server_sent_it() {
    let mut stage = Stage::new("mcp", SHELF);
    let read = |stage: &Stage, supervisor: &str, flags: &[&str]| {
        let flags = [&["--uri", "book://a"], flags].concat();
        let output = stage.call(supervisor, &["mcp", "read-resource"], &flags);
        printed(&output).to_owned()
    };
    let sent = r#"{"contents":[{"uri":"book://a","text":"{\"title\":\"Ērgļi\\n\"}"}]}"#;
    assert_eq!(read(&stage, "inprocess", &["--raw"]), format!("{sent}\n"));
    let pretty = read(&stage, "inprocess", &[]);
    assert!(pretty.lines().count() > 1, "{pretty}");

    stage.start_bridge();
    assert_eq!(read(&stage, "pitchfork", &["--raw"]), format!("{sent}\n"));
    assert_eq!(read(&stage, "pitchfork", &[]), pretty);
    let [sent, pretty]: [Value; 2] =
        [sent, &pretty].map(|text| serde_json::from_str(text).unwrap());
    assert_eq!(sent, pretty);
}
