//! Observe one foreground invocation. Each pipe preserves its own ordering.
//! The foreground child handles terminal interrupts. Signal the observer to cancel the group.
//! Output draining after child exit is bounded so detached writers never hang the observer.

use std::{
    collections::VecDeque,
    io::{self, Write as _},
    path::{Path, PathBuf},
    pin::pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nusage_model::{Execution, Framing, ParamKind};
#[cfg(not(any(unix, windows)))]
use process_wrap::tokio::KillOnDrop;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufWriter, Stdout},
    process::Command,
    time::sleep,
};

#[cfg(unix)]
mod terminal;

/// Runtime observation limits and stdio policy.
#[derive(Clone, Copy)]
pub(crate) struct Options {
    pub timeout_ms: Option<u64>,
    pub grace_ms: Option<u64>,
    pub drain_ms: Option<u64>,
    pub stdin_null: bool,
}

impl Options {
    fn grace(self) -> Duration {
        self.grace_ms
            .map(Duration::from_millis)
            .unwrap_or(SIGNAL_GRACE)
    }

    fn drain(self) -> Duration {
        self.drain_ms
            .map(Duration::from_millis)
            .unwrap_or(DRAIN_LIMIT)
    }
}

/// A validated observation target ready to spawn.
pub(crate) enum Prepared {
    Script { target: PathBuf, args: Vec<String> },
    Mise { target: PathBuf, args: Vec<String> },
    BinaryWrapper { bin: String, args: Vec<String> },
    ProtocolWrapper { code: String, pass_stdin: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Script,
    Mise,
    Wrapper,
}

/// Emit a terminal JSONL `finished` event for a pre-spawn validation failure and exit non-zero.
pub(crate) fn validation_failure(message: &str) -> Result<(), String> {
    let event = json!({
        "event": "finished",
        "reason": "validation",
        "exit_code": 1,
        "signal": null,
        "output_incomplete": false,
        "failure": {
            "kind": "validation",
            "message": message,
        }
    });
    let mut line = serde_json::to_vec(&event).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    out.write_all(&line).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    std::process::exit(1);
}

/// Prepare a `.kdl` protocol/HTTP wrapper command for observed execution via Nushell.
///
/// Rebinds the checked explicit CLI arguments against the live environment rather than draft-validation context facts.
pub(crate) fn prepare_protocol_wrapper(
    source: &Path,
    overlays: &[PathBuf],
    mapping: &Path,
    argv: &[String],
    stdin_null: bool,
) -> Result<Prepared, String> {
    let live_facts = crate::SpecContext::default();
    let mut assembled =
        crate::explain::wrapper::model_declarations(source, overlays, Some(mapping), &live_facts)
            .map_err(|e| e.to_string())?;
    crate::route::prepare_choices(&mut assembled, true);
    let parsed = usage::parse::Parser::new(&assembled.spec)
        .parse(argv)
        .map_err(|e| e.to_string())?;
    assembled
        .apply_route(&parsed.cmds)
        .map_err(|e| e.to_string())?;
    let tree = nusage_model::model_with_context(&assembled, Some(&live_facts))
        .map_err(|e| e.to_string())?;
    let selected = crate::route::command_path(&parsed);
    let command = tree
        .commands
        .iter()
        .find(|candidate| candidate.path == selected)
        .ok_or_else(|| format!("no command for `{selected}`"))?;
    let record =
        crate::interpret::usage_record(command, &parsed, Some(&tree), Some(&assembled.headers))?;
    let module_text =
        crate::generate_with(source, None, overlays, Some(mapping)).map_err(|e| e.to_string())?;
    let module_file = written_wrapper(&tree.bin, &module_text)
        .map_err(|e| format!("cannot cache wrapper: {e}"))?;

    let mut invocation = if command.path.is_root() {
        nusage_nu::word(&tree.bin)
    } else {
        format!(
            "{} {}",
            nusage_nu::word(&tree.bin),
            command
                .path
                .words()
                .iter()
                .map(|w| nusage_nu::word(w))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };

    let flags_val = record.get_data_by_key("flags");
    for param in command.flags.iter().filter(|p| !p.clause) {
        let Some(value) = flags_val
            .as_ref()
            .and_then(|rec| rec.get_data_by_key(&param.key))
        else {
            continue;
        };
        let long = param
            .nushell_long()
            .unwrap_or_else(|| param.usage_name.clone());
        match param.kind {
            ParamKind::Switch => {
                if value.as_bool().unwrap_or(false) {
                    invocation.push_str(&format!(" --{long}"));
                } else if let Some(negate) = &param.negate
                    && param
                        .default
                        .as_ref()
                        .and_then(|v| v.as_bool().ok())
                        .unwrap_or(false)
                {
                    invocation.push_str(&format!(" --{negate}"));
                }
            }
            ParamKind::Count => {
                if let Ok(count) = value.as_int()
                    && count > 0
                {
                    invocation.push_str(&format!(" --{long} ({count})"));
                }
            }
            ParamKind::Repeated => {
                if let Ok(items) = value.as_list()
                    && !items.is_empty()
                {
                    invocation.push_str(&format!(" --{long} ({})", nusage_nu::nuon(&value)));
                }
            }
            ParamKind::Valued => {
                if !value.is_nothing() {
                    invocation.push_str(&format!(" --{long} ({})", nusage_nu::nuon(&value)));
                }
            }
            ParamKind::Required | ParamKind::Optional | ParamKind::Rest => {}
        }
    }

    let args_val = record.get_data_by_key("args");
    let non_rest: Vec<_> = command
        .positionals
        .iter()
        .filter(|p| !p.clause && p.kind != ParamKind::Rest)
        .collect();
    let rest_param = command
        .positionals
        .iter()
        .find(|p| !p.clause && p.kind == ParamKind::Rest);
    let rest_items = rest_param
        .and_then(|p| {
            args_val
                .as_ref()
                .and_then(|rec| rec.get_data_by_key(&p.key))
        })
        .and_then(|v| v.into_list().ok())
        .unwrap_or_default();
    let positional_values: Vec<_> = non_rest
        .iter()
        .map(|p| {
            args_val
                .as_ref()
                .and_then(|rec| rec.get_data_by_key(&p.key))
                .unwrap_or_else(|| nu_protocol::Value::nothing(nu_protocol::Span::unknown()))
        })
        .collect();
    let keep_until = if !rest_items.is_empty() {
        positional_values.len()
    } else {
        positional_values
            .iter()
            .rposition(|v| !v.is_nothing())
            .map_or(0, |idx| idx + 1)
    };
    for value in &positional_values[..keep_until] {
        invocation.push_str(&format!(" ({})", nusage_nu::nuon(value)));
    }
    for item in &rest_items {
        invocation.push_str(&format!(" ({})", nusage_nu::nuon(item)));
    }

    let body_media = match &command.execution {
        Execution::Request(req) => req.body.as_ref().map(|b| b.media.as_str()),
        Execution::Graphql(call) if call.body_var.is_some() => Some("application/json"),
        Execution::Rpc(call) if call.body.is_some() => Some("application/json"),
        Execution::Mcp(call) if call.body.is_some() => Some("application/json"),
        Execution::Grpc(call) if call.body.is_some() => Some("application/json"),
        _ => None,
    };
    let has_stdin = !stdin_null && crate::interpret::stdin_is_stream();
    let pass_stdin = body_media.is_some() && has_stdin;
    let pipe_prefix = match body_media {
        Some(media) if pass_stdin && media.to_ascii_lowercase().contains("json") => {
            "($in | from json) | "
        }
        Some(_) if pass_stdin => "$in | ",
        _ => "",
    };
    let output_suffix = match command.structured.as_ref().map(|s| s.framing) {
        Some(Framing::Json) => " | to json --raw",
        Some(Framing::Jsonl) => " | each --keep-empty { to json --raw } | str join (char nl)",
        _ => "",
    };
    let code = format!(
        "use {} *\n{pipe_prefix}{invocation}{output_suffix}\n",
        nusage_nu::word(&module_file.to_string_lossy()),
    );
    Ok(Prepared::ProtocolWrapper { code, pass_stdin })
}

fn written_wrapper(bin: &str, text: &str) -> io::Result<PathBuf> {
    let name = crate::common::fnv1a(text.bytes());
    let dir = crate::common::cache_dir()
        .join("nusage")
        .join("wrappers")
        .join(name);
    let stem: String = bin
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if stem.is_empty() { "wrapper" } else { &stem };
    let file = dir.join(format!("{stem}.nu"));
    if std::fs::read_to_string(&file).ok().as_deref() == Some(text) {
        return Ok(file);
    }
    std::fs::create_dir_all(&dir)?;
    let partial = dir.join(format!(".{stem}.{}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, &file)?;
    Ok(file)
}

pub(crate) fn run(prepared: Prepared, options: Options) -> Result<(), String> {
    let (mut command, kind) = match prepared {
        Prepared::Script { target, args } => {
            let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
            command.arg(target).args(args);
            (command, TargetKind::Script)
        }
        Prepared::Mise { target, args } => {
            let mut command = Command::new("mise");
            command.arg("run").arg(target).args(args);
            (command, TargetKind::Mise)
        }
        Prepared::BinaryWrapper { bin, args } => {
            let mut command = Command::new(bin);
            command.args(args);
            (command, TargetKind::Wrapper)
        }
        Prepared::ProtocolWrapper { code, pass_stdin } => {
            let mut command = Command::new(crate::nu::real_nu());
            command.arg("-n");
            if pass_stdin {
                command.arg("--stdin");
            }
            command.arg("-c").arg(code);
            (command, TargetKind::Wrapper)
        }
    };
    command
        .stdin(if options.stdin_null {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let code = observe(command.into(), options, kind).map_err(|e| e.to_string())?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Cancellation {
    Interrupt,
    Terminate,
    #[cfg(unix)]
    Hangup,
    Timeout,
}

const SIGNAL_GRACE: Duration = Duration::from_millis(250);
const DRAIN_LIMIT: Duration = Duration::from_millis(250);
#[cfg(unix)]
const GROUP_POLL_INTERVAL: Duration = Duration::from_millis(15);
#[cfg(unix)]
const POST_KILL_DRAIN_LIMIT: Duration = Duration::from_millis(500);
const STDERR_TAIL_MAX_BYTES: usize = 1024 * 1024;

/// Bounded tracker for trailing stderr bytes.
///
/// Distinguishes a `#!/usr/bin/env nus` typed-error `Err` envelope (single-line or multiline JSON/NUON) from an ordinary `exit 3` without buffering unbounded stderr in memory.
struct StderrTail {
    tail: VecDeque<u8>,
}

impl StderrTail {
    fn new() -> Self {
        Self {
            tail: VecDeque::new(),
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= STDERR_TAIL_MAX_BYTES {
            self.tail.clear();
            self.tail
                .extend(&bytes[bytes.len() - STDERR_TAIL_MAX_BYTES..]);
        } else {
            let overflow = self
                .tail
                .len()
                .saturating_add(bytes.len())
                .saturating_sub(STDERR_TAIL_MAX_BYTES);
            if overflow > 0 {
                self.tail.drain(..overflow);
            }
            self.tail.extend(bytes);
        }
    }

    fn is_typed_error_envelope(&mut self) -> bool {
        let trimmed = self.tail.make_contiguous().trim_ascii_end();
        let utf8_tail = longest_valid_utf8_suffix(trimmed);
        if !utf8_tail.as_bytes().contains(&b'}') {
            return false;
        }
        let prefix_len = trimmed.len() - utf8_tail.len();
        let starts_at_line_start = prefix_len == 0 || trimmed[prefix_len - 1] == b'\n';
        let Some((start, end, max_depth)) = trailing_record_span(utf8_tail, starts_at_line_start)
        else {
            return false;
        };
        let candidate = &utf8_tail[start..end];
        if max_depth > MAX_RECURSIVE_NUON_DEPTH {
            return is_typed_error_deep(candidate);
        }
        match try_typed_error_json(candidate) {
            Some(matched) => matched,
            None => is_typed_error_nuon(candidate),
        }
    }
}

/// Return the longest valid trailing UTF-8 suffix of `bytes` in a single linear backward pass.
fn longest_valid_utf8_suffix(bytes: &[u8]) -> &str {
    let mut pos = bytes.len();
    while pos > 0 {
        let last = bytes[pos - 1];
        if last < 0x80 {
            pos -= 1;
        } else if (last & 0xC0) == 0x80 {
            // Walk backward over at most 3 continuation bytes to reach the leading byte.
            let mut start = pos - 1;
            let mut conts = 1usize;
            while start > 0 && conts < 4 && (bytes[start - 1] & 0xC0) == 0x80 {
                start -= 1;
                conts += 1;
            }
            if start == 0 || conts > 3 {
                break;
            }
            start -= 1;
            if std::str::from_utf8(&bytes[start..pos]).is_ok() {
                pos = start;
            } else {
                break;
            }
        } else {
            // Orphaned leading byte or invalid UTF-8 byte (`0xC0..=0xFF`).
            break;
        }
    }
    std::str::from_utf8(&bytes[pos..]).unwrap_or("")
}

const MAX_ENVELOPE_SCAN_RESTARTS: usize = 4;
// `nu_parser` uses large debug stack frames per nested `{...}` / `[...]` level, so
// anything deeper than 16 switches to the zero-recursion iterative validator to stay
// safely within 2 MiB Tokio/test thread stacks in debug builds.
const MAX_RECURSIVE_NUON_DEPTH: usize = 16;

fn is_raw_string_opener_boundary(bytes: &[u8], start: usize, r_idx: usize) -> bool {
    r_idx == start
        || bytes[r_idx - 1].is_ascii_whitespace()
        || matches!(bytes[r_idx - 1], b':' | b',' | b'[' | b'{' | b'(' | b';')
}

fn is_at_line_start(bytes: &[u8], start: usize, pos: usize, start_is_line_start: bool) -> bool {
    let mut i = pos;
    while i > start {
        i -= 1;
        match bytes[i] {
            b'\n' => return true,
            b' ' | b'\t' | b'\r' => continue,
            _ => return false,
        }
    }
    start_is_line_start
}

fn is_at_column_zero(bytes: &[u8], start: usize, pos: usize, start_is_line_start: bool) -> bool {
    if pos == start {
        start_is_line_start
    } else {
        bytes[pos - 1] == b'\n'
    }
}

fn is_nuon_continuation_delimiter(byte: u8) -> bool {
    matches!(byte, b':' | b',' | b'[' | b'{' | b'(')
}

fn next_line_start(bytes: &[u8], after: usize) -> Option<usize> {
    let mut i = after;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return (i + 1 < bytes.len()).then_some(i + 1);
        }
        i += 1;
    }
    None
}

/// Suffix frontier of raw-string closing runs (`'` followed by consecutive `#`s), strictly increasing in byte offset and strictly decreasing in hash count.
/// Built lazily at most once per buffer in O(N) so arbitrarily many unclosed `r#*'...` openers across arbitrary hash counts skip in amortized O(1) via a monotonic per-pass cursor (strict O(N) total).
fn build_raw_close_frontier(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut frontier = Vec::new();
    let mut best = 0usize;
    let mut hashes = 0usize;
    for pos in (0..bytes.len()).rev() {
        match bytes[pos] {
            b'#' => hashes += 1,
            b'\'' => {
                if hashes > best {
                    best = hashes;
                    frontier.push((pos, hashes));
                }
                hashes = 0;
            }
            _ => hashes = 0,
        }
    }
    frontier.reverse();
    frontier
}

/// Memoized EOF-unclosed string bounds shared across scan passes so no delimiter kind scans to EOF more than once (strict O(N) even across 50,000+ broken quoted/raw-string lines or distinct raw-string hash counts).
struct UnclosedBounds {
    double_from: usize,
    single_from: usize,
    backtick_from: usize,
    raw_frontier: Option<Vec<(usize, usize)>>,
}

impl Default for UnclosedBounds {
    fn default() -> Self {
        Self {
            double_from: usize::MAX,
            single_from: usize::MAX,
            backtick_from: usize::MAX,
            raw_frontier: None,
        }
    }
}

impl UnclosedBounds {
    /// Check whether a raw string with `hashes` `#`s starting at `body_start` cannot close before EOF, advancing the monotonic per-pass `cursor` left-to-right in amortized O(1).
    fn is_raw_unclosed(&self, cursor: &mut usize, body_start: usize, hashes: usize) -> bool {
        let Some(frontier) = self.raw_frontier.as_deref() else {
            return false;
        };
        while *cursor < frontier.len() && frontier[*cursor].0 < body_start {
            *cursor += 1;
        }
        let max_hashes = frontier.get(*cursor).map_or(0, |&(_, count)| count);
        hashes > max_hashes
    }

    fn ensure_raw_frontier(&mut self, bytes: &[u8]) {
        if self.raw_frontier.is_none() {
            self.raw_frontier = Some(build_raw_close_frontier(bytes));
        }
    }
}

#[derive(Clone, Copy)]
enum Delim {
    Brace { open: usize, can_promote: bool },
    Bracket,
    Paren,
}

#[derive(Clone, Copy)]
struct OpenFrame {
    delim: Delim,
    /// Maximum nesting depth observed within this open delimiter's subtree (`1` for a flat container).
    subtree_depth: usize,
}

#[derive(Clone, Copy)]
struct MultilineGroup {
    first: usize,
    last: usize,
}

impl MultilineGroup {
    fn record(slot: &mut Option<Self>, open_pos: usize) {
        match slot {
            Some(group) => group.last = open_pos,
            None => {
                *slot = Some(Self {
                    first: open_pos,
                    last: open_pos,
                });
            }
        }
    }
}

enum ForwardScan {
    Candidate {
        start: usize,
        end: usize,
        max_depth: usize,
    },
    RestartAfter(MultilineGroup),
    NoMatch,
}

/// Forward stack-based NUON/JSON lexer over `bytes[start..]` in one strict O(N) pass.
///
/// Tracks `{`/`}`, `[`/`]`, and `(`/`)` collection nesting plus per-candidate maximum nesting depth in O(1) per delimiter, skips Nu `# ...` line comments (start-of-input or preceded by ASCII whitespace, terminating strictly on `\n` per Nu 0.117's lexer) everywhere outside strings, ignores bare prose quotes while `open_stack` is empty, refuses to promote or restart past multiline strings while inside any unclosed `[` list or `(` group, and lexes `"..."`, `'...'`, `` `...` ``, and `r#*'...'#*` raw strings strictly left-to-right inside collections with memoized EOF-unclosed skipping and a monotonic frontier cursor so arbitrarily many broken diagnostic lines remain strict O(N).
fn scan_trailing_record_from(
    bytes: &[u8],
    start: usize,
    start_is_line_start: bool,
    unclosed: &mut UnclosedBounds,
) -> ForwardScan {
    let mut open_stack: Vec<OpenFrame> = Vec::new();
    let mut list_depth: usize = 0;
    let mut paren_depth: usize = 0;
    let mut last_closed: Option<(usize, usize, bool, usize)> = None;
    let mut trailing_non_ws = false;
    let mut last_sig_byte: Option<u8> = None;
    let mut current_group_multiline_string: Option<MultilineGroup> = None;
    let mut raw_frontier_cursor: usize = 0;

    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        // Nu/NUON line comment: `#` at start of scan or preceded by ASCII whitespace,
        // terminating only on `\n` (never bare `\r`; CRLF `\r\n` terminates at `\n`).
        if b == b'#'
            && ((i == start && start_is_line_start)
                || (i > start && bytes[i - 1].is_ascii_whitespace()))
        {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'{' {
            if open_stack.is_empty() {
                if is_at_line_start(bytes, start, i, start_is_line_start) {
                    current_group_multiline_string = None;
                    open_stack.push(OpenFrame {
                        delim: Delim::Brace {
                            open: i,
                            can_promote: true,
                        },
                        subtree_depth: 1,
                    });
                }
            } else {
                // Only promote a `{` nested inside an unclosed outer `{` as an independent
                // top-level envelope when not inside any unclosed `[` list or `(` group,
                // it begins at column 0 (no indentation), AND the last non-whitespace,
                // non-comment byte before it is not a NUON continuation delimiter.
                let can_promote = list_depth == 0
                    && paren_depth == 0
                    && is_at_column_zero(bytes, start, i, start_is_line_start)
                    && !last_sig_byte.is_some_and(is_nuon_continuation_delimiter);
                open_stack.push(OpenFrame {
                    delim: Delim::Brace {
                        open: i,
                        can_promote,
                    },
                    subtree_depth: 1,
                });
            }
            trailing_non_ws = true;
            last_sig_byte = Some(b'{');
            i += 1;
            continue;
        }
        if b == b'}' {
            if let Some(OpenFrame {
                delim: Delim::Brace { open, can_promote },
                subtree_depth,
            }) = open_stack.last().copied()
            {
                open_stack.pop();
                if let Some(parent) = open_stack.last_mut() {
                    parent.subtree_depth = parent.subtree_depth.max(subtree_depth + 1);
                }
                last_closed = Some((open, i + 1, can_promote, subtree_depth));
                trailing_non_ws = false;
            } else {
                trailing_non_ws = true;
            }
            last_sig_byte = Some(b'}');
            i += 1;
            continue;
        }
        if b == b'[' {
            if open_stack.is_empty() {
                if is_at_line_start(bytes, start, i, start_is_line_start) {
                    current_group_multiline_string = None;
                    open_stack.push(OpenFrame {
                        delim: Delim::Bracket,
                        subtree_depth: 1,
                    });
                    list_depth += 1;
                }
            } else {
                open_stack.push(OpenFrame {
                    delim: Delim::Bracket,
                    subtree_depth: 1,
                });
                list_depth += 1;
            }
            trailing_non_ws = true;
            last_sig_byte = Some(b'[');
            i += 1;
            continue;
        }
        if b == b']' {
            if let Some(OpenFrame {
                delim: Delim::Bracket,
                subtree_depth,
            }) = open_stack.last().copied()
            {
                open_stack.pop();
                list_depth -= 1;
                if let Some(parent) = open_stack.last_mut() {
                    parent.subtree_depth = parent.subtree_depth.max(subtree_depth + 1);
                }
            }
            trailing_non_ws = true;
            last_sig_byte = Some(b']');
            i += 1;
            continue;
        }
        if b == b'(' {
            if open_stack.is_empty() {
                if is_at_line_start(bytes, start, i, start_is_line_start) {
                    current_group_multiline_string = None;
                    open_stack.push(OpenFrame {
                        delim: Delim::Paren,
                        subtree_depth: 1,
                    });
                    paren_depth += 1;
                }
            } else {
                open_stack.push(OpenFrame {
                    delim: Delim::Paren,
                    subtree_depth: 1,
                });
                paren_depth += 1;
            }
            trailing_non_ws = true;
            last_sig_byte = Some(b'(');
            i += 1;
            continue;
        }
        if b == b')' {
            if let Some(OpenFrame {
                delim: Delim::Paren,
                subtree_depth,
            }) = open_stack.last().copied()
            {
                open_stack.pop();
                paren_depth -= 1;
                if let Some(parent) = open_stack.last_mut() {
                    parent.subtree_depth = parent.subtree_depth.max(subtree_depth + 1);
                }
            }
            trailing_non_ws = true;
            last_sig_byte = Some(b')');
            i += 1;
            continue;
        }
        // Any non-whitespace, non-comment token after a closed record invalidates it as trailing.
        trailing_non_ws = true;
        if open_stack.is_empty() {
            // Outside NUON collections: ignore bare prose quotes such as `warning: can't read`.
            last_sig_byte = Some(b);
            i += 1;
            continue;
        }

        // Inside a NUON collection (`!open_stack.is_empty()`): lex NUON/JSON string literals left-to-right.
        match b {
            b'"' => {
                let open_pos = i;
                let body_start = i + 1;
                if body_start >= unclosed.double_from {
                    if list_depth == 0
                        && paren_depth == 0
                        && let Some(group) = current_group_multiline_string
                    {
                        return ForwardScan::RestartAfter(group);
                    }
                    last_sig_byte = Some(b'"');
                    i = body_start;
                    continue;
                }
                i = body_start;
                let mut crossed_nl = false;
                let mut closed = false;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => {
                            if i + 1 < bytes.len() {
                                if bytes[i + 1] == b'\n' {
                                    crossed_nl = true;
                                }
                                i += 2;
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        b'"' => {
                            i += 1;
                            closed = true;
                            break;
                        }
                        b'\n' => {
                            crossed_nl = true;
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                if closed {
                    if crossed_nl && list_depth == 0 && paren_depth == 0 {
                        MultilineGroup::record(&mut current_group_multiline_string, open_pos);
                    }
                    last_sig_byte = Some(b'"');
                } else {
                    unclosed.double_from = unclosed.double_from.min(body_start);
                    if list_depth == 0
                        && paren_depth == 0
                        && let Some(group) = current_group_multiline_string
                    {
                        return ForwardScan::RestartAfter(group);
                    }
                    last_sig_byte = Some(b'"');
                    i = body_start;
                }
            }
            b'\'' | b'`' => {
                let quote = b;
                let open_pos = i;
                let body_start = i + 1;
                let unclosed_from = if quote == b'\'' {
                    &mut unclosed.single_from
                } else {
                    &mut unclosed.backtick_from
                };
                if body_start >= *unclosed_from {
                    if list_depth == 0
                        && paren_depth == 0
                        && let Some(group) = current_group_multiline_string
                    {
                        return ForwardScan::RestartAfter(group);
                    }
                    last_sig_byte = Some(quote);
                    i = body_start;
                    continue;
                }
                i = body_start;
                let mut crossed_nl = false;
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        crossed_nl = true;
                    }
                    i += 1;
                }
                if closed {
                    if crossed_nl && list_depth == 0 && paren_depth == 0 {
                        MultilineGroup::record(&mut current_group_multiline_string, open_pos);
                    }
                    last_sig_byte = Some(quote);
                } else {
                    *unclosed_from = (*unclosed_from).min(body_start);
                    if list_depth == 0
                        && paren_depth == 0
                        && let Some(group) = current_group_multiline_string
                    {
                        return ForwardScan::RestartAfter(group);
                    }
                    last_sig_byte = Some(quote);
                    i = body_start;
                }
            }
            b'r' if is_raw_string_opener_boundary(bytes, start, i) => {
                let open_pos = i;
                let mut k = 0usize;
                while i + 1 + k < bytes.len() && bytes[i + 1 + k] == b'#' {
                    k += 1;
                }
                if k > 0 && i + 1 + k < bytes.len() && bytes[i + 1 + k] == b'\'' {
                    let body_start = i + 1 + k + 1;
                    if unclosed.is_raw_unclosed(&mut raw_frontier_cursor, body_start, k) {
                        if list_depth == 0
                            && paren_depth == 0
                            && let Some(group) = current_group_multiline_string
                        {
                            return ForwardScan::RestartAfter(group);
                        }
                        last_sig_byte = Some(b'\'');
                        i = body_start;
                        continue;
                    }
                    let mut j = body_start;
                    let mut crossed_nl = false;
                    let mut closed = None;
                    while j < bytes.len() {
                        if bytes[j] == b'\'' {
                            let mut hashes = 0usize;
                            let mut p = j + 1;
                            while p < bytes.len() && bytes[p] == b'#' && hashes < k {
                                hashes += 1;
                                p += 1;
                            }
                            if hashes == k {
                                closed = Some(p);
                                break;
                            }
                            // Bytes in `j + 1..p` are all `#` (never `'`), so advancing `j = p`
                            // visits every byte at most once (strict O(N)).
                            j = p;
                        } else {
                            if bytes[j] == b'\n' {
                                crossed_nl = true;
                            }
                            j += 1;
                        }
                    }
                    if let Some(end_pos) = closed {
                        if crossed_nl && list_depth == 0 && paren_depth == 0 {
                            MultilineGroup::record(&mut current_group_multiline_string, open_pos);
                        }
                        last_sig_byte = Some(b'#');
                        i = end_pos;
                    } else {
                        unclosed.ensure_raw_frontier(bytes);
                        if list_depth == 0
                            && paren_depth == 0
                            && let Some(group) = current_group_multiline_string
                        {
                            return ForwardScan::RestartAfter(group);
                        }
                        last_sig_byte = Some(b'\'');
                        i = body_start;
                    }
                } else {
                    last_sig_byte = Some(if k > 0 { b'#' } else { b'r' });
                    i += 1 + k;
                }
            }
            _ => {
                last_sig_byte = Some(b);
                i += 1;
            }
        }
    }

    if let Some((rec_start, rec_end, can_promote, max_depth)) = last_closed
        && !trailing_non_ws
    {
        if open_stack.is_empty() || can_promote {
            return ForwardScan::Candidate {
                start: rec_start,
                end: rec_end,
                max_depth,
            };
        }
        // Cleanly balanced nested record inside an unclosed outer structure that is not an
        // independent column-0 envelope: do not restart past earlier multiline fields to bypass it.
        return ForwardScan::NoMatch;
    }
    if list_depth == 0
        && paren_depth == 0
        && let Some(group) = current_group_multiline_string
    {
        return ForwardScan::RestartAfter(group);
    }
    ForwardScan::NoMatch
}

/// Locate the trailing balanced JSON/NUON record in `text` (allowing trailing whitespace and Nu `#` line comments) in strict O(N) time with memoized EOF-unclosed string skipping and bounded restarts.
fn trailing_record_span(
    text: &str,
    text_starts_at_line_start: bool,
) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut unclosed = UnclosedBounds::default();
    let mut pending_starts = VecDeque::from([0usize]);
    let mut tried = Vec::with_capacity(MAX_ENVELOPE_SCAN_RESTARTS + 1);

    for _ in 0..=MAX_ENVELOPE_SCAN_RESTARTS {
        let start = pending_starts.pop_front()?;
        if tried.contains(&start) {
            continue;
        }
        tried.push(start);
        let start_is_line_start = start > 0 || text_starts_at_line_start;
        match scan_trailing_record_from(bytes, start, start_is_line_start, &mut unclosed) {
            ForwardScan::Candidate {
                start: s,
                end: e,
                max_depth,
            } => return Some((s, e, max_depth)),
            ForwardScan::RestartAfter(group) => {
                for anchor in [group.last, group.first] {
                    if let Some(next) = next_line_start(bytes, anchor)
                        && next > start
                        && !tried.contains(&next)
                        && !pending_starts.contains(&next)
                    {
                        pending_starts.push_back(next);
                    }
                }
            }
            ForwardScan::NoMatch => {}
        }
    }
    None
}

fn skip_nuon_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'#') && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        break;
    }
    i
}

fn parse_hex_u32(slice: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(slice).ok()?;
    u32::from_str_radix(s, 16).ok()
}

fn scan_nuon_double_string(bytes: &[u8], start: usize) -> Option<(usize, String)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    let mut chunk_start = i;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                out.push_str(std::str::from_utf8(&bytes[chunk_start..i]).ok()?);
                return Some((i + 1, out));
            }
            b'\\' => {
                out.push_str(std::str::from_utf8(&bytes[chunk_start..i]).ok()?);
                i += 1;
                let esc = *bytes.get(i)?;
                i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'\'' => out.push('\''),
                    b'(' => out.push('('),
                    b')' => out.push(')'),
                    b'{' => out.push('{'),
                    b'}' => out.push('}'),
                    b'$' => out.push('$'),
                    b'^' => out.push('^'),
                    b'#' => out.push('#'),
                    b'|' => out.push('|'),
                    b'~' => out.push('~'),
                    b'a' => out.push('\x07'),
                    b'b' => out.push('\x08'),
                    b'e' => out.push('\x1b'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if bytes.get(i) == Some(&b'{') {
                            // Nu Unicode escape: `\u{HEX}` (1..=6 hex digits).
                            let hex_start = i + 1;
                            let mut j = hex_start;
                            while j < bytes.len()
                                && bytes[j].is_ascii_hexdigit()
                                && j - hex_start < 6
                            {
                                j += 1;
                            }
                            if j == hex_start || bytes.get(j) != Some(&b'}') {
                                return None;
                            }
                            let code = parse_hex_u32(&bytes[hex_start..j])?;
                            let ch = char::from_u32(code)?;
                            out.push(ch);
                            i = j + 1;
                        } else {
                            // JSON Unicode escape: `\uXXXX` (with UTF-16 surrogate pairs).
                            if i + 4 > bytes.len()
                                || !bytes[i..i + 4].iter().all(u8::is_ascii_hexdigit)
                            {
                                return None;
                            }
                            let code = parse_hex_u32(&bytes[i..i + 4])?;
                            i += 4;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if bytes.get(i..i + 2) != Some(b"\\u")
                                    || i + 6 > bytes.len()
                                    || !bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit)
                                {
                                    return None;
                                }
                                let low = parse_hex_u32(&bytes[i + 2..i + 6])?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return None;
                                }
                                i += 6;
                                let combined = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                out.push(char::from_u32(combined)?);
                            } else {
                                out.push(char::from_u32(code)?);
                            }
                        }
                    }
                    _ => return None,
                }
                chunk_start = i;
            }
            _ => i += 1,
        }
    }
    None
}

fn scan_nuon_simple_string(bytes: &[u8], start: usize, quote: u8) -> Option<(usize, &str)> {
    if bytes.get(start) != Some(&quote) {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            return Some((i + 1, std::str::from_utf8(&bytes[start + 1..i]).ok()?));
        }
        i += 1;
    }
    None
}

fn scan_nuon_raw_string(bytes: &[u8], start: usize) -> Option<(usize, &str)> {
    if bytes.get(start) != Some(&b'r') {
        return None;
    }
    let mut k = 0usize;
    while start + 1 + k < bytes.len() && bytes[start + 1 + k] == b'#' {
        k += 1;
    }
    if k == 0 || bytes.get(start + 1 + k) != Some(&b'\'') {
        return None;
    }
    let body_start = start + 1 + k + 1;
    let mut j = body_start;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            let mut hashes = 0usize;
            let mut p = j + 1;
            while p < bytes.len() && bytes[p] == b'#' && hashes < k {
                hashes += 1;
                p += 1;
            }
            if hashes == k {
                return Some((p, std::str::from_utf8(&bytes[body_start..j]).ok()?));
            }
            j = p;
        } else {
            j += 1;
        }
    }
    None
}

fn scan_nuon_binary_literal(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'0') || bytes.get(start + 2) != Some(&b'[') {
        return None;
    }
    let kind = *bytes.get(start + 1)?;
    let valid_digit: fn(u8) -> bool = match kind {
        b'x' | b'X' => |b| b.is_ascii_hexdigit(),
        b'b' | b'B' => |b| matches!(b, b'0' | b'1'),
        b'o' | b'O' => |b| (b'0'..=b'7').contains(&b),
        _ => return None,
    };
    let mut i = start + 3;
    let mut digits = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b']' {
            let valid_len = match kind {
                b'x' | b'X' => digits.is_multiple_of(2),
                b'b' | b'B' => digits.is_multiple_of(8),
                _ => true,
            };
            return valid_len.then_some(i + 1);
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' && (i == start + 3 || bytes[i - 1].is_ascii_whitespace()) {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if valid_digit(b) {
            digits += 1;
            i += 1;
            continue;
        }
        return None;
    }
    None
}

fn is_nuon_raw_opener_at(bytes: &[u8], start: usize) -> bool {
    if bytes.get(start) != Some(&b'r') {
        return false;
    }
    let mut k = 0usize;
    while start + 1 + k < bytes.len() && bytes[start + 1 + k] == b'#' {
        k += 1;
    }
    k > 0 && bytes.get(start + 1 + k) == Some(&b'\'')
}

fn parse_nuon_key(bytes: &[u8], start: usize) -> Option<(usize, String)> {
    match *bytes.get(start)? {
        b'"' => scan_nuon_double_string(bytes, start),
        b'\'' => scan_nuon_simple_string(bytes, start, b'\'').map(|(end, s)| (end, s.to_owned())),
        b'`' => scan_nuon_simple_string(bytes, start, b'`').map(|(end, s)| (end, s.to_owned())),
        b'r' if is_nuon_raw_opener_at(bytes, start) => {
            scan_nuon_raw_string(bytes, start).map(|(end, s)| (end, s.to_owned()))
        }
        b'[' | b']' | b'{' | b'}' | b'(' | b')' | b',' | b':' | b';' | b'|' | b'$' | b'#' => None,
        _ => {
            if bytes.get(start..start + 3) == Some(b"...") {
                return None;
            }
            let mut i = start;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b':' | b','
                            | b'}'
                            | b'{'
                            | b'['
                            | b']'
                            | b'('
                            | b')'
                            | b';'
                            | b'|'
                            | b'"'
                            | b'\''
                            | b'`'
                            | b'$'
                    )
                {
                    break;
                }
                i += 1;
            }
            if i == start {
                return None;
            }
            Some((i, std::str::from_utf8(&bytes[start..i]).ok()?.to_owned()))
        }
    }
}

/// Scan a flat (non-collection) NUON/JSON scalar value, returning `(end_pos, optional_string_key)`.
fn scan_nuon_scalar_value(
    bytes: &[u8],
    start: usize,
    in_list: bool,
) -> Option<(usize, Option<String>)> {
    match *bytes.get(start)? {
        b'"' => scan_nuon_double_string(bytes, start).map(|(end, s)| (end, Some(s))),
        b'\'' => {
            scan_nuon_simple_string(bytes, start, b'\'').map(|(end, s)| (end, Some(s.to_owned())))
        }
        b'`' => {
            scan_nuon_simple_string(bytes, start, b'`').map(|(end, s)| (end, Some(s.to_owned())))
        }
        b'r' if is_nuon_raw_opener_at(bytes, start) => {
            scan_nuon_raw_string(bytes, start).map(|(end, s)| (end, Some(s.to_owned())))
        }
        b'0' if matches!(
            bytes.get(start + 1),
            Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
        ) && bytes.get(start + 2) == Some(&b'[') =>
        {
            scan_nuon_binary_literal(bytes, start).map(|end| (end, None))
        }
        b'[' | b']' | b'{' | b'}' | b'(' | b')' | b',' | b':' | b';' | b'|' | b'$' | b'#' => None,
        _ => {
            if bytes.get(start..start + 3) == Some(b"...") {
                return None;
            }
            let allow_colon = in_list || bytes[start].is_ascii_digit();
            let mut i = start;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_whitespace()
                    || (b == b':' && !allow_colon)
                    || matches!(
                        b,
                        b',' | b'}'
                            | b'{'
                            | b'['
                            | b']'
                            | b'('
                            | b')'
                            | b';'
                            | b'|'
                            | b'"'
                            | b'\''
                            | b'`'
                            | b'$'
                    )
                {
                    break;
                }
                i += 1;
            }
            if i == start || (!in_list && bytes[i - 1] == b':') {
                return None;
            }
            let raw = std::str::from_utf8(&bytes[start..i]).ok()?;
            // Bareword numbers/null/bools are not string keys in NUON tables.
            let is_non_string_keyword = matches!(raw, "null" | "true" | "false")
                || raw.as_bytes()[0].is_ascii_digit()
                || (raw.starts_with('-') && raw.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
            let key = (!is_non_string_keyword).then(|| raw.to_owned());
            Some((i, key))
        }
    }
}

enum KeySet {
    Small(Vec<String>),
    Large(std::collections::HashSet<String>),
}

impl KeySet {
    fn new() -> Self {
        Self::Small(Vec::new())
    }

    fn insert(&mut self, key: String) -> bool {
        match self {
            Self::Small(vec) => {
                if vec.iter().any(|existing| existing == &key) {
                    return false;
                }
                if vec.len() >= 16 {
                    let mut set: std::collections::HashSet<String> = vec.drain(..).collect();
                    set.insert(key);
                    *self = Self::Large(set);
                } else {
                    vec.push(key);
                }
                true
            }
            Self::Large(set) => set.insert(key),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Small(vec) => vec.len(),
            Self::Large(set) => set.len(),
        }
    }
}

enum NuonFrame {
    List {
        count: usize,
        after_comma: bool,
        first_header_cols: Option<usize>,
        table_cols: Option<usize>,
        /// Tracked lazily only when this list is the first element of an enclosing list (candidate table header).
        header_keys: Option<KeySet>,
    },
    Record {
        keys: KeySet,
    },
}

struct ClosedValueInfo {
    is_plain_list: bool,
    list_len: usize,
    header_cols: Option<usize>,
    scalar_key: Option<String>,
}

/// Iteratively validate one complete NUON/JSON value starting at `start` using an explicit heap stack (ZERO recursion, strict O(N)).
fn parse_nuon_value_iteratively(bytes: &[u8], start: usize) -> Option<usize> {
    enum Phase {
        ExpectValue,
        InsideContainer,
        AfterValue(ClosedValueInfo),
    }

    let mut stack: Vec<NuonFrame> = Vec::new();
    let mut i = start;
    let mut phase = Phase::ExpectValue;

    loop {
        match phase {
            Phase::ExpectValue => {
                i = skip_nuon_ws_and_comments(bytes, i);
                match *bytes.get(i)? {
                    b'[' => {
                        let may_be_header = matches!(
                            stack.last(),
                            Some(NuonFrame::List {
                                count: 0,
                                table_cols: None,
                                ..
                            })
                        );
                        stack.push(NuonFrame::List {
                            count: 0,
                            after_comma: false,
                            first_header_cols: None,
                            table_cols: None,
                            header_keys: may_be_header.then(KeySet::new),
                        });
                        i += 1;
                        phase = Phase::InsideContainer;
                    }
                    b'{' => {
                        stack.push(NuonFrame::Record {
                            keys: KeySet::new(),
                        });
                        i += 1;
                        phase = Phase::InsideContainer;
                    }
                    _ => {
                        let in_list = matches!(stack.last(), Some(NuonFrame::List { .. }));
                        let (end, scalar_key) = scan_nuon_scalar_value(bytes, i, in_list)?;
                        i = end;
                        phase = Phase::AfterValue(ClosedValueInfo {
                            is_plain_list: false,
                            list_len: 0,
                            header_cols: None,
                            scalar_key,
                        });
                    }
                }
            }
            Phase::InsideContainer => {
                i = skip_nuon_ws_and_comments(bytes, i);
                match stack.last_mut()? {
                    NuonFrame::List {
                        count,
                        after_comma,
                        first_header_cols,
                        table_cols,
                        ..
                    } => {
                        let b = *bytes.get(i)?;
                        if b == b']' {
                            i += 1;
                            let Some(NuonFrame::List {
                                count,
                                table_cols,
                                header_keys,
                                ..
                            }) = stack.pop()
                            else {
                                unreachable!();
                            };
                            let header_cols = if table_cols.is_none() {
                                header_keys.and_then(|keys| (keys.len() > 0).then_some(keys.len()))
                            } else {
                                None
                            };
                            phase = Phase::AfterValue(ClosedValueInfo {
                                is_plain_list: table_cols.is_none(),
                                list_len: count,
                                header_cols,
                                scalar_key: None,
                            });
                        } else if b == b';'
                            && !*after_comma
                            && *count == 1
                            && table_cols.is_none()
                            && let Some(cols) = *first_header_cols
                        {
                            *table_cols = Some(cols);
                            *count = 0;
                            i += 1;
                        } else {
                            *after_comma = false;
                            phase = Phase::ExpectValue;
                        }
                    }
                    NuonFrame::Record { keys } => {
                        let b = *bytes.get(i)?;
                        if b == b'}' {
                            i += 1;
                            stack.pop();
                            phase = Phase::AfterValue(ClosedValueInfo {
                                is_plain_list: false,
                                list_len: 0,
                                header_cols: None,
                                scalar_key: None,
                            });
                        } else {
                            let (after_key, key) = parse_nuon_key(bytes, i)?;
                            if !keys.insert(key) {
                                return None;
                            }
                            i = skip_nuon_ws_and_comments(bytes, after_key);
                            if bytes.get(i) != Some(&b':') {
                                return None;
                            }
                            i += 1;
                            phase = Phase::ExpectValue;
                        }
                    }
                }
            }
            Phase::AfterValue(info) => {
                let Some(parent) = stack.last_mut() else {
                    return Some(i);
                };
                match parent {
                    NuonFrame::List {
                        count,
                        after_comma,
                        first_header_cols,
                        table_cols,
                        header_keys,
                    } => {
                        if let Some(expected_cols) = *table_cols {
                            if !info.is_plain_list || info.list_len != expected_cols {
                                return None;
                            }
                        } else {
                            if let Some(keys) = header_keys.as_mut() {
                                match info.scalar_key {
                                    Some(key) => {
                                        if !keys.insert(key) {
                                            *header_keys = None;
                                        }
                                    }
                                    None => *header_keys = None,
                                }
                            }
                            if *count == 0 {
                                *first_header_cols = info.header_cols;
                            }
                        }
                        *count += 1;
                        i = skip_nuon_ws_and_comments(bytes, i);
                        if bytes.get(i) == Some(&b',') {
                            *after_comma = true;
                            i += 1;
                        } else {
                            *after_comma = false;
                        }
                        phase = Phase::InsideContainer;
                    }
                    NuonFrame::Record { .. } => {
                        i = skip_nuon_ws_and_comments(bytes, i);
                        if bytes.get(i) == Some(&b',') {
                            i += 1;
                        }
                        phase = Phase::InsideContainer;
                    }
                }
            }
        }
    }
}

/// Validate a deeply nested typed-error candidate (`max_depth > MAX_RECURSIVE_NUON_DEPTH`) without invoking recursive `nuon::from_nuon` or `serde_json::from_str` on the deep `data` payload.
fn is_typed_error_deep(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    let mut i = skip_nuon_ws_and_comments(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return false;
    }
    i += 1;

    let mut seen_root_tag = false;
    let mut seen_error = false;
    let mut data_span: Option<(usize, usize)> = None;

    loop {
        i = skip_nuon_ws_and_comments(bytes, i);
        if bytes.get(i) == Some(&b'}') {
            i += 1;
            break;
        }
        let Some((after_key, key)) = parse_nuon_key(bytes, i) else {
            return false;
        };
        i = skip_nuon_ws_and_comments(bytes, after_key);
        if bytes.get(i) != Some(&b':') {
            return false;
        }
        i = skip_nuon_ws_and_comments(bytes, i + 1);
        match key.as_str() {
            "_tag" if !seen_root_tag => {
                seen_root_tag = true;
                // `_tag` must be a flat scalar (`Err`), never a nested collection.
                let Some((after_val, _)) = scan_nuon_scalar_value(bytes, i, false) else {
                    return false;
                };
                i = after_val;
            }
            "error" if !seen_error => {
                seen_error = true;
                if bytes.get(i) != Some(&b'{') {
                    return false;
                }
                i += 1;
                let mut seen_err_tag = false;
                let mut seen_data = false;
                loop {
                    i = skip_nuon_ws_and_comments(bytes, i);
                    if bytes.get(i) == Some(&b'}') {
                        i += 1;
                        break;
                    }
                    let Some((after_ekey, ekey)) = parse_nuon_key(bytes, i) else {
                        return false;
                    };
                    i = skip_nuon_ws_and_comments(bytes, after_ekey);
                    if bytes.get(i) != Some(&b':') {
                        return false;
                    }
                    i = skip_nuon_ws_and_comments(bytes, i + 1);
                    match ekey.as_str() {
                        "_tag" if !seen_err_tag => {
                            seen_err_tag = true;
                            let Some((after_val, _)) = scan_nuon_scalar_value(bytes, i, false)
                            else {
                                return false;
                            };
                            i = after_val;
                        }
                        "data" if !seen_data => {
                            seen_data = true;
                            let data_start = i;
                            let Some(data_end) = parse_nuon_value_iteratively(bytes, data_start)
                            else {
                                return false;
                            };
                            data_span = Some((data_start, data_end));
                            i = data_end;
                        }
                        _ => return false,
                    }
                    i = skip_nuon_ws_and_comments(bytes, i);
                    if bytes.get(i) == Some(&b',') {
                        i += 1;
                    }
                }
                if !seen_err_tag || !seen_data {
                    return false;
                }
            }
            _ => return false,
        }
        i = skip_nuon_ws_and_comments(bytes, i);
        if bytes.get(i) == Some(&b',') {
            i += 1;
        }
    }
    i = skip_nuon_ws_and_comments(bytes, i);
    if i != bytes.len() || !seen_root_tag || !seen_error {
        return false;
    }
    let Some((data_start, data_end)) = data_span else {
        return false;
    };

    // Replace only the iteratively validated `data` value span with `null` so the flat
    // depth-2 outer envelope validates through the exact native JSON/NUON parsers.
    let mut shallow = String::with_capacity(data_start + 4 + (candidate.len() - data_end));
    shallow.push_str(&candidate[..data_start]);
    shallow.push_str("null");
    shallow.push_str(&candidate[data_end..]);
    match try_typed_error_json(&shallow) {
        Some(matched) => matched,
        None => is_typed_error_nuon(&shallow),
    }
}

fn try_typed_error_json(trimmed: &str) -> Option<bool> {
    let value = serde_json::from_str::<Value>(trimmed).ok()?;
    let Value::Object(root) = value else {
        return Some(false);
    };
    if root.len() != 2 || root.get("_tag").and_then(Value::as_str) != Some("Err") {
        return Some(false);
    }
    let Some(Value::Object(err)) = root.get("error") else {
        return Some(false);
    };
    Some(
        err.len() == 2
            && err
                .get("_tag")
                .and_then(Value::as_str)
                .is_some_and(|tag| !tag.is_empty())
            && err.contains_key("data"),
    )
}

fn is_typed_error_nuon(trimmed: &str) -> bool {
    let Ok(val) = nuon::from_nuon(trimmed, None) else {
        return false;
    };
    let Ok(root) = val.as_record() else {
        return false;
    };
    if root.len() != 2 || root.get("_tag").and_then(|v| v.as_str().ok()) != Some("Err") {
        return false;
    }
    let Some(err) = root.get("error").and_then(|v| v.as_record().ok()) else {
        return false;
    };
    err.len() == 2
        && err
            .get("_tag")
            .and_then(|v| v.as_str().ok())
            .is_some_and(|tag| !tag.is_empty())
        && err.get("data").is_some()
}

#[cfg(unix)]
struct GroupWatcher(tokio::signal::unix::Signal);

#[cfg(unix)]
impl GroupWatcher {
    fn new() -> io::Result<Self> {
        Ok(Self(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::child(),
        )?))
    }

    async fn recv(&mut self) {
        let _ = self.0.recv().await;
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_stat_pgrp(stat: &[u8]) -> Option<(char, i32)> {
    // Per proc(5), field 2 (`comm`) is enclosed in `(...)` and can contain spaces,
    // literal `)`, newlines, or truncated invalid UTF-8 bytes; find the LAST `)`.
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(stat.get(close + 1..)?).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = match fields.next()?.as_bytes() {
        [byte] if byte.is_ascii() => *byte as char,
        _ => return None,
    };
    let _ppid: i32 = fields.next()?.parse().ok()?;
    let pgrp: i32 = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
fn is_transient_proc_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
        || err.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32)
}

/// Check `proc_root` (`/proc`) for any live (non-zombie, non-dead) member of `target` PGID other than `target` itself.
///
/// Returns `Some(true)` if a live non-leader member is observed, `Some(false)` only when every live numeric PID entry was read and parsed cleanly with no match, and `None` (inconclusive) on any non-transient enumeration, read, or parse failure.
#[cfg(target_os = "linux")]
fn linux_group_has_live_members_in(proc_root: &Path, target: i32) -> Option<bool> {
    let entries = std::fs::read_dir(proc_root).ok()?;
    let mut inconclusive = false;
    for entry in entries {
        let Ok(entry) = entry else {
            inconclusive = true;
            continue;
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<i32>() else {
            inconclusive = true;
            continue;
        };
        if pid == target {
            continue;
        }
        match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => match parse_proc_stat_pgrp(&stat) {
                Some((state, pgrp)) => {
                    if pgrp == target && !matches!(state, 'Z' | 'X' | 'x') {
                        return Some(true);
                    }
                }
                None => inconclusive = true,
            },
            Err(err) if is_transient_proc_error(&err) => continue,
            Err(_) => inconclusive = true,
        }
    }
    (!inconclusive).then_some(false)
}

#[cfg(target_os = "linux")]
fn unix_group_has_live_members_excluding(pgid: nix::unistd::Pid) -> Option<bool> {
    linux_group_has_live_members_in(Path::new("/proc"), pgid.as_raw())
}

#[cfg(target_os = "macos")]
fn unix_group_has_live_members_excluding(pgid: nix::unistd::Pid) -> Option<bool> {
    use libproc::bsd_info::BSDInfo;
    use libproc::proc_pid::pidinfo;
    use libproc::processes::{ProcFilter, pids_by_type};

    const SZOMB: u32 = 5;
    let Ok(target) = u32::try_from(pgid.as_raw()) else {
        return None;
    };
    let pids = pids_by_type(ProcFilter::ByProgramGroup { pgrpid: target }).ok()?;
    let mut inconclusive = false;
    for pid in pids {
        if pid == 0 || pid == target {
            continue;
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            inconclusive = true;
            continue;
        };
        match pidinfo::<BSDInfo>(raw_pid, 0) {
            Ok(info) => {
                if info.pbi_status != SZOMB {
                    return Some(true);
                }
            }
            Err(_) => {
                if nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw_pid), None)
                    == Err(nix::errno::Errno::ESRCH)
                {
                    continue;
                }
                inconclusive = true;
            }
        }
    }
    (!inconclusive).then_some(false)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_group_has_live_members_excluding(_pgid: nix::unistd::Pid) -> Option<bool> {
    None
}

#[cfg(all(
    unix,
    not(any(
        target_os = "cygwin",
        target_os = "horizon",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi"
    ))
))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnixLeaderStatus {
    Running,
    /// Leader terminated and remains an unreaped zombie pinning the PGID.
    ExitedZombie,
    /// `ECHILD`: child ownership was lost (already reaped or not our child); PGID is not pinned.
    OwnershipLost,
}

#[cfg(all(
    unix,
    not(any(
        target_os = "cygwin",
        target_os = "horizon",
        target_os = "openbsd",
        target_os = "redox",
        target_os = "wasi"
    ))
))]
fn unix_leader_status(pgid: nix::unistd::Pid) -> io::Result<UnixLeaderStatus> {
    use rustix::io::Errno;
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

    let Some(pid) = Pid::from_raw(pgid.as_raw()) else {
        return Ok(UnixLeaderStatus::OwnershipLost);
    };
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), flags) {
            Ok(None) => return Ok(UnixLeaderStatus::Running),
            Ok(Some(status)) => {
                if status.exited() || status.killed() || status.dumped() {
                    return Ok(UnixLeaderStatus::ExitedZombie);
                }
                return Ok(UnixLeaderStatus::Running);
            }
            Err(Errno::INTR) => continue,
            Err(Errno::CHILD) => return Ok(UnixLeaderStatus::OwnershipLost),
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaderPinState {
    /// Leader is unreaped (alive or zombie), pinning `pgid` against kernel reuse.
    Pinned {
        pgid: nix::unistd::Pid,
        exited: bool,
    },
    /// Reaping has started or child ownership was lost; `pgid` is retired and MUST NEVER be signaled.
    Unpinned,
    /// Leader was reaped with this exit status; `pgid` is retired.
    Reaped(ExitStatus),
}

/// Ownership state pinning a Unix PGID until reaping begins or ownership is lost.
///
/// While in `Pinned`, the leader has not been reaped (alive or zombie), so the kernel cannot recycle the PGID to an unrelated process group.
/// Calling [`Self::unpin`] or [`Self::mark_reaped`] retires the PGID immediately and structurally disables all subsequent group signals.
#[cfg(unix)]
struct GroupPin {
    state: LeaderPinState,
}

#[cfg(unix)]
impl GroupPin {
    fn new(pgid: Option<nix::unistd::Pid>) -> Self {
        let state = match pgid {
            Some(pgid) => LeaderPinState::Pinned {
                pgid,
                exited: false,
            },
            None => LeaderPinState::Unpinned,
        };
        Self { state }
    }

    fn pinned_pgid(&self) -> Option<nix::unistd::Pid> {
        match self.state {
            LeaderPinState::Pinned { pgid, .. } => Some(pgid),
            LeaderPinState::Unpinned | LeaderPinState::Reaped(_) => None,
        }
    }

    fn leader_exited(&self) -> bool {
        match self.state {
            LeaderPinState::Pinned { exited, .. } => exited,
            LeaderPinState::Unpinned | LeaderPinState::Reaped(_) => true,
        }
    }

    fn mark_leader_exited(&mut self) {
        if let LeaderPinState::Pinned { exited, .. } = &mut self.state {
            *exited = true;
        }
    }

    /// Retire the PGID pin before starting any operation that may reap the leader, or when ownership is lost (`ECHILD`).
    fn unpin(&mut self) {
        if matches!(self.state, LeaderPinState::Pinned { .. }) {
            self.state = LeaderPinState::Unpinned;
        }
    }

    fn mark_reaped(&mut self, status: ExitStatus) -> ExitStatus {
        self.state = LeaderPinState::Reaped(status);
        status
    }

    fn reaped_status(&self) -> Option<ExitStatus> {
        match self.state {
            LeaderPinState::Reaped(status) => Some(status),
            LeaderPinState::Pinned { .. } | LeaderPinState::Unpinned => None,
        }
    }

    fn dispatch_signal<E>(
        &self,
        dispatch: impl FnOnce(nix::unistd::Pid) -> Result<(), E>,
    ) -> Result<bool, E> {
        let Some(pgid) = self.pinned_pgid() else {
            return Ok(false);
        };
        dispatch(pgid)?;
        Ok(true)
    }
}

/// Process supervisor owning the spawned child wrapper and enforcing platform lifecycle invariants.
///
/// On Unix, keeps the leader child unreaped (alive or zombie) until the final possible `killpg` completes, and retires the PGID pin BEFORE initiating any reap syscall so PGID reuse can never be signaled.
/// On Windows, avoids `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so normal completion leaves surviving background descendants alive while cancellation and errors explicitly terminate the Job Object.
struct ObservedProcess {
    child: Box<dyn ChildWrapper>,
    #[cfg(unix)]
    pin: GroupPin,
    #[cfg(windows)]
    detach_on_drop: bool,
}

#[cfg(unix)]
impl Drop for ObservedProcess {
    fn drop(&mut self) {
        // Only signal the process group on an abnormal drop (e.g. panic unwind) while
        // the leader still pins PGID. Once `unpin()` or `mark_reaped()` runs, never signal.
        if self.pin.pinned_pgid().is_some() {
            let _ = self.signal_group(nix::sys::signal::Signal::SIGKILL);
        }
    }
}

#[cfg(windows)]
impl Drop for ObservedProcess {
    fn drop(&mut self) {
        if !self.detach_on_drop {
            let _ = self.child.start_kill();
        }
    }
}

impl ObservedProcess {
    fn new(child: Box<dyn ChildWrapper>) -> Self {
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .map(nix::unistd::Pid::from_raw);
        Self {
            child,
            #[cfg(unix)]
            pin: GroupPin::new(pgid),
            #[cfg(windows)]
            detach_on_drop: false,
        }
    }

    #[cfg(windows)]
    fn allow_detach(&mut self) {
        self.detach_on_drop = true;
    }

    fn id(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            self.pin
                .pinned_pgid()
                .map(|pgid| pgid.as_raw() as u32)
                .or_else(|| self.child.id())
        }
        #[cfg(not(unix))]
        {
            self.child.id()
        }
    }

    fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout().take()
    }

    fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr().take()
    }

    #[cfg(unix)]
    fn pinned_pgid(&self) -> Option<nix::unistd::Pid> {
        self.pin.pinned_pgid()
    }

    #[cfg(unix)]
    fn leader_exited(&self) -> bool {
        self.pin.leader_exited()
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) -> io::Result<bool> {
        self.pin
            .dispatch_signal(|pgid| nix::sys::signal::killpg(pgid, signal).map_err(io::Error::from))
    }

    #[cfg(unix)]
    fn poll_leader_exited(&mut self) -> io::Result<bool> {
        if self.pin.leader_exited() {
            return Ok(true);
        }
        let Some(pgid) = self.pin.pinned_pgid() else {
            return Ok(true);
        };
        #[cfg(not(any(
            target_os = "cygwin",
            target_os = "horizon",
            target_os = "openbsd",
            target_os = "redox",
            target_os = "wasi"
        )))]
        {
            match unix_leader_status(pgid)? {
                UnixLeaderStatus::Running => Ok(false),
                UnixLeaderStatus::ExitedZombie => {
                    self.pin.mark_leader_exited();
                    Ok(true)
                }
                UnixLeaderStatus::OwnershipLost => {
                    // Lost child ownership (`ECHILD`): retire PGID immediately so cleanup
                    // never sends `killpg` to an already-reaped or recycled process group.
                    self.pin.unpin();
                    if let Some(status) = self.child.inner_mut().try_wait()? {
                        self.pin.mark_reaped(status);
                        return Ok(true);
                    }
                    Err(io::Error::from_raw_os_error(
                        nix::errno::Errno::ECHILD as i32,
                    ))
                }
            }
        }
        #[cfg(any(
            target_os = "cygwin",
            target_os = "horizon",
            target_os = "openbsd",
            target_os = "redox",
            target_os = "wasi"
        ))]
        {
            let _ = pgid;
            // Query Tokio's underlying `Child` directly (never `ProcessGroupChild::try_wait`,
            // which calls raw `waitpid(-pgid)` behind Tokio's back).
            match self.child.inner_mut().try_wait() {
                Ok(Some(status)) => {
                    self.pin.mark_reaped(status);
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(err) => {
                    if err.raw_os_error() == Some(nix::errno::Errno::ECHILD as i32) {
                        self.pin.unpin();
                    }
                    Err(err)
                }
            }
        }
    }

    #[cfg(unix)]
    fn has_live_descendants(&self) -> Option<bool> {
        let Some(pgid) = self.pin.pinned_pgid() else {
            return Some(false);
        };
        unix_group_has_live_members_excluding(pgid)
    }

    #[cfg(unix)]
    async fn wait_group_drain(&self) {
        if self.pin.pinned_pgid().is_none() {
            return;
        }
        let deadline = tokio::time::Instant::now() + POST_KILL_DRAIN_LIMIT;
        while tokio::time::Instant::now() < deadline {
            if self.has_live_descendants() == Some(false) {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.pin.reaped_status() {
            return Ok(status);
        }
        // Retire the PGID pin BEFORE initiating any reap syscall, and await Tokio's
        // underlying `Child` directly rather than `ProcessGroupChild::wait` (which runs
        // extra fallible `waitpid(-pgid)` loops after reaping the leader).
        self.pin.unpin();
        let status = self.child.inner_mut().wait().await?;
        Ok(self.pin.mark_reaped(status))
    }

    #[cfg(unix)]
    async fn kill_group_and_reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.pin.reaped_status() {
            return Ok(status);
        }
        if self.pin.pinned_pgid().is_some() {
            // Leader is still unreaped (alive or zombie), pinning PGID against reuse.
            match self.signal_group(nix::sys::signal::Signal::SIGKILL) {
                Ok(_) => {}
                Err(err) if err.raw_os_error() == Some(nix::errno::Errno::ESRCH as i32) => {}
                Err(err) => {
                    if !self.poll_leader_exited()? {
                        return Err(err);
                    }
                }
            }
            self.wait_group_drain().await;
            return self.reap().await;
        }
        // Pin was already retired (reap failed after unpinning, or ownership was lost via ECHILD):
        // never send `killpg`; only harvest a non-blocking status if Tokio holds one.
        if let Some(status) = self.child.inner_mut().try_wait()? {
            return Ok(self.pin.mark_reaped(status));
        }
        Err(io::Error::from_raw_os_error(
            nix::errno::Errno::ECHILD as i32,
        ))
    }

    #[cfg(windows)]
    async fn wait_leader(&mut self) -> io::Result<ExitStatus> {
        // Await only the underlying Tokio `Child` (the leader), not `JobObjectChild::wait`,
        // so normal completion with a background descendant starts the drain timer immediately.
        self.child.inner_mut().wait().await
    }

    #[cfg(all(not(unix), not(windows)))]
    async fn wait_leader(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    #[cfg(not(unix))]
    async fn wait_job(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    #[cfg(windows)]
    fn send_ctrl_break(&self) -> bool {
        self.child.id().is_some_and(send_windows_ctrl_break)
    }

    #[cfg(not(unix))]
    async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        // The group/job can disappear between the cancellation request and termination.
        // Only ignore a failed kill if the child/job has actually exited.
        if let Err(error) = self.child.start_kill() {
            return self.child.try_wait()?.ok_or(error);
        }
        self.child.wait().await
    }
}

#[cfg(windows)]
fn send_windows_ctrl_break(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    uucore::process::sys::generate_console_ctrl_event(
        uucore::windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
        pid,
    )
    .is_ok()
}

/// Buffered JSONL event writer that reuses one `tokio::io::Stdout` handle and line buffer.
struct EventSink {
    writer: BufWriter<Stdout>,
    line: Vec<u8>,
}

impl EventSink {
    fn new() -> Self {
        Self {
            writer: BufWriter::with_capacity(16 * 1024, tokio::io::stdout()),
            line: Vec::with_capacity(16 * 1024),
        }
    }

    async fn emit(mut self, event: Value) -> io::Result<Self> {
        self.line.clear();
        serde_json::to_writer(&mut self.line, &event)?;
        self.line.push(b'\n');
        self.writer.write_all(&self.line).await?;
        self.writer.flush().await?;
        Ok(self)
    }
}

/// Register handlers before spawning so a supervisor can cancel on the started event.
fn cancellation(timeout_ms: Option<u64>) -> io::Result<impl Future<Output = Cancellation>> {
    #[cfg(unix)]
    let (mut interrupt, mut terminate, mut hangup) = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
        )
    };
    #[cfg(windows)]
    let (mut interrupt, mut terminate) = {
        use tokio::signal::windows::{ctrl_break, ctrl_c};
        (ctrl_c()?, ctrl_break()?)
    };
    Ok(async move {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = interrupt.recv() => Cancellation::Interrupt,
                _ = terminate.recv() => Cancellation::Terminate,
                _ = hangup.recv() => Cancellation::Hangup,
                _ = sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                    if timeout_ms.is_some() => Cancellation::Timeout,
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = interrupt.recv() => Cancellation::Interrupt,
                _ = terminate.recv() => Cancellation::Terminate,
                _ = sleep(Duration::from_millis(timeout_ms.unwrap_or_default())),
                    if timeout_ms.is_some() => Cancellation::Timeout,
            }
        }
    })
}

fn observe(command: CommandWrap, options: Options, kind: TargetKind) -> io::Result<i32> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(observe_async(command, options, kind));
    // On Windows, `ChildStdout` / `ChildStderr` use Tokio's blocking pool (`ReadFile`).
    // If a surviving background descendant still holds an inherited pipe write end open
    // past `--drain-ms`, dropping the runtime normally would block until that descendant
    // exits. All JSONL output is already flushed by `finish` / `failed`, so shutting down
    // the runtime in the background keeps exit bounded while preserving detached children.
    runtime.shutdown_background();
    result
}

async fn observe_async(
    mut command: CommandWrap,
    options: Options,
    kind: TargetKind,
) -> io::Result<i32> {
    let cancel = cancellation(options.timeout_ms)?;
    #[cfg(unix)]
    let watcher = GroupWatcher::new()?;
    // Do NOT wrap `KillOnDrop` on Unix or Windows:
    // - On Unix, `ObservedProcess::Drop` signals the pinned PGID only while the leader
    //   remains unreaped, avoiding raw `kill(pid)` after `reap()` starts or `ECHILD`.
    // - On Windows, `process-wrap` translates `KillOnDrop` into
    //   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, which would kill surviving background
    //   descendants when the Job Object closes after normal completion. Cancellation
    //   and error paths terminate the Job Object explicitly instead.
    #[cfg(not(any(unix, windows)))]
    command.wrap(KillOnDrop);
    #[cfg(unix)]
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    #[cfg(windows)]
    {
        command.wrap(process_wrap::tokio::CreationFlags(
            uucore::windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP,
        ));
        command.wrap(process_wrap::tokio::JobObject);
    }
    let sink = EventSink::new();
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return failed(sink, "spawn", error).await,
    };
    let mut proc = ObservedProcess::new(child);
    let track_typed_error = matches!(kind, TargetKind::Script | TargetKind::Mise);
    match forward(
        &mut proc,
        #[cfg(unix)]
        watcher,
        cancel,
        options,
        sink,
        track_typed_error,
    )
    .await
    {
        Ok((sink, status, cancelled, incomplete, mut stderr_tail)) => {
            let result = finish(sink, status, cancelled, incomplete, kind, &mut stderr_tail).await;
            #[cfg(windows)]
            if result.is_ok() && cancelled.is_none() {
                proc.allow_detach();
            }
            result
        }
        Err(error) => {
            // A failed reader or event sink must not orphan the workload.
            // On Unix, `kill_group_and_reap` signals only while the leader pins PGID and
            // is a guaranteed no-op if reaping already began or ownership was lost.
            #[cfg(unix)]
            let _ = proc.kill_group_and_reap().await;
            #[cfg(not(unix))]
            let _ = proc.kill_and_wait().await;
            failed(EventSink::new(), "observe", error).await
        }
    }
}

async fn failed(sink: EventSink, kind: &str, error: io::Error) -> io::Result<i32> {
    let _ = sink
        .emit(json!({
            "event": "finished",
            "reason": kind,
            "exit_code": 1,
            "signal": null,
            "output_incomplete": false,
            "failure": {
                "kind": kind,
                "message": error.to_string(),
                "os_code": error.raw_os_error(),
            }
        }))
        .await?;
    Ok(1)
}

enum Lifecycle {
    Running,
    /// On Unix, leader exited normally and stays unreaped (pinning PGID) while output drains.
    #[cfg(unix)]
    Draining,
    Cancelling,
    Stopped(ExitStatus),
}

async fn forward(
    proc: &mut ObservedProcess,
    #[cfg(unix)] mut watcher: GroupWatcher,
    cancel: impl Future<Output = Cancellation>,
    options: Options,
    sink: EventSink,
    track_typed_error: bool,
) -> io::Result<(
    EventSink,
    ExitStatus,
    Option<Cancellation>,
    bool,
    StderrTail,
)> {
    #[cfg(unix)]
    let mut terminal = if options.stdin_null {
        None
    } else {
        terminal::give_to(proc.pinned_pgid())?
    };
    let mut stdout = proc.take_stdout().expect("piped stdout");
    let mut stderr = proc.take_stderr().expect("piped stderr");
    // Keep at most one write in flight. Backpressure pauses both reads, but
    // the same write stays pinned while we supervise and reap the group.
    let mut sink_slot: Option<EventSink> = None;
    let mut write = pin!(sink.emit(json!({"event": "started", "pid": proc.id()})));
    let mut writing = true;
    let mut cancel = pin!(cancel);
    let mut cancelled = None;
    let mut lifecycle = Lifecycle::Running;
    let mut grace_deadline = pin!(sleep(Duration::ZERO));
    let mut drain_deadline = pin!(sleep(Duration::ZERO));
    #[cfg(unix)]
    let mut group_poll = pin!(sleep(Duration::ZERO));
    let (mut out, mut err) = ([0; 8192], [0; 8192]);
    let (mut stdout_bytes, mut stderr_bytes) = (0_u64, 0_u64);
    let (mut out_open, mut err_open) = (true, true);
    let mut stderr_tail = StderrTail::new();

    let status = loop {
        let drained = !out_open && !err_open;
        #[cfg(unix)]
        match lifecycle {
            Lifecycle::Running => {
                if proc.poll_leader_exited()? {
                    terminal = None;
                    if drained {
                        break proc.reap().await?;
                    }
                    lifecycle = Lifecycle::Draining;
                    drain_deadline.set(sleep(options.drain()));
                }
            }
            Lifecycle::Draining => {
                if drained {
                    break proc.reap().await?;
                }
            }
            Lifecycle::Cancelling => {
                // Only probe leader exit during cancellation when `waitid(WNOWAIT)` is available.
                // On platforms without `WNOWAIT`, probing via `try_wait` would reap the leader
                // early, unpinning the PGID and disabling `SIGKILL` escalation for descendants.
                #[cfg(not(any(
                    target_os = "cygwin",
                    target_os = "horizon",
                    target_os = "openbsd",
                    target_os = "redox",
                    target_os = "wasi"
                )))]
                if !proc.leader_exited() && proc.poll_leader_exited()? {
                    terminal = None;
                }
                if proc.leader_exited() && proc.has_live_descendants() == Some(false) {
                    let status = proc.reap().await?;
                    terminal = None;
                    if drained {
                        break status;
                    }
                    lifecycle = Lifecycle::Stopped(status);
                    drain_deadline.set(sleep(options.drain()));
                }
            }
            Lifecycle::Stopped(status) if drained => break status,
            Lifecycle::Stopped(_) => {}
        }
        #[cfg(not(unix))]
        if drained && let Lifecycle::Stopped(status) = lifecycle {
            break status;
        }

        let grace_active = matches!(lifecycle, Lifecycle::Cancelling);
        #[cfg(unix)]
        let drain_active =
            matches!(lifecycle, Lifecycle::Draining | Lifecycle::Stopped(_)) && !drained;
        #[cfg(not(unix))]
        let drain_active = matches!(lifecycle, Lifecycle::Stopped(_)) && !drained;
        #[cfg(unix)]
        let watch_sigchld = matches!(lifecycle, Lifecycle::Running | Lifecycle::Cancelling);
        #[cfg(unix)]
        let poll_group = matches!(lifecycle, Lifecycle::Cancelling);
        #[cfg(not(unix))]
        let wait_for_child = matches!(lifecycle, Lifecycle::Running | Lifecycle::Cancelling);
        #[cfg(not(unix))]
        let wait_job = matches!(lifecycle, Lifecycle::Cancelling);

        #[cfg(unix)]
        let (event, bytes, total) = tokio::select! {
            reason = &mut cancel, if matches!(lifecycle, Lifecycle::Running) => {
                cancelled = Some(reason);
                let signal = match reason {
                    Cancellation::Interrupt => nix::sys::signal::Signal::SIGINT,
                    Cancellation::Terminate | Cancellation::Timeout => {
                        nix::sys::signal::Signal::SIGTERM
                    }
                    Cancellation::Hangup => nix::sys::signal::Signal::SIGHUP,
                };
                let delay = if proc.signal_group(signal).unwrap_or(false) {
                    options.grace()
                } else {
                    Duration::ZERO
                };
                lifecycle = Lifecycle::Cancelling;
                grace_deadline.set(sleep(delay));
                group_poll.set(sleep(GROUP_POLL_INTERVAL));
                continue;
            }
            _ = watcher.recv(), if watch_sigchld => {
                continue;
            }
            _ = &mut group_poll, if poll_group => {
                group_poll.set(sleep(GROUP_POLL_INTERVAL));
                continue;
            }
            _ = &mut grace_deadline, if grace_active => {
                let status = proc.kill_group_and_reap().await?;
                terminal = None;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            _ = &mut drain_deadline, if drain_active => {
                match lifecycle {
                    Lifecycle::Draining => {
                        // A detached writer still holds stdout or stderr open past the drain limit.
                        // Reap now (releasing the PGID pin) before finishing any in-flight write.
                        let status = proc.reap().await?;
                        break status;
                    }
                    Lifecycle::Stopped(status) => break status,
                    _ => continue,
                }
            }
            done = &mut write, if writing => {
                sink_slot = Some(done?);
                writing = false;
                continue;
            }
            n = stdout.read(&mut out), if out_open && !writing => {
                let n = n?;
                out_open = n != 0;
                ("stdout", &out[..n], &mut stdout_bytes)
            },
            n = stderr.read(&mut err), if err_open && !writing => {
                let n = n?;
                err_open = n != 0;
                if n != 0 && track_typed_error {
                    stderr_tail.push(&err[..n]);
                }
                ("stderr", &err[..n], &mut stderr_bytes)
            },
        };

        #[cfg(not(unix))]
        let (event, bytes, total) = tokio::select! {
            status = async {
                if wait_job {
                    proc.wait_job().await
                } else {
                    proc.wait_leader().await
                }
            }, if wait_for_child => {
                let status = status?;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            reason = &mut cancel, if matches!(lifecycle, Lifecycle::Running) => {
                cancelled = Some(reason);
                lifecycle = Lifecycle::Cancelling;
                #[cfg(windows)]
                let delay = if proc.send_ctrl_break() {
                    options.grace()
                } else {
                    Duration::ZERO
                };
                #[cfg(not(windows))]
                let delay = Duration::ZERO;
                grace_deadline.set(sleep(delay));
                continue;
            }
            _ = &mut grace_deadline, if grace_active => {
                let status = proc.kill_and_wait().await?;
                lifecycle = Lifecycle::Stopped(status);
                if !drained {
                    drain_deadline.set(sleep(options.drain()));
                }
                continue;
            }
            _ = &mut drain_deadline, if drain_active => {
                if let Lifecycle::Stopped(status) = lifecycle {
                    // A detached writer still holds stdout or stderr open past the drain limit.
                    break status;
                }
                continue;
            }
            done = &mut write, if writing => {
                sink_slot = Some(done?);
                writing = false;
                continue;
            }
            n = stdout.read(&mut out), if out_open && !writing => {
                let n = n?;
                out_open = n != 0;
                ("stdout", &out[..n], &mut stdout_bytes)
            },
            n = stderr.read(&mut err), if err_open && !writing => {
                let n = n?;
                err_open = n != 0;
                if n != 0 && track_typed_error {
                    stderr_tail.push(&err[..n]);
                }
                ("stderr", &err[..n], &mut stderr_bytes)
            },
        };

        if !bytes.is_empty() {
            *total += bytes.len() as u64;
            let current = sink_slot.take().expect("sink available when not writing");
            write.set(current.emit(json!({
                "event": event, "base64": STANDARD.encode(bytes), "bytes": *total
            })));
            writing = true;
        }
    };
    drop(stdout);
    drop(stderr);
    #[cfg(unix)]
    drop(terminal);
    // A drain timeout may leave part of a line in the pipe. Finish that
    // line before the terminal event, after the child has been stopped.
    let sink = if writing {
        write.await?
    } else {
        sink_slot.take().expect("sink available")
    };
    Ok((sink, status, cancelled, out_open || err_open, stderr_tail))
}

async fn finish(
    sink: EventSink,
    status: ExitStatus,
    cancelled: Option<Cancellation>,
    incomplete: bool,
    kind: TargetKind,
    stderr_tail: &mut StderrTail,
) -> io::Result<i32> {
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let raw_code = status.code().unwrap_or(1);
    let is_typed_error = cancelled.is_none()
        && signal.is_none()
        && matches!(kind, TargetKind::Script | TargetKind::Mise)
        && raw_code == crate::script_contract::TYPED_ERROR_EXIT_CODE
        && stderr_tail.is_typed_error_envelope();
    let (reason, exit_code) = match (cancelled, signal) {
        (Some(Cancellation::Interrupt), _) => ("interrupt", 130),
        (Some(Cancellation::Terminate), _) => ("terminate", 143),
        #[cfg(unix)]
        (Some(Cancellation::Hangup), _) => ("hangup", 129),
        (Some(Cancellation::Timeout), _) => ("timeout", 124),
        (None, Some(number)) => ("signal", 128 + number),
        (None, None) if is_typed_error => ("typed_error", raw_code),
        (None, None) => ("exited", raw_code),
    };
    let failure = if cancelled.is_some() {
        Some(json!({"kind": "cancelled", "reason": reason, "output_incomplete": incomplete}))
    } else if let Some(number) = signal {
        Some(json!({"kind": "signal", "signal": number}))
    } else if is_typed_error {
        Some(json!({"kind": "typed_error", "code": exit_code}))
    } else if exit_code != 0 {
        Some(json!({"kind": "exit", "code": exit_code}))
    } else {
        None
    };
    let _ = sink
        .emit(json!({
            "event": "finished",
            "exit_code": exit_code,
            "signal": signal,
            "reason": reason,
            "output_incomplete": incomplete,
            "failure": failure,
        }))
        .await?;
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_grace_honors_explicit_or_default_duration() {
        let default_opts = Options {
            timeout_ms: None,
            grace_ms: None,
            drain_ms: None,
            stdin_null: false,
        };
        assert_eq!(default_opts.grace(), SIGNAL_GRACE);
        let custom_opts = Options {
            grace_ms: Some(75),
            ..default_opts
        };
        assert_eq!(custom_opts.grace(), Duration::from_millis(75));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_parser_handles_spaces_parentheses_non_utf8_and_states() {
        assert_eq!(
            parse_proc_stat_pgrp(b"1234 (my ) weird (cmd) S 1000 1234 1234 0 -1"),
            Some(('S', 1234))
        );
        // 15-byte truncated `aaaaaaaaaaaaaaé` (`0xc3` orphaned UTF-8 lead byte in comm).
        assert_eq!(
            parse_proc_stat_pgrp(b"4321 (aaaaaaaaaaaaaa\xc3) S 1000 5600 5600 0 -1\n"),
            Some(('S', 5600))
        );
        // Both literal `)` and invalid UTF-8 inside `comm`.
        assert_eq!(
            parse_proc_stat_pgrp(b"4322 (bad)\xc3\xff) R 1 5600 5600 0 -1\n"),
            Some(('R', 5600))
        );
        assert_eq!(
            parse_proc_stat_pgrp(b"5678 (sleep) Z 1 5600 5600 0 -1"),
            Some(('Z', 5600))
        );
        assert_eq!(parse_proc_stat_pgrp(b"malformed"), None);
        assert_eq!(parse_proc_stat_pgrp(b"1234 (cmd) S not_a_ppid 5600"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_scan_handles_non_utf8_and_fails_closed_on_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Missing /proc root -> inconclusive (None), never Some(false).
        assert_eq!(
            linux_group_has_live_members_in(&root.join("nonexistent"), 5600),
            None
        );

        // Non-PID entries, leader itself, zombie in group, and unrelated live process -> Some(false).
        std::fs::create_dir(root.join("self")).unwrap();
        std::fs::create_dir(root.join("5600")).unwrap();
        std::fs::write(
            root.join("5600/stat"),
            b"5600 (leader) S 1 5600 5600 0 -1\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("5601")).unwrap();
        std::fs::write(
            root.join("5601/stat"),
            b"5601 (zombie) Z 5600 5600 5600 0 -1\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("9999")).unwrap();
        std::fs::write(root.join("9999/stat"), b"9999 (other) S 1 9999 9999 0 -1\n").unwrap();
        // Transient exit: PID dir without `stat` (`NotFound`) is skipped cleanly.
        std::fs::create_dir(root.join("7777")).unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), Some(false));

        // Malformed stat on a live PID fails closed -> None (never Some(false)).
        std::fs::create_dir(root.join("8888")).unwrap();
        std::fs::write(root.join("8888/stat"), b"corrupt").unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), None);
        std::fs::remove_dir_all(root.join("8888")).unwrap();

        // Live descendant with invalid-UTF-8 comm in target group -> Some(true).
        std::fs::create_dir(root.join("5602")).unwrap();
        std::fs::write(
            root.join("5602/stat"),
            b"5602 (aaaaaaaaaaaaaa\xc3) S 1 5600 5600 0 -1\n",
        )
        .unwrap();
        assert_eq!(linux_group_has_live_members_in(root, 5600), Some(true));
    }

    #[cfg(unix)]
    #[test]
    fn group_pin_disables_signal_dispatch_once_reaped() {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut pin = GroupPin::new(Some(nix::unistd::Pid::from_raw(4242)));
        let calls = AtomicUsize::new(0);
        assert_eq!(pin.pinned_pgid(), Some(nix::unistd::Pid::from_raw(4242)));
        assert!(!pin.leader_exited());

        // Signals dispatch while leader is alive.
        let sent = pin
            .dispatch_signal::<()>(|pgid| {
                assert_eq!(pgid, nix::unistd::Pid::from_raw(4242));
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(sent);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Observing leader exit via NOWAIT keeps the PGID pinned for escalation.
        pin.mark_leader_exited();
        assert!(pin.leader_exited());
        assert_eq!(pin.pinned_pgid(), Some(nix::unistd::Pid::from_raw(4242)));
        let sent_while_zombie = pin
            .dispatch_signal::<()>(|_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(sent_while_zombie);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Reaping clears the PGID and structurally blocks all further group signals.
        let status = ExitStatus::from_raw(0);
        assert_eq!(pin.mark_reaped(status), status);
        assert_eq!(pin.pinned_pgid(), None);
        assert_eq!(pin.reaped_status(), Some(status));
        let sent_after_reap = pin
            .dispatch_signal::<()>(|_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!sent_after_reap);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // Retiring the pin (e.g. start of reap or ECHILD ownership loss) blocks all further signals.
        let mut unpinned = GroupPin::new(Some(nix::unistd::Pid::from_raw(5353)));
        unpinned.unpin();
        assert_eq!(unpinned.pinned_pgid(), None);
        assert!(unpinned.leader_exited());
        assert_eq!(unpinned.reaped_status(), None);
        let sent_after_unpin = unpinned
            .dispatch_signal::<()>(|_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
        assert!(!sent_after_unpin);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observed_process_unpins_pgid_after_reap() {
        let mut command: CommandWrap = Command::new("true").into();
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        let child = command.spawn().unwrap();
        let mut proc = ObservedProcess::new(child);
        assert!(proc.pinned_pgid().is_some());

        let status = proc.reap().await.unwrap();
        assert!(status.success());
        assert_eq!(proc.pinned_pgid(), None);
        assert!(
            !proc
                .signal_group(nix::sys::signal::Signal::SIGKILL)
                .unwrap()
        );
        assert_eq!(proc.kill_group_and_reap().await.unwrap(), status);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn observed_process_disarms_pgid_before_failed_reap_and_on_echild() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct FailingChild {
            pid: u32,
            wait_err_raw: i32,
            signal_calls: Arc<AtomicUsize>,
        }

        impl ChildWrapper for FailingChild {
            fn inner(&self) -> &dyn ChildWrapper {
                self
            }
            fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
                self
            }
            fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
                self
            }
            fn id(&self) -> Option<u32> {
                Some(self.pid)
            }
            fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
                Err(io::Error::from_raw_os_error(self.wait_err_raw))
            }
            fn wait(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
                let raw = self.wait_err_raw;
                Box::pin(async move { Err(io::Error::from_raw_os_error(raw)) })
            }
            fn signal(&self, _sig: i32) -> io::Result<()> {
                self.signal_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        // 1. Failure inside `reap()` (e.g. EINTR after leader reaping) must leave PGID retired
        //    so subsequent cleanup dispatches ZERO `killpg` signals.
        let calls = Arc::new(AtomicUsize::new(0));
        let fake_pid = u32::try_from(i32::MAX - 1).unwrap();
        let mut proc = ObservedProcess::new(Box::new(FailingChild {
            pid: fake_pid,
            wait_err_raw: nix::errno::Errno::EINTR as i32,
            signal_calls: Arc::clone(&calls),
        }));
        assert_eq!(
            proc.pinned_pgid(),
            Some(nix::unistd::Pid::from_raw(fake_pid as i32))
        );
        let err = proc.reap().await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(nix::errno::Errno::EINTR as i32));
        assert_eq!(proc.pinned_pgid(), None);
        // `signal_group` returns `Ok(false)` (no syscall at all; calling `killpg` on fake_pid
        // would have returned `Err(ESRCH)`).
        assert!(
            !proc
                .signal_group(nix::sys::signal::Signal::SIGKILL)
                .unwrap()
        );
        let cleanup = proc.kill_group_and_reap().await;
        assert!(cleanup.is_err());
        assert_eq!(proc.pinned_pgid(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 2. Real `waitid` returning `ECHILD` (lost ownership on an already-reaped PID) must
        //    retire PGID immediately and never allow subsequent `killpg` dispatch.
        let mut already_reaped = Command::new("true").spawn().unwrap();
        let dead_pid = already_reaped.id().unwrap();
        assert!(already_reaped.wait().await.unwrap().success());
        let mut lost = ObservedProcess::new(Box::new(FailingChild {
            pid: dead_pid,
            wait_err_raw: nix::errno::Errno::ECHILD as i32,
            signal_calls: Arc::clone(&calls),
        }));
        let poll_err = lost.poll_leader_exited().unwrap_err();
        assert_eq!(
            poll_err.raw_os_error(),
            Some(nix::errno::Errno::ECHILD as i32)
        );
        assert_eq!(lost.pinned_pgid(), None);
        assert!(
            !lost
                .signal_group(nix::sys::signal::Signal::SIGKILL)
                .unwrap()
        );
        let lost_cleanup = lost.kill_group_and_reap().await;
        assert!(lost_cleanup.is_err());
        assert_eq!(lost.pinned_pgid(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stderr_tail_distinguishes_typed_error_envelopes_from_plain_exit_3() {
        let mut json_env = StderrTail::new();
        json_env.push(b"debug warning\n");
        json_env.push(br#"{"_tag":"Err","error":{"_tag":"NotFound","data":{"id":7}}}"#);
        json_env.push(b"\n\n");
        assert!(json_env.is_typed_error_envelope());

        let mut nuon_env = StderrTail::new();
        nuon_env.push(b"{_tag: Err, error: {_tag: Empty, data: null}}\n");
        assert!(nuon_env.is_typed_error_envelope());

        // Multiline NUON string (Nu 0.117 preserves literal newlines inside `to nuon` strings).
        let mut multiline_nuon = StderrTail::new();
        multiline_nuon.push(b"diagnostic note\n");
        multiline_nuon.push(b"{_tag: Err, error: {_tag: Fail, data: \"one\ntwo\"}}\n");
        assert!(multiline_nuon.is_typed_error_envelope());

        // Multiline NUON preceded by invalid UTF-8 bytes and containing an inner `{_tag: ...}` line.
        let mut tricky_nuon = StderrTail::new();
        tricky_nuon.push(b"bad bytes: \xff\xfe\n");
        tricky_nuon
            .push(b"{_tag: Err, error: {_tag: Fail, data: \"one\n{_tag: Err, bogus}\ntwo\"}}\n");
        assert!(tricky_nuon.is_typed_error_envelope());

        // Valid 405-byte NUON typed error containing 33+ lines beginning with `{_tag: Err`.
        let inner = "{_tag: Err\n".repeat(33);
        let many_inner_payload = format!("{{_tag: Err, error: {{_tag: Fail, data: \"{inner}\"}}}}");
        assert_eq!(many_inner_payload.len(), 405);
        let mut many_inner = StderrTail::new();
        many_inner.push(many_inner_payload.as_bytes());
        assert!(many_inner.is_typed_error_envelope());

        // Even 40 inner lines starting with the full structural header `{_tag: Err, error:` work.
        let inner_structural = "{_tag: Err, error: fake\n".repeat(40);
        let many_structural_payload =
            format!("{{_tag: Err, error: {{_tag: Fail, data: \"{inner_structural}done\"}}}}\n");
        let mut many_structural = StderrTail::new();
        many_structural.push(many_structural_payload.as_bytes());
        assert!(many_structural.is_typed_error_envelope());

        // 50,000 blank lines + `}` must finish in strict O(N) time (well under 500ms).
        let mut blank_flood = StderrTail::new();
        let blanks = vec![b'\n'; 50_000];
        blank_flood.push(&blanks);
        blank_flood.push(b"}");
        let started = std::time::Instant::now();
        assert!(!blank_flood.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "quadratic blank-line classification took {:?}",
            started.elapsed()
        );

        let mut plain = StderrTail::new();
        plain.push(b"ordinary error message\n");
        assert!(!plain.is_typed_error_envelope());

        let mut empty = StderrTail::new();
        assert!(!empty.is_typed_error_envelope());

        let mut wrong_tag = StderrTail::new();
        wrong_tag.push(br#"{"_tag":"Ok","value":1}"#);
        assert!(!wrong_tag.is_typed_error_envelope());

        let mut extra_field = StderrTail::new();
        extra_field.push(br#"{"_tag":"Err","error":{"_tag":"A","data":1},"extra":2}"#);
        assert!(!extra_field.is_typed_error_envelope());

        // Malformed `{_tag: Err, garbage: 123}` and >1 MiB padded variant must NEVER match.
        let mut malformed = StderrTail::new();
        malformed.push(b"{_tag: Err, garbage: 123}\n");
        assert!(!malformed.is_typed_error_envelope());

        let mut oversized_garbage = StderrTail::new();
        oversized_garbage.push(b"{_tag: Err, error: {_tag: Bad}, garbage: \"");
        let pad = vec![b'x'; STDERR_TAIL_MAX_BYTES + 4096];
        oversized_garbage.push(&pad);
        oversized_garbage.push(b"\"}\n");
        assert!(!oversized_garbage.is_typed_error_envelope());

        // Blocker 2 exact reproducer: 1,000,000 bytes of `"{_tag: Err\n"` + invalid UTF-8 `[0xff, 0x7d]`
        // must classify in strict O(N) time (well under 150ms) and return false.
        let mut invalid_utf8_flood = StderrTail::new();
        let line = b"{_tag: Err\n";
        let mut flood = Vec::with_capacity(1_000_002);
        while flood.len() + line.len() <= 1_000_000 {
            flood.extend_from_slice(line);
        }
        flood.resize(1_000_000, b' ');
        flood.extend_from_slice(&[0xff, b'}']);
        assert_eq!(flood.len(), 1_000_002);
        invalid_utf8_flood.push(&flood);
        let started = std::time::Instant::now();
        assert!(!invalid_utf8_flood.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "invalid-UTF-8 flood took {:?}",
            started.elapsed()
        );

        // Adversarial `'` + `#` flood ending with `}` must also run in strict O(N) time.
        let mut hash_flood = StderrTail::new();
        let mut raw_noise = Vec::with_capacity(500_001);
        for _ in 0..250_000 {
            raw_noise.extend_from_slice(b"'#");
        }
        raw_noise.push(b'}');
        hash_flood.push(&raw_noise);
        let started = std::time::Instant::now();
        assert!(!hash_flood.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "raw-string noise flood took {:?}",
            started.elapsed()
        );

        // Blocker 3 exact reproducer: 6 fake `{_tag: Err, error: fake` diagnostic lines printed
        // before a 500 KB NUON typed-error envelope whose `data` payload also contains those 6 lines.
        let fake_lines = "{_tag: Err, error: fake\n".repeat(6);
        let big_pad = "x".repeat(500 * 1024);
        let mut large_envelope = StderrTail::new();
        large_envelope.push(fake_lines.as_bytes());
        large_envelope.push(
            format!("{{_tag: Err, error: {{_tag: Fail, data: \"{fake_lines}{big_pad}\"}}}}\n")
                .as_bytes(),
        );
        assert!(large_envelope.is_typed_error_envelope());

        // Binary garbage followed by a valid trailing NUON typed error.
        let mut binary_prefix = StderrTail::new();
        binary_prefix.push(&[0xff, 0xfe, 0x80, 0xc3, 0x28, b'\n']);
        binary_prefix.push(b"{_tag: Err, error: {_tag: Fail, data: \"after-binary\"}}\n");
        assert!(binary_prefix.is_typed_error_envelope());

        // All NUON and JSON string literal forms with embedded braces, quotes, and escapes.
        for (label, raw) in [
            (
                "escaped-quote-and-brace",
                r#"{_tag: Err, error: {_tag: Fail, data: "with \" } inside"}}"#,
            ),
            (
                "trailing-escaped-backslash",
                r#"{_tag: Err, error: {_tag: Fail, data: "ends with \\"}}"#,
            ),
            (
                "escaped-backslash-before-quote-and-brace",
                r#"{_tag: Err, error: {_tag: Fail, data: "a\\\"}"}}"#,
            ),
            (
                "single-quoted-with-brace",
                "{_tag: Err, error: {_tag: Fail, data: 'single } quote'}}",
            ),
            (
                "backtick-quoted-with-brace",
                "{_tag: Err, error: {_tag: Fail, data: `backtick } quote`}}",
            ),
            (
                "raw-string-single-hash",
                r#"{_tag: Err, error: {_tag: Fail, data: r#'raw " } ' string'#}}"#,
            ),
            (
                "raw-string-double-hash",
                r##"{_tag: Err, error: {_tag: Fail, data: r##'raw '# } " ' string'##}}"##,
            ),
            (
                "raw-string-embedded-same-opener",
                r###"{_tag: Err, error: {_tag: Fail, data: r##'a } r##' z'##}}"###,
            ),
            (
                "raw-string-trailing-apostrophe",
                r###"{_tag: Err, error: {_tag: Fail, data: r##'ends with ''##}}"###,
            ),
            (
                "trailing-nuon-comment",
                r#"{_tag: Err, error: {_tag: Fail, data: "ok"}} # trailing"#,
            ),
            (
                "trailing-multiline-nuon-comments",
                "{_tag: Err, error: {_tag: Fail, data: \"ok\"}} # trailing\n# second comment\n",
            ),
            (
                "inner-nuon-comment-with-brace",
                "{_tag: Err, error: {_tag: Fail, data: ok # } comment\n}}",
            ),
            (
                "bareword-hash-not-a-comment",
                "{_tag: Err, error: {_tag: Fail, data: foo#bar}}",
            ),
            (
                "json-unicode-escape",
                r#"{"_tag":"Err","error":{"_tag":"Fail","data":"esc \u001b } ok"}}"#,
            ),
            (
                "unmatched-quote-in-earlier-stderr",
                "broken diagnostic line with \" and ' and {\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "prose-apostrophe-before-envelope",
                "warning: can't read\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "open-brace-and-apostrophe-before-envelope",
                "{ can't\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "open-brace-and-apostrophe-before-single-quoted-envelope",
                "{ can't\n{_tag: Err, error: {_tag: Fail, data: 'single } quote'}}\n",
            ),
            (
                "open-brace-and-double-quote-before-envelope",
                "{ broken \"\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "open-brace-and-unclosed-raw-string-before-envelope",
                "{ r#'unclosed raw\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "many-balanced-multiline-records-then-open-brace-apostrophe",
                "{a: \"1\n2\"}\n{a: \"1\n2\"}\n{a: \"1\n2\"}\n{a: \"1\n2\"}\n{a: \"1\n2\"}\n{ can't\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "trailing-comment-with-bare-cr-keeps-discard-inside-comment",
                "{_tag: Err, error: {_tag: Fail, data: ok}} # text\rdiscard",
            ),
            (
                "unclosed-prefix-then-envelope-with-trailing-bare-cr-comment",
                "{ unclosed\n{_tag: Err, error: {_tag: Fail, data: ok}} # text\rdiscard",
            ),
            (
                "leading-comment-terminated-by-crlf-before-envelope",
                "# ignore\r\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "leading-bare-cr-whitespace-before-envelope",
                "\r{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "eleven-odd-unclosed-double-quote-lines-before-envelope",
                "{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{ \"broken\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "eleven-odd-unclosed-single-quote-lines-before-single-quoted-envelope",
                "{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{ can't\n{_tag: Err, error: {_tag: Fail, data: 'single } quote'}}\n",
            ),
            (
                "twelve-broken-raw-string-lines-before-envelope",
                "{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{ r#'broken\n{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n",
            ),
            (
                "six-fake-open-brace-lines-before-col0-envelope",
                "{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "closed-list-tag-prefix-before-envelope",
                "[INFO] starting job\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "closed-paren-prefix-before-envelope",
                "(notice) starting job\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "real-envelope-containing-list-and-nested-record",
                "{_tag: Err, error: {_tag: Fail, data: [1, {a: 2}]}}",
            ),
            (
                "closed-list-with-multiline-string-before-envelope",
                "[\"a\nb\" \"c\"]\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
        ] {
            let mut tail = StderrTail::new();
            tail.push(raw.as_bytes());
            assert!(
                tail.is_typed_error_envelope(),
                "{label}: expected typed-error envelope match for {raw:?}"
            );
        }

        // Commented-out envelopes, trailing non-comment tokens, bare-CR comment traps, and unclosed enclosing records must NEVER match.
        for (label, raw) in [
            (
                "garbage-record-with-commented-envelope",
                r#"{_tag: Err, garbage: 123} # {_tag: Err, error: {_tag: Fail, data: "ok"}}"#,
            ),
            (
                "commented-out-envelope-only",
                r#"# {_tag: Err, error: {_tag: Fail, data: "ok"}}"#,
            ),
            (
                "comment-with-bare-cr-swallows-following-envelope",
                "# ignore\r{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "prose-then-bare-cr-before-envelope",
                "warning\r{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "trailing-text-after-comment",
                "{_tag: Err, error: {_tag: Fail, data: \"ok\"}} # comment\nextra",
            ),
            (
                "trailing-text-after-crlf-comment",
                "{_tag: Err, error: {_tag: Fail, data: ok}} # text\r\ndiscard",
            ),
            (
                "trailing-text-on-next-line-after-bare-cr-comment",
                "{_tag: Err, error: {_tag: Fail, data: ok}} # text\rdiscard\nmore",
            ),
            (
                "hash-without-whitespace-after-close-brace",
                r#"{_tag: Err, error: {_tag: Fail, data: "ok"}}#trailing"#,
            ),
            (
                "unclosed-brace-after-valid-envelope",
                r#"{_tag: Err, error: {_tag: Fail, data: "ok"}} { unclosed"#,
            ),
            (
                "unclosed-outer-record-containing-valid-envelope-same-line",
                r#"{_tag: Err, garbage: {_tag: Err, error: {_tag: Fail, data: "ok"}}"#,
            ),
            (
                "unclosed-outer-record-colon-newline-indented-envelope",
                "{_tag: Err, garbage:\n  {_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-colon-newline-col0-envelope",
                "{_tag: Err, garbage:\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-colon-comment-newline-col0-envelope",
                "{_tag: Err, garbage: # comment\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-colon-newline-comment-line-col0-envelope",
                "{_tag: Err, garbage:\n# comment\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-comma-newline-col0-envelope",
                "{_tag: Err, a: 1,\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-list-newline-col0-envelope",
                "{_tag: Err, items: [\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-brace-newline-col0-envelope",
                "{\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-paren-newline-col0-envelope",
                "{_tag: Err, x: (\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-outer-record-with-multiline-string-and-comma-before-nested-envelope",
                "{_tag: Err, garbage: \"foo\nbar\",\n  {_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "six-fake-lines-then-indented-envelope",
                "{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n{_tag: Err, error: fake\n  {_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "complete-garbage-record-with-envelope-in-multiline-string",
                "{_tag: Err, garbage: \"foo\n{_tag: Err, error: {_tag: Fail, data: 'ok'}}\"}",
            ),
            (
                "unclosed-list-inside-record-after-item-col0-envelope",
                "{x: [1\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-top-level-list-indented-envelope",
                "[\n  {_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-top-level-list-col0-envelope",
                "[\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-top-level-list-after-record-col0-envelope",
                "[\n  {a: 1}\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "closed-top-level-list-containing-envelope",
                "[\n  {_tag: Err, error: {_tag: Fail, data: ok}}\n]",
            ),
            (
                "unclosed-top-level-paren-col0-envelope",
                "(\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-paren-inside-record-after-item-col0-envelope",
                "{x: (1\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-list-multiline-string-and-unclosed-quote-before-envelope",
                "[\"a\nb\" \"\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-paren-and-unclosed-quote-before-envelope",
                "(\n\"\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-paren-multiline-string-and-unclosed-quote-before-envelope",
                "(\"a\nb\" \"\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-list-after-brace-multiline-string-and-unclosed-quote",
                "{ \"a\nb\" [ \"\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-list-multiline-single-quote-and-unclosed-single-quote",
                "['a\nb' '\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-list-multiline-backtick-and-unclosed-backtick",
                "[`a\nb` `\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
            (
                "unclosed-list-multiline-raw-string-and-unclosed-raw-string",
                "[r#'a\nb'# r#'\n{_tag: Err, error: {_tag: Fail, data: ok}}",
            ),
        ] {
            let mut tail = StderrTail::new();
            tail.push(raw.as_bytes());
            assert!(
                !tail.is_typed_error_envelope(),
                "{label}: expected non-match for {raw:?}"
            );
        }

        // Strict O(N) recovery past 20,000 broken raw-string lines and past 500 distinct hash counts.
        let mut many_raw_lines = StderrTail::new();
        let broken_raw_block = "{ r#'broken\n".repeat(20_000);
        many_raw_lines.push(broken_raw_block.as_bytes());
        many_raw_lines.push(b"{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n");
        let started = std::time::Instant::now();
        assert!(many_raw_lines.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "20k broken raw-string recovery took {:?}",
            started.elapsed()
        );

        let mut distinct_hash_raw = StderrTail::new();
        let mut distinct_buf = Vec::new();
        for hashes in 1..=500 {
            distinct_buf.extend_from_slice(b"{ r");
            distinct_buf.resize(distinct_buf.len() + hashes, b'#');
            distinct_buf.extend_from_slice(b"'broken\n");
        }
        distinct_buf.extend_from_slice(b"{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n");
        distinct_hash_raw.push(&distinct_buf);
        let started = std::time::Instant::now();
        assert!(distinct_hash_raw.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "500 distinct raw-string hash counts recovery took {:?}",
            started.elapsed()
        );

        // Adversarial large-hash raw string and repeated unclosed-quote lines stay strict O(N).
        let mut big_raw = StderrTail::new();
        let mut big_raw_bytes = Vec::with_capacity(200_010);
        big_raw_bytes.extend_from_slice(b"{ r");
        big_raw_bytes.resize(big_raw_bytes.len() + 50_000, b'#');
        big_raw_bytes.push(b'\'');
        for _ in 0..50_000 {
            big_raw_bytes.extend_from_slice(b"'#");
        }
        big_raw_bytes.push(b'}');
        big_raw.push(&big_raw_bytes);
        let started = std::time::Instant::now();
        assert!(!big_raw.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "large-hash raw-string flood took {:?}",
            started.elapsed()
        );

        let mut unclosed_quote_flood = StderrTail::new();
        let repeated_quote = b"{ '\n".repeat(200_000);
        unclosed_quote_flood.push(&repeated_quote);
        unclosed_quote_flood.push(b"}");
        let started = std::time::Instant::now();
        assert!(!unclosed_quote_flood.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "unclosed-quote flood took {:?}",
            started.elapsed()
        );

        // Adversarial large-frontier monotonic cursor check: descending closing hash runs
        // create a multi-hundred-entry frontier while thousands of unclosed raw openers advance
        // left-to-right across it in strict O(N) total time.
        let mut frontier_flood = StderrTail::new();
        let mut frontier_buf = Vec::new();
        for hashes in (1..=300).rev() {
            frontier_buf.extend_from_slice(b"{ r");
            frontier_buf.resize(frontier_buf.len() + hashes + 1, b'#');
            frontier_buf.extend_from_slice(b"'u\n");
            frontier_buf.push(b'\'');
            frontier_buf.resize(frontier_buf.len() + hashes, b'#');
            frontier_buf.push(b'\n');
        }
        frontier_buf.extend_from_slice(b"{_tag: Err, error: {_tag: Fail, data: \"ok\"}}\n");
        frontier_flood.push(&frontier_buf);
        let started = std::time::Instant::now();
        assert!(frontier_flood.is_typed_error_envelope());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "monotonic raw frontier scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn stderr_tail_handles_deeply_nested_nuon_without_stack_overflow() {
        for depth in [14usize, 15, 16, 17, 32, 64, 65, 200, 2_000, 20_000] {
            let left = "[".repeat(depth);
            let right = "]".repeat(depth);
            let payload = format!("{{_tag: Err, error: {{_tag: Fail, data: {left}1{right}}}}}");
            let mut tail = StderrTail::new();
            tail.push(payload.as_bytes());
            let started = std::time::Instant::now();
            assert!(
                tail.is_typed_error_envelope(),
                "expected valid deeply nested list envelope at depth {depth}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(250),
                "deeply nested depth={depth} took {:?}",
                started.elapsed()
            );
        }

        // Deeply nested records and alternating list/record structures across the
        // recursive/iterative threshold and up to 2,000 levels must never stack-overflow
        // even on a 2 MiB debug thread stack.
        for rec_depth in [14usize, 15, 16, 17, 32, 62, 63, 200, 2_000] {
            let rec_left = "{a: ".repeat(rec_depth);
            let rec_right = "}".repeat(rec_depth);
            let rec_payload =
                format!("{{_tag: Err, error: {{_tag: Fail, data: {rec_left}1{rec_right}}}}}");
            let mut rec_tail = StderrTail::new();
            rec_tail.push(rec_payload.as_bytes());
            assert!(
                rec_tail.is_typed_error_envelope(),
                "expected valid deeply nested record envelope at depth {rec_depth}"
            );
        }
        for alt_depth in [7usize, 8, 9, 32, 200] {
            let alt_left = "[{a: ".repeat(alt_depth);
            let alt_right = "}]".repeat(alt_depth);
            let alt_payload =
                format!("{{_tag: Err, error: {{_tag: Fail, data: {alt_left}1{alt_right}}}}}");
            let mut alt_tail = StderrTail::new();
            alt_tail.push(alt_payload.as_bytes());
            assert!(
                alt_tail.is_typed_error_envelope(),
                "expected valid alternating list/record envelope at depth {alt_depth}"
            );
        }

        let left200 = "[".repeat(200);
        let right200 = "]".repeat(200);
        for (label, payload) in [
            (
                "deep-json",
                format!(
                    r#"{{"_tag":"Err","error":{{"_tag":"Fail","data":{left200}1{right200}}}}}"#
                ),
            ),
            (
                "deep-reversed-keys",
                format!("{{error: {{data: {left200}\"ok\"{right200}, _tag: Fail}}, _tag: Err}}"),
            ),
            (
                "deep-with-comments-table-and-datetime",
                format!(
                    "{{_tag: Err, # ok\n error: {{_tag: Fail, data: {left200}[[a, b]; [2024-01-01T12:00:00Z, 0x[deadbeef]]]{right200}}}}}"
                ),
            ),
            (
                "deep-bareword-url-in-list",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}https://example.com{right200}}}}}"
                ),
            ),
        ] {
            let mut tail = StderrTail::new();
            tail.push(payload.as_bytes());
            assert!(tail.is_typed_error_envelope(), "{label} should match");
        }

        // Malformed deeply nested envelopes MUST return false with zero crash.
        let right199 = "]".repeat(199);
        for (label, payload) in [
            (
                "deep-garbage-key",
                format!("{{_tag: Err, garbage: {{_tag: Fail, data: {left200}1{right200}}}}}"),
            ),
            (
                "deep-unbalanced-data",
                format!("{{_tag: Err, error: {{_tag: Fail, data: {left200}1{right199}}}}}"),
            ),
            (
                "deep-disallowed-subexpression",
                format!("{{_tag: Err, error: {{_tag: Fail, data: {left200}(1 + 2){right200}}}}}"),
            ),
            (
                "deep-duplicate-record-key",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}{{a: 1, a: 2}}{right200}}}}}"
                ),
            ),
            (
                "deep-missing-colon-in-record",
                format!("{{_tag: Err, error: {{_tag: Fail, data: {left200}{{bad}}{right200}}}}}"),
            ),
            (
                "deep-chained-colons-in-record",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}{{a: b: c: 1}}{right200}}}}}"
                ),
            ),
            (
                "deep-non-string-error-tag",
                format!("{{_tag: Err, error: {{_tag: 123, data: {left200}1{right200}}}}}"),
            ),
            (
                "deep-wrong-outer-tag",
                format!("{{_tag: Ok, error: {{_tag: Fail, data: {left200}1{right200}}}}}"),
            ),
            (
                "deep-extra-error-field",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, extra: 1, data: {left200}1{right200}}}}}"
                ),
            ),
            (
                "deep-bad-table-columns",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}[[a, b]; [1, 2, 3]]{right200}}}}}"
                ),
            ),
        ] {
            let mut tail = StderrTail::new();
            tail.push(payload.as_bytes());
            assert!(!tail.is_typed_error_envelope(), "{label} must not match");
        }
    }

    #[test]
    fn longest_valid_utf8_suffix_matches_exact_boundary() {
        assert_eq!(longest_valid_utf8_suffix(b""), "");
        assert_eq!(longest_valid_utf8_suffix(b"hello}"), "hello}");
        assert_eq!(longest_valid_utf8_suffix(b"\xff}"), "}");
        // Orphaned lead byte before valid 2-byte UTF-8 `é`.
        assert_eq!(longest_valid_utf8_suffix(b"\xc3\xc3\xa9}"), "é}");
        // 3-byte `€` and 4-byte `😀` after invalid bytes.
        let mut mixed = vec![0x80, 0x80, 0x80, 0x80];
        mixed.extend_from_slice("€😀}".as_bytes());
        assert_eq!(longest_valid_utf8_suffix(&mixed), "€😀}");
        // Overlong 2-byte sequence `[0xc0, 0xaf]` and UTF-16 surrogate `[0xed, 0xa0, 0x80]`.
        assert_eq!(longest_valid_utf8_suffix(b"\xc0\xaf}"), "}");
        assert_eq!(longest_valid_utf8_suffix(b"\xed\xa0\x80}"), "}");
        // Stray continuation byte right before `}`.
        assert_eq!(longest_valid_utf8_suffix(b"\xc2\x80\x80}"), "}");
    }
}
