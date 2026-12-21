//! The petstore module, generated from the fixture's spec and HTTP mapping, against a server of the test's own: what each wrapper sends, and the typed value it returns.
//! Nushell runs the module, so without `nu` on PATH the test is skipped, except in CI, where it fails.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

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
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return None;
    }
    let module = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/http-petstore/expected/petstore.nu")
        .canonicalize()
        .unwrap();
    let script = format!("use {} *\n{code}", nuon_string(&module.to_string_lossy()));
    Some(
        Command::new("nu")
            .args(["-n", "-c", &script])
            .env("PETSTORE_URL", url)
            .env("PETSTORE_TOKEN", "s3cret")
            .output()
            .unwrap(),
    )
}

fn nuon_string(text: &str) -> String {
    format!("{:?}", text)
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
