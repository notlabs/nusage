//! The petstore module, generated from the fixture's spec and HTTP mapping, against a server of the test's own: what each wrapper sends, and the typed value it returns.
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
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return None;
    }
    let script = format!(
        "use {} *\n{code}",
        nuon_string(&petstore().to_string_lossy())
    );
    Some(
        Command::new("nu")
            .args(["-n", "-c", &script])
            .env("PETSTORE_URL", url)
            .env("PETSTORE_TOKEN", "s3cret")
            .envs(env.iter().copied())
            .output()
            .unwrap(),
    )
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
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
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
        (
            "http://localhost:port/v1?base=Sec@Secret",
            "http://***@/pets?session=***&api_key=***",
        ),
        (
            "http://localhost:port/v1#Secret",
            "http://localhost:port/v1",
        ),
        (
            "http://usr:Pass\nSecret@localhost:port",
            "http://***@localhost:port/pets?session=***&api_key=***",
        ),
        (
            "http://usr:Pa?Secret@localhost:port",
            "http://***@/pets?session=***&api_key=***",
        ),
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
    std::fs::write(dir.path().join(".curlrc"), "verbose\n").unwrap();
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
