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

fn is_nu_ascii_ws(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0x0b
}

fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Skip Nu whitespace, optional commas, and `# ...` comments that appear at a valid token boundary inside a NUON container.
fn skip_nuon_separators(
    bytes: &[u8],
    mut i: usize,
    inner_start: usize,
    allow_comma: bool,
) -> usize {
    loop {
        while i < bytes.len() && (is_nu_ascii_ws(bytes[i]) || (allow_comma && bytes[i] == b',')) {
            i += 1;
        }
        if bytes.get(i) == Some(&b'#')
            && (i == inner_start
                || is_nu_ascii_ws(bytes[i - 1])
                || (allow_comma && bytes[i - 1] == b',')
                || matches!(bytes[i - 1], b':' | b';'))
        {
            i += 1;
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        break;
    }
    i
}

/// Scan a Nu raw string (`r#*'...'#*`) starting at `start`, returning the byte index immediately past the closing `#` run.
fn scan_nuon_raw_string_end(bytes: &[u8], start: usize) -> Option<usize> {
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
    let mut j = start + 1 + k + 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            let mut hashes = 0usize;
            let mut p = j + 1;
            while p < bytes.len() && bytes[p] == b'#' && hashes < k {
                hashes += 1;
                p += 1;
            }
            if hashes == k {
                return Some(p);
            }
            j = p;
        } else {
            j += 1;
        }
    }
    None
}

/// Advance past a double-quoted, single-quoted, or backtick string literal (including interpolated `$"..."` / `$'...'` subexpression parens) within `bytes[..end_limit]`.
fn scan_nuon_quoted_end(bytes: &[u8], start: usize, end_limit: usize) -> Option<usize> {
    let quote = *bytes.get(start)?;
    if !matches!(quote, b'"' | b'\'' | b'`') || start >= end_limit {
        return None;
    }
    let is_interp = quote != b'`' && start > 0 && bytes[start - 1] == b'$';
    let mut i = start + 1;
    let mut interp_stack: Vec<u8> = Vec::new();
    while i < end_limit {
        let b = bytes[i];
        if let Some(&expected) = interp_stack.last() {
            if expected == b'"' && b == b'\\' {
                if i + 1 >= end_limit {
                    return None;
                }
                i += 2;
                continue;
            }
            if b == expected {
                interp_stack.pop();
            } else if expected == b')' {
                match b {
                    b'(' => interp_stack.push(b')'),
                    b'"' => interp_stack.push(b'"'),
                    b'\'' => interp_stack.push(b'\''),
                    _ => {}
                }
            }
            i += 1;
            continue;
        }
        if quote == b'"' && b == b'\\' {
            if i + 1 >= end_limit {
                return None;
            }
            i += 2;
            continue;
        }
        if b == quote {
            return Some(i + 1);
        }
        if is_interp && b == b'(' {
            interp_stack.push(b')');
        }
        i += 1;
    }
    None
}

/// Precompute matching closing positions and subtree nesting depths for every `[`/`]`, `{`/`}`, and `(`/`)` in `bytes[start..]` in one linear O(N) pass (zero recursion), mirroring Nu 0.117's outer bracket scan.
fn build_nuon_bracket_map(
    bytes: &[u8],
    start: usize,
) -> Option<std::collections::HashMap<usize, (usize, usize)>> {
    let mut map = std::collections::HashMap::new();
    let mut stack: Vec<(u8, usize, usize)> = Vec::new();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'#' && (i == start || is_nu_ascii_ws(bytes[i - 1])) {
            i += 1;
            while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => {
                i = scan_nuon_quoted_end(bytes, i, bytes.len())?;
            }
            b'r' if bytes.get(i + 1) == Some(&b'#') => {
                i = scan_nuon_raw_string_end(bytes, i)?;
            }
            b'[' => {
                stack.push((b']', i, 1));
                i += 1;
            }
            b'{' => {
                stack.push((b'}', i, 1));
                i += 1;
            }
            b'(' => {
                stack.push((b')', i, 1));
                i += 1;
            }
            b']' | b'}' | b')' => {
                let (expected, open_pos, depth) = stack.pop()?;
                if b != expected {
                    return None;
                }
                if let Some(parent) = stack.last_mut() {
                    parent.2 = parent.2.max(depth + 1);
                }
                map.insert(open_pos, (i, depth));
                i += 1;
            }
            _ => i += 1,
        }
    }
    stack.is_empty().then_some(map)
}

/// Scan one complete NUON atom token starting at `start` within `bytes[..end_limit]`, stopping only at Nu item delimiters (whitespace, `,`, `;`, `]`, `}`, or `:` when `stop_at_colon`) and jumping over paired delimiters in O(1) via `brackets`.
fn scan_nuon_atom(
    bytes: &[u8],
    start: usize,
    end_limit: usize,
    stop_at_colon: bool,
    brackets: &std::collections::HashMap<usize, (usize, usize)>,
) -> Option<usize> {
    let mut i = start;
    while i < end_limit {
        let b = bytes[i];
        if is_nu_ascii_ws(b)
            || matches!(b, b',' | b';' | b']' | b'}')
            || (stop_at_colon && b == b':')
        {
            break;
        }
        match b {
            b'"' | b'\'' | b'`' => {
                i = scan_nuon_quoted_end(bytes, i, end_limit)?;
            }
            b'r' if bytes.get(i + 1) == Some(&b'#') => {
                let end = scan_nuon_raw_string_end(bytes, i)?;
                if end > end_limit {
                    return None;
                }
                i = end;
            }
            b'[' | b'{' | b'(' => {
                let &(close, depth) = brackets.get(&i)?;
                if close >= end_limit {
                    return None;
                }
                // Guard native `nuon::from_nuon` against deeply nested delimiters inside any leaf
                // atom (e.g. `...[[[...]]]` or `1..[[[...]]]` which would recurse in `nu-parser`).
                if depth > MAX_RECURSIVE_NUON_DEPTH {
                    return None;
                }
                i = close + 1;
            }
            _ => i += 1,
        }
    }
    (i > start).then_some(i)
}

/// Per-envelope memoized native `nuon::from_nuon` leaf/key/table-column validator.
///
/// Every scalar leaf, binary literal (`0x[...]`/`0b[...]`/`0o[...]`), record key, and table column header is validated directly by native `nuon::from_nuon` at bounded depth 1..2 (zero stack risk, exact Nu 0.117 grammar parity).
#[derive(Default)]
struct NuonNativeCache<'a> {
    list_leaves: std::collections::HashMap<&'a str, bool>,
    record_values: std::collections::HashMap<&'a str, bool>,
    record_keys: std::collections::HashMap<&'a str, Option<String>>,
    table_columns: std::collections::HashMap<&'a str, Option<String>>,
}

impl<'a> NuonNativeCache<'a> {
    fn validate_list_leaf(&mut self, slice: &'a str) -> bool {
        if let Some(&ok) = self.list_leaves.get(slice) {
            return ok;
        }
        let wrapped = format!("[{slice}]");
        let ok = nuon::from_nuon(&wrapped, None)
            .ok()
            .and_then(|v| v.into_list().ok())
            .is_some_and(|list| list.len() == 1);
        self.list_leaves.insert(slice, ok);
        ok
    }

    fn validate_record_value_leaf(&mut self, slice: &'a str) -> bool {
        if let Some(&ok) = self.record_values.get(slice) {
            return ok;
        }
        let wrapped = format!("{{k: {slice}}}");
        let ok = nuon::from_nuon(&wrapped, None)
            .ok()
            .and_then(|v| v.into_record().ok())
            .is_some_and(|rec| rec.len() == 1);
        self.record_values.insert(slice, ok);
        ok
    }

    fn validate_record_key(&mut self, slice: &'a str) -> Option<String> {
        if let Some(cached) = self.record_keys.get(slice) {
            return cached.clone();
        }
        let wrapped = format!("{{{slice}: null}}");
        let parsed = nuon::from_nuon(&wrapped, None)
            .ok()
            .and_then(|v| v.into_record().ok())
            .and_then(|rec| {
                (rec.len() == 1)
                    .then(|| rec.columns().next().cloned())
                    .flatten()
            });
        self.record_keys.insert(slice, parsed.clone());
        parsed
    }

    fn validate_table_column(&mut self, slice: &'a str) -> Option<String> {
        if let Some(cached) = self.table_columns.get(slice) {
            return cached.clone();
        }
        let wrapped = format!("[[{slice}]; [null]]");
        let parsed = nuon::from_nuon(&wrapped, None)
            .ok()
            .and_then(|v| v.into_list().ok())
            .and_then(|mut rows| (rows.len() == 1).then(|| rows.pop()).flatten())
            .and_then(|row| row.into_record().ok())
            .and_then(|rec| {
                (rec.len() == 1)
                    .then(|| rec.columns().next().cloned())
                    .flatten()
            });
        self.table_columns.insert(slice, parsed.clone());
        parsed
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
}

enum NuonFrame {
    List {
        inner_start: usize,
        end_limit: usize,
        count: usize,
        table_cols: Option<usize>,
        is_table_row: bool,
    },
    Record {
        inner_start: usize,
        end_limit: usize,
        keys: KeySet,
    },
}

/// Validate one NUON table header (`bytes[open..=close]`) by delegating every column token to native `nuon::from_nuon` and rejecting duplicates or embedded semicolons.
fn validate_nuon_table_header<'a>(
    text: &'a str,
    open: usize,
    close: usize,
    brackets: &std::collections::HashMap<usize, (usize, usize)>,
    cache: &mut NuonNativeCache<'a>,
) -> Option<usize> {
    let bytes = text.as_bytes();
    let inner_start = open + 1;
    let mut i = inner_start;
    let mut keys = KeySet::new();
    let mut count = 0usize;
    loop {
        i = skip_nuon_separators(bytes, i, inner_start, true);
        if i >= close {
            return Some(count);
        }
        if bytes[i] == b';' {
            return None;
        }
        let end = scan_nuon_atom(bytes, i, close, false, brackets)?;
        let col_slice = text.get(i..end)?;
        let col_name = cache.validate_table_column(col_slice)?;
        if !keys.insert(col_name) {
            return None;
        }
        count += 1;
        i = end;
    }
}

/// Iteratively validate one complete NUON value starting at `start` within `text[..value_end_limit]` using an explicit heap stack (ZERO Rust recursion, strict O(N)) and native `nuon::from_nuon` delegation for every leaf, record key, and table header.
fn parse_nuon_value_iteratively<'a>(
    text: &'a str,
    start: usize,
    value_end_limit: usize,
    in_list_context: bool,
    brackets: &std::collections::HashMap<usize, (usize, usize)>,
    cache: &mut NuonNativeCache<'a>,
) -> Option<usize> {
    enum Phase {
        ExpectValue,
        InsideContainer,
        AfterContainer { list_len: Option<usize> },
    }

    let bytes = text.as_bytes();
    let mut stack: Vec<NuonFrame> = Vec::new();
    let mut i = start;
    let mut phase = Phase::ExpectValue;

    loop {
        match phase {
            Phase::ExpectValue => {
                let (limit, in_list) = match stack.last() {
                    Some(NuonFrame::List { end_limit, .. }) => (*end_limit, true),
                    Some(NuonFrame::Record { end_limit, .. }) => (*end_limit, false),
                    None => (value_end_limit, in_list_context),
                };
                if i >= limit {
                    return None;
                }
                match bytes[i] {
                    b'[' => {
                        let &(close, _) = brackets.get(&i)?;
                        if close >= limit {
                            return None;
                        }
                        stack.push(NuonFrame::List {
                            inner_start: i + 1,
                            end_limit: close,
                            count: 0,
                            table_cols: None,
                            is_table_row: false,
                        });
                        i += 1;
                        phase = Phase::InsideContainer;
                    }
                    b'{' => {
                        let &(close, _) = brackets.get(&i)?;
                        if close >= limit {
                            return None;
                        }
                        stack.push(NuonFrame::Record {
                            inner_start: i + 1,
                            end_limit: close,
                            keys: KeySet::new(),
                        });
                        i += 1;
                        phase = Phase::InsideContainer;
                    }
                    b'(' => return None,
                    _ => {
                        let end = scan_nuon_atom(bytes, i, limit, false, brackets)?;
                        let leaf = text.get(i..end)?;
                        let valid = if in_list {
                            cache.validate_list_leaf(leaf)
                        } else {
                            cache.validate_record_value_leaf(leaf)
                        };
                        if !valid {
                            return None;
                        }
                        i = end;
                        match stack.last_mut() {
                            Some(NuonFrame::List { count, .. }) => {
                                *count += 1;
                                phase = Phase::InsideContainer;
                            }
                            Some(NuonFrame::Record { .. }) => {
                                phase = Phase::InsideContainer;
                            }
                            None => return Some(i),
                        }
                    }
                }
            }
            Phase::InsideContainer => match stack.last_mut()? {
                NuonFrame::List {
                    inner_start,
                    end_limit,
                    count,
                    table_cols,
                    is_table_row,
                } => {
                    let inner_start = *inner_start;
                    let end_limit = *end_limit;
                    i = skip_nuon_separators(bytes, i, inner_start, true);
                    if i == end_limit {
                        let table_cols = *table_cols;
                        let count = *count;
                        if table_cols.is_some() && count == 0 {
                            // Nu 0.117 rejects header-only tables with zero rows (e.g. `[[a];]`).
                            return None;
                        }
                        i = end_limit + 1;
                        stack.pop();
                        phase = Phase::AfterContainer {
                            list_len: table_cols.is_none().then_some(count),
                        };
                    } else if i > end_limit {
                        return None;
                    } else if table_cols.is_some() {
                        // Every item after a table header's `;` must be a `[...]` row list.
                        if bytes[i] != b'[' {
                            return None;
                        }
                        let &(row_close, _) = brackets.get(&i)?;
                        if row_close >= end_limit {
                            return None;
                        }
                        stack.push(NuonFrame::List {
                            inner_start: i + 1,
                            end_limit: row_close,
                            count: 0,
                            table_cols: None,
                            is_table_row: true,
                        });
                        i += 1;
                        phase = Phase::InsideContainer;
                    } else if *count == 0 && !*is_table_row && bytes[i] == b'[' {
                        let &(hdr_close, _) = brackets.get(&i)?;
                        if hdr_close >= end_limit {
                            return None;
                        }
                        let after_hdr =
                            skip_nuon_separators(bytes, hdr_close + 1, inner_start, true);
                        if after_hdr < end_limit && bytes[after_hdr] == b';' {
                            let cols =
                                validate_nuon_table_header(text, i, hdr_close, brackets, cache)?;
                            *table_cols = Some(cols);
                            *count = 0;
                            i = after_hdr + 1;
                            phase = Phase::InsideContainer;
                        } else {
                            phase = Phase::ExpectValue;
                        }
                    } else {
                        phase = Phase::ExpectValue;
                    }
                }
                NuonFrame::Record {
                    inner_start,
                    end_limit,
                    keys,
                } => {
                    let inner_start = *inner_start;
                    let end_limit = *end_limit;
                    i = skip_nuon_separators(bytes, i, inner_start, true);
                    if i == end_limit {
                        i = end_limit + 1;
                        stack.pop();
                        phase = Phase::AfterContainer { list_len: None };
                    } else if i > end_limit {
                        return None;
                    } else {
                        let key_end = scan_nuon_atom(bytes, i, end_limit, true, brackets)?;
                        let key_slice = text.get(i..key_end)?;
                        let key_name = cache.validate_record_key(key_slice)?;
                        if !keys.insert(key_name) {
                            return None;
                        }
                        i = skip_nuon_separators(bytes, key_end, inner_start, true);
                        if i >= end_limit || bytes[i] != b':' {
                            return None;
                        }
                        i = skip_nuon_separators(bytes, i + 1, inner_start, true);
                        phase = Phase::ExpectValue;
                    }
                }
            },
            Phase::AfterContainer { list_len } => {
                let Some(parent) = stack.last_mut() else {
                    return Some(i);
                };
                match parent {
                    NuonFrame::List {
                        end_limit,
                        count,
                        table_cols,
                        ..
                    } => {
                        if let Some(expected_cols) = *table_cols
                            && list_len != Some(expected_cols)
                        {
                            return None;
                        }
                        *count += 1;
                        // A closed container inside a list/table must be followed by `]`, `,`, or whitespace
                        // (never glued directly to another container, token, `#`, or `;`).
                        if i < *end_limit && !is_nu_ascii_ws(bytes[i]) && bytes[i] != b',' {
                            return None;
                        }
                        phase = Phase::InsideContainer;
                    }
                    NuonFrame::Record { end_limit, .. } => {
                        // A closed container as a record value must be followed by `}`, `,`, or whitespace
                        // (never glued directly to the next key or `#`).
                        if i < *end_limit && !is_nu_ascii_ws(bytes[i]) && bytes[i] != b',' {
                            return None;
                        }
                        phase = Phase::InsideContainer;
                    }
                }
            }
        }
    }
}

/// Skip RFC 8259 JSON whitespace.
fn skip_json_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_json_ws(bytes[i]) {
        i += 1;
    }
    i
}

/// Scan a JSON double-quoted string token starting at `start` and validate it via `serde_json::from_str`.
fn scan_json_string(text: &str, start: usize) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                i += 2;
            }
            b'"' => {
                let end = i + 1;
                let parsed: String = serde_json::from_str(text.get(start..end)?).ok()?;
                return Some((end, parsed));
            }
            _ => i += 1,
        }
    }
    None
}

/// Iteratively validate one RFC 8259 JSON value starting at `start` (ZERO recursion, strict O(N)), delegating every scalar leaf directly to `serde_json::from_str`.
fn parse_json_value_iteratively(text: &str, start: usize) -> Option<usize> {
    enum JsonFrame {
        Array { count: usize },
        Object { count: usize },
    }
    enum Phase {
        ExpectValue,
        AfterValue,
    }

    let bytes = text.as_bytes();
    let mut stack: Vec<JsonFrame> = Vec::new();
    let mut i = start;
    let mut phase = Phase::ExpectValue;

    loop {
        match phase {
            Phase::ExpectValue => {
                i = skip_json_ws(bytes, i);
                match *bytes.get(i)? {
                    b'[' => {
                        i = skip_json_ws(bytes, i + 1);
                        if bytes.get(i) == Some(&b']') {
                            i += 1;
                            phase = Phase::AfterValue;
                        } else {
                            stack.push(JsonFrame::Array { count: 0 });
                            phase = Phase::ExpectValue;
                        }
                    }
                    b'{' => {
                        i = skip_json_ws(bytes, i + 1);
                        if bytes.get(i) == Some(&b'}') {
                            i += 1;
                            phase = Phase::AfterValue;
                        } else {
                            stack.push(JsonFrame::Object { count: 0 });
                            let (after_key, _) = scan_json_string(text, i)?;
                            i = skip_json_ws(bytes, after_key);
                            if bytes.get(i) != Some(&b':') {
                                return None;
                            }
                            i += 1;
                            phase = Phase::ExpectValue;
                        }
                    }
                    b'"' => {
                        let (end, _) = scan_json_string(text, i)?;
                        i = end;
                        phase = Phase::AfterValue;
                    }
                    _ => {
                        let tok_start = i;
                        while i < bytes.len()
                            && !is_json_ws(bytes[i])
                            && !matches!(bytes[i], b',' | b']' | b'}')
                        {
                            i += 1;
                        }
                        if i == tok_start {
                            return None;
                        }
                        let leaf = text.get(tok_start..i)?;
                        serde_json::from_str::<Value>(leaf).ok()?;
                        phase = Phase::AfterValue;
                    }
                }
            }
            Phase::AfterValue => {
                let Some(parent) = stack.last_mut() else {
                    return Some(i);
                };
                i = skip_json_ws(bytes, i);
                match parent {
                    JsonFrame::Array { count } => {
                        *count += 1;
                        match *bytes.get(i)? {
                            b',' => {
                                i += 1;
                                phase = Phase::ExpectValue;
                            }
                            b']' => {
                                i += 1;
                                stack.pop();
                                phase = Phase::AfterValue;
                            }
                            _ => return None,
                        }
                    }
                    JsonFrame::Object { count } => {
                        *count += 1;
                        match *bytes.get(i)? {
                            b',' => {
                                i = skip_json_ws(bytes, i + 1);
                                let (after_key, _) = scan_json_string(text, i)?;
                                i = skip_json_ws(bytes, after_key);
                                if bytes.get(i) != Some(&b':') {
                                    return None;
                                }
                                i += 1;
                                phase = Phase::ExpectValue;
                            }
                            b'}' => {
                                i += 1;
                                stack.pop();
                                phase = Phase::AfterValue;
                            }
                            _ => return None,
                        }
                    }
                }
            }
        }
    }
}

/// Validate a deeply nested pure-JSON candidate (`max_depth > MAX_RECURSIVE_NUON_DEPTH`), returning `Some(matched)` when the candidate is valid RFC 8259 JSON or `None` when it is not valid JSON (so the caller falls back to NUON validation).
fn try_typed_error_json_deep(candidate: &str) -> Option<bool> {
    let bytes = candidate.as_bytes();
    let mut i = skip_json_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_json_ws(bytes, i + 1);
    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let mut first_root = true;
    while bytes.get(i) != Some(&b'}') {
        if !first_root {
            if bytes.get(i) != Some(&b',') {
                return None;
            }
            i = skip_json_ws(bytes, i + 1);
        }
        first_root = false;
        let (after_key, key) = scan_json_string(candidate, i)?;
        i = skip_json_ws(bytes, after_key);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_json_ws(bytes, i + 1);
        if key == "error" && bytes.get(i) == Some(&b'{') {
            i = skip_json_ws(bytes, i + 1);
            let mut first_err = true;
            while bytes.get(i) != Some(&b'}') {
                if !first_err {
                    if bytes.get(i) != Some(&b',') {
                        return None;
                    }
                    i = skip_json_ws(bytes, i + 1);
                }
                first_err = false;
                let (after_ekey, ekey) = scan_json_string(candidate, i)?;
                i = skip_json_ws(bytes, after_ekey);
                if bytes.get(i) != Some(&b':') {
                    return None;
                }
                i = skip_json_ws(bytes, i + 1);
                let val_start = i;
                let val_end = parse_json_value_iteratively(candidate, val_start)?;
                if ekey == "data" {
                    replacements.push((val_start, val_end));
                } else if val_start < val_end && matches!(bytes[val_start], b'{' | b'[') {
                    // Non-`data` nested values inside `error` can never match `_tag: string`
                    // but still need to be replaced with `{}`/`[]` so shallow JSON check doesn't recurse.
                    replacements.push((val_start, val_end));
                }
                i = skip_json_ws(bytes, val_end);
            }
            i = skip_json_ws(bytes, i + 1);
        } else {
            let val_start = i;
            let val_end = parse_json_value_iteratively(candidate, val_start)?;
            if val_start < val_end && matches!(bytes[val_start], b'{' | b'[') {
                replacements.push((val_start, val_end));
            }
            i = skip_json_ws(bytes, val_end);
        }
    }
    i = skip_json_ws(bytes, i + 1);
    if i != bytes.len() {
        return None;
    }

    let mut shallow = String::with_capacity(candidate.len());
    let mut cursor = 0usize;
    for (s, e) in replacements {
        shallow.push_str(&candidate[cursor..s]);
        // Preserve top-level container kind for non-data fields (so `{_tag: [...]}` stays non-string),
        // while replacing `data` with `null` (which is still present as a key).
        match bytes[s] {
            b'{' => shallow.push_str("{}"),
            b'[' => shallow.push_str("[]"),
            _ => shallow.push_str("null"),
        }
        cursor = e;
    }
    shallow.push_str(&candidate[cursor..]);
    try_typed_error_json(&shallow)
}

/// Validate a deeply nested typed-error candidate (`max_depth > MAX_RECURSIVE_NUON_DEPTH`) without invoking recursive `nuon::from_nuon` or `serde_json::from_str` on the deep `data` payload.
fn is_typed_error_deep(candidate: &str) -> bool {
    if let Some(matched) = try_typed_error_json_deep(candidate) {
        return matched;
    }
    is_typed_error_nuon_deep(candidate)
}

fn is_typed_error_nuon_deep(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    let Some(brackets) = build_nuon_bracket_map(bytes, 0) else {
        return false;
    };
    let mut cache = NuonNativeCache::default();
    let mut i = skip_nuon_separators(bytes, 0, 0, false);
    if bytes.get(i) != Some(&b'{') {
        return false;
    }
    let Some(&(root_close, _)) = brackets.get(&i) else {
        return false;
    };
    let root_inner = i + 1;
    i = root_inner;

    let mut seen_root_tag = false;
    let mut seen_error = false;
    let mut data_span: Option<(usize, usize)> = None;

    loop {
        i = skip_nuon_separators(bytes, i, root_inner, true);
        if i == root_close {
            i = root_close + 1;
            break;
        }
        if i > root_close {
            return false;
        }
        let Some(key_end) = scan_nuon_atom(bytes, i, root_close, true, &brackets) else {
            return false;
        };
        let Some(key_slice) = candidate.get(i..key_end) else {
            return false;
        };
        let Some(key) = cache.validate_record_key(key_slice) else {
            return false;
        };
        i = skip_nuon_separators(bytes, key_end, root_inner, true);
        if i >= root_close || bytes[i] != b':' {
            return false;
        }
        i = skip_nuon_separators(bytes, i + 1, root_inner, true);
        if i >= root_close {
            return false;
        }
        match key.as_str() {
            "_tag" if !seen_root_tag => {
                seen_root_tag = true;
                if matches!(bytes[i], b'[' | b'{' | b'(') {
                    return false;
                }
                let Some(after_val) = scan_nuon_atom(bytes, i, root_close, false, &brackets) else {
                    return false;
                };
                let Some(val_slice) = candidate.get(i..after_val) else {
                    return false;
                };
                if !cache.validate_record_value_leaf(val_slice) {
                    return false;
                }
                i = after_val;
            }
            "error" if !seen_error => {
                seen_error = true;
                if bytes[i] != b'{' {
                    return false;
                }
                let Some(&(err_close, _)) = brackets.get(&i) else {
                    return false;
                };
                if err_close >= root_close {
                    return false;
                }
                let err_inner = i + 1;
                i = err_inner;
                let mut seen_err_tag = false;
                let mut seen_data = false;
                loop {
                    i = skip_nuon_separators(bytes, i, err_inner, true);
                    if i == err_close {
                        i = err_close + 1;
                        break;
                    }
                    if i > err_close {
                        return false;
                    }
                    let Some(ekey_end) = scan_nuon_atom(bytes, i, err_close, true, &brackets)
                    else {
                        return false;
                    };
                    let Some(ekey_slice) = candidate.get(i..ekey_end) else {
                        return false;
                    };
                    let Some(ekey) = cache.validate_record_key(ekey_slice) else {
                        return false;
                    };
                    i = skip_nuon_separators(bytes, ekey_end, err_inner, true);
                    if i >= err_close || bytes[i] != b':' {
                        return false;
                    }
                    i = skip_nuon_separators(bytes, i + 1, err_inner, true);
                    if i >= err_close {
                        return false;
                    }
                    match ekey.as_str() {
                        "_tag" if !seen_err_tag => {
                            seen_err_tag = true;
                            if matches!(bytes[i], b'[' | b'{' | b'(') {
                                return false;
                            }
                            let Some(after_val) =
                                scan_nuon_atom(bytes, i, err_close, false, &brackets)
                            else {
                                return false;
                            };
                            let Some(val_slice) = candidate.get(i..after_val) else {
                                return false;
                            };
                            if !cache.validate_record_value_leaf(val_slice) {
                                return false;
                            }
                            i = after_val;
                        }
                        "data" if !seen_data => {
                            seen_data = true;
                            let data_start = i;
                            let Some(data_end) = parse_nuon_value_iteratively(
                                candidate, data_start, err_close, false, &brackets, &mut cache,
                            ) else {
                                return false;
                            };
                            if data_end < err_close
                                && !is_nu_ascii_ws(bytes[data_end])
                                && bytes[data_end] != b','
                            {
                                return false;
                            }
                            data_span = Some((data_start, data_end));
                            i = data_end;
                        }
                        _ => return false,
                    }
                }
                if !seen_err_tag || !seen_data {
                    return false;
                }
                if i < root_close && !is_nu_ascii_ws(bytes[i]) && bytes[i] != b',' {
                    return false;
                }
            }
            _ => return false,
        }
    }
    i = skip_nuon_separators(bytes, i, 0, false);
    if i != bytes.len() || !seen_root_tag || !seen_error {
        return false;
    }
    let Some((data_start, data_end)) = data_span else {
        return false;
    };

    // Replace only the iteratively validated `data` value span with `null` so the flat
    // depth-2 outer envelope validates through native `nuon::from_nuon`.
    let mut shallow = String::with_capacity(data_start + 4 + (candidate.len() - data_end));
    shallow.push_str(&candidate[..data_start]);
    shallow.push_str("null");
    shallow.push_str(&candidate[data_end..]);
    is_typed_error_nuon(&shallow)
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
    fn stderr_tail_deep_nuon_matches_shallow_native_from_nuon_differentially() {
        let eval_tail = |payload: &str| {
            let mut tail = StderrTail::new();
            tail.push(payload.as_bytes());
            tail.is_typed_error_envelope()
        };

        let left200 = "[".repeat(200);
        let right200 = "]".repeat(200);

        // 1. Comprehensive list-leaf & nested-construct differential corpus (80+ cases):
        //    shallow (depth 1 -> native `nuon::from_nuon`) MUST agree 100% with deep
        //    (depth 200 -> iterative container walker + native leaf/key/header delegation).
        let nuon_cases: &[(&str, &str, bool)] = &[
            // Astra Blocker 4 invalid cases (all MUST be rejected at both depths).
            ("invalid-hex-int", "0xgg", false),
            ("invalid-bin-int", "0b222", false),
            ("invalid-oct-int", "0o8", false),
            ("invalid-oct-binary-overflow", "0o[777]", false),
            ("invalid-glued-record-entry", "{x:1y:2}", false),
            ("invalid-header-only-table", "[[a];]", false),
            // Astra Blocker 4 valid cases (all MUST be accepted at both depths).
            ("valid-hex-binary-odd", "0x[f]", true),
            ("valid-bin-binary-1bit", "0b[1]", true),
            ("valid-hex-binary-comma", "0x[00, ff]", true),
            ("valid-table-bool-col", "[[true]; [1]]", true),
            ("valid-table-digit-prefix-col", "[[1name b]; [1 2]]", true),
            // Binary literals (valid & invalid).
            ("valid-hex-binary-empty", "0x[]", true),
            ("valid-bin-binary-empty", "0b[]", true),
            ("valid-oct-binary-empty", "0o[]", true),
            ("valid-oct-binary-max-byte", "0o[377]", true),
            ("valid-hex-binary-comment", "0x[00 # comment ]\n ff]", true),
            ("valid-hex-binary-multiline", "0x[00\nff]", true),
            ("valid-uppercase-bareword-not-binary", "0X[ff]", true),
            ("invalid-binary-trailing-ident", "0x[ff]foo", false),
            ("invalid-hex-binary-underscore", "0x[00_ff]", false),
            ("invalid-hex-binary-bad-digit", "0x[zz]", false),
            ("invalid-bin-binary-bad-digit", "0b[012]", false),
            ("invalid-oct-binary-bad-digit", "0o[8]", false),
            ("invalid-binary-glued-comment", "0x[ff]#hi", false),
            // Numbers, dates, durations, filesizes, ranges, booleans, null.
            ("valid-int-underscores", "1_000_000", true),
            ("valid-neg-hex-int", "-0x10", true),
            ("valid-pos-hex-int", "+0x10", true),
            ("valid-upper-hex-int", "0xFF", true),
            ("valid-bin-int-underscore", "0b1010_0101", true),
            ("valid-oct-int", "0o755", true),
            ("valid-float-exp", "1.5e-3", true),
            ("valid-float-leading-dot", ".5", true),
            ("valid-inf", "inf", true),
            ("valid-neg-inf", "-inf", true),
            ("valid-pos-inf", "+inf", true),
            ("valid-nan", "nan", true),
            ("valid-date", "2024-01-01", true),
            ("valid-datetime-utc", "2024-01-01T12:00:00Z", true),
            ("valid-datetime-offset", "2024-01-01T12:00:00+02:00", true),
            ("valid-duration-ms", "100ms", true),
            ("valid-duration-neg", "-5sec", true),
            ("valid-filesize-kib", "10KiB", true),
            ("valid-filesize-kb", "10kB", true),
            ("valid-filesize-neg", "-10B", true),
            ("valid-range-inclusive", "1..5", true),
            ("valid-range-step", "1..2..5", true),
            ("valid-range-exclusive", "1..<5", true),
            ("valid-cell-path", "$.a.b", true),
            ("valid-bool-true", "true", true),
            ("valid-bool-false", "false", true),
            ("valid-null", "null", true),
            (
                "invalid-duration-overflow",
                "100000000000000000000000sec",
                false,
            ),
            (
                "invalid-filesize-overflow",
                "100000000000000000000000gb",
                false,
            ),
            // Strings, raw strings, escapes, barewords.
            ("valid-double-string-nu-unicode", r#""\u{0041}""#, true),
            (
                "invalid-double-string-json-unicode-in-nuon",
                r#""\u0041""#,
                false,
            ),
            ("valid-double-string-adjacent-quotes", r#""a""b""#, true),
            ("invalid-double-string-glued-ident", r#""a"b"#, false),
            ("valid-single-string-backslash", r"'a\nb'", true),
            ("valid-single-string-adjacent", "'a''b'", true),
            ("valid-backtick-string", "`a b`", true),
            ("valid-raw-string", "r#'hello'#", true),
            ("valid-raw-string-multi-hash", "r##'a'#b'##", true),
            ("valid-raw-string-adjacent", "r#'a'#r#'b'#", true),
            ("invalid-raw-string-trailing-ident", "r#'a'#foo", false),
            ("valid-bareword-url-in-list", "https://example.com", true),
            ("valid-bareword-brackets", "foo[1]", true),
            ("valid-bareword-braces", "foo{a}", true),
            ("invalid-bareword-parens", "foo(1)", false),
            ("valid-bareword-mid-hash", "1#comment", true),
            ("invalid-var", "$x", false),
            ("invalid-interp-string", r#"$"($x)""#, false),
            ("invalid-spread-list", "...[1]", false),
            ("invalid-subexpr", "(1 + 2)", false),
            // Records: separators, keys, duplicate detection, comments.
            ("valid-record-space-separated", "{x: 1 y: 2}", true),
            ("valid-record-comma-separated", "{a: 1, b: 2}", true),
            ("valid-record-trailing-comma", "{a: 1,}", true),
            ("valid-record-leading-comma", "{,a: 1}", true),
            ("valid-record-double-comma", "{a: 1,, b: 2}", true),
            ("valid-record-string-space-key", r#"{a: "x" b: 2}"#, true),
            ("valid-record-list-space-key", "{a: [1] b: 2}", true),
            ("valid-record-rec-space-key", "{a: {c: 1} b: 2}", true),
            (
                "valid-record-keyword-keys",
                "{true: 1, false: 2, null: 3, 1: 4, 1name: 5}",
                true,
            ),
            ("valid-record-bracket-key", "{[a]: 1}", true),
            ("valid-record-colon-comment", "{a:# c\n1}", true),
            ("valid-record-leading-comment", "{# c\na: 1}", true),
            ("valid-record-between-comment", "{a: 1 # c\n b: 2}", true),
            ("invalid-record-string-glued-key", r#"{a:"x"b:2}"#, false),
            ("invalid-record-list-glued-key", "{a:[1]b:2}", false),
            ("invalid-record-rec-glued-key", "{a:{c:1}b:2}", false),
            ("invalid-record-binary-glued-key", "{a:0x[ff]b:2}", false),
            (
                "invalid-record-raw-string-glued-key",
                "{a:r#'x'#b:2}",
                false,
            ),
            ("invalid-record-raw-string-key", "{r#'a'#: 1}", false),
            ("invalid-record-brace-key", "{{a: 1}: 1}", false),
            (
                "invalid-record-duplicate-quoted-bare",
                r#"{"a": 1, a: 2}"#,
                false,
            ),
            (
                "invalid-record-duplicate-unicode-escape",
                r#"{"a\u{0062}": 1, ab: 2}"#,
                false,
            ),
            (
                "invalid-record-url-value",
                "{a: https://example.com}",
                false,
            ),
            ("invalid-record-colon-value", "{a: 1:2}", false),
            (
                "invalid-record-glued-hash-after-string",
                "{a: \"x\"#comment\n}",
                false,
            ),
            (
                "invalid-record-glued-hash-after-brace",
                "{a: {b: 1}#comment\n}",
                false,
            ),
            ("invalid-record-semicolon", "{a: 1; b: 2}", false),
            // Lists & tables: headers, row counts, widths, nesting, separators.
            ("valid-list-trailing-comma", "[1,]", true),
            ("valid-list-leading-comma", "[,1]", true),
            ("valid-list-double-comma", "[1,, 2]", true),
            ("valid-list-leading-comment", "[# c\n 1]", true),
            ("invalid-list-glued-lists", "[[1][2]]", false),
            ("invalid-list-glued-records", "[{a:1}{b:2}]", false),
            ("invalid-list-glued-hash", "[[1]#comment\n]", false),
            ("invalid-list-semicolon", "[1; 2]", false),
            ("valid-table-empty-cols-empty-row", "[[]; []]", true),
            ("valid-table-hex-like-col", "[[0xgg]; [1]]", true),
            (
                "valid-table-num-and-null-cols",
                "[[1, null]; [10, 20]]",
                true,
            ),
            ("valid-table-bracket-col", "[[[a]]; [1]]", true),
            (
                "valid-table-multi-row-trailing-comma",
                "[[a, b]; [1, 2], [3, 4],]",
                true,
            ),
            ("valid-table-space-separated-rows", "[[a]; [1] [2]]", true),
            ("valid-table-comma-before-semi", "[[a] , ; [1]]", true),
            ("valid-table-comma-after-semi", "[[a]; , [1]]", true),
            ("valid-table-comment-after-semi", "[[a];# c\n[1]]", true),
            (
                "valid-table-comment-between-rows",
                "[[a]; [1] # c\n [2]]",
                true,
            ),
            (
                "valid-table-nested-table-cell",
                "[[a]; [ [[b]; [1]] ]]",
                true,
            ),
            ("invalid-table-empty-rows-with-comma", "[[a]; ,]", false),
            (
                "invalid-table-empty-rows-with-comment",
                "[[a]; # c\n]",
                false,
            ),
            ("invalid-table-empty-cols-no-rows", "[[];]", false),
            ("invalid-table-duplicate-cols", "[[a a]; [1 2]]", false),
            (
                "invalid-table-duplicate-quoted-cols",
                r#"[["a", a]; [1 2]]"#,
                false,
            ),
            ("invalid-table-raw-string-col", "[[r#'a'#]; [1]]", false),
            ("invalid-table-record-col", "[[{a: 1}]; [1]]", false),
            ("invalid-table-row-too-wide", "[[a]; [1, 2]]", false),
            ("invalid-table-row-too-narrow", "[[a, b]; [1]]", false),
            ("invalid-table-scalar-row", "[[a]; 1]", false),
            ("invalid-table-glued-rows", "[[a]; [1][2]]", false),
            ("invalid-table-second-semicolon", "[[a]; [1]; [2]]", false),
            (
                "invalid-table-nested-table-as-row",
                "[[a]; [[1]; [2]]]",
                false,
            ),
        ];

        for &(label, leaf, expected) in nuon_cases {
            let shallow = format!("{{_tag: Err, error: {{_tag: Fail, data: [{leaf}]}}}}");
            let deep =
                format!("{{_tag: Err, error: {{_tag: Fail, data: {left200}{leaf}{right200}}}}}");
            let shallow_ok = eval_tail(&shallow);
            let deep_ok = eval_tail(&deep);
            assert_eq!(
                shallow_ok, expected,
                "{label}: shallow native verdict mismatch for {leaf:?}"
            );
            assert_eq!(
                deep_ok, shallow_ok,
                "{label}: deep (200) vs shallow (1) verdict mismatch for {leaf:?}"
            );
        }

        // 2. Record-value differential checks (verifies list vs record scalar context parity,
        //    e.g. `1y:2` and `https://example.com` are valid in lists but invalid as bare record values).
        for &(label, leaf, expected) in &[
            ("rec-val-bare-word", "ok", true),
            ("rec-val-datetime", "2024-01-01T12:00:00Z", true),
            ("rec-val-binary-comma", "0x[00, ff]", true),
            ("rec-val-invalid-colon-ident", "1y:2", false),
            ("rec-val-invalid-url", "https://example.com", false),
            ("rec-val-invalid-oct-overflow", "0o[777]", false),
            ("rec-val-invalid-hex", "0xgg", false),
        ] {
            let shallow = format!("{{_tag: Err, error: {{_tag: Fail, data: {{v: {leaf}}}}}}}");
            let deep = format!(
                "{{_tag: Err, error: {{_tag: Fail, data: {left200}{{v: {leaf}}}{right200}}}}}"
            );
            let shallow_ok = eval_tail(&shallow);
            let deep_ok = eval_tail(&deep);
            assert_eq!(shallow_ok, expected, "{label}: shallow mismatch");
            assert_eq!(deep_ok, shallow_ok, "{label}: deep vs shallow mismatch");
        }

        // 3. Pure JSON differential checks (depth 1 vs depth 200, including JSON `\u0041`
        //    and UTF-16 surrogate pairs that JSON accepts and NUON rejects).
        for &(label, leaf, expected) in &[
            ("json-int", "42", true),
            ("json-float", "-1.25e+4", true),
            ("json-bool", "true", true),
            ("json-null", "null", true),
            ("json-unicode-escape", r#""\u0041""#, true),
            ("json-surrogate-pair", r#""\uD83D\uDE00""#, true),
            ("json-nested-obj", r#"{"a":[1,true,null,"ok"]}"#, true),
            (
                "json-trailing-comma-invalid-for-json-but-valid-nuon",
                r#"{"a":1,}"#,
                true,
            ),
            ("json-bad-escape", r#""\q""#, false),
            ("json-unquoted-invalid-hex", "0xgg", false),
        ] {
            let shallow = format!(r#"{{"_tag":"Err","error":{{"_tag":"Fail","data":[{leaf}]}}}}"#);
            let deep = format!(
                r#"{{"_tag":"Err","error":{{"_tag":"Fail","data":{left200}{leaf}{right200}}}}}"#
            );
            let shallow_ok = eval_tail(&shallow);
            let deep_ok = eval_tail(&deep);
            assert_eq!(shallow_ok, expected, "{label}: shallow JSON mismatch");
            assert_eq!(
                deep_ok, shallow_ok,
                "{label}: deep vs shallow JSON mismatch"
            );
        }

        // 4. Adversarial deeply nested spread/range leaves must reject without stack overflow.
        for (label, payload) in [
            (
                "deep-spread-list",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}...{left200}1{right200}{right200}}}}}"
                ),
            ),
            (
                "deep-range-list",
                format!(
                    "{{_tag: Err, error: {{_tag: Fail, data: {left200}1..{left200}1{right200}{right200}}}}}"
                ),
            ),
        ] {
            assert!(!eval_tail(&payload), "{label} must reject safely");
        }

        // 5. 2,000-deep nested record with distinct keys remains fast and stack-safe.
        let mut distinct = String::from("{_tag: Err, error: {_tag: Fail, data: ");
        for idx in 0..2_000usize {
            distinct.push_str(&format!("{{k{idx}: "));
        }
        distinct.push_str("0x[00, ff]");
        for _ in 0..2_000usize {
            distinct.push('}');
        }
        distinct.push_str("}}");
        let started = std::time::Instant::now();
        assert!(eval_tail(&distinct));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "2,000 distinct deep keys took {:?}",
            started.elapsed()
        );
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
