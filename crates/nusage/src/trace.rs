//! A trace of a script that runs, for an OpenTelemetry collector: a span for its command, and inside that the spans the script leaves in a file ([`SPAN`]).
//! It is on where the standard `OTEL_*` variables name a collector.
//!
//! `nus` becomes Nushell to run a script, so nothing of it is left to send the trace afterwards, and a script cannot do that itself once a signal ends it.
//! With tracing on, `nus` starts itself a second time, and that one runs the script as ever.
//! The first waits, sends the trace and ends in the same way.
//! A trace never changes a script: what goes wrong here is no error, and a collector gets [`LIMIT`] to answer.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

#[cfg(unix)]
use nix::sys::signal::Signal;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::{
    SpanContext, SpanId, SpanKind, Status, TraceContextExt as _, TraceFlags, TraceState,
};
use opentelemetry::{Context, InstrumentationScope, KeyValue, Value};
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::{
    Protocol, RetryPolicy, SpanExporter, WithExportConfig as _, WithHttpConfig as _,
    WithTonicConfig as _,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{Config, SamplingDecision, SpanData, SpanExporter as _};
use serde::Deserialize;

/// How a script records a span: part of every module and script that does.
pub(crate) const SPAN: &str = include_str!("trace/span.nu");

/// `with-span`, for the steps of a script. It needs [`SPAN`].
const WITH_SPAN: &str = include_str!("trace/with-span.nu");

/// The file the running script leaves its spans in, a JSON object on each line.
const FILE: &str = "NUS_TRACE_FILE";

/// Set on the `nus` that runs a traced script, to the process id of the one that sends the trace.
/// Another `nus` that inherits it has another parent.
const TRACED_BY: &str = "NUS_TRACED_BY";

/// The `TRACEPARENT` for a script whose trace the sampler has left out, so that the scripts it starts leave theirs out too.
static NOT_SAMPLED: OnceLock<String> = OnceLock::new();

/// How long a script waits at its end for the collector.
const LIMIT: Duration = Duration::from_secs(1);

/// The same for a script that a signal has ended: whoever sent it may soon use force.
const LIMIT_AFTER_SIGNAL: Duration = Duration::from_millis(200);

/// How long after a signal `nus observe` uses force.
const FORCE: Duration = Duration::from_millis(250);

/// What a collector that works gets in any case.
const LEAST: Duration = Duration::from_millis(50);

/// For how long nothing more is sent from a script and the ones it starts once the collector has let one wait in vain.
const RESPITE: Duration = Duration::from_secs(60);

/// Whether a script defines a `with-span` of its own, which a checker does not take beside another.
pub(crate) fn has_own_steps(source: &str) -> bool {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(|line| line.split(';'))
        .any(|statement| {
            let mut words = statement
                .split_whitespace()
                .skip_while(|word| *word == "export");
            words
                .next()
                .is_some_and(|word| ["def", "alias", "extern"].contains(&word))
                && words
                    .find(|word| !word.starts_with('-'))
                    .is_some_and(|name| name.trim_matches(['"', '\'', '`']) == "with-span")
        })
}

/// The definitions that a script needs for the `with-span` in it.
pub(crate) fn step_definitions(source: &str) -> Option<String> {
    source
        .contains("with-span")
        .then(|| format!("{SPAN}\n{WITH_SPAN}"))
}

/// What a plan reads in their place, on one line: the step runs, and recording it is no effect of the script.
pub(crate) fn step_outline(source: &str) -> Option<String> {
    (source.contains("with-span") && !has_own_steps(source))
        .then(|| "def with-span [name: string, step: closure]: any -> any { do $step }".to_string())
}

/// Run this command line in a second `nus`, trace the script it runs, and give the exit code.
/// `None` is for the caller to run the script: this is the second one, or there is nothing to trace.
pub(crate) fn run() -> Option<i32> {
    if is_traced() {
        // Killed for good, the first `nus` can pass nothing on, so this one and the Nushell it becomes end with it.
        #[cfg(target_os = "linux")]
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        return None;
    }
    if !is_on() {
        return None;
    }
    let trace = Trace::new()?;
    let mut script = Command::new(std::env::current_exe().ok()?);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::arg0(&mut script, std::env::args_os().next()?);
    script
        .args(std::env::args_os().skip(1))
        .env(TRACED_BY, std::process::id().to_string())
        .env(FILE, trace.file.path())
        .env("TRACEPARENT", traceparent(&trace.command));
    let start = SystemTime::now();
    let (status, asked) = match wait(&mut script)? {
        Ok(end) => end,
        // The script has started, so the caller must not run it again.
        Err(why) => {
            let _ = writeln!(
                io::stderr(),
                "nus: the exit code of the script is not known: {why}"
            );
            return Some(1);
        }
    };
    trace.send((start, SystemTime::now()), status, asked);
    Some(end_as(status))
}

/// Prepare the `nu` that is about to take this process's place for running the script of the command with this name.
pub(crate) fn begin(nu: &mut Command, name: &str) {
    if is_traced() {
        leave(
            std::env::var_os(FILE),
            &serde_json::json!({ "command": name }),
        );
        nu.env_remove(TRACED_BY);
        return;
    }
    if let Some(around) = NOT_SAMPLED.get() {
        nu.env("TRACEPARENT", around);
    }
    if std::env::var_os(FILE).is_some() {
        // Tracing is off for this script alone, inside one that has it on.
        nu.env_remove(FILE);
    }
}

fn is_traced() -> bool {
    std::env::var(TRACED_BY).is_ok_and(|first| {
        #[cfg(unix)]
        return first == nix::unistd::getppid().to_string();
        #[cfg(not(unix))]
        return !first.is_empty();
    })
}

/// The value of the first of these variables that is not empty, as OpenTelemetry takes an empty one for an unset one.
fn setting(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

fn collector() -> Option<String> {
    setting(&[
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ])
}

fn is_on() -> bool {
    collector().is_some()
        && setting(&["OTEL_SDK_DISABLED"]).is_none_or(|off| !off.eq_ignore_ascii_case("true"))
        && setting(&["OTEL_TRACES_EXPORTER"])
            .is_none_or(|to| to.split(',').any(|to| to.trim() == "otlp"))
}

struct Trace {
    /// The span around the command, which is not valid where there is none.
    parent: SpanContext,
    command: SpanContext,
    file: tempfile::NamedTempFile,
}

impl Trace {
    fn new() -> Option<Self> {
        let config = Config::default();
        let around = context(
            &setting(&["TRACEPARENT"]).unwrap_or_default(),
            setting(&["TRACESTATE"]),
        );
        let parent = around.span().span_context().clone();
        let trace_id = if parent.is_valid() {
            parent.trace_id()
        } else {
            config.id_generator.new_trace_id()
        };
        let sampled = config.sampler.should_sample(
            Some(&around),
            trace_id,
            "nus",
            &SpanKind::Internal,
            &[],
            &[],
        );
        let is_sampled = sampled.decision == SamplingDecision::RecordAndSample;
        let command = SpanContext::new(
            trace_id,
            config.id_generator.new_span_id(),
            TraceFlags::default().with_sampled(is_sampled),
            false,
            sampled.trace_state,
        );
        if !is_sampled {
            let _ = NOT_SAMPLED.set(traceparent(&command));
            return None;
        }
        Some(Self {
            command,
            parent,
            file: tempfile::Builder::new()
                .prefix("nus-trace-")
                .tempfile()
                .ok()?,
        })
    }

    /// `asked` is when a signal last told the script to end.
    fn send(self, during: (SystemTime, SystemTime), status: ExitStatus, asked: Option<Instant>) {
        let lines = lines(self.file.path());
        // It names the command once that runs: not for `--help`, or arguments that are refused.
        let Some(name) = lines.iter().find_map(|line| match line {
            Line::Command { command } => Some(command.clone()),
            _ => None,
        }) else {
            return;
        };
        // The file of the script that this one runs in, if any.
        let outer = std::env::var_os(FILE);
        let around = outer
            .as_deref()
            .map(|file| crate::trace::lines(file.as_ref()));
        let all = lines.iter().chain(around.iter().flatten());
        let mut lost = all
            .filter_map(|line| match line {
                Line::Lost { lost } => Some(*lost),
                _ => None,
            })
            .max()
            .filter(|at| seconds().abs_diff(*at) < RESPITE.as_secs());
        let mut spans = vec![self.command_span(name, during, status)];
        spans.extend(lines.into_iter().filter_map(|line| match line {
            Line::Span(span) => span.data(self.command.trace_state()),
            _ => None,
        }));
        drop(self.file);
        // What the script itself took to end is part of the time before force, unless that was longer.
        let limit = asked.map_or(LIMIT, |at| match at.elapsed() {
            took if took < FORCE => LIMIT_AFTER_SIGNAL.saturating_sub(took).max(LEAST),
            _ => LIMIT_AFTER_SIGNAL,
        });
        let sent = if lost.is_some() {
            Err("the collector did not answer a moment ago".to_string())
        } else {
            let (sent, answer) = std::sync::mpsc::channel();
            std::thread::spawn(move || sent.send(export(spans)));
            answer.recv_timeout(limit).unwrap_or_else(|_| {
                if asked.is_none() {
                    lost = Some(seconds());
                }
                Err(format!("no answer within {limit:?}"))
            })
        };
        if let Some(at) = lost {
            leave(outer, &serde_json::json!({ "lost": at }));
        }
        if let Err(why) = sent
            && setting(&["OTEL_LOG_LEVEL"]).is_some_and(|level| level == "debug")
        {
            let _ = writeln!(io::stderr(), "nus: the trace was not sent: {why}");
        }
    }

    fn command_span(
        &self,
        name: String,
        during: (SystemTime, SystemTime),
        status: ExitStatus,
    ) -> SpanData {
        let mut attributes = Vec::new();
        if let Some(code) = status.code() {
            attributes.push(KeyValue::new("process.exit.code", i64::from(code)));
        }
        let failed = match status.code() {
            Some(0) => None,
            Some(code) => Some(code.to_string()),
            None => Some(signal_name(status)),
        };
        span(
            self.command.clone(),
            &self.parent,
            SpanKind::Internal,
            name,
            during,
            attributes,
            failed,
        )
    }
}

/// What the file has on a line.
#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    Command {
        command: String,
    },
    /// When a script that this one started got no answer from the collector, in seconds.
    Lost {
        lost: u64,
    },
    Span(Recorded),
}

fn lines(file: &Path) -> Vec<Line> {
    let written = std::fs::read(file).unwrap_or_default();
    written
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

/// Add a line to such a file, if it is there.
fn leave(file: Option<OsString>, line: &serde_json::Value) {
    let _ = file
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        .and_then(|file| std::fs::OpenOptions::new().append(true).open(file))
        .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
}

fn seconds() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// A span as `nus span end` writes it.
#[derive(Deserialize)]
struct Recorded {
    id: String,
    /// The `TRACEPARENT` it began in.
    parent: String,
    start: u64,
    end: u64,
    name: String,
    kind: String,
    attributes: serde_json::Map<String, serde_json::Value>,
    failed: Option<String>,
}

impl Recorded {
    fn data(self, state: &TraceState) -> Option<SpanData> {
        let around = context(&self.parent, None);
        let parent = around.span().span_context().clone();
        if !parent.is_sampled() {
            return None;
        }
        let at = |nanoseconds| SystemTime::UNIX_EPOCH + Duration::from_nanos(nanoseconds);
        let attributes = self
            .attributes
            .into_iter()
            .filter_map(|(key, value)| Some(KeyValue::new(key, attribute(value)?)))
            .collect();
        Some(span(
            SpanContext::new(
                parent.trace_id(),
                SpanId::from_hex(&self.id).ok()?,
                TraceFlags::SAMPLED,
                false,
                state.clone(),
            ),
            &parent,
            if self.kind == "client" {
                SpanKind::Client
            } else {
                SpanKind::Internal
            },
            self.name,
            (at(self.start), at(self.end)),
            attributes,
            self.failed,
        ))
    }
}

fn attribute(value: serde_json::Value) -> Option<Value> {
    match value {
        serde_json::Value::String(text) => Some(text.into()),
        serde_json::Value::Number(number) => number.as_i64().map(Value::from),
        serde_json::Value::Bool(yes) => Some(yes.into()),
        _ => None,
    }
}

/// `failed` is a word for the kind of failure.
/// An error's own text stays out: it can hold anything.
fn span(
    span_context: SpanContext,
    parent: &SpanContext,
    span_kind: SpanKind,
    name: String,
    (start_time, end_time): (SystemTime, SystemTime),
    mut attributes: Vec<KeyValue>,
    failed: Option<String>,
) -> SpanData {
    let status = match failed {
        Some(kind) => {
            attributes.push(KeyValue::new("error.type", kind));
            Status::error("")
        }
        None => Status::Unset,
    };
    SpanData {
        span_context,
        parent_span_id: parent.span_id(),
        parent_span_is_remote: parent.is_remote(),
        span_kind,
        name: name.into(),
        start_time,
        end_time,
        attributes,
        dropped_attributes_count: 0,
        events: Default::default(),
        links: Default::default(),
        status,
        instrumentation_scope: InstrumentationScope::builder("nusage")
            .with_version(env!("CARGO_PKG_VERSION"))
            .build(),
    }
}

fn context(traceparent: &str, tracestate: Option<String>) -> Context {
    let mut carrier = HashMap::from([("traceparent".to_string(), traceparent.to_string())]);
    carrier.extend(tracestate.map(|state| ("tracestate".to_string(), state)));
    TraceContextPropagator::new().extract_with_context(&Context::new(), &carrier)
}

fn traceparent(span: &SpanContext) -> String {
    let flags = span.trace_flags().to_u8();
    format!("00-{}-{}-{flags:02x}", span.trace_id(), span.span_id())
}

/// Send the spans in one request, the way the `OTEL_*` variables say.
/// It is not tried again: nobody should wait for that.
fn export(spans: Vec<SpanData>) -> Result<(), String> {
    let protocol = setting(&[
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
    ]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|why| why.to_string())?;
    runtime.block_on(async {
        let builder = SpanExporter::builder();
        let once = RetryPolicy::disabled();
        let mut exporter = match protocol.as_deref() {
            Some("grpc") => {
                let builder = builder.with_tonic().with_retry_policy(once);
                // Left to itself, it trusts nobody.
                if collector().is_some_and(|url| url.starts_with("https:")) {
                    builder.with_tls_config(ClientTlsConfig::new().with_native_roots())
                } else {
                    builder
                }
                .build()
            }
            Some("http/json") => builder
                .with_http()
                .with_protocol(Protocol::HttpJson)
                .with_retry_policy(once)
                .build(),
            _ => builder
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_retry_policy(once)
                .build(),
        }
        .map_err(|why| why.to_string())?;
        exporter.set_resource(&resource());
        exporter.export(spans).await.map_err(|why| why.to_string())
    })
}

/// What the environment says the trace is from, which is `nus` where it names no service.
fn resource() -> Resource {
    let resource = Resource::builder().build();
    let named = resource
        .get(&"service.name".into())
        .is_some_and(|name| !name.as_str().starts_with("unknown_service"));
    if named {
        resource
    } else {
        Resource::builder().with_service_name("nus").build()
    }
}

/// How the script ended, and when a signal last told it to.
type End = (ExitStatus, Option<Instant>);

/// The signals that would have reached the script, had it taken this process's place.
#[cfg(unix)]
const PASSED: [Signal; 7] = [
    Signal::SIGINT,
    Signal::SIGTERM,
    Signal::SIGHUP,
    Signal::SIGQUIT,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
    Signal::SIGCONT,
];

/// Wait for the script, and meanwhile pass these signals on.
/// `None` means that the script has not started.
#[cfg(unix)]
fn wait(script: &mut Command) -> Option<io::Result<End>> {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use signal_hook::iterator::{SignalsInfo, exfiltrator::origin::WithOrigin};

    // A process that was started to ignore this one never learns how the script ended.
    signal_hook::flag::register(Signal::SIGCHLD as i32, Default::default()).ok()?;
    // The script must inherit what this process was started to ignore, and would not from one that handles it.
    let ignored = ignored();
    let (after, before): (Vec<_>, Vec<_>) = PASSED
        .map(|signal| signal as i32)
        .into_iter()
        .partition(|signal| ignored & (1 << (signal - 1)) != 0);
    let mut signals = SignalsInfo::<WithOrigin>::new(before).ok()?;
    let handle = signals.handle();
    let mut witness = Witness::new();
    let mut script = script.spawn().ok()?;
    // Now that it has, pass these on as well: a script can still handle them, as Nushell does with `SIGINT`.
    for signal in after {
        let _ = handle.add_signal(signal);
    }
    let pid = Pid::from_raw(script.id().cast_signed());
    let passing = std::thread::spawn(move || {
        let mut asked = None;
        for origin in &mut signals {
            let Ok(signal) = Signal::try_from(origin.signal) else {
                continue;
            };
            if !matches!(signal, Signal::SIGUSR1 | Signal::SIGUSR2 | Signal::SIGCONT) {
                asked = Some(Instant::now());
            }
            let had_it = witness.had(signal);
            // One without a sender is the terminal's, which signals the whole group.
            // Only when it closes, these two are for the leader of the session alone.
            let is_key =
                origin.process.is_none() && !matches!(signal, Signal::SIGHUP | Signal::SIGCONT);
            if !is_key && !had_it {
                let _ = kill(pid, signal);
            }
        }
        asked
    });
    let status = script.wait();
    handle.close();
    let asked = passing.join().ok().flatten();
    Some(status.map(|status| (status, asked)))
}

/// Another process in the group of the script, which says what signals have come to it.
/// Mise, Pitchfork and `nus observe` signal the whole group, and then the script needs no second signal from here: many a server takes that as an order to drop everything.
/// Nothing in a signal itself tells whether it was for the group or for this process alone.
#[cfg(unix)]
struct Witness {
    process: Option<std::process::Child>,
    /// When it last had each of [`PASSED`].
    last: [Option<Instant>; PASSED.len()],
}

/// The name that `nus` starts itself by to be one.
#[cfg(unix)]
pub const WITNESS: &str = "nus-trace-witness";

#[cfg(unix)]
impl Witness {
    fn new() -> Self {
        use nix::sys::signal::{SigSet, SigmaskHow};
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;
        // It inherits this. A signal that comes before it is ready for one waits, instead of ending it.
        let mask = SigSet::from_iter(PASSED).thread_swap_mask(SigmaskHow::SIG_BLOCK);
        let process = std::env::current_exe().and_then(|nus| {
            Command::new(nus)
                .arg0(WITNESS)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        });
        if let Ok(mask) = mask {
            let _ = mask.thread_set_mask();
        }
        Self {
            process: process.ok(),
            ..Self::none()
        }
    }

    /// Whether it had this signal just now, as this process did.
    fn had(&mut self, signal: Signal) -> bool {
        let Some(index) = PASSED.iter().position(|passed| *passed == signal) else {
            return false;
        };
        for wait in [0, 10] {
            // Not every sender knows the group: some go from process to process.
            std::thread::sleep(Duration::from_millis(wait));
            let had = self.ask().unwrap_or_default();
            for (at, last) in self.last.iter_mut().enumerate() {
                if had & (1 << at) != 0 {
                    *last = Some(Instant::now());
                }
            }
            // `timeout` signals the process and then its group, which would be one signal for the script.
            if self.last[index].is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
                return true;
            }
        }
        false
    }

    /// The signals it has had since it was last asked, a bit for each.
    /// The kernel gives a signal to a whole group at once, and to a process before that reads on, so one that has come here is in the answer.
    fn ask(&mut self) -> Option<u8> {
        use nix::errno::Errno;
        use nix::poll::{PollFd, PollFlags, poll};
        use std::io::Read as _;
        use std::os::fd::AsFd as _;
        let process = self.process.as_mut()?;
        process.stdin.as_mut()?.write_all(&[0]).ok()?;
        let answer = process.stdout.as_mut()?;
        let mut ready = [PollFd::new(answer.as_fd(), PollFlags::POLLIN)];
        // Half a second, in short turns: both processes may be stopped meanwhile, and only one turn of that counts.
        let turn = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        let answers = loop {
            let start = Instant::now();
            match poll(&mut ready, 50u8) {
                // Signals come here all the time, and end a turn.
                Ok(0) | Err(Errno::EINTR) if waited < turn * 10 => {
                    waited += start.elapsed().min(turn);
                }
                answers => break answers == Ok(1),
            }
        };
        // It may have been stopped, and this process not. Then it is of no more use.
        if !answers {
            drop(std::mem::replace(self, Self::none()));
            return None;
        }
        let mut had = [0];
        answer.read_exact(&mut had).ok()?;
        Some(had[0])
    }

    fn none() -> Self {
        Self {
            process: None,
            last: Default::default(),
        }
    }
}

#[cfg(unix)]
impl Drop for Witness {
    fn drop(&mut self) {
        if let Some(process) = &mut self.process {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// Be that process, for as long as the one that started it asks.
#[cfg(unix)]
pub fn witness() -> io::Result<i32> {
    use std::io::Read as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let had = PASSED.map(|_| Arc::new(AtomicBool::new(false)));
    for (signal, had) in PASSED.into_iter().zip(&had) {
        signal_hook::flag::register(signal as i32, had.clone())?;
    }
    nix::sys::signal::SigSet::from_iter(PASSED).thread_unblock()?;
    while io::stdin().read_exact(&mut [0]).is_ok() {
        let bits = had.iter().enumerate().map(|(at, had)| {
            let had = had.swap(false, Ordering::SeqCst);
            u8::from(had) << at
        });
        io::stdout().write_all(&[bits.sum()])?;
        io::stdout().flush()?;
    }
    Ok(0)
}

/// The signals this process was started to ignore, a bit for each, as `nohup` does with `SIGHUP` and a shell with `SIGINT` for a command in the background.
#[cfg(unix)]
fn ignored() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))?;
            u64::from_str_radix(mask.trim(), 16).ok()
        })
        // Not known without `/proc`, so any of them may be.
        .unwrap_or(u64::MAX)
}

#[cfg(not(unix))]
fn wait(script: &mut Command) -> Option<io::Result<End>> {
    Some(script.spawn().ok()?.wait().map(|status| (status, None)))
}

#[cfg(unix)]
fn signal_name(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .signal()
        .and_then(|signal| nix::sys::signal::Signal::try_from(signal).ok())
        .map_or_else(|| "signal".to_string(), |signal| signal.to_string())
}

#[cfg(not(unix))]
fn signal_name(_: ExitStatus) -> String {
    "signal".to_string()
}

/// End the way the script did: with its exit code, or by the same signal.
fn end_as(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            let _ = signal_hook::low_level::emulate_default_handler(signal);
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}
