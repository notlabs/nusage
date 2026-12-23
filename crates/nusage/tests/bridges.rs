//! What a fresh `nus` does with a bridge that is already running, and without one.
#![cfg(unix)]

use std::io::Write as _;
use std::net::{Shutdown, TcpListener, TcpStream};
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
    connect_timeout: Option<&'static str>,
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
            connect_timeout: None,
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
            // Nothing listens there, so a request to a bridge that went by the proxy would fail.
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("NUSAGE_BRIDGE_DIR", self.dir.join("state"))
            .env_remove("NUSAGE_CONNECT_TIMEOUT")
            .envs(
                self.connect_timeout
                    .map(|limit| ("NUSAGE_CONNECT_TIMEOUT", limit)),
            );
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

    /// Stop the bridge without ending it, so that it accepts requests and never gets to them.
    fn suspend_bridge(&self) {
        let pid = self.bridge.as_ref().unwrap().id();
        let stop = Command::new("/bin/sh")
            .args(["-c", &format!("kill -STOP {pid}")])
            .status();
        assert!(stop.unwrap().success());
    }

    /// Run a client command against the upstream of this stage.
    fn call(&self, supervisor: &str, words: &[&str], flags: &[&str]) -> Output {
        self.call_within("30", supervisor, words, flags)
    }

    /// Run a client command that gives each JSON-RPC request up to `limit`.
    fn call_within(&self, limit: &str, supervisor: &str, words: &[&str], flags: &[&str]) -> Output {
        let mut child = self
            .nus(supervisor)
            .env("NUSAGE_REQUEST_TIMEOUT", limit)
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
fn a_bridge_that_hangs_is_given_up() {
    let mut stage = Stage::new("mcp", SHELF);
    stage.start_bridge();
    stage.suspend_bridge();
    let output = stage.call("auto", &["mcp", "read-resource"], &["--uri", "book://a"]);
    assert!(printed(&output).contains("book://a"));

    // A call that ran out of time may have run, so it fails, but the next one passes the bridge over.
    let mut stage = Stage::new("rpc", COUNTER);
    stage.start_bridge();
    stage.suspend_bridge();
    let count = ["--method", "count"];
    let output = stage.call_within("500ms", "auto", &["rpc", "call"], &count);
    assert!(!output.status.success(), "{output:?}");
    let output = stage.call("auto", &["rpc", "call"], &count);
    assert_eq!(printed(&output), "1\n");
}

/// A port that lets nobody in: its queue is full, and nothing takes connections out of it.
fn crowded_port() -> (TcpListener, Vec<TcpStream>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let port = runtime.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        socket.listen(1).unwrap().into_std().unwrap()
    });
    port.set_nonblocking(false).unwrap();
    let address = port.local_addr().unwrap();
    let mut queue = Vec::new();
    while let Ok(queued) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
        queue.push(queued);
        assert!(queue.len() < 100, "the queue has no end");
    }
    (port, queue)
}

/// Pass whatever comes to `port` on to `address`, and back.
fn relay(port: TcpListener, address: String) {
    for client in port.incoming().map_while(Result::ok) {
        let Ok(server) = TcpStream::connect(&address) else {
            continue;
        };
        let back = (server.try_clone().unwrap(), client.try_clone().unwrap());
        for (mut from, mut to) in [(client, server), back] {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Write);
            });
        }
    }
}

#[test]
fn a_bridge_that_is_slow_to_accept_gets_the_time_that_is_set() {
    let mut stage = Stage::new("rpc", COUNTER);
    stage.start_bridge();
    let file = stage.endpoint_file();
    let mut endpoint: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let url = endpoint["url"].as_str().unwrap();
    let bridge = url.strip_prefix("http://").unwrap().to_owned();
    let (port, queue) = crowded_port();
    endpoint["url"] = json!(format!("http://{}", port.local_addr().unwrap()));
    let count = |stage: &Stage| {
        // In place, so that the file stays private.
        std::fs::write(&file, endpoint.to_string()).unwrap();
        stage.call("pitchfork", &["rpc", "call"], &["--method", "count"])
    };

    let output = count(&stage);
    assert!(!output.status.success(), "{output:?}");

    std::thread::spawn(move || {
        // Longer than a bridge has by default.
        std::thread::sleep(Duration::from_millis(1200));
        drop(queue);
        relay(port, bridge);
    });
    stage.connect_timeout = Some("20s");
    assert_eq!(printed(&count(&stage)), "1\n");
}

#[test]
fn a_bridge_that_runs_without_pitchfork_is_listed_and_closed() {
    let mut stage = Stage::new("rpc", COUNTER);
    stage.start_bridge();
    let count = ["--method", "count"];
    for expected in ["1\n", "2\n"] {
        let output = stage.call("auto", &["rpc", "call"], &count);
        assert_eq!(printed(&output), expected);
    }
    let sessions = |stage: &Stage| -> Value {
        let output = stage
            .nus("auto")
            .args(["rpc", "sessions"])
            .output()
            .unwrap();
        serde_json::from_str(printed(&output)).unwrap()
    };
    let listed = sessions(&stage);
    let pid = stage.bridge.as_ref().unwrap().id();
    assert_eq!(listed[0]["pid"], json!(pid), "{listed}");
    assert_eq!(listed[0]["status"], "unsupervised", "{listed}");

    let close = |filter: &str| {
        let mut nus = stage.nus("auto");
        nus.args(["rpc", "close"]).args(["--filter", filter]);
        printed(&nus.output().unwrap()).to_owned()
    };
    assert_eq!(close("no such session"), "0\n");
    assert_eq!(close("/bin/sh"), "1\n");
    let ended = stage.bridge.take().unwrap().wait().unwrap();
    assert!(ended.success(), "{ended}");
    assert_eq!(sessions(&stage), json!([]));
    assert!(!stage.endpoint_file().exists());
}

#[test]
fn a_server_that_runs_for_one_notification_gets_to_act_on_it() {
    let slow = "/bin/sleep 0.3; read -r line; printf %s \"$line\" >got";
    let stage = Stage::new("rpc", slow);
    let output = stage.call("inprocess", &["rpc", "notify"], &["--method", "remember"]);
    assert_eq!(printed(&output), "");
    let got = std::fs::read_to_string(stage.dir.join("got")).unwrap();
    assert!(got.contains(r#""method":"remember""#), "{got}");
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
