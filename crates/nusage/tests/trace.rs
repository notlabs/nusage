//! The traces of scripts, as a collector gets them, and that a script runs the same with one as without.
//! Nushell runs the scripts, so without `nu` on PATH a test is skipped, except in CI, where it fails.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant, SystemTime};

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::trace::v1::span::SpanKind;
use opentelemetry_proto::tonic::trace::v1::status::StatusCode;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use prost::Message as _;

const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const AROUND: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

/// A request as a server got it: the headers in lower case.
struct Seen {
    line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn read(stream: &TcpStream) -> Option<Self> {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            if header == "\r\n" {
                break;
            }
            // Without one, the client has given up and closed the connection.
            let (name, value) = header.trim_end().split_once(':')?;
            headers.push((name.to_lowercase(), value.trim().to_string()));
        }
        let mut seen = Self {
            line: line.trim_end().to_string(),
            headers,
            body: Vec::new(),
        };
        let length = seen.header("content-length").map(|text| text.parse());
        seen.body = vec![0; length.and_then(Result::ok).unwrap_or(0)];
        reader.read_exact(&mut seen.body).ok()?;
        Some(seen)
    }

    fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(key, _)| key == name);
        found.map(|(_, value)| value.as_str())
    }
}

/// A server that answers every request the same, or never where there is no answer.
struct Server {
    url: String,
    seen: Receiver<Seen>,
}

impl Server {
    fn start(answer: Option<&'static str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, seen) = channel();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let Some(request) = Seen::read(&stream) else {
                    continue;
                };
                if sender.send(request).is_err() {
                    break;
                }
                match answer {
                    Some(answer) => drop(stream.write_all(answer.as_bytes())),
                    None => open.push(stream),
                }
            }
        });
        Self { url, seen }
    }

    fn collector() -> Self {
        Self::start(Some(
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ))
    }

    /// What each request to a collector carried, in the order they came.
    /// A script has waited for its own.
    fn traces(&self) -> Vec<ResourceSpans> {
        let requests = self.seen.try_iter().map(|request| {
            assert_eq!(request.line, "POST /v1/traces HTTP/1.1");
            let sent = ExportTraceServiceRequest::decode(&*request.body).unwrap();
            assert_eq!(sent.resource_spans.len(), 1);
            sent.resource_spans.into_iter().next().unwrap()
        });
        requests.collect()
    }

    /// The spans of the one request there was.
    fn trace(&self) -> Vec<Span> {
        let mut traces = self.traces();
        assert_eq!(traces.len(), 1, "one request for one script");
        spans(traces.remove(0))
    }
}

fn spans(trace: ResourceSpans) -> Vec<Span> {
    trace
        .scope_spans
        .into_iter()
        .flat_map(|scope| scope.spans)
        .collect()
}

fn named<'a>(spans: &'a [Span], name: &str) -> &'a Span {
    let found = spans.iter().find(|span| span.name == name);
    found.unwrap_or_else(|| {
        let names: Vec<_> = spans.iter().map(|span| &span.name).collect();
        panic!("no span `{name}` in {names:?}")
    })
}

fn hex(id: &[u8]) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn failed(span: &Span) -> bool {
    span.status
        .as_ref()
        .is_some_and(|status| status.code == StatusCode::Error as i32)
}

/// The attributes as `name=value`, sorted.
fn attributes(span: &Span) -> Vec<String> {
    let mut all: Vec<String> = span
        .attributes
        .iter()
        .map(|attribute| {
            let value = match attribute.value.as_ref().unwrap().value.as_ref().unwrap() {
                Value::StringValue(text) => text.clone(),
                Value::IntValue(number) => number.to_string(),
                other => format!("{other:?}"),
            };
            format!("{}={value}", attribute.key)
        })
        .collect();
    all.sort();
    all
}

/// A directory with these files, or `None` without a `nu` to run them.
fn scripts(files: &[(&str, &str)]) -> Option<tempfile::TempDir> {
    if Command::new("nu").arg("--version").output().is_err() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "nu is not on PATH"
        );
        eprintln!("skipped: nu is not on PATH");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    Some(dir)
}

/// This command without what the environment of the tests says about tracing.
fn untraced(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if ["OTEL_", "TRACE", "NUS_TRACE"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            command.env_remove(&*name);
        }
    }
    command.env("NUS", env!("CARGO_BIN_EXE_nus"));
    command
}

/// `nus` with this script and a trace for this collector.
fn traced(script: &Path, collector: &str) -> Command {
    let mut command = untraced(env!("CARGO_BIN_EXE_nus"));
    command
        .arg(script)
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", collector);
    command
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_script_sends_its_command_and_steps_in_the_trace_it_is_in() {
    let Some(dir) = scripts(&[
        ("mod.nu", "#!/usr/bin/env nus\n#USAGE bin \"pets\"\n"),
        (
            "feed.nu",
            "#!/usr/bin/env nus
#USAGE arg \"<name>\"
with-span \"warm up\" { ^$env.NUS other.nu }
with-span \"broken\" { ^$env.NUS missing.nu }
",
        ),
        ("other.nu", "#!/usr/bin/env nus\nexit 0\n"),
    ]) else {
        return;
    };
    let collector = Server::collector();
    let output = traced(&dir.path().join("feed.nu"), &collector.url)
        .arg("Kit")
        .env("TRACEPARENT", AROUND)
        .env("OTEL_SERVICE_NAME", "shelter")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));

    // The script that the first step starts has sent its own trace by the time the step ends.
    let mut traces = collector.traces();
    assert_eq!(traces.len(), 2);
    let whole = traces.remove(1);
    let service = &whole.resource.as_ref().unwrap().attributes;
    assert!(service.iter().any(|attribute| {
        attribute.key == "service.name"
            && attribute.value.as_ref().unwrap().value
                == Some(Value::StringValue("shelter".to_string()))
    }));
    let whole = spans(whole);
    let names: Vec<_> = whole.iter().map(|span| &span.name).collect();
    assert_eq!(names, ["pets feed", "warm up", "broken"]);
    let command = named(&whole, "pets feed");
    assert_eq!(hex(&command.trace_id), TRACE);
    assert_eq!(hex(&command.parent_span_id), "b7ad6b7169203331");
    assert_eq!(attributes(command), ["error.type=2", "process.exit.code=2"]);
    assert!(failed(command));
    let step = named(&whole, "warm up");
    assert_eq!(step.parent_span_id, command.span_id);
    assert!(!failed(step));
    assert!(command.start_time_unix_nano < step.start_time_unix_nano);
    assert!(step.end_time_unix_nano < command.end_time_unix_nano);
    assert!(failed(named(&whole, "broken")));

    let other = spans(traces.remove(0));
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].name, "pets other");
    assert_eq!(hex(&other[0].trace_id), TRACE);
    assert_eq!(other[0].parent_span_id, step.span_id);
    assert_eq!(attributes(&other[0]), ["process.exit.code=0"]);
    assert!(!failed(&other[0]));
}

/// A generated client of a service that takes its token in the query.
fn client(dir: &Path) -> PathBuf {
    let spec = "name \"pets\"
bin \"pets\"
cmd \"show\" { arg \"<id>\"; flag \"--owner <owner>\"; flag \"--session <session>\"; }
cmd \"create\" { flag \"--traceparent <traceparent>\"; flag \"--tracestate <tracestate>\"; }
";
    let http = "auth \"query\" name=\"api_key\"
cmd \"show\" method=\"get\" path=\"/pets/{petId}\" { path \"petId\" arg=\"id\"; query \"owner\" flag=\"owner\"; header \"X-Session\" flag=\"session\"; }
cmd \"create\" method=\"post\" path=\"/pets\" { header \"Traceparent\" flag=\"traceparent\"; header \"Tracestate\" flag=\"tracestate\"; body \"application/json\"; }
";
    let (spec_file, http_file) = (dir.join("pets.usage.kdl"), dir.join("pets.http.kdl"));
    std::fs::write(&spec_file, spec).unwrap();
    std::fs::write(&http_file, http).unwrap();
    let module = dir.join("pets.nu");
    let text = nusage::generate_with(&spec_file, Some(&module), &[], Some(&http_file)).unwrap();
    std::fs::write(&module, text).unwrap();
    module
}

const PETS: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
const REFUSED: &str =
    "HTTP/1.1 403 Forbidden\r\nContent-Length: 11\r\nConnection: close\r\n\r\nno 5ecret-a";

#[test]
fn a_request_is_a_span_that_the_service_can_continue() {
    let Some(dir) = scripts(&[(
        "ask.nu",
        "#!/usr/bin/env nus
use pets.nu *
with-span \"look\" { pets show 7 } | ignore
with-env {PETS_URL: $env.BROKEN} { try { pets show 7 } }
",
    )]) else {
        return;
    };
    client(dir.path());
    let collector = Server::collector();
    let (service, refusing) = (Server::start(Some(PETS)), Server::start(Some(REFUSED)));
    let output = traced(&dir.path().join("ask.nu"), &collector.url)
        .env("PETS_URL", format!("{}/v1", service.url))
        .env("BROKEN", &refusing.url)
        .env("TRACEPARENT", AROUND)
        .env("TRACESTATE", "vendor=a b")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));

    let whole = collector.trace();
    let port = service.url.rsplit(':').next().unwrap();
    let requests: Vec<_> = whole
        .iter()
        .filter(|span| span.name == "GET /pets/{petId}")
        .collect();
    let [good, bad] = requests[..] else {
        panic!("{} requests", requests.len());
    };
    assert_eq!(good.kind, SpanKind::Client as i32);
    assert_eq!(good.parent_span_id, named(&whole, "look").span_id);
    assert_eq!(
        attributes(good),
        [
            "http.request.method=GET",
            "http.response.status_code=200",
            "server.address=127.0.0.1",
            &format!("server.port={port}"),
            "url.template=/pets/{petId}",
        ]
    );
    assert!(!failed(good));
    let seen = service.seen.try_recv().unwrap();
    let id = hex(&good.span_id);
    assert_eq!(
        seen.header("traceparent"),
        Some(&*format!("00-{TRACE}-{id}-01"))
    );
    assert_eq!(seen.header("tracestate"), Some("vendor=a b"));
    assert!(failed(bad));
    assert!(attributes(bad).contains(&"error.type=403".to_string()));
}

#[test]
fn a_request_carries_the_trace_on_without_a_collector() {
    let Some(dir) = scripts(&[]) else {
        return;
    };
    client(dir.path());
    let service = Server::start(Some(PETS));
    let create = "{a: 1} | pets create";
    let own = "{a: 1} | pets create --traceparent mine";
    let own_state = "{a: 1} | pets create --tracestate mine";
    for (env, call, expected) in [
        (vec![("TRACEPARENT", AROUND)], create, Some(AROUND)),
        (vec![("TRACEPARENT", AROUND)], own, Some("mine")),
        (
            vec![("TRACEPARENT", AROUND), ("TRACESTATE", "a=1")],
            own_state,
            None,
        ),
        (
            vec![("TRACEPARENT", AROUND), ("OTEL_PROPAGATORS", "none")],
            create,
            None,
        ),
        (vec![("TRACEPARENT", "junk\r\nX-Evil: 1")], create, None),
        (vec![], create, None),
    ] {
        let output = untraced("nu")
            .args(["-n", "-c", &format!("use pets.nu *; {call} | ignore")])
            .current_dir(dir.path())
            .env("PETS_URL", &service.url)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert!(output.status.success());
        // Nor does Nushell find fault with the module, as it does with a deprecated command.
        assert!(!text(&output.stderr).contains("nu::"), "{env:?} {call}");
        let seen = service.seen.try_recv().unwrap();
        assert_eq!(seen.header("traceparent"), expected, "{env:?} {call}");
        assert_eq!(seen.header("x-evil"), None);
    }
}

#[test]
fn a_trace_holds_no_value_that_could_be_a_secret() {
    let Some(dir) = scripts(&[(
        "ask.nu",
        "#!/usr/bin/env nus
#USAGE bin \"ask\"
#USAGE arg \"<key>\"
#USAGE flag \"--password <password>\"
use pets.nu *
try { pets show 5ecretpath --owner 5ecret-query --session 5ecret-header }
try { {name: 5ecret-body} | pets create }
with-span \"step\" {
    try { with-span \"inner\" { error make {msg: 5ecret-error} } }
    print 5ecret-out
}
error make {msg: $\"5ecret-last ($usage.args.key)\"}
",
    )]) else {
        return;
    };
    client(dir.path());
    let refusing = Server::start(Some(REFUSED));
    let address = refusing.url.replace("http://", "");
    for url in [
        format!("http://ana:5ecret-user@{address}/5ecret-base"),
        "5ecret-url:5ecret-port".to_string(),
    ] {
        let collector = Server::collector();
        let output = traced(&dir.path().join("ask.nu"), &collector.url)
            .args(["5ecret-arg", "--password", "5ecret-flag"])
            .env("PETS_URL", url)
            .env("PETS_TOKEN", "5ecret-token")
            .env("OTEL_EXPORTER_OTLP_HEADERS", "x-key=5ecret-key")
            .env("OTHER", "5ecret-env")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
        assert!(text(&output.stderr).contains("5ecret-last 5ecret-arg"));
        let sent = collector.seen.try_recv().unwrap();
        assert_eq!(sent.header("x-key"), Some("5ecret-key"));
        let trace = ExportTraceServiceRequest::decode(&*sent.body).unwrap();
        let count: usize = trace
            .resource_spans
            .into_iter()
            .map(|all| spans(all).len())
            .sum();
        assert_eq!(count, 5);
        assert!(!text(&sent.body).contains("5ecret"), "{}", text(&sent.body));
    }
    // They did reach the service.
    let seen = refusing.seen.try_recv().unwrap();
    assert!(seen.line.contains("5ecretpath") && seen.line.contains("5ecret-token"));
}

#[test]
fn a_script_runs_the_same_whatever_the_collector_does() {
    let Some(dir) = scripts(&[(
        "work.nu",
        "#!/usr/bin/env nus
print 'out'
print --stderr 'err'
with-span 'step' { print $in }
date now | into int | save ended
error make --unspanned {msg: 'on purpose'}
",
    )]) else {
        return;
    };
    let script = dir.path().join("work.nu");
    let run = |command: &mut Command| -> (Output, Duration) {
        let input = std::fs::File::open(&script).unwrap();
        let output = command
            .current_dir(dir.path())
            .stdin(input)
            .output()
            .unwrap();
        let ended = dir.path().join("ended");
        let at = std::fs::read_to_string(&ended).unwrap();
        std::fs::remove_file(ended).unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_nanos(at.trim().parse().unwrap());
        (output, at.elapsed().unwrap())
    };
    let (expected, _) = run(untraced(env!("CARGO_BIN_EXE_nus")).arg(&script));
    assert_eq!(expected.status.code(), Some(1));
    assert!(text(&expected.stderr).contains("on purpose"));

    let error = "HTTP/1.1 503 Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy";
    let working = Server::collector();
    let (hanging, failing) = (Server::start(None), Server::start(Some(error)));
    let gone = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let gone = format!("http://{}", gone.unwrap());
    let secure = hanging.url.replace("http:", "https:");
    for (what, collector) in [
        ("works", &*working.url),
        ("hangs", &hanging.url),
        ("hangs in TLS", &secure),
        ("fails", &failing.url),
        ("is gone", &gone),
        ("is no URL", "nonsense"),
    ] {
        for protocol in ["http/protobuf", "http/json", "grpc"] {
            let (output, after) =
                run(traced(&script, collector).env("OTEL_EXPORTER_OTLP_PROTOCOL", protocol));
            let case = format!("a collector that {what}, {protocol}");
            assert_eq!(output.status, expected.status, "{case}");
            assert_eq!(text(&output.stdout), text(&expected.stdout), "{case}");
            assert_eq!(text(&output.stderr), text(&expected.stderr), "{case}");
            // A second for the collector, and room for a busy machine. Its own default is ten.
            assert!(after < Duration::from_secs(5), "{case}: {after:?}");
        }
    }
    assert!(hanging.seen.try_recv().is_ok() && failing.seen.try_recv().is_ok());
}

#[test]
fn nothing_is_sent_with_tracing_off() {
    let Some(dir) = scripts(&[(
        "work.nu",
        "#!/usr/bin/env nus
#USAGE arg \"[word]\"
with-span 'step' { $env.NUS_TRACE_FILE? | describe | print }
",
    )]) else {
        return;
    };
    let script = dir.path().join("work.nu");
    let collector = Server::collector();
    let unsampled = AROUND.replace("-01", "-00");
    for (name, value) in [
        ("OTEL_EXPORTER_OTLP_ENDPOINT", ""),
        ("OTEL_SDK_DISABLED", "true"),
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_TRACES_SAMPLER", "always_off"),
        ("TRACEPARENT", &unsampled),
    ] {
        let output = traced(&script, &collector.url)
            // As in a script that has tracing on.
            .env("NUS_TRACE_FILE", dir.path().join("around"))
            .env(name, value)
            .output()
            .unwrap();
        assert_eq!(text(&output.stdout), "nothing\n", "{name}={value}");
        assert!(output.status.success());
    }
    // No command runs for these.
    for arguments in [vec!["--help"], vec!["one", "two"]] {
        traced(&script, &collector.url)
            .args(arguments)
            .output()
            .unwrap();
    }
    assert!(collector.seen.try_recv().is_err());
}

#[test]
fn a_step_runs_the_same_with_and_without_a_trace() {
    let Some(dir) = scripts(&[(
        "steps.nu",
        r#"#!/usr/bin/env nus
print (1.. | with-span "lazy input" { first 3 } | to nuon)
print ([3 4] | with-span "input" { math sum })
print (with-span "none" { $in | describe })
print (with-span "early" { return 5; 6 })
print (try { with-span "program" { ^$env.NUS missing.nu } } catch {|error| $error.exit_code })
print (try { with-span "error" { error make {msg: "own words"} } } catch { get msg })
with-span "outer" { with-span "inner" { exit 4 } }
"#,
    )]) else {
        return;
    };
    let script = dir.path().join("steps.nu");
    let collector = Server::collector();
    let expected = "[1, 2, 3]\n7\nnothing\n5\n2\nown words\n";
    for mut command in [traced(&script, &collector.url), traced(&script, "")] {
        let output = command.current_dir(dir.path()).output().unwrap();
        assert_eq!(text(&output.stdout), expected, "{}", text(&output.stderr));
        assert_eq!(output.status.code(), Some(4));
    }
    let whole = collector.trace();
    for (name, kind) in [("program", "2"), ("error", "error")] {
        let step = named(&whole, name);
        assert!(failed(step));
        assert_eq!(attributes(step), [format!("error.type={kind}")]);
    }
    assert!(!failed(named(&whole, "early")));
}

#[test]
fn a_called_script_and_the_checker_know_the_steps() {
    let Some(dir) = scripts(&[
        (
            "caller.nu",
            "#!/usr/bin/env nus
let word = ./called.nu
with-span \"own\" { print $word }
",
        ),
        (
            "called.nu",
            "#!/usr/bin/env nus
#USAGE output (\"string\")\"json\" default=#true
with-span \"in it\" { \"word\" }
",
        ),
    ]) else {
        return;
    };
    let script = dir.path().join("caller.nu");
    let collector = Server::collector();
    let output = traced(&script, &collector.url).output().unwrap();
    assert_eq!(text(&output.stdout), "word\n", "{}", text(&output.stderr));
    let whole = collector.trace();
    assert_eq!(
        named(&whole, "in it").parent_span_id,
        named(&whole, "own").parent_span_id
    );
    for command in ["check", "plan"] {
        let output = untraced(env!("CARGO_BIN_EXE_nus"))
            .args([command.as_ref(), script.as_os_str()])
            .output()
            .unwrap();
        let said = text(&output.stdout) + &text(&output.stderr);
        assert!(output.status.success(), "{command}: {said}");
        assert!(!said.contains("external:with-span"), "{command}: {said}");
    }
}

#[test]
fn a_plan_sees_what_a_step_does() {
    let Some(dir) = scripts(&[
        (
            "pure.nu",
            "#!/usr/bin/env nus\n[1 2] | with-span sum { math sum }\n",
        ),
        (
            "write.nu",
            "#!/usr/bin/env nus\nwith-span remove { rm gone.txt }\n",
        ),
        // As for `do $later`, which the audit does not follow.
        (
            "later.nu",
            "#!/usr/bin/env nus\nlet later = {|| rm gone.txt }\nwith-span remove $later\n",
        ),
        (
            "own.nu",
            "#!/usr/bin/env nus\nconst A = 1; def with-span [name: string, step: closure] { rm gone.txt }\nwith-span x { 1 }\n",
        ),
    ]) else {
        return;
    };
    for (script, verdict) in [
        ("pure.nu", "pure"),
        ("write.nu", "workspace"),
        ("later.nu", "unknown"),
        ("own.nu", "workspace"),
    ] {
        let output = untraced(env!("CARGO_BIN_EXE_nus"))
            .args(["plan".as_ref(), dir.path().join(script).as_os_str()])
            .output()
            .unwrap();
        let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            plan["static_audit"]["verdict"], verdict,
            "{script}: {plan:#}"
        );
    }
}

#[test]
fn a_script_can_have_a_step_of_its_own_or_none_of_nusage() {
    let own = "#!/usr/bin/env nus
def --env \"with-span\" [name: string] { $\"own ($name)\" }
print (with-span x)
";
    let Some(dir) = scripts(&[
        ("own.nu", own),
        ("later.nu", &own.replace("\ndef", "\nconst A = 1; def")),
        (
            "comment.nu",
            "#!/usr/bin/env nus\n# No need to\n#def with-span here, or def with-span there.\nwith-span x { print step }\n",
        ),
        // This one is for Nushell, whatever words are in it.
        (
            "plain.nu",
            "# without a with-span\ndef main [...rest] { print $rest.0 }\n",
        ),
    ]) else {
        return;
    };
    for (args, expected) in [
        (&["own.nu"][..], "own x\n"),
        (&["check", "own.nu"], ""),
        (&["later.nu"], "own x\n"),
        (&["check", "later.nu"], ""),
        (&["comment.nu"], "step\n"),
        (&["nu", "plain.nu", "word"], "word\n"),
    ] {
        let output = untraced(env!("CARGO_BIN_EXE_nus"))
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            text(&output.stderr)
        );
        assert!(text(&output.stdout).contains(expected), "{args:?}");
    }
}

#[test]
fn only_the_first_script_of_a_run_waits_for_a_collector_that_hangs() {
    let Some(dir) = scripts(&[
        (
            "outer.nu",
            "#!/usr/bin/env nus\n1..3 | each { ^$env.NUS inner.nu } | str join ' ' | print\n",
        ),
        ("inner.nu", "#!/usr/bin/env nus\nprint hi\n"),
    ]) else {
        return;
    };
    let hanging = Server::start(None);
    let output = traced(&dir.path().join("outer.nu"), &hanging.url)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(text(&output.stdout).split_whitespace().count(), 3);
    assert!(hanging.seen.try_iter().count() <= 1);
}

/// `nus` with this script, started to ignore a signal.
#[cfg(target_os = "linux")]
fn ignoring(signal: &str, nus: &Command) -> Command {
    let mut command = untraced("env");
    command
        .arg(format!("--ignore-signal={signal}"))
        .arg(nus.get_program())
        .args(nus.get_args());
    for (name, value) in nus.get_envs() {
        value.map(|value| command.env(name, value));
    }
    command
}

/// Some programs start others that way, and it hides from `nus` how the script ended.
#[cfg(target_os = "linux")]
#[test]
fn a_traced_script_runs_once_when_its_end_goes_unreported() {
    let Some(dir) = scripts(&[("once.nu", "#!/usr/bin/env nus\nprint once\nexit 7\n")]) else {
        return;
    };
    let collector = Server::collector();
    let nus = traced(&dir.path().join("once.nu"), &collector.url);
    let output = ignoring("CHLD", &nus).output().unwrap();
    assert_eq!(text(&output.stdout), "once\n");
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(collector.trace().len(), 1);
}

/// Wait for a process that should be about to end, or have ended.
#[cfg(unix)]
fn ends(pid: nix::unistd::Pid) {
    let start = Instant::now();
    while nix::sys::signal::kill(pid, None).is_ok() {
        // One that nobody has waited for yet has still ended.
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        if state.is_ok_and(|state| state.contains(") Z ")) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "it still runs");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The terminal then tells only the leader of its session, which is `nus` where a terminal starts it.
#[cfg(target_os = "linux")]
#[test]
fn a_traced_script_ends_when_its_terminal_closes() {
    let Some(dir) = scripts(&[("wait.nu", "#!/usr/bin/env nus\nprint $nu.pid\nsleep 1min\n")])
    else {
        return;
    };
    let collector = Server::collector();
    let mut terminal = untraced("script");
    let terminal = terminal
        .args(["-qec", "exec $NUS wait.nu", "/dev/null"])
        .current_dir(dir.path())
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &collector.url)
        .env("SHELL", "/bin/sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut terminal) = terminal else {
        assert!(std::env::var_os("CI").is_none(), "script is not on PATH");
        eprintln!("skipped: script is not on PATH");
        return;
    };
    let out = BufReader::new(terminal.stdout.take().unwrap());
    let nu = out
        .lines()
        .find_map(|line| line.unwrap().trim().parse().ok())
        .unwrap();
    terminal.kill().unwrap();
    terminal.wait().unwrap();
    ends(nix::unistd::Pid::from_raw(nu));
}

#[cfg(unix)]
#[test]
fn a_signal_ends_a_traced_script_as_it_would_any() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    use std::os::unix::process::ExitStatusExt as _;

    let Some(dir) = scripts(&[(
        "wait.nu",
        "#!/usr/bin/env nus
try { print $nu.pid; sleep 1min } finally { print cleaned }
",
    )]) else {
        return;
    };
    let script = dir.path().join("wait.nu");
    let collector = Server::collector();
    let mut sent = Vec::new();
    let as_is = |nus: Command| nus;
    type Start = fn(Command) -> Command;
    let cases: &[(Signal, Start)] = &[
        (Signal::SIGTERM, as_is),
        (Signal::SIGINT, as_is),
        (Signal::SIGHUP, as_is),
        // Nushell handles this one also where a shell has started it in the background, to ignore it.
        #[cfg(target_os = "linux")]
        (Signal::SIGINT, |nus| ignoring("INT", &nus)),
        // Elsewhere the script goes on without the `nus` that this ends.
        #[cfg(target_os = "linux")]
        (Signal::SIGKILL, as_is),
    ];
    for (signal, start) in cases.iter().copied() {
        let ends = [&*collector.url, ""].map(|url| {
            let mut nus = start(traced(&script, url))
                // `SIGKILL` leaves the file with the spans behind.
                .env("TMPDIR", dir.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut out = BufReader::new(nus.stdout.take().unwrap());
            let mut nu = String::new();
            out.read_line(&mut nu).unwrap();
            let nu = Pid::from_raw(nu.trim().parse().unwrap());
            kill(Pid::from_raw(nus.id().cast_signed()), signal).unwrap();
            let status = nus.wait().unwrap();
            // Only `SIGKILL` leaves `nus` no time to wait for it.
            ends(nu);
            let mut rest = String::new();
            out.read_to_string(&mut rest).unwrap();
            (status.code(), status.signal(), rest)
        });
        assert_eq!(ends[0], ends[1], "{signal}");
        for trace in collector.traces() {
            sent.extend(attributes(&spans(trace)[0]));
        }
    }
    // On a busy machine, a trace can miss the short time it has after a signal.
    let named = |signal| sent.contains(&format!("error.type={signal}"));
    assert!(named(Signal::SIGTERM) || named(Signal::SIGHUP), "{sent:?}");
    assert!(!named(Signal::SIGKILL));
}

/// A server that a script hands over to may take the second one as an order to drop everything.
#[cfg(unix)]
#[test]
fn a_signal_reaches_what_a_script_becomes_once() {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::unistd::Pid;

    let collector = Server::collector();
    let Some((dir, mut nus)) = serving(&collector) else {
        return;
    };
    let pid = Pid::from_raw(nus.id().cast_signed());
    let mut out = BufReader::new(nus.stdout.take().unwrap());
    let mut said = String::new();
    out.read_line(&mut said).unwrap();
    // `nus` passes on what was for it alone, also after what the whole group had.
    let group = |pid, signal| killpg(pid, signal);
    for (send, signal, pause) in [
        (
            kill as fn(Pid, Signal) -> nix::Result<()>,
            Signal::SIGTERM,
            300,
        ),
        (group, Signal::SIGINT, 50),
        (group, Signal::SIGTERM, 300),
        (kill, Signal::SIGTERM, 300),
        (kill, Signal::SIGINT, 300),
    ] {
        send(pid, signal).unwrap();
        std::thread::sleep(Duration::from_millis(pause));
    }
    // As Ctrl-Z and `fg` do.
    for signal in [Signal::SIGSTOP, Signal::SIGCONT].iter().cycle().take(60) {
        killpg(pid, *signal).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    // A long stop, while `nus` still sees to the signal before it.
    for _ in 0..3 {
        for (signal, pause) in [
            (Signal::SIGCONT, Duration::from_micros(20)),
            (Signal::SIGSTOP, Duration::from_millis(600)),
            (Signal::SIGCONT, Duration::from_millis(100)),
        ] {
            killpg(pid, signal).unwrap();
            std::thread::sleep(pause);
        }
    }
    killpg(pid, Signal::SIGTERM).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(dir.path().join("done"), "").unwrap();
    out.read_to_string(&mut said).unwrap();
    nus.wait().unwrap();
    assert_eq!(said, "ready\nterm\nint\nterm\nterm\nint\nterm\n");
}

/// A script in a process group of its own that says which signals it gets, until there is a file `done`.
#[cfg(unix)]
fn serving(collector: &Server) -> Option<(tempfile::TempDir, std::process::Child)> {
    use std::os::unix::process::CommandExt as _;

    let dir = scripts(&[
        ("serve.nu", "#!/usr/bin/env nus\nexec sh serve.sh\n"),
        (
            "serve.sh",
            // It is busy all the time, as two signals at once count as one where it sleeps.
            "trap 'echo int' INT\ntrap 'echo term' TERM\necho ready\nwhile [ ! -e done ]; do :; done\n",
        ),
    ])?;
    let nus = traced(&dir.path().join("serve.nu"), &collector.url)
        .current_dir(dir.path())
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    Some((dir, nus))
}

/// The script can be ready before the process that tells whether the group had a signal.
#[cfg(target_os = "linux")]
#[test]
fn a_signal_to_the_group_as_a_script_starts_reaches_it_once() {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::unistd::Pid;

    let collector = Server::collector();
    let Some((dir, mut nus)) = serving(&collector) else {
        return;
    };
    let pid = Pid::from_raw(nus.id().cast_signed());
    // Hold that process back from its first moment on.
    let children = format!("/proc/{pid}/task/{pid}/children");
    let started = Instant::now();
    let witness = loop {
        assert!(started.elapsed() < Duration::from_secs(60));
        let found = std::fs::read_to_string(&children)
            .unwrap()
            .split_whitespace()
            .find(|child| {
                std::fs::read(format!("/proc/{child}/cmdline"))
                    .is_ok_and(|line| line.starts_with(b"nus-trace-witness"))
            })
            .map(|child| Pid::from_raw(child.parse().unwrap()));
        if let Some(found) = found {
            break found;
        }
    };
    kill(witness, Signal::SIGSTOP).unwrap();
    let mut out = BufReader::new(nus.stdout.take().unwrap());
    let mut said = String::new();
    out.read_line(&mut said).unwrap();
    killpg(pid, Signal::SIGTERM).unwrap();
    kill(witness, Signal::SIGCONT).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(dir.path().join("done"), "").unwrap();
    out.read_to_string(&mut said).unwrap();
    nus.wait().unwrap();
    assert_eq!(said, "ready\nterm\n");
}

#[test]
fn a_run_that_is_not_sampled_says_so_to_the_scripts_in_it() {
    let Some(dir) = scripts(&[("ask.nu", "#!/usr/bin/env nus\nprint $env.TRACEPARENT\n")]) else {
        return;
    };
    let collector = Server::collector();
    let output = traced(&dir.path().join("ask.nu"), &collector.url)
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .output()
        .unwrap();
    let around = text(&output.stdout);
    assert!(
        around.starts_with("00-") && around.trim_end().ends_with("-00"),
        "{around}"
    );
    assert!(collector.traces().is_empty());
}
