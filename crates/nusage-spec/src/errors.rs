//! `nusage-error`: declared expected failure variants lifted from canonical `.usage.kdl` specs, overlays, and `#USAGE` script headers before `usage` parses them.
//!
//! Commands declaring one or more `nusage-error` variants return a typed value-level `Result`
//! (`Ok` | `Err { _tag, data }`) instead of collapsing expected failures into unstructured exit
//! codes or `error make` strings.
//! Undeclared exit/HTTP/RPC/gRPC codes, signals, transport crashes, and payloads violating their declared schema always remain `Defect`s (`error make`).
//!
//! ```kdl
//! cmd "check" {
//!     output "json" framing="json" default=#true {
//!         schema file="ok.schema.json"
//!     }
//!     nusage-error "ValidationFailed" code=2 channel="stdout" framing="json" {
//!         schema file="validation-error.schema.json"
//!     }
//!     nusage-error (record<reason: string>)"DirtyWorkspace" code=3 channel="stderr" {
//!         nusage-decode "lines | {reason: ($in | str join '\n')}"
//!     }
//!     nusage-error "NotFound" code=4 channel="none"
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use usage::kdl::{KdlDocument, KdlNode};

use crate::header::DECODE;
use crate::{CommandPath, Diagnostic};

/// The KDL node name lifted from command scopes before `usage` reads the spec.
pub const NODE: &str = "nusage-error";

/// Canonical gRPC status names (excluding `OK`, which is a success outcome).
pub const GRPC_ERROR_STATUSES: &[&str] = &[
    "CANCELLED",
    "UNKNOWN",
    "INVALID_ARGUMENT",
    "DEADLINE_EXCEEDED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "PERMISSION_DENIED",
    "RESOURCE_EXHAUSTED",
    "FAILED_PRECONDITION",
    "ABORTED",
    "OUT_OF_RANGE",
    "UNIMPLEMENTED",
    "INTERNAL",
    "UNAVAILABLE",
    "DATA_LOSS",
    "UNAUTHENTICATED",
];

/// Which stream carries the payload of a CLI binary's declared non-zero exit code.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ErrorChannel {
    Stdout,
    Stderr,
    None,
}

impl ErrorChannel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "stdout" => Some(Self::Stdout),
            "stderr" => Some(Self::Stderr),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::None => "none",
        }
    }
}

/// Wire-level condition that maps a process/transport failure to a declared [`ErrorSpec`].
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ErrorMatcher {
    /// Non-zero CLI process exit code (`1..=255`) paired with the stream holding its payload.
    ExitCode { code: u8, channel: ErrorChannel },
    /// Non-2xx HTTP status code (`100..=199` or `300..=599`).
    HttpStatus { status: u16 },
    /// Non-2xx HTTP status class (`1XX`, `3XX`, `4XX`, or `5XX`).
    HttpStatusClass { class: u8 },
    /// Fallback matcher for any undeclared non-2xx HTTP status (`status="default"`).
    HttpDefault,
    /// JSON-RPC 2.0 / OpenRPC / MCP error object `code`.
    RpcCode { code: i64 },
    /// Canonical gRPC non-OK status name (e.g. `"NOT_FOUND"`, `"INVALID_ARGUMENT"`).
    GrpcStatus { status: String },
    /// GraphQL error `extensions.code` string (e.g. `"UNAUTHENTICATED"`).
    GraphqlCode { code: String },
    /// MCP tool execution failure (`CallToolResult { isError: true }`).
    McpToolError,
}

/// One declared `nusage-error` variant on a command or script header.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ErrorSpec {
    /// Discriminator tag (e.g. `"ValidationFailed"`, `"NotFound"`).
    pub tag: String,
    /// Optional documentation from `help="..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Wire matcher (`None` for script `#NUSAGE nusage-error` declarations, which a Mise task shares).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<ErrorMatcher>,
    /// Optional KDL type annotation `(T)"Tag"` on the tag argument.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    /// Optional framing (`"text"`, `"json"`, `"jsonl"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framing: Option<String>,
    /// Optional IANA media type (e.g. `"application/problem+json"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// Resolved JSON Schema text from child `schema "..."` or `schema file="..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Custom Nushell decoding pipeline from child `nusage-decode "..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode: Option<String>,
    /// When `true`, suppresses an ancestor's error variant of the same tag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide: bool,
    /// 1-based line number in the declaring source, when known.
    #[serde(default)]
    pub line: usize,
}

impl ErrorSpec {
    /// Single-line canonical attribute spelling carried on generated Nu definitions (`@usage 'nusage-error "Tag" ...'`) so downstream AST checks see declared variants directly on imported modules without requiring an external spec file.
    pub fn attr_text(&self) -> String {
        let mut out = format!("{NODE} {:?}", self.tag);
        match &self.matcher {
            Some(ErrorMatcher::ExitCode { code, channel }) => {
                out.push_str(&format!(" code={code} channel=\"{}\"", channel.as_str()));
            }
            Some(ErrorMatcher::HttpStatus { status }) => {
                out.push_str(&format!(" status={status}"));
            }
            Some(ErrorMatcher::HttpStatusClass { class }) => {
                out.push_str(&format!(" status=\"{class}XX\""));
            }
            Some(ErrorMatcher::HttpDefault) => {
                out.push_str(" status=\"default\"");
            }
            Some(ErrorMatcher::RpcCode { code }) => {
                out.push_str(&format!(" rpc_code={code}"));
            }
            Some(ErrorMatcher::GrpcStatus { status }) => {
                out.push_str(&format!(" grpc_status={status:?}"));
            }
            Some(ErrorMatcher::GraphqlCode { code }) => {
                out.push_str(&format!(" graphql_code={code:?}"));
            }
            Some(ErrorMatcher::McpToolError) => {
                out.push_str(" mcp_error=#true");
            }
            None => {}
        }
        if let Some(framing) = &self.framing {
            out.push_str(&format!(" framing={framing:?}"));
        }
        out
    }
}

/// Declared `nusage-error` nodes keyed by command path (empty path = spec root).
pub type CommandErrors = BTreeMap<CommandPath, Vec<ErrorSpec>>;

/// Resolve effective errors for `path` by walking ancestors root -> `path`.
///
/// Child declarations with the same `tag` replace ancestor declarations; `hide=#true` suppresses an inherited variant.
/// Preserves declaration order (ancestors first, overridden in place).
pub fn effective_errors(
    all: &CommandErrors,
    path: &CommandPath,
    file: &Path,
) -> Result<Vec<ErrorSpec>, Diagnostic> {
    let mut resolved: Vec<ErrorSpec> = Vec::new();
    let words = path.words();
    for depth in 0..=words.len() {
        let ancestor = CommandPath(words[..depth].to_vec());
        let Some(entries) = all.get(&ancestor) else {
            continue;
        };
        for spec in entries {
            if spec.hide {
                resolved.retain(|existing| existing.tag != spec.tag);
            } else if let Some(existing) = resolved.iter_mut().find(|e| e.tag == spec.tag) {
                *existing = spec.clone();
            } else {
                resolved.push(spec.clone());
            }
        }
    }
    // Verify no two effective variants claim the same wire matcher.
    let mut seen_matchers: BTreeMap<&ErrorMatcher, &str> = BTreeMap::new();
    for spec in &resolved {
        if let Some(matcher) = &spec.matcher
            && let Some(prev_tag) = seen_matchers.insert(matcher, spec.tag.as_str())
        {
            let command = if path.is_root() {
                String::new()
            } else {
                format!("`{path}`: ")
            };
            let diag = Diagnostic::new(
                file,
                format!(
                    "{command}`{NODE}`: error variants `{prev_tag}` and `{}` declare the same wire matcher ({})",
                    spec.tag,
                    describe_matcher(matcher)
                ),
            );
            return Err(if spec.line > 0 {
                diag.at_line(spec.line)
            } else {
                diag
            });
        }
    }
    Ok(resolved)
}

/// Lift every `nusage-error` node out of `doc` (root and nested `cmd` blocks) before `usage` reads it, resolving `schema file="..."` against `file`'s directory (and any `extra_dirs`, such as overlay directories).
pub(crate) fn lift(
    doc: &mut KdlDocument,
    file: &Path,
    extra_dirs: &[PathBuf],
    line_of: &impl Fn(usize) -> usize,
) -> Result<CommandErrors, Diagnostic> {
    let mut found = CommandErrors::new();
    let base_dir = file.parent().unwrap_or(Path::new("."));
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        base_dir,
        extra_dirs,
        true,
        line_of,
        &mut found,
    )?;
    Ok(found)
}

/// Lift `nusage-error` nodes without loading external `schema file="..."` paths from disk.
/// Used for catalog/static-analysis indexing where only command paths and variant tags are needed.
pub fn parse_catalog_kdl(kdl: &str, file: &Path) -> Result<CommandErrors, Diagnostic> {
    let mut doc: KdlDocument = kdl
        .parse()
        .map_err(|err| Diagnostic::new(file, format!("not valid KDL: {err}")))?;
    let bin = doc.nodes().iter().find_map(|node| {
        (node.name().value() == "bin")
            .then(|| first_arg(node))
            .flatten()
    });
    let line_of = |offset: usize| kdl[..offset.min(kdl.len())].matches('\n').count() + 1;
    let mut raw = CommandErrors::new();
    let base_dir = file.parent().unwrap_or(Path::new("."));
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        base_dir,
        &[],
        false,
        &line_of,
        &mut raw,
    )?;
    if let Some(bin_name) = bin {
        let mut prefixed = CommandErrors::new();
        for (path, specs) in raw {
            let mut words = Vec::with_capacity(path.words().len() + 1);
            words.push(bin_name.clone());
            words.extend(path.words().iter().cloned());
            prefixed.insert(CommandPath(words), specs);
        }
        Ok(prefixed)
    } else {
        Ok(raw)
    }
}

/// Parse declared `#NUSAGE nusage-error` tags directly from a script's source text.
/// Returns an empty list if the script has no `#NUSAGE` header or no `nusage-error` nodes.
pub fn parse_script_header_errors(source: &str, file: &Path) -> Result<Vec<ErrorSpec>, Diagnostic> {
    let lines = crate::header::extract_nusage_lines(file, source)?;
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let mut offsets = Vec::with_capacity(lines.len());
    let mut kdl = String::new();
    for (line, text) in &lines {
        offsets.push((kdl.len(), *line));
        kdl.push_str(text);
        kdl.push('\n');
    }
    let first_line = lines.first().map(|(l, _)| *l).unwrap_or(1);
    let mut doc: KdlDocument = kdl.parse().map_err(|err| {
        Diagnostic::new(file, format!("`#NUSAGE` header is not valid KDL: {err}"))
            .at_line(first_line)
    })?;
    let line_of = |offset: usize| {
        offsets
            .iter()
            .take_while(|(start, _)| *start <= offset)
            .last()
            .map(|(_, line)| *line)
            .unwrap_or(first_line)
    };
    let mut found = CommandErrors::new();
    let base_dir = file.parent().unwrap_or(Path::new("."));
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        base_dir,
        &[],
        false,
        &line_of,
        &mut found,
    )?;
    effective_errors(&found, &CommandPath::root(), file)
}

/// Extract declared error tag from a single `@usage 'nusage-error ...'` attribute text.
pub fn parse_attr_tag(attr_text: &str) -> Option<String> {
    let trimmed = attr_text.trim();
    if !trimmed.starts_with(NODE) {
        return None;
    }
    let doc: KdlDocument = trimmed.parse().ok()?;
    let node = doc.nodes().first()?;
    if node.name().value() != NODE {
        return None;
    }
    first_arg(node)
}

#[allow(clippy::too_many_arguments)]
fn lift_nodes(
    nodes: &mut Vec<KdlNode>,
    path: &CommandPath,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line_of: &impl Fn(usize) -> usize,
    found: &mut CommandErrors,
) -> Result<(), Diagnostic> {
    let mut lifted: Vec<KdlNode> = Vec::new();
    let mut kept: Vec<KdlNode> = Vec::new();
    let mut place: Option<String> = None;

    for mut node in nodes.drain(..) {
        match node.name().value() {
            NODE => {
                if place.is_none() {
                    place = node.format().map(|f| f.leading.clone());
                }
                lifted.push(node);
            }
            "cmd" => {
                if let (Some(leading), Some(format)) = (place.take(), node.format_mut()) {
                    format.leading = leading;
                }
                if let Some(name) = first_arg(&node) {
                    let child_path = path.child(&name);
                    if let Some(children) = node.children_mut() {
                        lift_nodes(
                            children.nodes_mut(),
                            &child_path,
                            file,
                            base_dir,
                            extra_dirs,
                            load_schemas,
                            line_of,
                            found,
                        )?;
                        if children.nodes().is_empty() {
                            node.clear_children();
                        }
                    }
                }
                kept.push(node);
            }
            _ => {
                if let (Some(leading), Some(format)) = (place.take(), node.format_mut()) {
                    format.leading = leading;
                }
                kept.push(node);
            }
        }
    }
    *nodes = kept;

    if lifted.is_empty() {
        return Ok(());
    }

    let mut specs = Vec::with_capacity(lifted.len());
    let mut seen_tags = BTreeSet::new();
    let mut seen_matchers: BTreeMap<ErrorMatcher, String> = BTreeMap::new();

    for node in &lifted {
        let line = line_of(node.span().offset());
        let spec = parse_error_node(
            node,
            path,
            file,
            base_dir,
            extra_dirs,
            load_schemas,
            line,
            line_of,
        )?;
        if !seen_tags.insert(spec.tag.clone()) {
            return Err(at(
                path,
                file,
                line,
                &format!(
                    "error variant `{}` declared more than once on the same command",
                    spec.tag
                ),
            ));
        }
        if !spec.hide
            && let Some(matcher) = &spec.matcher
            && let Some(prev) = seen_matchers.insert(matcher.clone(), spec.tag.clone())
        {
            return Err(at(
                path,
                file,
                line,
                &format!(
                    "error variants `{prev}` and `{}` declare the same wire matcher ({})",
                    spec.tag,
                    describe_matcher(matcher)
                ),
            ));
        }
        specs.push(spec);
    }

    found.entry(path.clone()).or_default().extend(specs);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_error_node(
    node: &KdlNode,
    path: &CommandPath,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line: usize,
    line_of: &impl Fn(usize) -> usize,
) -> Result<ErrorSpec, Diagnostic> {
    let mut tag: Option<String> = None;
    let mut ty: Option<String> = None;
    let mut help: Option<String> = None;
    let mut exit_code: Option<u8> = None;
    let mut channel: Option<ErrorChannel> = None;
    let mut http_status: Option<u16> = None;
    let mut http_status_class: Option<u8> = None;
    let mut http_default = false;
    let mut rpc_code: Option<i64> = None;
    let mut grpc_status: Option<String> = None;
    let mut graphql_code: Option<String> = None;
    let mut mcp_error = false;
    let mut framing: Option<String> = None;
    let mut media_type: Option<String> = None;
    let mut hide = false;

    for entry in node.entries() {
        match entry.name() {
            None => {
                if tag.is_some() {
                    return Err(at(
                        path,
                        file,
                        line,
                        "takes a single error variant tag positional argument",
                    ));
                }
                let Some(raw) = entry.value().as_string() else {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!("tag must be a string, got `{}`", entry.value()),
                    ));
                };
                if raw.trim().is_empty() || raw.contains(char::is_whitespace) {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!("tag `{raw}` must be a non-empty identifier without whitespace"),
                    ));
                }
                tag = Some(raw.to_string());
                ty = entry.ty().map(|t| t.value().to_string());
            }
            Some(prop) => match prop.value() {
                "code" => {
                    let Some(val) = entry.value().as_integer() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `code` must be an integer (1..=255), got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    if !(1..=255).contains(&val) {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `code` must be in 1..=255 (exit 0 is Success), got `{val}`"
                            ),
                        ));
                    }
                    exit_code = Some(val as u8);
                }
                "channel" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `channel` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    let Some(parsed) = ErrorChannel::parse(raw) else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("unknown channel `{raw}` (expected stdout, stderr, or none)"),
                        ));
                    };
                    channel = Some(parsed);
                }
                "status" => {
                    if let Some(val) = entry.value().as_integer() {
                        if !(100..=599).contains(&val) || (200..=299).contains(&val) {
                            return Err(at(
                                path,
                                file,
                                line,
                                &format!(
                                    "property `status` must be a non-2xx HTTP status (100..=599), got `{val}`"
                                ),
                            ));
                        }
                        http_status = Some(val as u16);
                    } else if let Some(raw) = entry.value().as_string() {
                        let upper = raw.trim().to_ascii_uppercase();
                        if upper == "DEFAULT" {
                            http_default = true;
                        } else if upper.len() == 3
                            && upper.ends_with("XX")
                            && let Some(first) = upper.chars().next()
                            && matches!(first, '1' | '3' | '4' | '5')
                        {
                            http_status_class = Some(first as u8 - b'0');
                        } else {
                            return Err(at(
                                path,
                                file,
                                line,
                                &format!(
                                    "property `status` string must be `1XX`, `3XX`, `4XX`, `5XX`, or `default`, got `{raw}`"
                                ),
                            ));
                        }
                    } else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `status` must be an HTTP status integer or class (`4XX`, `5XX`, `default`), got `{}`",
                                entry.value()
                            ),
                        ));
                    }
                }
                "rpc_code" => {
                    let Some(val) = entry.value().as_integer() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `rpc_code` must be an integer, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    let Ok(code) = i64::try_from(val) else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `rpc_code` is out of i64 range: `{val}`"),
                        ));
                    };
                    rpc_code = Some(code);
                }
                "grpc_status" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `grpc_status` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    let upper = raw.trim().to_ascii_uppercase();
                    if upper == "OK" {
                        return Err(at(
                            path,
                            file,
                            line,
                            "property `grpc_status` cannot be `OK` (OK is Success)",
                        ));
                    }
                    if !GRPC_ERROR_STATUSES.contains(&upper.as_str()) {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "unknown `grpc_status` `{raw}` (expected a canonical non-OK gRPC status such as NOT_FOUND, INVALID_ARGUMENT, PERMISSION_DENIED)"
                            ),
                        ));
                    }
                    grpc_status = Some(upper);
                }
                "graphql_code" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `graphql_code` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(at(
                            path,
                            file,
                            line,
                            "property `graphql_code` must be non-empty",
                        ));
                    }
                    graphql_code = Some(trimmed.to_string());
                }
                "mcp_error" => {
                    let Some(val) = entry.value().as_bool() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `mcp_error` must be a boolean, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    if !val {
                        return Err(at(
                            path,
                            file,
                            line,
                            "property `mcp_error` must be `#true` when specified",
                        ));
                    }
                    mcp_error = true;
                }
                "framing" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `framing` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    if !matches!(raw, "text" | "json" | "jsonl") {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("unknown framing `{raw}` (expected text, json, or jsonl)"),
                        ));
                    }
                    framing = Some(raw.to_string());
                }
                "media_type" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `media_type` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    media_type = Some(raw.to_string());
                }
                "help" => {
                    let Some(raw) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `help` must be a string, got `{}`", entry.value()),
                        ));
                    };
                    help = Some(raw.to_string());
                }
                "hide" => {
                    let Some(val) = entry.value().as_bool() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `hide` must be a boolean, got `{}`", entry.value()),
                        ));
                    };
                    hide = val;
                }
                other => {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!(
                            "unknown property `{other}` (expected code, channel, status, rpc_code, grpc_status, graphql_code, mcp_error, framing, media_type, help, or hide)"
                        ),
                    ));
                }
            },
        }
    }

    let Some(tag) = tag else {
        return Err(at(path, file, line, "missing error variant tag"));
    };

    let matcher_count = usize::from(exit_code.is_some())
        + usize::from(http_status.is_some())
        + usize::from(http_status_class.is_some())
        + usize::from(http_default)
        + usize::from(rpc_code.is_some())
        + usize::from(grpc_status.is_some())
        + usize::from(graphql_code.is_some())
        + usize::from(mcp_error);
    if matcher_count > 1 {
        return Err(at(
            path,
            file,
            line,
            &format!(
                "variant `{tag}` declares multiple wire matchers; specify at most one of code, status, rpc_code, grpc_status, graphql_code, or mcp_error"
            ),
        ));
    }
    if channel.is_some() && exit_code.is_none() {
        return Err(at(
            path,
            file,
            line,
            &format!("variant `{tag}`: property `channel` is only valid with `code`"),
        ));
    }

    let matcher = if let Some(code) = exit_code {
        Some(ErrorMatcher::ExitCode {
            code,
            channel: channel.unwrap_or(ErrorChannel::Stderr),
        })
    } else if let Some(status) = http_status {
        Some(ErrorMatcher::HttpStatus { status })
    } else if let Some(class) = http_status_class {
        Some(ErrorMatcher::HttpStatusClass { class })
    } else if http_default {
        Some(ErrorMatcher::HttpDefault)
    } else if let Some(code) = rpc_code {
        Some(ErrorMatcher::RpcCode { code })
    } else if let Some(status) = grpc_status {
        Some(ErrorMatcher::GrpcStatus { status })
    } else if let Some(code) = graphql_code {
        Some(ErrorMatcher::GraphqlCode { code })
    } else if mcp_error {
        Some(ErrorMatcher::McpToolError)
    } else {
        None
    };

    let mut has_schema = false;
    let mut schema: Option<String> = None;
    let mut decode: Option<String> = None;
    if let Some(children) = node.children() {
        for child in children.nodes() {
            let child_line = line_of(child.span().offset());
            match child.name().value() {
                "schema" => {
                    if has_schema {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("variant `{tag}` declares `schema` more than once"),
                        ));
                    }
                    has_schema = true;
                    schema = parse_schema_child(
                        child,
                        path,
                        &tag,
                        file,
                        base_dir,
                        extra_dirs,
                        load_schemas,
                        child_line,
                    )?;
                }
                DECODE => {
                    if decode.is_some() {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("variant `{tag}` declares `{DECODE}` more than once"),
                        ));
                    }
                    let Some(pipeline) = first_arg(child) else {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!(
                                "variant `{tag}`: `{DECODE}` requires a Nushell pipeline string"
                            ),
                        ));
                    };
                    decode = Some(pipeline);
                }
                other => {
                    return Err(at(
                        path,
                        file,
                        child_line,
                        &format!(
                            "variant `{tag}`: unknown child node `{other}` (expected `schema` or `{DECODE}`)"
                        ),
                    ));
                }
            }
        }
    }

    if matches!(
        matcher,
        Some(ErrorMatcher::ExitCode {
            channel: ErrorChannel::None,
            ..
        })
    ) && (has_schema
        || decode.is_some()
        || framing.is_some()
        || media_type.is_some()
        || ty.is_some())
    {
        return Err(at(
            path,
            file,
            line,
            &format!(
                "variant `{tag}` with `channel=\"none\"` carries no payload and cannot declare a type, schema, framing, media_type, or `{DECODE}`"
            ),
        ));
    }

    if has_schema && ty.is_some() {
        return Err(at(
            path,
            file,
            line,
            &format!("variant `{tag}` has both a schema and a type annotation; declare one"),
        ));
    }

    Ok(ErrorSpec {
        tag,
        help,
        matcher,
        ty,
        framing,
        media_type,
        schema,
        decode,
        hide,
        line,
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_schema_child(
    child: &KdlNode,
    path: &CommandPath,
    tag: &str,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line: usize,
) -> Result<Option<String>, Diagnostic> {
    let inline = first_arg(child);
    let schema_file = child
        .entries()
        .iter()
        .find(|e| e.name().is_some_and(|n| n.value() == "file"))
        .and_then(|e| e.value().as_string());

    match (inline, schema_file) {
        (Some(_), Some(_)) => Err(at(
            path,
            file,
            line,
            &format!(
                "variant `{tag}`: `schema` takes either an inline JSON string or `file=\"...\"`, not both"
            ),
        )),
        (Some(text), None) => Ok(Some(text)),
        (None, Some(rel)) => {
            if !load_schemas {
                return Ok(None);
            }
            let rel_path = Path::new(rel);
            let candidate = if rel_path.is_absolute() {
                rel_path.to_path_buf()
            } else {
                let primary = base_dir.join(rel_path);
                if primary.is_file() {
                    primary
                } else {
                    extra_dirs
                        .iter()
                        .map(|d| d.join(rel_path))
                        .find(|p| p.is_file())
                        .unwrap_or(primary)
                }
            };
            let text = fs::read_to_string(&candidate).map_err(|err| {
                at(
                    path,
                    file,
                    line,
                    &format!(
                        "variant `{tag}`: cannot read schema file `{}` ({}): {err}",
                        rel,
                        candidate.display()
                    ),
                )
            })?;
            Ok(Some(text))
        }
        (None, None) => Err(at(
            path,
            file,
            line,
            &format!("variant `{tag}`: `schema` requires an inline JSON string or `file=\"...\"`"),
        )),
    }
}

fn describe_matcher(matcher: &ErrorMatcher) -> String {
    match matcher {
        ErrorMatcher::ExitCode { code, .. } => format!("code={code}"),
        ErrorMatcher::HttpStatus { status } => format!("status={status}"),
        ErrorMatcher::HttpStatusClass { class } => format!("status=\"{class}XX\""),
        ErrorMatcher::HttpDefault => "status=\"default\"".to_string(),
        ErrorMatcher::RpcCode { code } => format!("rpc_code={code}"),
        ErrorMatcher::GrpcStatus { status } => format!("grpc_status={status:?}"),
        ErrorMatcher::GraphqlCode { code } => format!("graphql_code={code:?}"),
        ErrorMatcher::McpToolError => "mcp_error=#true".to_string(),
    }
}

fn at(path: &CommandPath, file: &Path, line: usize, what: &str) -> Diagnostic {
    let command = if path.is_root() {
        String::new()
    } else {
        format!("`{path}`: ")
    };
    let diag = Diagnostic::new(file, format!("{command}`{NODE}`: {what}"));
    if line > 0 { diag.at_line(line) } else { diag }
}

fn first_arg(node: &KdlNode) -> Option<String> {
    node.entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.value().as_string().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifts_cli_http_rpc_grpc_and_script_errors() {
        let src = r#"name "tool"
bin "tool"
nusage-error "Unauthorized" status=401 framing="json" {
    schema "{\"type\":\"object\"}"
}
cmd "check" {
    nusage-error "ValidationFailed" code=2 channel="stdout" framing="json" {
        schema "{\"type\":\"object\",\"required\":[\"msg\"],\"properties\":{\"msg\":{\"type\":\"string\"}}}"
    }
    nusage-error ("record<reason: string>")"DirtyWorkspace" code=3 channel="stderr" {
        nusage-decode "lines | {reason: ($in | str join '\n')}"
    }
    nusage-error "NotFound" code=4 channel="none"
}
cmd "rpc" {
    nusage-error "InvalidParams" rpc_code=-32602
}
cmd "grpc" {
    nusage-error "Missing" grpc_status="not_found"
}
"#;
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        let mut doc: KdlDocument = src.parse().unwrap();
        let found = lift(&mut doc, Path::new("tool.usage.kdl"), &[], &line_of(src)).unwrap();
        let rest = doc.to_string();
        assert!(!rest.contains(NODE), "{rest}");

        let check = CommandPath::root().child("check");
        assert_eq!(found[&check].len(), 3);
        assert_eq!(found[&check][0].tag, "ValidationFailed");
        assert_eq!(found[&check][0].line, 7);
        assert_eq!(found[&check][1].line, 10);
        assert_eq!(found[&check][2].line, 13);
        assert_eq!(
            found[&check][0].matcher,
            Some(ErrorMatcher::ExitCode {
                code: 2,
                channel: ErrorChannel::Stdout
            })
        );
        assert_eq!(
            found[&check][1].ty.as_deref(),
            Some("record<reason: string>")
        );
        assert!(found[&check][1].decode.is_some());
        assert_eq!(
            found[&check][2].matcher,
            Some(ErrorMatcher::ExitCode {
                code: 4,
                channel: ErrorChannel::None
            })
        );

        let rpc = CommandPath::root().child("rpc");
        assert_eq!(
            found[&rpc][0].matcher,
            Some(ErrorMatcher::RpcCode { code: -32602 })
        );
        let grpc = CommandPath::root().child("grpc");
        assert_eq!(
            found[&grpc][0].matcher,
            Some(ErrorMatcher::GrpcStatus {
                status: "NOT_FOUND".into()
            })
        );
    }

    #[test]
    fn resolves_inheritance_override_and_hide() {
        let src = r#"name "api"
bin "api"
nusage-error "Unauthorized" status=401
nusage-error "RateLimited" status=429
cmd "health" {
    nusage-error "Unauthorized" hide=#true
}
cmd "get" {
    nusage-error "NotFound" status=404
}
"#;
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        let mut doc: KdlDocument = src.parse().unwrap();
        let found = lift(&mut doc, Path::new("api.usage.kdl"), &[], &line_of(src)).unwrap();

        let health = effective_errors(
            &found,
            &CommandPath::root().child("health"),
            Path::new("api.usage.kdl"),
        )
        .unwrap();
        assert_eq!(
            health.iter().map(|e| e.tag.as_str()).collect::<Vec<_>>(),
            ["RateLimited"]
        );

        let get = effective_errors(
            &found,
            &CommandPath::root().child("get"),
            Path::new("api.usage.kdl"),
        )
        .unwrap();
        assert_eq!(
            get.iter().map(|e| e.tag.as_str()).collect::<Vec<_>>(),
            ["Unauthorized", "RateLimited", "NotFound"]
        );
    }

    #[test]
    fn rejects_invalid_error_declarations() {
        for (src, why) in [
            (r#"nusage-error "Ok" code=0"#, "1..=255"),
            (r#"nusage-error "Ok" status=200"#, "non-2xx"),
            (r#"nusage-error "Ok" grpc_status="OK""#, "cannot be `OK`"),
            (
                r#"nusage-error "Bad" grpc_status="BOGUS""#,
                "unknown `grpc_status`",
            ),
            (
                r#"nusage-error "Dual" code=2 status=404"#,
                "multiple wire matchers",
            ),
            (
                r#"nusage-error "NoCode" channel="stdout""#,
                "only valid with `code`",
            ),
            (
                r#"nusage-error "Empty" code=2 channel="none" framing="json""#,
                "carries no payload",
            ),
            (
                r#"nusage-error (int)"Both" code=2 { schema "{}"; }"#,
                "both a schema and a type",
            ),
            (
                r#"nusage-error "A" code=2; nusage-error "A" code=3"#,
                "more than once",
            ),
            (
                r#"nusage-error "A" code=2; nusage-error "B" code=2"#,
                "same wire matcher",
            ),
        ] {
            let line_of = |offset: usize| src[..offset.min(src.len())].matches('\n').count() + 1;
            let mut doc: KdlDocument = src.parse().unwrap();
            let err = lift(&mut doc, Path::new("bad.usage.kdl"), &[], &line_of).unwrap_err();
            assert!(err.to_string().contains(why), "{src}: {err}");
            assert_eq!(err.line, Some(1), "{src}: {err:?}");
        }
    }

    #[test]
    fn parses_script_header_errors() {
        let src = "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\n#NUSAGE nusage-error \"NotFound\"\n#NUSAGE nusage-error (\"record<msg: string>\")\"Invalid\"\n\n1\n";
        let errs = parse_script_header_errors(src, Path::new("check.nu")).unwrap();
        assert_eq!(errs.len(), 2);
        assert_eq!(errs[0].tag, "NotFound");
        assert_eq!(errs[0].matcher, None);
        assert_eq!(errs[0].line, 3);
        assert_eq!(errs[1].tag, "Invalid");
        assert_eq!(errs[1].ty.as_deref(), Some("record<msg: string>"));
        assert_eq!(errs[1].line, 4);
    }
}
