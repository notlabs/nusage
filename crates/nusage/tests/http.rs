//! Generated clients against a server of the test's own, including what each wrapper sends and what it returns.
//! Nushell runs the module, so without `nu` on PATH the test is skipped, except in CI, where it fails.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// One request as the server saw it: the request line, the headers in lower case, the body.
#[derive(Debug)]
struct Seen {
    line: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A server answering `replies` in order, one connection each, and what it saw.
fn serve(replies: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<Seen>>) {
    serve_after(Duration::ZERO, replies)
}

fn serve_after(
    delay: Duration,
    replies: Vec<(u16, &'static str)>,
) -> (String, std::thread::JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut headers = Vec::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let (key, value) = header.split_once(':').unwrap();
                headers.push((key.to_lowercase(), value.trim().to_string()));
            }
            let length: usize = headers
                .iter()
                .find(|(key, _)| key == "content-length")
                .map(|(_, value)| value.parse().unwrap())
                .unwrap_or(0);
            let mut received = vec![0; length];
            reader.read_exact(&mut received).unwrap();
            seen.push(Seen {
                line: line.trim_end().to_string(),
                headers,
                body: String::from_utf8(received).unwrap(),
            });
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            std::thread::sleep(delay);
            reader.get_mut().write_all(response.as_bytes()).unwrap();
        }
        seen
    });
    (url, handle)
}

/// `code` run by `nu` with the petstore module in scope, pointed at `url`; the output, or `None` without a `nu` to run it.
fn run(url: &str, code: &str) -> Option<std::process::Output> {
    run_with(url, &[], code)
}

/// [`run`], with these variables as well.
fn run_with(url: &str, env: &[(&str, &str)], code: &str) -> Option<std::process::Output> {
    let script = format!(
        "use {} *\n{code}",
        nuon_string(&petstore().to_string_lossy())
    );
    Some(
        nu()?
            .arg(script)
            .env("PETSTORE_URL", url)
            .env("PETSTORE_TOKEN", "s3cret")
            .envs(env.iter().copied())
            .output()
            .unwrap(),
    )
}

fn nu() -> Option<Command> {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return None;
    }
    let mut command = Command::new("nu");
    command.args(["-n", "-c"]);
    Some(command)
}

fn petstore() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/http-petstore/expected/petstore.nu")
        .canonicalize()
        .unwrap()
}

fn nuon_string(text: &str) -> String {
    format!("{:?}", text)
}

/// A server that reads the head of one request on each connection, then leaves the connection to the next of `answers`.
fn answer(answers: Vec<fn(&mut TcpStream)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for answer in answers {
            let mut reader = BufReader::new(listener.accept().unwrap().0);
            let mut line = String::new();
            let mut length = 0;
            while reader.read_line(&mut line).unwrap() > 2 {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            // Closing with a part of the request unread resets the connection, and Windows then drops the answer.
            reader.read_exact(&mut vec![0; length]).unwrap();
            answer(reader.get_mut());
        }
    });
    url
}

/// The message `call` fails with, then the error as Nushell prints it, and how long the call takes, without the start of Nushell.
fn failure(url: &str, env: &[(&str, &str)], call: &str) -> Option<(String, Duration)> {
    let code = format!(
        "let started = date now; try {{ {call} }} catch {{|err| print ((date now) - $started | into int); print --stderr $err.msg $err.rendered; exit 1 }}"
    );
    let output = run_with(url, env, &code)?;
    let message = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{message}");
    let took = String::from_utf8(output.stdout).unwrap();
    Some((message, Duration::from_nanos(took.trim().parse().unwrap())))
}

const PET: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"id\": 7,\"name\": \"Kit\"}";

#[test]
fn a_request_that_gets_no_answer_fails_within_its_time_limit() {
    // Connections wait in the backlog: the server takes the request and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let code = "petstore show-pet-by-id 9";
    let Some((stderr, took)) = failure(&url, &[("PETSTORE_TIMEOUT", "1sec")], code) else {
        return;
    };
    assert!(
        stderr.contains(&format!(
            "GET {url}/pets/9 failed: no complete answer within 1sec; set $env.PETSTORE_TIMEOUT"
        )),
        "{stderr}"
    );
    assert!(took >= Duration::from_secs(1), "{took:?}");
    assert!(took < Duration::from_secs(20), "{took:?}");
}

#[test]
fn an_answer_that_does_not_end_is_an_error_and_not_a_short_body() {
    // The status arrives, and only the start of the body before the limit.
    let stalled = answer(vec![|stream| {
        stream.write_all(&PET[..PET.len() - 5]).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }]);
    let code = "petstore show-pet-by-id 7";
    let Some((stderr, _)) = failure(&stalled, &[("PETSTORE_TIMEOUT", "1sec")], code) else {
        return;
    };
    assert!(
        stderr.contains("no complete answer within 1sec"),
        "{stderr}"
    );
    // The server closes the connection in the middle of the body.
    let cut = answer(vec![|stream| {
        stream.write_all(&PET[..PET.len() - 5]).unwrap();
    }]);
    let (stderr, _) = failure(&cut, &[], code).unwrap();
    assert!(
        stderr.contains(&format!(
            "GET {cut}/pets/7 failed: the answer broke off after status 200"
        )),
        "{stderr}"
    );
}

#[test]
fn a_lost_connection_gives_its_reason() {
    let url = answer(vec![|_| {}]);
    let Some((stderr, _)) = failure(&url, &[], "petstore delete-pets-pet-id 7") else {
        return;
    };
    assert!(
        stderr.contains(&format!(
            "DELETE {url}/pets/7 failed: transport error (timeout, DNS failure, connection refused, etc.)"
        )),
        "{stderr}"
    );
}

#[test]
fn a_call_can_have_a_longer_time_limit_or_none() {
    let late: fn(&mut TcpStream) = |stream| {
        std::thread::sleep(Duration::from_millis(1500));
        stream.write_all(PET).unwrap();
    };
    let url = answer(vec![late, late, late]);
    let code = "
let none = with-env {PETSTORE_TIMEOUT: 0sec} { petstore show-pet-by-id 7 | get name }
let longer = with-env {PETSTORE_TIMEOUT: 5min} { petstore show-pet-by-id 7 | get name }
let limited = try { petstore show-pet-by-id 7 | get name } catch { 'gave up' }
[$none $longer $limited] | str join ' '
";
    let Some(output) = run_with(&url, &[("PETSTORE_TIMEOUT", "1sec")], code) else {
        return;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout.trim(), "Kit Kit gave up", "{stderr}");
}

#[test]
fn a_time_limit_that_is_no_duration_is_refused() {
    for limit in ["soon", "-1sec", "9999999999"] {
        let env = [("PETSTORE_TIMEOUT", limit)];
        let code = "petstore show-pet-by-id 7";
        let Some((stderr, _)) = failure("http://127.0.0.1:1", &env, code) else {
            return;
        };
        assert!(
            stderr.contains(&format!("$env.PETSTORE_TIMEOUT is `{limit}`")),
            "{stderr}"
        );
    }
}

/// A service that takes its token in the query, with a command for each method, `<method>`, and one that sends a body, `send-<method>`.
fn keyed(dir: &Path) -> String {
    let mut spec = "name \"keyed\"\nbin \"keyed\"\n".to_string();
    let mut http = "auth \"query\" name=\"api_key\"\n".to_string();
    for method in METHODS {
        spec += &format!("cmd \"{method}\" {{ flag \"--session <session>\"; }}\n");
        http += &format!(
            "cmd \"{method}\" method=\"{method}\" path=\"/pets\" {{ query \"session\" flag=\"session\"; }}\n"
        );
    }
    for method in ["delete", "post", "put", "patch"] {
        spec += &format!("cmd \"send-{method}\"\n");
        http += &format!(
            "cmd \"send-{method}\" method=\"{method}\" path=\"/pets\" {{ body \"application/json\"; }}\n"
        );
    }
    let (spec_file, http_file) = (dir.join("keyed.usage.kdl"), dir.join("keyed.http.kdl"));
    std::fs::write(&spec_file, spec).unwrap();
    std::fs::write(&http_file, http).unwrap();
    let module = dir.join("keyed.nu");
    let text = nusage::generate_with(&spec_file, Some(&module), &[], Some(&http_file)).unwrap();
    std::fs::write(&module, text).unwrap();
    format!("use {} *", nuon_string(&module.to_string_lossy()))
}

/// The same call with and without a declared error takes different paths through the generated module.
fn protocol_client(dir: &Path, protocol: &str, auth: &str, declared: bool) -> String {
    let (ext, mapping, matcher) = match protocol {
        "GraphQL" => (
            "graphql",
            r#"cmd "read" operation="query" field="item" { document "query { item }"; }"#,
            r#"graphql_code="MISSING""#,
        ),
        "JSON-RPC" => (
            "rpc",
            "transport \"http\"\ncmd \"read\" method=\"item\"",
            "rpc_code=-32001",
        ),
        _ => unreachable!(),
    };
    let spec = dir.join("items.usage.kdl");
    let sidecar = dir.join(format!("items.{ext}.kdl"));
    let module = dir.join("items.nu");
    std::fs::write(
        &spec,
        r#"name "items"
bin "items"
cmd "read" { output "json" framing="json" default=#true; }
"#,
    )
    .unwrap();
    std::fs::write(
        &sidecar,
        format!("auth \"{auth}\" name=\"key\"\n{mapping}\n"),
    )
    .unwrap();
    let mut overlays = Vec::new();
    if declared {
        let overlay = dir.join("items.overlay.kdl");
        std::fs::write(
            &overlay,
            format!("cmd \"read\" {{ nusage-error \"Missing\" {matcher}; }}\n"),
        )
        .unwrap();
        overlays.push(overlay);
    }
    let text = nusage::generate_with(&spec, Some(&module), &overlays, Some(&sidecar)).unwrap();
    std::fs::write(&module, text).unwrap();
    format!("use {} *", nuon_string(&module.to_string_lossy()))
}

#[test]
fn protocol_posts_send_credentials_but_never_print_them() {
    let dir = tempfile::tempdir().unwrap();
    for (protocol, success, error) in [
        (
            "GraphQL",
            r#"{"data":{"item":7}}"#,
            r#"{"errors":[{"message":"Denied","extensions":{"code":"DENIED"}}]}"#,
        ),
        (
            "JSON-RPC",
            r#"{"jsonrpc":"2.0","id":1,"result":7}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"Denied"}}"#,
        ),
    ] {
        for declared in [false, true] {
            for auth in ["query", "header"] {
                let Some(mut nu) = nu() else { return };
                let import = protocol_client(dir.path(), protocol, auth, declared);
                let case = format!("{protocol}, {auth}, declared={declared}");
                nu.arg(format!(
                    "{import}\ntry {{ items read | to json -r }} catch {{|err| print --stderr $err.msg $err.rendered; exit 1 }}"
                )).env("ITEMS_TOKEN", "s3cret");
                let (path, shown_path, sent_path) = match (auth, declared) {
                    ("query", false) => ("/api", "/api?key=***", "/api?key=s3cret"),
                    ("query", true) => (
                        "/api?page=s3cret#s3cret",
                        "/api?page=***&key=***",
                        "/api?page=s3cret&key=s3cret",
                    ),
                    _ => (
                        "/api?page=s3cret#s3cret",
                        "/api?page=***",
                        "/api?page=s3cret",
                    ),
                };
                let mut call = |base: &str, timeout: &str, ok: bool| {
                    let url = base.replace("http://", "http://login:s3cret@");
                    let output = nu
                        .env("ITEMS_URL", format!("{url}{path}"))
                        .env("ITEMS_TIMEOUT", timeout)
                        .output()
                        .unwrap();
                    let stdout = String::from_utf8(output.stdout).unwrap();
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    for secret in ["login", "s3cret"] {
                        assert!(
                            !stdout.contains(secret) && !stderr.contains(secret),
                            "{case}: {stdout} {stderr}"
                        );
                    }
                    assert_eq!(output.status.success(), ok, "{case}: {stdout} {stderr}");
                    if ok {
                        return stdout;
                    }
                    let shown = base.replace("http://", "http://***@");
                    assert!(
                        stderr.contains(&format!("{protocol} "))
                            && stderr.contains(&format!("{shown}{shown_path}")),
                        "{case}: {stderr}"
                    );
                    stderr
                };
                let (url, server) = serve(vec![(401, "Nope"), (200, error)]);
                let refused = call(&url, "2sec", false);
                assert!(refused.contains("answered 401\nNope"), "{case}: {refused}");
                let denied = call(&url, "2sec", false);
                assert!(denied.contains("Denied"), "{case}: {denied}");
                server.join().unwrap();

                // A closed port may refuse the connection or leave it waiting.
                let closed = call(&url, "100ms", false);
                assert!(
                    closed.contains("failed: transport error")
                        || closed.contains("failed: no complete answer within 100ms"),
                    "{case}: {closed}"
                );

                // The same server delay would exceed the short limit below.
                let (url, server) = serve_after(Duration::from_millis(200), vec![(200, success)]);
                let result = call(&url, "0sec", true);
                let expected = if declared {
                    r#"{"_tag":"Ok","value":7}"#
                } else {
                    "7"
                };
                assert_eq!(result.trim(), expected, "{case}");
                let requests = server.join().unwrap();
                assert_eq!(requests[0].line, format!("POST {sent_path} HTTP/1.1"));
                if auth == "header" {
                    assert_eq!(requests[0].header("key"), Some("s3cret"));
                }

                let lost = answer(vec![|_| {}]);
                let cut = answer(vec![|stream| {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{")
                        .unwrap();
                }]);
                for (base, reason) in [
                    ("http://localhost:bad", "failed: Unsupported input: "),
                    (&lost, "failed: transport error"),
                    (&cut, "failed: the answer broke off after status 200"),
                ] {
                    let message = call(base, "2sec", false);
                    assert!(message.contains(reason), "{case}: {message}");
                }
                let stalled = answer(vec![|_| std::thread::sleep(Duration::from_secs(2))]);
                let message = call(&stalled, "100ms", false);
                assert!(
                    message.contains(
                        "failed: no complete answer within 100ms; set $env.ITEMS_TIMEOUT"
                    ),
                    "{case}: {message}"
                );
            }
        }
    }
}

// Generated event commands delegate to the Rust client even when ordinary calls use Nu.
#[test]
fn rpc_wait_event_hides_credentials_on_refusal_and_disconnect() {
    let (url, server) = serve(vec![(401, "Nope")]);
    let lost = answer(vec![|_| {}]);
    for (base, reason) in [
        (&url, "answered 401 Unauthorized: Nope"),
        (&lost, "failed: error sending request"),
    ] {
        let host = base.strip_prefix("http://").unwrap();
        let target = format!("http://login:s3cret@{host}/rpc?key=s3cret#s3cret");
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .env("NUSAGE_SUPERVISOR", "inprocess")
            .args([
                "rpc",
                "wait-event",
                "--transport",
                "http",
                "--target",
                &target,
                "--method",
                "tick",
                "--timeout-ms",
                "200",
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        for text in [String::from_utf8_lossy(&out.stdout), stderr.clone()] {
            assert!(
                !text.contains("login") && !text.contains("s3cret"),
                "{text}"
            );
        }
        assert!(
            stderr.contains(&format!("POST http://***@{host}/rpc?key=*** {reason}")),
            "{stderr}"
        );
    }
    server.join().unwrap();
}

const METHODS: [&str; 8] = [
    "get", "delete", "post", "put", "patch", "head", "options", "trace",
];

#[test]
fn every_method_has_the_time_limit_and_its_error_names_no_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://ana:passw0rd@{address}/v1");
    let env = [
        ("KEYED_URL", &*url),
        ("KEYED_TOKEN", "t0ken"),
        ("KEYED_TIMEOUT", "200ms"),
    ];
    let calls = METHODS
        .map(|method| {
            let call = format!("keyed {method} --session s3ssion");
            (method, call, "session=***&api_key=***")
        })
        .into_iter()
        .chain(["delete", "post", "put", "patch"].map(|method| {
            let call = format!("{{name: s3ssion}} | keyed send-{method}");
            (method, call, "api_key=***")
        }));
    for (method, call, query) in calls {
        let Some((message, _)) = failure("", &env, &format!("{import}; {call}")) else {
            return;
        };
        let sent = method.to_uppercase();
        assert!(
            message.contains(&format!(
                "{sent} http://***@{address}/v1/pets?{query} failed: no complete answer within 200ms"
            )),
            "{call}: {message}"
        );
        for secret in ["t0ken", "passw0rd", "s3ssion"] {
            assert!(!message.contains(secret), "{call}: {message}");
        }
    }
}

#[test]
fn a_url_that_nushell_refuses_is_named_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    for (url, shown) in [
        ("http://localhost:notaport", "http://localhost:notaport"),
        ("http://ana:pass/w0rd@localhost", "http://***@localhost"),
        ("ana:passw0rd@localhost:notaport", "***@localhost:notaport"),
    ] {
        let env = [("KEYED_URL", url), ("KEYED_TOKEN", "t0ken")];
        let Some((message, _)) = failure("", &env, &format!("{import}; keyed get")) else {
            return;
        };
        assert!(
            message.contains(&format!(
                "GET {shown}/pets?api_key=*** failed: Unsupported input: "
            )),
            "{message}"
        );
        for secret in ["t0ken", "w0rd"] {
            assert!(!message.contains(secret), "{message}");
        }
    }
}

#[test]
fn the_error_of_a_refused_request_names_no_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    let address = answer(vec![|stream| {
        stream
            .write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nNope",
            )
            .unwrap();
    }]);
    let url = address.replace("http://", "http://ana:passw0rd@");
    let env = [("KEYED_URL", &*url), ("KEYED_TOKEN", "t0ken")];
    let code = format!("{import}; keyed get --session s3ssion");
    let Some((message, _)) = failure("", &env, &code) else {
        return;
    };
    let shown = address.replace("http://", "http://***@");
    assert!(
        message.contains(&format!(
            "GET {shown}/pets?session=***&api_key=*** answered 403\nNope\n"
        )),
        "{message}"
    );
    for secret in ["t0ken", "passw0rd", "s3ssion"] {
        assert!(!message.contains(secret), "{message}");
    }
}

#[test]
fn an_error_names_the_query_parameters_and_hides_every_value() {
    for (flags, sent, shown) in [
        (
            r#"--limit 25 --tags ["a&limit=b" "c=***d" "é f"]"#,
            "?limit=25&tags=a%26limit%3Db&tags=c%3D***d&tags=%C3%A9+f",
            "?limit=***&tags=***&tags=***&tags=***",
        ),
        (r#"--tags [""]"#, "?tags=", "?tags=***"),
        ("", "", ""),
        // Nushell sends the `?` of a query that an empty list leaves empty.
        ("--tags []", "?", ""),
    ] {
        let (url, server) = serve(vec![(404, "Nope")]);
        let call = format!("petstore list-pets {flags}");
        let Some((message, _)) = failure(&url, &[], &call) else {
            return;
        };
        let seen = server.join().unwrap();
        assert_eq!(seen[0].line, format!("GET /pets{sent} HTTP/1.1"));
        assert!(
            message.contains(&format!("GET {url}/pets{shown} answered 404\nNope\n")),
            "{call}: {message}"
        );
    }
}

#[test]
fn an_error_hides_what_the_base_url_and_the_path_may_hold() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    for (base, shown) in [
        (
            "http://localhost:port/v1?base=Secret",
            "http://localhost:port/v1?base=***&api_key=***",
        ),
        (
            "http://localhost:port/v1?Secret",
            "http://localhost:port/v1?***&api_key=***",
        ),
        ("http://localhost:port/v1?base=Sec@Secret", "http://***"),
        (
            "http://localhost:port/v1#Secret",
            "http://localhost:port/v1",
        ),
        (
            "http://usr:Pass\nSecret@localhost:port",
            "http://***@localhost:port/pets?session=***&api_key=***",
        ),
        ("http://usr:Pa?Secret@localhost:port", "http://***"),
    ] {
        let env = [("KEYED_URL", base), ("KEYED_TOKEN", "Secret")];
        let call = format!("{import}; keyed get --session Secret");
        let Some((message, _)) = failure("", &env, &call) else {
            return;
        };
        assert!(
            message.contains(&format!("GET {shown} failed: ")),
            "{base}: {message}"
        );
        for secret in ["Secret", "usr", "Pa"] {
            assert!(!message.contains(secret), "{base}: {message}");
        }
    }
    // A path can have a query of its own, or an `@`.
    let code = format!(
        "source {}
['/pets?filter=Secret' '/users/@me?limit=Secret'] | each {{|path| $\"http://ana:Secret@host($path)\" | nus shown-url http://ana:Secret@host }} | to nuon",
        nuon_string(&petstore().to_string_lossy())
    );
    let output = run_with("", &[], &code).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        r#"["http://***@host/pets?filter=***", "http://***@host/users/@me?limit=***"]"#,
        "{stderr}"
    );
}

/// curl takes brackets in a URL for a pattern, and what it prints can hold the whole request.
#[test]
fn a_trace_request_takes_brackets_in_its_url_and_shows_nothing_that_curl_prints() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    std::fs::write(dir.path().join(".curlrc"), "verbose\nstderr = \"-\"\n").unwrap();
    let address = answer(vec![
        |stream| {
            stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\nConnection: close\r\n\r\nNope",
                )
                .unwrap();
        },
        |_| {},
    ]);
    let url = address.replace("http://", "http://ana:passw0rd@") + "/v[beta]";
    let home = dir.path().to_string_lossy();
    let env = [
        ("KEYED_URL", &*url),
        ("KEYED_TOKEN", "t0ken"),
        ("CURL_HOME", &*home),
    ];
    let code = format!("{import}; keyed trace --session s3ssion");
    let shown = address.replace("http://", "http://***@");
    for outcome in [
        "answered 403\nNope\n",
        "failed: curl ended with exit code 52",
    ] {
        let Some((message, _)) = failure("", &env, &code) else {
            return;
        };
        assert!(
            message.contains(&format!(
                "TRACE {shown}/v[beta]/pets?session=***&api_key=*** {outcome}"
            )),
            "{message}"
        );
        for secret in ["t0ken", "passw0rd", "s3ssion"] {
            assert!(!message.contains(secret), "{message}");
        }
    }
}

/// Nushell asks for a compressed body, and finds none where the server names the encoding but the answer has no body.
#[test]
fn an_answer_without_a_body_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let import = keyed(dir.path());
    let url = answer(vec![
        |stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 20\r\nConnection: close\r\n\r\n")
                .unwrap();
        },
        |stream| {
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n")
                .unwrap();
        },
        |stream| {
            stream
                .write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n")
                .unwrap();
        },
    ]);
    let code = format!("{import}; [(keyed head) (keyed delete) (keyed get)] | to nuon");
    let Some(output) = run_with("", &[("KEYED_URL", &url)], &code) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), r#"["", "", ""]"#, "{stderr}");
}

#[test]
fn the_time_limit_is_a_duration_or_seconds() {
    let module = petstore();
    let code = format!(
        "source {}
let given = [null, '', 45, ' 45 ', 1.5, '1e2', '2min', 1min, 0, '0sec']
$given | each --keep-empty {{|limit| with-env {{PETSTORE_TIMEOUT: $limit}} {{ nus timeout petstore }} }} | to nuon",
        nuon_string(&module.to_string_lossy())
    );
    let Some(output) = run_with("", &[], &code) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let limits = "[30sec, 30sec, 45sec, 45sec, 1500ms, 100sec, 2min, 1min, null, null]";
    let read = |text: &str| nuon::from_nuon(text, None).unwrap();
    assert_eq!(read(&stdout), read(limits), "{stderr}");
}

#[test]
fn the_wrappers_send_what_the_mapping_says_and_return_typed_values() {
    let (url, server) = serve(vec![
        (
            200,
            r#"[{"id": 1, "name": "Rex", "born": "2024-01-02T03:04:05Z"}, {"id": 2, "name": "Tom", "tag": "cat", "owner": {"name": "Ana"}}]"#,
        ),
        (200, r#"{"id": 3, "name": "Rex", "tag": "dog"}"#),
        (200, r#"{"id": 7, "name": "Kit", "owner": null}"#),
        (200, ""),
    ]);
    let code = r#"
let pets = petstore list-pets --limit 2 --tags [a b] --x-request-id 7
let created = {name: Rex, tag: dog} | petstore create-pets
let kit = petstore show-pet-by-id 7
let gone = petstore delete-pets-pet-id 7 --force
{
    pets: $pets,
    born: ($pets | first | get born | describe),
    created: $created,
    kit: $kit,
    gone: $gone,
    where: (petstore),
} | to nuon
"#;
    let Some(output) = run(&url, code) else {
        return;
    };
    let seen = server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = nuon::from_nuon(&stdout, None).unwrap();
    let field = |name: &str| value.get_data_by_key(name).unwrap();
    // The query from the flags, a list repeated, the header from its flag, the token as
    // the bearer.
    assert_eq!(seen[0].line, "GET /pets?limit=2&tags=a&tags=b HTTP/1.1");
    assert_eq!(seen[0].header("x-request-id"), Some("7"));
    assert_eq!(seen[0].header("authorization"), Some("Bearer s3cret"));
    // The body as JSON, from the input.
    assert_eq!(seen[1].line, "POST /pets HTTP/1.1");
    assert!(
        seen[1]
            .header("content-type")
            .is_some_and(|media| media.starts_with("application/json")),
        "{:?}",
        seen[1].headers
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&seen[1].body).unwrap(),
        serde_json::json!({"name": "Rex", "tag": "dog"})
    );
    // The path parameter in the path, and the switch in the query.
    assert_eq!(seen[2].line, "GET /pets/7 HTTP/1.1");
    assert_eq!(seen[3].line, "DELETE /pets/7?force=true HTTP/1.1");
    // Typed: the absent properties filled, the date a datetime.
    assert_eq!(field("born").coerce_string().unwrap(), "datetime");
    let pets = field("pets").into_list().unwrap();
    assert_eq!(pets.len(), 2);
    assert_eq!(
        pets[1]
            .get_data_by_key("owner")
            .unwrap()
            .get_data_by_key("pets")
            .unwrap(),
        nu_protocol::Value::test_nothing()
    );
    // The pet created, decoded by its schema: the body went as the input and the response
    // came back typed, with the absent properties filled.
    let created = field("created");
    assert_eq!(
        created.get_data_by_key("id").unwrap(),
        nu_protocol::Value::test_int(3)
    );
    assert_eq!(
        created.get_data_by_key("born").unwrap(),
        nu_protocol::Value::test_nothing()
    );
    assert_eq!(
        field("kit")
            .get_data_by_key("name")
            .unwrap()
            .coerce_string()
            .unwrap(),
        "Kit"
    );
    assert_eq!(field("gone").coerce_string().unwrap(), "");
    assert_eq!(field("where").coerce_string().unwrap(), url);
}

#[test]
fn a_response_that_is_not_a_success_is_an_error_naming_the_status() {
    let (url, server) = serve(vec![(404, r#"{"code": 404, "message": "no such pet"}"#)]);
    let Some(output) = run(&url, "petstore show-pet-by-id 9") else {
        return;
    };
    server.join().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("GET")
            && stderr.contains("/pets/9 answered 404")
            && stderr.contains("no such pet"),
        "{stderr}"
    );
}

#[test]
fn http_wrapper_supports_head_options_binary_path_encoding_and_explicit_false() {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let dir = std::env::temp_dir().join(format!("nusage-http-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let spec_path = dir.join("files.usage.kdl");
    let http_path = dir.join("files.http.kdl");
    std::fs::write(
        &spec_path,
        r#"name "files"
bin "files"
about "File API"
cmd "ping" {
    arg "<slug>"
}
cmd "opts"
cmd "download" {
    arg "<key>"
    output "binary" media_type="application/octet-stream" default=#true
}
cmd "search" {
    flag (bool)"--active <active>"
    flag "--verbose"
    flag "--color" negate="--no-color"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &http_path,
        r#"base "http://127.0.0.1:1"
cmd "ping" method="head" path="/ping/{slug}" {
    path "slug" arg="slug"
}
cmd "opts" method="options" path="/items"
cmd "download" method="get" path="/files/{key}" {
    path "key" arg="key"
}
cmd "search" method="get" path="/search" {
    query "active" flag="active"
    query "verbose" flag="verbose"
    query "color" flag="color"
}
"#,
    )
    .unwrap();

    let mod_path = dir.join("files.nu");
    let generated =
        nusage::generate_with(&spec_path, Some(&mod_path), &[], Some(&http_path)).unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    let raw_bytes: Vec<u8> = vec![0x00, 0x01, 0xfe, 0xff, 0x42];
    let raw_clone = raw_bytes.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for idx in 0..5 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                if hdr.trim_end().is_empty() {
                    break;
                }
            }
            seen.push(line.trim_end().to_string());
            let sock = reader.get_mut();
            match idx {
                0 => {
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                }
                1 => {
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nAllow: GET, OPTIONS\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .unwrap();
                }
                2 => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        raw_clone.len()
                    );
                    sock.write_all(hdr.as_bytes()).unwrap();
                    sock.write_all(&raw_clone).unwrap();
                }
                _ => {
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .unwrap();
                }
            }
        }
        seen
    });

    let script = format!(
        r#"use {mod_lit} *
let head_res = (files ping "a/b c")
let opt_res = (files opts)
let bin_res = (files download "dir/file.bin")
let s1 = (files search --active false)
let s2 = (files search --no-color)
{{
    opt: $opt_res,
    bin_type: ($bin_res | describe),
    bin_hex: ($bin_res | encode hex),
    s1: $s1,
    s2: $s2,
}} | to json -r
"#,
        mod_lit = nuon_string(&mod_path.to_string_lossy())
    );

    let output = Command::new("nu")
        .args(["-n", "-c", &script])
        .env("FILES_URL", &url)
        .output()
        .unwrap();
    let seen = server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(seen[0], "HEAD /ping/a%2Fb%20c HTTP/1.1");
    assert_eq!(seen[1], "OPTIONS /items HTTP/1.1");
    assert_eq!(seen[2], "GET /files/dir%2Ffile%2Ebin HTTP/1.1");
    assert_eq!(seen[3], "GET /search?active=false HTTP/1.1");
    assert_eq!(seen[4], "GET /search?color=false HTTP/1.1");

    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["opt"], serde_json::json!("ok"));
    assert_eq!(parsed["bin_type"], serde_json::json!("binary"));
    assert_eq!(parsed["bin_hex"], serde_json::json!("0001FEFF42"));
}

fn library(dir: &Path, security: serde_json::Value) {
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../openapi-usage/tests/logins.json")).unwrap();
    doc["security"] = security;
    generate_library(dir, &doc, &[]);
}

fn generate_library(dir: &Path, doc: &serde_json::Value, auth: &[&str]) {
    std::fs::write(dir.join("api.json"), doc.to_string()).unwrap();
    let nus = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nus"));
        cmd.current_dir(dir);
        cmd
    };
    for cmd in [
        nus()
            .args(["extract", "openapi", "api.json", "-o", "."])
            .args(auth),
        nus().args([
            "generate",
            "library.usage.kdl",
            "--http",
            "library.http.kdl",
            "--overlay",
            "library.overlay.kdl",
            "-o",
            "library.nu",
        ]),
    ] {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn openapi_194_repeated_auth_is_one_login_and_respects_public_operations() {
    let Some(mut client) = nu() else { return };
    let dir = tempfile::tempdir().unwrap();
    let doc = serde_json::json!({
        "openapi":"3.1.0", "info":{"title":"Library"}, "paths":{
            "/read":{"get":{"operationId":"read"}},
            "/about":{"get":{"operationId":"about","security":[]}}
        }
    });
    generate_library(
        dir.path(),
        &doc,
        &["--auth", "query:ticket", "--auth", "basic"],
    );
    let (url, server) = serve(vec![(200, "{}"); 3]);
    let output = client.current_dir(dir.path())
        .env("LIBRARY_URL", url)
        .env("LIBRARY_TOKEN", "s3cret")
        .env("LIBRARY_USER", "reader")
        .env_remove("LIBRARY_PASSWORD")
        .arg("use library.nu *; library read; $env.LIBRARY_PASSWORD = 'pass'; library read; library about")
        .output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let seen = server.join().unwrap();
    assert_eq!(seen[0].line, "GET /read?ticket=s3cret HTTP/1.1");
    assert_eq!(seen[0].header("authorization"), Some("Basic cmVhZGVyOg=="));
    assert_eq!(seen[1].line, "GET /read?ticket=s3cret HTTP/1.1");
    assert_eq!(
        seen[1].header("authorization"),
        Some("Basic cmVhZGVyOnBhc3M=")
    );
    assert_eq!(seen[2].line, "GET /about HTTP/1.1");
    assert_eq!(seen[2].header("authorization"), None);
}

#[test]
fn openapi_194_legacy_authorization_uses_available_credentials() {
    let Some(mut client) = nu() else { return };
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("library.usage.kdl");
    let mapping = dir.path().join("library.http.kdl");
    std::fs::write(&spec, "bin \"library\"\ncmd \"read\"\n").unwrap();
    std::fs::write(
        &mapping,
        "auth \"bearer\"\nauth \"basic\"\ncmd \"read\" method=\"get\" path=\"/read\"\n",
    )
    .unwrap();
    let module = nusage::generate_with(&spec, None, &[], Some(&mapping)).unwrap();
    std::fs::write(dir.path().join("library.nu"), module).unwrap();
    let (url, server) = serve(vec![(200, "{}"); 3]);
    let out = client.current_dir(dir.path()).env("LIBRARY_URL",url)
        .env_remove("LIBRARY_USER").env_remove("LIBRARY_PASSWORD").env_remove("LIBRARY_TOKEN")
        .arg("use library.nu *; with-env {LIBRARY_USER: reader} { library read }; $env.LIBRARY_TOKEN = 's3cret'; library read; $env.LIBRARY_USER = 'reader'; $env.LIBRARY_PASSWORD = 'pass'; library read")
        .output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let seen = server.join().unwrap();
    assert_eq!(seen[0].header("authorization"), Some("Basic cmVhZGVyOg=="));
    for request in &seen[1..] {
        assert_eq!(request.header("authorization"), Some("Bearer s3cret"));
    }
}

#[test]
fn openapi_194_typed_error_data_is_never_redacted() {
    let Some(mut client) = nu() else { return };
    let dir = tempfile::tempdir().unwrap();
    let doc = serde_json::json!({"openapi":"3.1.0", "info":{"title":"Library"}, "paths":{
        "/read":{"get":{"operationId":"read", "responses":{"401":{"content":{
            "application/json":{"schema":{"type":"object","properties":{"user":{"type":"string"}}}}
        }}}}}
    }});
    let out = openapi_usage::transform(
        &doc,
        &openapi_usage::Options {
            typed_errors: true,
            auths: vec!["basic".into()],
            ..Default::default()
        },
    )
    .unwrap();
    out.write_to(dir.path()).unwrap();
    let module = nusage::generate_with(
        &dir.path().join("library.usage.kdl"),
        None,
        &[dir.path().join("library.errors.overlay.kdl")],
        Some(&dir.path().join("library.http.kdl")),
    )
    .unwrap();
    std::fs::write(dir.path().join("library.nu"), module).unwrap();
    let (url, server) = serve(vec![
        (401, r#"{"user":"admin"}"#),
        (403, "admin: pass YWRtaW46cGFzcw== cGFzcw=="),
    ]);
    let output = client
        .current_dir(dir.path())
        .env("LIBRARY_URL", url)
        .env("LIBRARY_USER", "admin")
        .env("LIBRARY_PASSWORD", "s")
        .arg("use library.nu *; library read | get error.data.user")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "admin");
    let out = client.env("LIBRARY_PASSWORD", "pass").output().unwrap();
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && message.contains("403") && message.contains("admin: *** *** ***"),
        "{message}"
    );
    server.join().unwrap();
}

#[test]
fn openapi_194_only_the_selected_operation_sends_its_login() {
    use serde_json::json;
    if nu().is_none() {
        return;
    }
    for (security, inherited) in [(json!([]), None), (json!([{"key": []}]), Some("s3cret"))] {
        let dir = tempfile::tempdir().unwrap();
        library(dir.path(), security);
        for token in [None, Some("s3cret")] {
            let (url, server) = serve(vec![(200, "{}"); 4]);
            let mut client = nu().unwrap();
            client
                .current_dir(dir.path())
                .env("LIBRARY_URL", url)
                .env_remove("LIBRARY_TOKEN");
            if let Some(value) = token {
                client.env("LIBRARY_TOKEN", value);
            }
            let output = client.arg("use library.nu *; library catalog; library search; library read; library about").output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(!String::from_utf8_lossy(&output.stderr).contains("s3cret"));
            let seen = server.join().unwrap();
            for (i, request) in seen.iter().enumerate() {
                assert_eq!(
                    request.header("authorization"),
                    if i == 1 {
                        token.map(|_| "Bearer s3cret")
                    } else {
                        None
                    }
                );
                assert_eq!(
                    request.header("x-key"),
                    match i {
                        0 => inherited.and(token),
                        2 => token,
                        _ => None,
                    }
                );
                assert_eq!(
                    request.line.contains("?ticket=s3cret"),
                    i == 2 && token.is_some()
                );
            }
        }
    }
}

#[test]
fn fetched_openapi_servers_are_relative_to_the_document_without_its_credentials() {
    for (body, expected) in [
        (
            r#"{"openapi":"3.1.0","info":{"title":"demo"},"servers":[{"url":"v3"}],"paths":{"/x":{"get":{}}}}"#,
            "/docs/v3",
        ),
        (
            r#"{"openapi":"3.1.0","info":{"title":"demo"},"paths":{"/x":{"get":{}}}}"#,
            "/",
        ),
    ] {
        let (url, server) = serve(vec![(200, body)]);
        let args = openapi_usage::CliArgs {
            url: Some(format!(
                "{}/docs/spec.json?key=s3cret#hidden",
                url.replace("://", "://login:pass@")
            )),
            ..Default::default()
        };
        let out = openapi_usage::extract_from_args(&args).unwrap();
        assert!(
            out.http.contains(&format!(r#"base "{url}{expected}""#)),
            "{}",
            out.http
        );
        server.join().unwrap();
    }
}

#[test]
fn refused_graphql_introspection_hides_credentials_that_the_server_repeats() {
    let (url, server) = serve(vec![(
        200,
        r#"{"data":null,"errors":[{"message":"no introspection for s3cret"}]}"#,
    )]);
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args(["extract", "graphql", "--url", &url])
        .args(["--header", "Authorization: Bearer s3cret"])
        .output()
        .unwrap();
    server.join().unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{message}");
    assert!(message.contains("no introspection for ***"), "{message}");
}

#[test]
fn extract_fetch_errors_hide_query_and_header_credentials() {
    for protocol in ["openapi", "openrpc", "graphql"] {
        let (url, server) = serve(vec![(
            401,
            "Unknown ticket: s3cret s3%63ret Basic bG9naW46cGFzcw== key-value. Send application/json or */*",
        )]);
        let output = Command::new(env!("CARGO_BIN_EXE_nus"))
            .args([
                "extract",
                protocol,
                "--url",
                &format!(
                    "{}/api?key=s3%63ret#hidden",
                    url.replace("://", "://login:pass@")
                ),
                "--header",
                "X-Key: key-value",
            ])
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && message.contains("401"),
            "{message}"
        );
        for secret in ["s3cret", "s3%63ret", "bG9naW46cGFzcw==", "key-value"] {
            assert!(!message.contains(secret), "{message}");
        }
        assert!(message.contains(&format!("{url}/api")) && message.contains("Unknown ticket"));
        assert!(
            message.contains("Send application/json or */*"),
            "{message}"
        );
        assert!(!message.contains("login:pass") && !message.contains("hidden"));
        let seen = server.join().unwrap();
        assert_eq!(seen[0].header("x-key"), Some("key-value"));
        assert_eq!(
            seen[0].header("authorization"),
            Some("Basic bG9naW46cGFzcw==")
        );
    }
}

#[test]
fn openapi_194_hides_a_login_repeated_by_the_server() {
    let Some(mut client) = nu() else { return };
    let dir = tempfile::tempdir().unwrap();
    library(dir.path(), serde_json::json!([]));
    let (url, server) = serve(vec![(401, "Unknown ticket: s3cret czNjcmV0")]);
    let output = client
        .current_dir(dir.path())
        .env("LIBRARY_URL", url)
        .env("LIBRARY_TOKEN", "s3cret")
        .arg("use library.nu *; library read")
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && message.contains("401"),
        "{message}"
    );
    assert!(message.contains("Unknown ticket: *** ***"), "{message}");
    assert!(
        !message.contains("s3cret") && !message.contains("czNjcmV0"),
        "{message}"
    );
    assert_eq!(server.join().unwrap()[0].header("x-key"), Some("s3cret"));
}

#[test]
fn openapi_194_missing_overlay_is_optional_but_invalid_or_unreadable_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    library(dir.path(), serde_json::json!([]));
    std::fs::write(
        dir.path().join("call.nu"),
        "#!/usr/bin/env nus\nlibrary read\n",
    )
    .unwrap();
    let overlay = dir.path().join("library.overlay.kdl");
    let check = |absent: bool| {
        for args in [
            &[
                "generate",
                "--http",
                "library.http.kdl",
                "library.usage.kdl",
            ][..],
            &[
                "explain",
                "--http",
                "library.http.kdl",
                "library.usage.kdl",
                "--",
                "read",
            ],
            &[
                "plan",
                "--context-json",
                r#"{"usage_specs":[]}"#,
                "--tool",
                "library",
                "--spec",
                "library.usage.kdl",
                "call.nu",
            ],
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_nus"))
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.success(), absent, "{args:?} {stderr}");
            assert!(
                absent || stderr.contains("library.overlay.kdl"),
                "{args:?} {stderr}"
            );
        }
    };
    std::fs::remove_file(&overlay).unwrap();
    check(true);
    std::fs::write(&overlay, "cmd {").unwrap();
    check(false);
    std::fs::remove_file(&overlay).unwrap();
    std::fs::create_dir(&overlay).unwrap();
    check(false);
}

#[test]
fn openapi_194_plan_and_explain_follow_the_request() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    library(dir.path(), json!([{"key": []}]));
    let report = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_nus"))
            .current_dir(dir.path())
            .env("LIBRARY_TOKEN", "s3cret")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        for bytes in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("s3cret"));
        }
        serde_json::from_slice(&out.stdout).unwrap()
    };
    for (op, auths, required) in [
        ("catalog", json!([{"header":"X-Key"}]), true),
        ("search", json!(["bearer"]), false),
        (
            "read",
            json!([{"header":"X-Key"}, {"query":"ticket"}]),
            true,
        ),
        ("about", json!(null), false),
    ] {
        let explain = report(&[
            "explain",
            "--http",
            "library.http.kdl",
            "library.usage.kdl",
            "--",
            op,
        ]);
        assert_eq!(explain["wire"]["auths"], auths, "{op}");
        std::fs::write(
            dir.path().join("call.nu"),
            format!("#!/usr/bin/env nus\nlibrary {op}\n"),
        )
        .unwrap();
        let plan = report(&[
            "plan",
            "--context-json",
            r#"{"usage_specs":[]}"#,
            "--tool",
            "library",
            "--spec",
            "library.usage.kdl",
            "call.nu",
        ]);
        for requirements in [
            &explain["requirements"],
            &plan["analysis"]["still_requires"],
        ] {
            let vars: Vec<_> = requirements
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry["env"].as_str())
                .collect();
            assert_eq!(
                vars,
                if required {
                    vec!["LIBRARY_TOKEN"]
                } else {
                    vec![]
                },
                "{op}: {requirements}"
            );
        }
    }
}

#[test]
fn extracted_openapi_boolean_params_send_explicit_false() {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }

    let doc = serde_json::json!({
        "openapi": "3.1.0",
        "info": { "title": "Flags API", "version": "1.0.0" },
        "paths": {
            "/items": {
                "get": {
                    "operationId": "listItems",
                    "parameters": [
                        {
                            "name": "active",
                            "in": "query",
                            "schema": { "type": "boolean" }
                        },
                        {
                            "name": "X-Debug",
                            "in": "header",
                            "schema": { "type": "boolean" }
                        }
                    ],
                    "responses": {
                        "200": { "description": "OK" }
                    }
                }
            }
        }
    });

    let transformed = openapi_usage::transform(&doc, &openapi_usage::Options::default()).unwrap();
    assert!(
        transformed.spec.contains(r#"arg (bool)"<ACTIVE>""#),
        "{}",
        transformed.spec
    );

    let dir = std::env::temp_dir().join(format!("nusage-openapi-bool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("flags.usage.kdl");
    let http_path = dir.join("flags.http.kdl");
    let mod_path = dir.join("flags.nu");
    std::fs::write(&spec_path, &transformed.spec).unwrap();
    std::fs::write(&http_path, &transformed.http).unwrap();
    let generated =
        nusage::generate_with(&spec_path, Some(&mod_path), &[], Some(&http_path)).unwrap();
    std::fs::write(&mod_path, &generated).unwrap();

    let (url, server) = serve(vec![(200, "ok"), (200, "ok")]);
    let script = format!(
        r#"use {mod_lit} *
let a = (flags-api list-items --active false --x-debug false)
let b = (flags-api list-items --active true)
[$a $b] | to json -r
"#,
        mod_lit = nuon_string(&mod_path.to_string_lossy())
    );
    let output = Command::new("nu")
        .args(["-n", "-c", &script])
        .env("FLAGS_API_URL", &url)
        .output()
        .unwrap();
    let seen = server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(seen[0].line, "GET /items?active=false HTTP/1.1");
    assert_eq!(seen[0].header("x-debug"), Some("false"));
    assert_eq!(seen[1].line, "GET /items?active=true HTTP/1.1");
    assert_eq!(seen[1].header("x-debug"), None);
}

#[test]
fn cookie_parameters_serialize_into_cookie_header_end_to_end() {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return;
    }
    let dir = std::env::temp_dir().join(format!("nusage-http-cookie-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spec = dir.join("sess.usage.kdl");
    let http = dir.join("sess.http.kdl");
    let module = dir.join("sess.nu");
    std::fs::write(
        &spec,
        r#"name "sess"
bin "sess"
cmd "me" {
    flag "--session <session>"
    flag "--theme <theme>"
}
"#,
    )
    .unwrap();
    std::fs::write(
        &http,
        r#"base "http://127.0.0.1:0"
cmd "me" method="get" path="/me" {
    cookie "session" flag="session"
    cookie "theme" flag="theme"
}
"#,
    )
    .unwrap();
    let generated = nusage::generate_with(&spec, Some(&module), &[], Some(&http)).unwrap();
    assert!(generated.contains("cookies:"), "{generated}");
    std::fs::write(&module, &generated).unwrap();

    let (url, server) = serve(vec![(200, r#"{"ok":true}"#)]);
    let script = format!(
        "use {} *\nsess me --session abc123 --theme dark",
        nuon_string(&module.to_string_lossy())
    );
    let output = Command::new("nu")
        .args(["-n", "-c", &script])
        .env("SESS_URL", &url)
        .output()
        .unwrap();
    let seen = server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(seen[0].line, "GET /me HTTP/1.1");
    assert_eq!(seen[0].header("cookie"), Some("session=abc123; theme=dark"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The module for an OpenAPI document, named `example`, and the import that brings its commands into scope.
fn example(dir: &Path, doc: &serde_json::Value) -> (String, String) {
    let options = openapi_usage::Options {
        name: Some("example".into()),
        ..Default::default()
    };
    let transformed = openapi_usage::transform(doc, &options).unwrap();
    transformed.write_to(dir).unwrap();
    let module = dir.join("example.nu");
    let text = nusage::generate_with(
        &dir.join("example.usage.kdl"),
        Some(&module),
        &[],
        Some(&dir.join("example.http.kdl")),
    )
    .unwrap();
    std::fs::write(&module, &text).unwrap();
    let import = format!("use {} *", nuon_string(&module.to_string_lossy()));
    (text, import)
}

/// A document with one operation, `patchPlain`, whose body has this content.
fn patch_plain(content: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "openapi": "3.0.3",
        "info": { "title": "Example", "version": "1.0.0" },
        "paths": { "/plain/{id}": { "patch": {
            "operationId": "patchPlain",
            "summary": "Change a plain",
            "parameters": [
                { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
            ],
            "requestBody": { "content": content },
            "responses": { "200": { "description": "ok" } }
        } } }
    })
}

fn json_body(schema: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "application/json": { "schema": schema } })
}

/// `code` run by the `nu` on PATH, which itself has an empty PATH, so there is no `nus`, and no plugin.
fn run_alone(url: &str, code: &str) -> Option<std::process::Output> {
    let found = run_with("", &[], "$nu.current-exe")?;
    let nu = String::from_utf8(found.stdout).unwrap();
    let output = Command::new(nu.trim())
        .args(["-n", "-c", code])
        .env("PATH", "")
        .env("EXAMPLE_URL", url)
        .output()
        .unwrap();
    Some(output)
}

#[test]
fn a_body_that_its_schema_refuses_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (_, import) = example(
        dir.path(),
        &patch_plain(json_body(serde_json::json!({
            "type": "object",
            "properties": {
                "disabled": { "type": "string", "enum": ["no", "yes"] },
                "password": { "type": "string", "minLength": 12 },
                "owner": {
                    "type": "object",
                    "required": ["id"],
                    "additionalProperties": false,
                    "properties": { "id": { "type": "integer" } }
                },
                "rules": { "type": "array", "items": {
                    "type": "object",
                    "properties": { "port": { "type": "integer", "nullable": true, "maximum": 65535 } }
                } }
            }
        }))),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    for (body, says) in [
        (
            "{disabled: s3cret}",
            r#"`disabled` must be one of "no", "yes""#,
        ),
        (
            r#"{password: "s3cret"}"#,
            "`password` must have a length of at least 12",
        ),
        (
            "{owner: {name: s3cret}}",
            "`owner.id` is required\n`owner.name` is not allowed, only `id`",
        ),
        (
            "{rules: [{port: 1} {port: null} {port: s3cret}]}",
            "`rules[].port` must be of type int or null",
        ),
        (
            "{rules: [{port: 90210}]}",
            "`rules[].port` must be at most 65535",
        ),
        ("{rules: s3cret}", "`rules` must be of type list"),
    ] {
        let code = format!(
            "{import}; try {{ {body} | example patch-plain 1 }} catch {{|err| print --stderr $err.msg $err.rendered; exit 1 }}"
        );
        let Some(output) = run_alone(&url, &code) else {
            return;
        };
        let message = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{body}: {message}");
        assert!(message.contains(says), "{body}: {message}");
        for value in ["s3cret", "90210"] {
            assert!(!message.contains(value), "{body}: {message}");
        }
        let err = listener.accept().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock, "{body}");
    }
}

#[test]
fn a_field_that_the_schema_does_not_list_is_sent_with_a_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (_, import) = example(
        dir.path(),
        &patch_plain(json_body(serde_json::json!({
            "allOf": [
                { "type": "object", "properties": {
                    "disabled": { "type": "boolean" },
                    // Below, another schema and an alternative list more of the items.
                    "rows": { "items": { "properties": { "id": {} } } },
                    "lines": {
                        "items": { "properties": { "id": {} } },
                        "anyOf": [{ "items": { "properties": { "note": {} } } }, { "maxItems": 1 }]
                    }
                } },
                { "properties": { "rows": { "items": { "properties": { "note": {} }, "required": ["kind"] } } } },
                // An alternative lists another field of the `owner`.
                { "properties": { "owner": { "properties": { "id": {} } } }, "anyOf": [
                    { "properties": { "owner": { "properties": { "note": {} } } } },
                    { "properties": { "other": {} } }
                ] },
                { "properties": {
                    "labels": { "type": "object", "additionalProperties": { "type": "string" } },
                    "size": { "oneOf": [
                        { "type": "object", "properties": { "small": { "type": "integer" } } },
                        { "type": "object", "properties": { "large": { "type": "integer" } } }
                    ] }
                } }
            ]
        }))),
    );
    let sent = "{
        disabeld: true, labels: {any: s3cret}, size: {large: 1, unknown: s3cret}, owner: {id: 1, note: s3cret},
        rows: [{id: 1, note: s3cret, kind: s3cret, unlisted: s3cret}], lines: [{id: 1, note: s3cret}]
    }";
    let (url, server) = serve(vec![(200, ""), (200, "")]);
    let code = format!(
        "{import}; {sent} | example patch-plain 1; {{disabled: true, size: {{large: 1}}}} | example patch-plain 1; null"
    );
    let Some(output) = run_alone(&url, &code) else {
        return;
    };
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let seen = server.join().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&seen[0].body).unwrap(),
        serde_json::json!({
            "disabeld": true, "labels": { "any": "s3cret" }, "size": { "large": 1, "unknown": "s3cret" },
            "owner": { "id": 1, "note": "s3cret" },
            "rows": [{ "id": 1, "note": "s3cret", "kind": "s3cret", "unlisted": "s3cret" }],
            "lines": [{ "id": 1, "note": "s3cret" }]
        })
    );
    // One hint for each of the three, and none for the second call.
    let hints: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("hint:"))
        .collect();
    assert_eq!(
        hints,
        [
            "hint: the schema of the body does not list the field `disabeld`. Did you mean `disabled`?",
            "hint: the schema of the body does not list the field `size.unknown`",
            "hint: the schema of the body does not list the field `rows[].unlisted`",
        ]
    );
}

/// The request is the one that a client without the schema sends.
#[test]
fn a_checked_body_is_sent_as_it_was() {
    let typed = serde_json::json!({
        "type": "object",
        "properties": {
            "at": { "type": "string", "format": "date-time" },
            "wait": { "type": "string", "format": "duration" },
            "data": { "type": "string", "format": "byte" },
            "size": { "type": "integer" },
            "ratio": { "type": "number" },
            "tag": { "type": "string", "nullable": true },
            "ids": { "type": "array", "items": { "type": "integer" } }
        }
    });
    // The signature leaves a field that may be null to the check, which takes a date as text too.
    let nullable = serde_json::json!({
        "type": "object",
        "required": ["at"],
        "properties": { "at": { "type": "string", "format": "date-time", "nullable": true } }
    });
    // Without a type or fields, the input is `any`, so it may be text.
    let untyped = serde_json::json!({ "maxItems": 3 });
    let cases = [
        (nullable, r#"{at: "2026-10-28T21:31:02+02:00"}"#),
        (
            typed.clone(),
            "{at: 2026-10-28T21:31:02+02:00, wait: 5sec, data: 0x[ff 00], size: 1kB, ratio: 1.0, tag: null}",
        ),
        (
            typed.clone(),
            "{ratio: 2, ids: [1 2.0 3], other: {z: 1, a: [null]}}",
        ),
        (typed.clone(), "{}"),
        (
            untyped.clone(),
            r#"'{"size": 18446744073709551615,  "ratio": 1e2, "at": "soon"}'"#,
        ),
        (untyped.clone(), "'not JSON'"),
        (untyped.clone(), "[[a b]; [1 2]]"),
        (untyped.clone(), "null"),
        (untyped, "0x[7b 22 61 22 3a 31 7d]"),
    ];
    for (schema, body) in cases {
        // `http` sends bytes only as a type that it doesn't know.
        let media = if body.starts_with("0x") {
            "application/merge-patch+json"
        } else {
            "application/json"
        };
        let mut sent = Vec::new();
        for (content, checked) in [
            (serde_json::json!({ media: { "schema": schema } }), true),
            (serde_json::json!({ media: {} }), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (module, import) = example(dir.path(), &patch_plain(content));
            assert_eq!(module.contains("| nus checked-body"), checked, "{module}");
            let (url, server) = serve(vec![(200, "")]);
            let code = format!("{import}; {body} | example patch-plain 1");
            let Some(output) = run_alone(&url, &code) else {
                return;
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{body}: {stderr}");
            sent.push(server.join().unwrap().remove(0).body);
        }
        assert_eq!(sent[0], sent[1], "{body}");
    }
}

/// Nushell's `http` writes a record or list as JSON for `application/json` only, and drops the parameters of that type.
#[test]
fn a_record_or_list_is_sent_as_json_for_every_json_type() {
    let bodies = [
        "{at: 2026-10-28T21:31:02+02:00, wait: 5sec, ratio: 1.0, tag: null, ids: [1 2], name: Zoë}",
        "[[a b]; [1 2]]",
        "[1 two]",
        "[]",
    ];
    let types = |request: &Seen| -> Vec<String> {
        request
            .headers
            .iter()
            .filter(|(name, _)| name == "content-type")
            .map(|(_, value)| value.trim_end_matches("; charset=utf-8").to_string())
            .collect()
    };
    let mut sent = Vec::new();
    for (method, media) in [
        ("patch", "application/json"),
        ("patch", "application/merge-patch+json"),
        ("post", "application/json; version=1"),
        ("put", "application/vnd.example+JSON; version=1"),
        ("delete", "application/merge-patch+json"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut doc = patch_plain(serde_json::json!({ media: {} }));
        let operation = doc["paths"]["/plain/{id}"]["patch"].take();
        doc["paths"]["/plain/{id}"] = serde_json::json!({ method: operation });
        let (_, import) = example(dir.path(), &doc);
        let (url, server) = serve(vec![(200, ""); bodies.len()]);
        let calls = bodies.map(|body| format!("{body} | example patch-plain 1"));
        let Some(output) = run_alone(&url, &format!("{import}; {}", calls.join("; "))) else {
            return;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{media}: {stderr}");
        let seen = server.join().unwrap();
        for request in &seen {
            assert!(request.line.starts_with(&method.to_uppercase()));
            assert_eq!(types(request), [media]);
        }
        sent.push(
            seen.into_iter()
                .map(|request| serde_json::from_str::<serde_json::Value>(&request.body).unwrap())
                .collect::<Vec<_>>(),
        );
    }
    assert!(sent.iter().all(|bodies| *bodies == sent[0]), "{sent:#?}");
    assert_eq!(
        sent[0][1..],
        [
            serde_json::json!([{"a": 1, "b": 2}]),
            serde_json::json!([1, "two"]),
            serde_json::json!([]),
        ]
    );

    // A type that the call itself gives goes instead.
    let dir = tempfile::tempdir().unwrap();
    let mut doc = patch_plain(serde_json::json!({ "application/merge-patch+json": {} }));
    doc["paths"]["/plain/{id}"]["patch"]["parameters"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "name": "content-type", "in": "header", "schema": { "type": "string" } }));
    let (_, import) = example(dir.path(), &doc);
    let (url, server) = serve(vec![(200, "")]);
    let call = "{a: 1} | example patch-plain 1 --content-type application/vnd.own+json";
    let Some(output) = run_alone(&url, &format!("{import}; {call}")) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        types(&server.join().unwrap()[0]),
        ["application/vnd.own+json"]
    );
}

/// OpenAPI asks for a `readOnly` field in answers only, wherever the schema of the body says that it is one.
/// The signature, the help and the check have to agree on that, and still ask for `name`.
#[test]
fn a_body_may_leave_out_what_is_read_only() {
    use serde_json::json;
    let base = |id: serde_json::Value| {
        json!({
            "type": "object",
            "required": ["id", "name"],
            "properties": { "id": id, "name": { "type": "string" } }
        })
    };
    let helpers = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/http-body-helpers.nu");
    let marked = json!({ "properties": { "id": { "readOnly": true } } });
    // One that is optional for everyone, and has no type.
    let mut optional = base(json!({}));
    optional["required"] = json!(["name"]);
    let schemas = [
        optional,
        base(json!({ "readOnly": true })),
        base(json!({ "type": "integer", "readOnly": true })),
        base(json!({ "oneOf": [
            { "type": "integer", "readOnly": true },
            { "type": "string", "readOnly": true }
        ] })),
        base(json!({ "$ref": "#/components/schemas/Id" })),
        json!({ "allOf": [{ "$ref": "#/components/schemas/Base" }, marked] }),
        json!({
            "type": "object",
            "required": ["meta"],
            "properties": { "meta": { "$ref": "#/components/schemas/Base" } },
            "anyOf": [
                { "properties": { "meta": marked } },
                { "properties": { "note": { "type": "string" } } }
            ]
        }),
    ];
    for schema in schemas {
        let (sent, refused, says) = if schema["properties"]["meta"].is_null() {
            ("{name: a}", r#"{"id": 1}"#, "`name` is required")
        } else {
            (
                "{meta: {name: a}}",
                r#"{"meta": {"id": 1}}"#,
                "`meta.name` is required",
            )
        };
        let mut doc = patch_plain(json_body(schema.clone()));
        doc["components"] = json!({ "schemas": {
            "Base": base(json!({ "type": "integer" })),
            "Id": { "type": "integer", "readOnly": true }
        } });
        *doc.pointer_mut("/paths/~1plain~1{id}/patch/responses/200")
            .unwrap() = json!({ "description": "ok", "content": json_body(schema.clone()) });
        let dir = tempfile::tempdir().unwrap();
        let (module, import) = example(dir.path(), &doc);
        let (url, server) = serve(vec![(200, "{}")]);
        let signature = module
            .lines()
            .find(|line| line.contains("]: ") && line.contains("name: "));
        let (takes, gives) = signature.unwrap().split_once(" -> ").unwrap();
        assert!(
            takes.contains("name: string") && !takes.contains("id: "),
            "{schema}: {takes}"
        );
        assert!(gives.contains("id: "), "{schema}: {gives}");

        // The signature already refuses a body without `name`, so call the check by itself for that.
        let check = module
            .lines()
            .find_map(|line| line.trim().strip_prefix("let body = $in | "));
        let code = format!(
            "{import}; source {}; {sent} | example patch-plain 1 | ignore; help example patch-plain | print; try {{ '{refused}' | {} }} catch {{|err| print $err.msg }}",
            nuon_string(&helpers.to_string_lossy()),
            check.unwrap()
        );
        let Some(output) = run_alone(&url, &code) else {
            return;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{schema}: {stderr}");
        assert!(!stderr.contains("hint:"), "{schema}: {stderr}");
        assert_eq!(server.join().unwrap().len(), 1, "{schema}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(says), "{schema}: {stdout}");
        let required = |field: &str| {
            let line = stdout
                .lines()
                .find(|line| line.trim_start().starts_with(field));
            line.unwrap().ends_with(", required")
        };
        assert!(
            required("name: ") && !required("id: "),
            "{schema}: {stdout}"
        );
    }
}

#[test]
fn only_json_with_a_schema_is_checked() {
    let schema =
        serde_json::json!({ "type": "object", "properties": { "a": { "type": "integer" } } });
    let form = serde_json::json!({ "application/x-www-form-urlencoded": { "schema": schema } });
    let none = serde_json::json!({ "application/json": {} });
    let merge = serde_json::json!({ "application/merge-patch+json": { "schema": schema } });
    for (content, checked) in [(form, false), (none, false), (merge, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (module, _) = example(dir.path(), &patch_plain(content.clone()));
        assert_eq!(
            module.contains("nus checked-body"),
            checked,
            "{content}: {module}"
        );
    }
    // A mapping written by hand can have a schema for a body that isn't JSON.
    let dir = tempfile::tempdir().unwrap();
    let (spec, http) = (
        dir.path().join("a.usage.kdl"),
        dir.path().join("a.http.kdl"),
    );
    std::fs::write(dir.path().join("a.json"), schema.to_string()).unwrap();
    std::fs::write(&spec, "name \"a\"\nbin \"a\"\ncmd \"send\"\n").unwrap();
    std::fs::write(
        &http,
        "cmd \"send\" method=\"post\" path=\"/\" { body \"application/x-www-form-urlencoded\" schema=\"a.json\"; }\n",
    )
    .unwrap();
    let module = nusage::generate_with(&spec, None, &[], Some(&http)).unwrap();
    assert!(!module.contains("nus checked-body"), "{module}");
}

/// Every schema here against every body, in one Nushell.
/// The check never refuses what the validator of `nus validate` accepts.
/// Of the schemas that it reads as a whole, it also refuses everything that the validator does.
#[test]
fn the_check_refuses_no_body_that_the_validator_accepts() {
    use serde_json::json;
    let pet = json!({
        "$defs": {
            "Pet": {
                "type": "object",
                "required": ["kind"],
                "properties": { "kind": { "type": "string" } },
                "anyOf": [{ "$ref": "#/$defs/Cat" }, { "$ref": "#/$defs/a~1b" }]
            },
            "Cat": { "allOf": [
                { "$ref": "#/$defs/Pet" },
                { "properties": { "kind": { "const": "cat" }, "lives": { "type": "integer" } } }
            ] },
            "a/b": { "allOf": [
                { "$ref": "#/$defs/Pet" },
                { "properties": { "kind": { "enum": ["dog"] }, "friend": { "$ref": "#/$defs/Pet" } } }
            ] }
        },
        "$ref": "#/$defs/Pet"
    });
    let read = [
        json!({ "type": "string" }),
        json!({ "type": ["integer", "null"] }),
        json!({ "type": "number", "minimum": 1, "exclusiveMaximum": 2 }),
        json!({ "exclusiveMinimum": 1, "maximum": 2.5 }),
        json!({ "type": "string", "minLength": 2, "maxLength": 3 }),
        json!({ "type": "string", "pattern": "^[a-c]+$" }),
        json!({ "enum": ["a", 1, null, { "a": 1 }] }),
        json!({ "const": 1.0 }),
        json!({ "type": "array", "items": { "type": "integer" } }),
        json!({ "type": "array", "minItems": 1, "maxItems": 2 }),
        json!({ "prefixItems": [{}, {}], "items": { "type": "string" } }),
        json!({ "items": { "type": "array", "items": { "type": "string" } } }),
        json!({ "type": "object", "required": ["a"] }),
        json!({ "type": "object", "additionalProperties": false, "properties": { "a": true } }),
        json!({ "properties": { "a": { "type": "integer" }, "b": false } }),
        json!({ "additionalProperties": { "type": "integer" } }),
        json!({ "patternProperties": { "^a": { "type": "integer" } }, "additionalProperties": { "type": "string" } }),
        json!({ "anyOf": [{ "type": "integer" }, { "type": "string", "enum": ["a", "b"] }] }),
        json!({ "type": "array", "items": { "anyOf": [{ "type": "null" }, { "type": "integer" }, { "required": ["a"], "type": "object" }] } }),
        json!({ "oneOf": [{ "type": "object" }, { "type": "array" }] }),
        json!({ "allOf": [{ "required": ["a"] }, { "properties": { "a": { "type": "integer" } } }], "type": "object" }),
        json!({ "allOf": [{ "properties": { "a": {} } }, { "additionalProperties": false }] }),
        json!({ "properties": { "a": {} }, "patternProperties": { "^k": {} }, "additionalProperties": false }),
        json!({ "exclusiveMinimum": 0 }),
        json!({ "items": { "anyOf": [
            { "properties": { "kind": { "const": "cat" }, "lives": { "type": "integer" } }, "required": ["kind"] },
            { "properties": { "kind": { "const": "dog" }, "lives": { "type": "null" } }, "required": ["kind"] }
        ] } }),
        json!(true),
        json!({}),
        pet,
    ];
    let left = [
        json!({ "additionalProperties": true, "unevaluatedProperties": false }),
        json!({ "properties": { "a": {} }, "unevaluatedProperties": false }),
        json!({ "not": { "type": "object" }, "multipleOf": 2, "uniqueItems": true, "minProperties": 2 }),
        json!({ "oneOf": [{ "type": "integer" }, { "type": "number" }] }),
        // Nushell reads both this and one less as the same float.
        json!({ "exclusiveMaximum": 18446744073709551615_u64 }),
        // Nushell reads these patterns in another way.
        json!({ "pattern": r"^[^\w]$" }),
        json!({ "pattern": "^[a&&b]+$" }),
    ];
    let schemas: Vec<_> = read.iter().chain(&left).collect();
    // Nushell takes these for 0.
    let close = [json!(1e-16), json!(-1e-16)];
    let bodies = [
        json!(null),
        json!(true),
        json!(0),
        json!(1),
        json!(1.0),
        json!(1.5),
        json!(2),
        json!(2.5),
        json!(""),
        json!("a"),
        json!("ab"),
        json!("abcd"),
        json!("ééé"),
        json!("é"),
        json!("a&b"),
        close[0].clone(),
        close[1].clone(),
        json!(18446744073709551614_u64),
        json!([]),
        json!([1]),
        json!([1, 2.0]),
        json!([1, "a", "b"]),
        json!([null, 1, { "a": 1 }]),
        json!([{ "b": 1 }, { "a": 1 }]),
        json!([["a"], []]),
        json!([["a"], [1]]),
        json!({}),
        json!({ "a": 1 }),
        json!({ "a": null }),
        json!({ "a": "1" }),
        json!({ "b": 1 }),
        json!({ "a": 1, "b": 1 }),
        json!({ "ab": 1, "c": "x" }),
        json!({ "kind": "cat", "lives": 9 }),
        json!({ "kind": "cat", "lives": "9" }),
        json!({ "kind": "dog", "lives": "9" }),
        json!({ "kind": "bird" }),
        json!({ "kind": "dog", "friend": { "kind": "cat", "lives": 1 } }),
        json!({ "kind": "dog", "friend": { "kind": "cat", "lives": null } }),
        json!([{ "kind": "cat", "lives": 1 }, { "kind": "dog", "lives": null }, { "kind": "cat", "lives": 2 }]),
        json!([{ "kind": "cat", "lives": null }, { "kind": "dog", "lives": null }, { "kind": "cat", "lives": 2 }]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let cases = dir.path().join("cases.json");
    std::fs::write(
        &cases,
        json!({ "schemas": schemas, "bodies": bodies[..] }).to_string(),
    )
    .unwrap();
    let helpers = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/http-body-helpers.nu");
    let code = format!(
        "source {}
let cases = open {}
$cases.schemas | each {{|schema|
    let schema = $schema | to json --raw
    # As text, so that a null is a body as well.
    $cases.bodies | each {{|body|
        try {{ $body | to json --raw | nus checked-body $schema | ignore; true }} catch {{|err|
            if $err.msg !~ '^the body does not match its schema' {{ error make $err }}
            false
        }}
    }}
}} | to json --raw",
        nuon_string(&helpers.to_string_lossy()),
        nuon_string(&cases.to_string_lossy()),
    );
    let Some(output) = run_with("", &[], &code) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let accepted: Vec<Vec<bool>> = serde_json::from_slice(&output.stdout).unwrap();
    for (index, (schema, accepted)) in schemas.iter().zip(&accepted).enumerate() {
        // The validator doesn't end on a schema that comes back to itself, so say what a reader of it would.
        let validator = schema
            .get("$defs")
            .is_none()
            .then(|| nushell_schema::validate::Schema::new(schema).unwrap());
        for (body, accepted) in bodies.iter().zip(accepted) {
            let valid = match &validator {
                Some(validator) => validator.is_valid(body),
                None => is_pet(body),
            };
            if valid {
                assert!(accepted, "refused {body} for {schema}: {stderr}");
            } else if index < read.len() && !close.contains(body) {
                assert!(!accepted, "accepted {body} for {schema}: {stderr}");
            }
        }
    }
}

fn is_pet(body: &serde_json::Value) -> bool {
    match body.get("kind").and_then(|kind| kind.as_str()) {
        Some("cat") => body.get("lives").is_none_or(serde_json::Value::is_i64),
        Some("dog") => body.get("friend").is_none_or(is_pet),
        _ => false,
    }
}

/// Neither does the validator, so these aren't in the table above.
#[test]
fn what_the_check_cannot_read_refuses_nothing() {
    let helpers = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/http-body-helpers.nu");
    let code = format!(
        r###"source {}
for schema in [
    {{properties: {{a: {{"$ref": "#here"}}}}}}
    {{properties: {{a: {{"$ref": "other.json"}}}}}}
    {{properties: {{a: {{"$ref": "#/$defs/None"}}}}}}
    {{patternProperties: {{"^prefix[^]$": {{type: integer}}}}}}
    {{patternProperties: {{"^prefix[^]$": {{}}}}, additionalProperties: false}}
    {{patternProperties: {{"^prefix[^]$": {{}}}}, additionalProperties: {{type: integer}}}}
    {{properties: {{a: {{pattern: "^prefix[^]$"}}}}}}
] {{
    {{a: x}} | nus checked-body ($schema | to json) | ignore
}}"###,
        nuon_string(&helpers.to_string_lossy()),
    );
    let Some(output) = run_with("", &[], &code) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
}

#[test]
fn help_lists_the_fields_of_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let (_, import) = example(
        dir.path(),
        &patch_plain(json_body(serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "disabled": { "type": "string", "enum": ["no", "yes"] },
                "priority": { "type": "integer", "enum": [1, 2], "nullable": true },
                "owner": { "nullable": true, "allOf": [
                    { "type": "object", "properties": { "id": { "type": "integer" } }, "required": ["id"] }
                ] },
                "rules": { "type": "array", "items": {
                    "type": "object", "properties": { "action": { "enum": ["allow", "deny"] } }
                } },
                "since": { "type": "string", "format": "date-time" }
            }
        }))),
    );
    let code = format!("{import}; help example patch-plain");
    let Some(output) = run_alone("", &code) else {
        return;
    };
    let help = String::from_utf8(output.stdout).unwrap();
    let fields = r#"
Body: record
  name: string, required
  disabled: string, one of "no", "yes"
  priority: oneof<int, nothing>, one of 1, 2, null
  owner: oneof<record, nothing>
    id: int, required
  rules: list<record>
    action: string, one of "allow", "deny"
  since: datetime
"#;
    assert!(help.contains("Change a plain"), "{help}");
    assert!(help.contains(fields), "{help}");
}

#[test]
fn a_bare_operation_is_described_by_its_request_and_may_have_a_parameter_named_body() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = patch_plain(json_body(
        serde_json::json!({ "type": "object", "properties": { "a": { "type": "integer" } } }),
    ));
    let operation = doc.pointer_mut("/paths/~1plain~1{id}/patch").unwrap();
    operation.as_object_mut().unwrap().remove("summary");
    operation["parameters"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "name": "body", "in": "query", "schema": { "type": "string" } }));
    let (_, import) = example(dir.path(), &doc);
    let (url, server) = serve(vec![(200, "")]);
    let code = format!(
        "{import}; {{a: 1}} | example patch-plain 1 --body full | ignore; help example patch-plain"
    );
    let Some(output) = run_alone(&url, &code) else {
        return;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let seen = server.join().unwrap().remove(0);
    let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    assert_eq!(body, serde_json::json!({ "a": 1 }));
    assert!(seen.line.contains("/plain/1?body=full"), "{}", seen.line);
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.starts_with("PATCH /plain/{id}\n"), "{help}");
    assert!(help.contains("\nBody: record\n  a: int\n"), "{help}");
}
