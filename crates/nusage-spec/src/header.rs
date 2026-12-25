use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use usage::kdl::{KdlDocument, KdlNode};

use crate::Diagnostic;
use crate::mise::SpecContext;

/// What one command declares, beyond what usage's parse of it keeps: its nodes as written, their type annotations, and its description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The file the declaration came from: the script, or the spec file.
    pub path: PathBuf,
    /// UTF-8 bytes of the `cmd` name in `path`, including KDL quotes.
    /// Implicit commands have no name token.
    pub declaration_span: Option<Range<usize>>,
    /// UTF-8 bytes of each `alias` argument in `path`, including hidden aliases, in declaration order.
    pub alias_spans: Vec<Range<usize>>,
    /// The command's own nodes, in order, with their verbatim text and annotations.
    /// For a script this is the whole header; for a `cmd` node of a spec file, its children other than nested `cmd`s.
    pub nodes: Vec<HeaderNode>,
    /// Nodes expanded from `include file="..."` and `#MISE extends="..."`, preserving KDL type annotations without altering the verbatim `nodes` emitted as `@usage` attributes.
    pub extra_nodes: Vec<HeaderNode>,
    /// usage `about` or a `cmd`'s `help`: the description.
    pub about: Option<String>,
    /// usage `long_about`: the extra description.
    pub about_long: Option<String>,
}

impl Header {
    /// Iterate the command's own nodes followed by nodes expanded from `include`, `#MISE extends`, and `mount`, including clause members.
    pub fn all_nodes(&self) -> impl DoubleEndedIterator<Item = &HeaderNode> {
        self.nodes
            .iter()
            .chain(&self.extra_nodes)
            .flat_map(|node| std::iter::once(node).chain(&node.members))
    }

    /// Iterate command-level nodes (excluding members nested inside `clause` blocks).
    pub fn command_nodes(&self) -> impl DoubleEndedIterator<Item = &HeaderNode> {
        self.nodes.iter().chain(&self.extra_nodes)
    }

    /// Iterate parameter nodes nested inside `clause` blocks.
    pub fn clause_nodes(&self) -> impl DoubleEndedIterator<Item = &HeaderNode> {
        self.nodes
            .iter()
            .chain(&self.extra_nodes)
            .filter(|node| node.name == "clause")
            .flat_map(|node| &node.members)
    }
}

/// One node of a declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderNode {
    /// Members of a clause retain their own source locations and annotations.
    /// Keeping them here leaves the original clause intact for KDL emission.
    pub members: Vec<HeaderNode>,
    /// The node's name: `arg`, `flag`, `output`, `about`, ...
    pub name: String,
    /// The node as written, surrounding whitespace trimmed.
    pub text: String,
    /// The node's first argument, when it is a string: `<target>`, `--dry-run`, `json`.
    pub first: Option<String>,
    /// The KDL type annotation on the first argument, which usage ignores: `(int)"<n>"`.
    pub ty: Option<String>,
    /// The annotation on a nested `arg` child's first argument, for `flag "--x" { arg (int)"<n>" }`.
    pub nested_arg_ty: Option<String>,
    /// An `output`'s `nusage-decode` child: the Nushell pipeline that turns the output's text into a value, as written, for an output no `from` reader decodes. nusage's own node, named as `nusage-args` is so that usage's grammar can grow without a collision, taken out before usage reads the spec.
    pub decode: Option<String>,
    /// 1-based line of the file where the node starts.
    pub line: usize,
}

impl HeaderNode {
    /// The annotation that types this node's value: a flag's nested `arg` wins over the flag itself, so both `flag (int)"--n <n>"` and `flag "--n" { arg (int)"<n>" }` work.
    pub fn value_type(&self) -> Option<&str> {
        self.nested_arg_ty.as_deref().or(self.ty.as_deref())
    }
}

/// A script's header: the declaration plus usage's reading of the same text.
#[derive(Debug, Clone)]
pub struct ScriptHeader {
    /// Missing template and directive line when reading only local declarations.
    pub(crate) missing_template: Option<(String, usize)>,
    pub header: Header,
    /// The header's KDL: the `#USAGE` lines joined, or the sidecar's text.
    pub kdl: String,
    /// usage's parse: the whole spec for a root script; for a subcommand's, the spec that wraps its header in a `cmd`, which [`ScriptHeader::cmd`] is taken from.
    pub spec: usage::Spec,
    /// The command this file declares: its args, flags, outputs, and for a subcommand its `alias` and `hide` too.
    pub cmd: usage::SpecCommand,
    /// The declarations of the commands the spec's own `cmd` nodes declare below this one, by their path under it.
    pub nested: BTreeMap<crate::CommandPath, Header>,
    /// Declared `nusage-args` output selectors lifted from this script's header (and nested `cmd` blocks).
    pub output_args: crate::args::OutputArgs,
    /// Declared `nusage-error` variants lifted from this script's header (and nested `cmd` blocks).
    pub errors: crate::errors::CommandErrors,
    /// Declared `nusage-input` contracts lifted from this script's header (and nested `cmd` blocks).
    pub inputs: crate::input::CommandInputs,
    /// Declared `nusage-effect` annotations lifted from this script's header (and nested `cmd` blocks).
    pub effects: crate::effect::CommandEffects,
    /// Declared `nusage-require` capability requirements lifted from this script's header.
    pub requirements: crate::require::CommandRequirements,
}

/// Lines that open or continue a header. Only the `#` comment prefix: these are Nushell files.
fn header_line(line: &str) -> Option<&str> {
    line.strip_prefix("#USAGE")
        .or_else(|| line.strip_prefix("#[USAGE]"))
        .or_else(|| line.strip_prefix("# [USAGE]"))
}

/// Lines that declare nusage-only extensions (`nusage-input`, `nusage-error`, `nusage-effect`, `nusage-require`) outside `#USAGE`, so Mise and raw `usage` parse `#USAGE` without warnings or dropped contracts.
fn nusage_header_line(line: &str) -> Option<&str> {
    line.strip_prefix("#NUSAGE")
        .or_else(|| line.strip_prefix("#[NUSAGE]"))
        .or_else(|| line.strip_prefix("# [NUSAGE]"))
}

fn blank_comment(line: &str) -> bool {
    line.strip_prefix('#')
        .map(|rest| rest.trim().is_empty())
        .unwrap_or(false)
}

/// Extract `#NUSAGE` extension lines (with 1-based line numbers) from a script's leading comment header block, stopping at the first code line.
/// Rejects `#NUSAGE` interleaved inside a `#USAGE` block so Mise and raw `usage` always see one contiguous `#USAGE` block.
pub fn extract_nusage_lines(path: &Path, source: &str) -> Result<Vec<(usize, String)>, Diagnostic> {
    let mut lines = Vec::new();
    let mut seen_usage = false;
    let mut seen_nusage_after_usage = false;
    for (index, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if index == 0 && trimmed.starts_with("#!") {
            continue;
        }
        if let Some(rest) = nusage_header_line(trimmed) {
            if seen_usage {
                seen_nusage_after_usage = true;
            }
            lines.push((index + 1, rest.trim().to_string()));
        } else if header_line(trimmed).is_some() {
            if seen_nusage_after_usage {
                return Err(Diagnostic::new(
                    path,
                    "do not interleave `#NUSAGE` between `#USAGE` lines (Mise and `usage` read one contiguous `#USAGE` block); place `#NUSAGE` either before or after the `#USAGE` block",
                )
                .at_line(index + 1));
            }
            seen_usage = true;
        } else if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        } else {
            break;
        }
    }
    Ok(lines)
}

pub(crate) fn is_nusage_extension_node(name: &str) -> bool {
    matches!(
        name,
        crate::errors::NODE | crate::input::NODE | crate::effect::NODE | crate::require::NODE
    )
}

fn validate_nusage_only_nodes(
    nodes: &[KdlNode],
    path: &Path,
    line_of: &impl Fn(usize) -> usize,
) -> Result<(), Diagnostic> {
    for node in nodes {
        let name = node.name().value();
        if is_nusage_extension_node(name) {
            continue;
        }
        if name == "cmd" {
            if let Some(children) = node.children() {
                validate_nusage_only_nodes(children.nodes(), path, line_of)?;
            }
            continue;
        }
        if name == "output" {
            let Some(children) = node.children() else {
                return Err(Diagnostic::new(
                    path,
                    format!(
                        "`#NUSAGE` `output` must carry `{}` or `{DECODE}` children; declare the output itself in `#USAGE`",
                        crate::args::NODE,
                    ),
                )
                .at_line(line_of(node.span().offset())));
            };
            if children.nodes().is_empty() {
                return Err(Diagnostic::new(
                    path,
                    format!(
                        "`#NUSAGE` `output` must carry `{}` or `{DECODE}` children",
                        crate::args::NODE,
                    ),
                )
                .at_line(line_of(node.span().offset())));
            }
            for child in children.nodes() {
                let child_name = child.name().value();
                if child_name != crate::args::NODE && child_name != DECODE {
                    return Err(Diagnostic::new(
                        path,
                        format!(
                            "`#NUSAGE` `output` only accepts `{}` and `{DECODE}` children; declare `{child_name}` in `#USAGE`",
                            crate::args::NODE,
                        ),
                    )
                    .at_line(line_of(child.span().offset())));
                }
            }
            continue;
        }
        if name == crate::args::NODE || name == DECODE {
            return Err(Diagnostic::new(
                path,
                format!("`{name}` must be declared inside an `output \"<name>\" {{ ... }}` block"),
            )
            .at_line(line_of(node.span().offset())));
        }
        return Err(Diagnostic::new(
            path,
            format!(
                "`#NUSAGE` only accepts nusage extension nodes (`{}`, `{}`, `{}`, `{}`, or `output` carrying `{}`/`{DECODE}`); declare `{name}` in `#USAGE`",
                crate::input::NODE,
                crate::errors::NODE,
                crate::effect::NODE,
                crate::require::NODE,
                crate::args::NODE,
            ),
        )
        .at_line(line_of(node.span().offset())));
    }
    Ok(())
}

fn reject_nusage_nodes_in_usage_header(
    nodes: &[KdlNode],
    path: &Path,
    line_of: &impl Fn(usize) -> usize,
) -> Result<(), Diagnostic> {
    for node in nodes {
        let name = node.name().value();
        if is_nusage_extension_node(name) {
            return Err(Diagnostic::new(
                path,
                format!(
                    "declare `{name}` in `#NUSAGE` lines instead of `#USAGE` so Mise and raw `usage` parse `#USAGE` without warnings or dropped contracts"
                ),
            )
            .at_line(line_of(node.span().offset())));
        }
        if name == "cmd"
            && let Some(children) = node.children()
        {
            reject_nusage_nodes_in_usage_header(children.nodes(), path, line_of)?;
        }
    }
    Ok(())
}

/// The header lines of a script, each with its 1-based line number, as usage reads them: a shebang first (when `require_shebang` is true), then `#USAGE` lines, blank comment lines allowed between them, stopping at the first other line.
/// Another tool's directives belong before the first `#USAGE` line, where usage passes over them too.
fn extract<'a>(
    path: &Path,
    source: &'a str,
    require_shebang: bool,
) -> Result<Vec<(usize, &'a str)>, Diagnostic> {
    if require_shebang && !source.starts_with("#!") {
        return Err(Diagnostic::new(
            path,
            "a script's usage header is only read after a shebang line; add `#!/usr/bin/env nus`",
        )
        .at_line(1));
    }
    let mut lines = Vec::new();
    let mut started = false;
    for (index, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if index == 0 && trimmed.starts_with("#!") {
            continue;
        }
        let candidate = if require_shebang {
            line
        } else {
            line.trim_start()
        };
        if let Some(rest) = header_line(candidate) {
            started = true;
            lines.push((index + 1, rest.trim()));
        } else if started {
            if blank_comment(candidate) {
                continue;
            }
            break;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            break;
        }
    }
    // No lines is a command with no parameters.
    Ok(lines)
}

fn string_arg(node: &KdlNode, index: usize) -> Option<String> {
    node.entries()
        .iter()
        .filter(|entry| entry.name().is_none())
        .nth(index)
        .and_then(|entry| entry.value().as_string().map(str::to_string))
}

fn first_arg_ty(node: &KdlNode) -> Option<String> {
    node.entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.ty().map(|ty| ty.value().to_string()))
}

fn nested_arg_ty(node: &KdlNode) -> Option<String> {
    node.children()?
        .nodes()
        .iter()
        .find(|child| child.name().value() == "arg")
        .and_then(first_arg_ty)
}

/// The name of the child node that states how an output is decoded.
pub(crate) const DECODE: &str = "nusage-decode";

fn decode_of(node: &KdlNode) -> Option<String> {
    if node.name().value() != "output" {
        return None;
    }
    node.children()?
        .nodes()
        .iter()
        .find(|child| child.name().value() == DECODE)
        .and_then(|child| string_arg(child, 0))
}

/// Take every output's `nusage-decode` child out of the document, so that usage, which knows no such node, reads the rest.
/// Whether any was there.
pub(crate) fn strip_decodes(doc: &mut KdlDocument) -> bool {
    let mut stripped = false;
    for node in doc.nodes_mut() {
        if node.name().value() == "output"
            && let Some(children) = node.children_mut()
        {
            let before = children.nodes().len();
            children
                .nodes_mut()
                .retain(|child| child.name().value() != DECODE);
            stripped |= children.nodes().len() != before;
        }
        if let Some(children) = node.children_mut() {
            stripped |= strip_decodes(children);
        }
    }
    stripped
}

/// The [`HeaderNode`] of a parsed node, with `text` sliced from the source it was parsed from and `line` looked up through `line_of`.
pub(crate) fn header_node(
    node: &KdlNode,
    source: &str,
    line_of: impl Fn(usize) -> usize,
) -> HeaderNode {
    let span = node.span();
    let start = span.offset();
    let end = start + span.len();
    HeaderNode {
        members: if node.name().value() == "clause" {
            let locate: &dyn Fn(usize) -> usize = &line_of;
            node.children()
                .into_iter()
                .flat_map(|d| d.nodes())
                .filter(|child| matches!(child.name().value(), "arg" | "flag"))
                .map(|child| header_node(child, source, locate))
                .collect()
        } else {
            Vec::new()
        },
        name: node.name().value().to_string(),
        text: source[start..end].trim().to_string(),
        first: string_arg(node, 0),
        ty: first_arg_ty(node),
        nested_arg_ty: nested_arg_ty(node),
        decode: decode_of(node),
        line: line_of(start),
    }
}

/// Text to read in place of what a file holds on disk, by the file's path: what an editor has open and not yet saved.
pub type Texts = BTreeMap<PathBuf, String>;

/// Read a root script's header: a usage spec, as its `#USAGE` lines or the sidecar beside it spell it.
pub fn read_header(path: &Path) -> Result<ScriptHeader, Diagnostic> {
    read(path, None, &Texts::new(), None)
}

/// [`read_header`], from the text `texts` holds for the path when it holds one.
pub fn read_header_in(path: &Path, texts: &Texts) -> Result<ScriptHeader, Diagnostic> {
    read(path, None, texts, None)
}

/// [`read_header_in`], with explicitly supplied host facts for `#MISE extends` template inheritance.
pub fn read_header_with_context(
    path: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<ScriptHeader, Diagnostic> {
    read(path, None, texts, context)
}

/// Read a subcommand script's header: what a `cmd "<name>" { }` holds, as its `#USAGE` lines or the sidecar beside it spell it, `about` and `long_about` standing for the command's `help` and `long_help`, so a subcommand declares what usage lets a command declare, an `alias` or `hide` included.
pub fn read_subcommand_header(path: &Path, name: &str) -> Result<ScriptHeader, Diagnostic> {
    read(path, Some(name), &Texts::new(), None)
}

pub(crate) fn read_subcommand_header_in(
    path: &Path,
    name: &str,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<Option<ScriptHeader>, Diagnostic> {
    let source = script_text(path, texts)?;
    // Plain Nu modules and non-`nus` scripts are discovered through `use`.
    // Only `nus` scripts or files declaring a usage interface become subcommands by filename.
    if !names_nusage(&source) && !declares_usage(path, &source, texts) {
        return Ok(None);
    }
    read_source(
        path,
        Some(name),
        texts,
        context,
        source,
        ReadOptions {
            require_shebang: true,
            allow_sidecar: true,
            base_dir: None,
            allow_missing: true,
        },
    )
    .map(Some)
}

/// Whether a script's text opens with a shebang naming nusage.
pub fn names_nusage(source: &str) -> bool {
    source.lines().next().is_some_and(|line| {
        line.strip_prefix("#!").is_some_and(|line| {
            line.split_whitespace()
                .any(|word| word == "nus" || word.ends_with("/nus"))
        })
    })
}

/// Whether the script itself has a Usage header, excluding sidecars and Mise templates.
pub fn has_usage_header(path: &Path, source: &str) -> bool {
    extract(path, source, false).is_ok_and(|lines| !lines.is_empty())
}

/// Whether a script declares anything of its own: `#USAGE` or `#NUSAGE` header lines, `#MISE extends`, or the sidecar beside it, a shebang or none.
/// Misplaced header lines count, for reading the header to refuse.
pub fn declares_usage(path: &Path, source: &str, texts: &Texts) -> bool {
    sidecar(path, texts).is_some()
        || script_mise_extends(source).is_some()
        || extract_nusage_lines(path, source).map_or(true, |lines| !lines.is_empty())
        || has_usage_header(path, source)
}

/// Read the script's own declared `output (<type>)` annotation directly without resolving `#MISE extends`.
/// Prefers the output marked `default=#true` when multiple outputs are declared.
pub fn own_output_type(path: &Path) -> Option<String> {
    own_output_type_in(path, &Texts::new())
}

/// [`own_output_type`], honoring editor `texts`, `.usage.kdl` sidecars, and `include` directives.
pub fn own_output_type_in(path: &Path, texts: &Texts) -> Option<String> {
    let (spec_path, raw_kdl) = if let Some((file, text)) = sidecar(path, texts) {
        (file, text)
    } else {
        let source = script_text(path, texts).ok()?;
        let lines = extract(path, &source, true).ok()?;
        let mut kdl = String::new();
        for (_, text) in lines {
            kdl.push_str(text);
            kdl.push('\n');
        }
        (path.to_path_buf(), kdl)
    };
    let spec_dir = spec_path.parent().unwrap_or(Path::new("."));
    let mut stack = vec![normalize_path(&spec_path)];
    let inlined =
        inline_template_includes(&raw_kdl, spec_dir, &spec_path, texts, &mut stack).ok()?;
    let doc: KdlDocument = inlined.parse().ok()?;
    let mut by_name: Vec<(String, Option<String>, bool, bool, bool)> = Vec::new();
    for node in doc.nodes() {
        if node.name().value() != "output" {
            continue;
        }
        let Some(name) = string_arg(node, 0) else {
            continue;
        };
        let ty = first_arg_ty(node);
        let is_default = node
            .get("default")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_select = node.get("select").is_some();
        let is_hide = node.get("hide").and_then(|v| v.as_bool()).unwrap_or(false);
        if let Some(existing) = by_name.iter_mut().find(|(n, ..)| n == &name) {
            if ty.is_some() {
                existing.1 = ty;
            }
            existing.2 = is_default;
            existing.3 = has_select;
            existing.4 = is_hide;
        } else {
            by_name.push((name, ty, is_default, has_select, is_hide));
        }
    }
    if let Some((_, Some(ty), _, _, _)) = by_name
        .iter()
        .rev()
        .find(|(_, ty, is_default, _, is_hide)| !*is_hide && *is_default && ty.is_some())
    {
        return Some(ty.clone());
    }
    by_name
        .into_iter()
        .find(|(_, ty, _, has_select, is_hide)| !*is_hide && !*has_select && ty.is_some())
        .and_then(|(_, ty, _, _, _)| ty)
}

/// usage's spec beside a script, `.<file name>.usage.kdl`, which usage reads in place of the script's header; with its text, as `texts` holds it or as it is on disk.
pub fn sidecar(script: &Path, texts: &Texts) -> Option<(PathBuf, String)> {
    let name = script.file_name()?.to_str()?;
    let file = script.with_file_name(format!(".{name}.usage.kdl"));
    if let Some(text) = texts.get(&file) {
        return Some((file, text.clone()));
    }
    let text = fs::read_to_string(&file).ok()?;
    Some((file, text))
}

/// Extract `#MISE extends="<template>"` and its 1-based line number from leading comment directives in a script.
pub fn script_mise_extends(source: &str) -> Option<(String, usize)> {
    let (task, extends_line) = mise_directives(source)?;
    let name = task.get("extends")?.as_str()?;
    Some((name.to_string(), extends_line.unwrap_or(1)))
}

/// What the `#MISE` directives that lead a script declare of its task, and the line that has `extends`.
pub(crate) fn mise_directives(source: &str) -> Option<(toml::Value, Option<usize>)> {
    let mut mise_toml = String::new();
    let mut extends_line = None;
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed.starts_with("#!") {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("#MISE")
            .or_else(|| trimmed.strip_prefix("#[MISE]"))
            .or_else(|| trimmed.strip_prefix("# [MISE]"))
        {
            let body = rest.trim();
            if extends_line.is_none() && body.contains("extends") {
                extends_line = Some(idx + 1);
            }
            mise_toml.push_str(body);
            mise_toml.push('\n');
        } else if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        } else {
            break;
        }
    }
    if mise_toml.is_empty() {
        return None;
    }
    let task = toml::from_str(&mise_toml).ok()?;
    Some((task, extends_line))
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn ensure_node_newline(node: &mut KdlNode) {
    if let Some(fmt) = node.format_mut() {
        if fmt.terminator.is_empty() {
            fmt.terminator = "\n".into();
        }
    } else {
        node.set_format(usage::kdl::KdlNodeFormat {
            terminator: "\n".into(),
            ..Default::default()
        });
    }
}

fn rewrite_relative_schema_paths(doc: &mut KdlDocument, inc_dir: &Path) {
    for node in doc.nodes_mut() {
        if node.name().value() == "schema"
            && let Some(entry) = node.entry_mut("file")
            && let Some(raw) = entry.value().as_string()
        {
            let p = Path::new(raw);
            if !p.is_absolute() {
                let candidate = inc_dir.join(p);
                if candidate.is_file() {
                    let abs = normalize_path(&candidate);
                    if let Some(abs_str) = abs.to_str() {
                        let val = usage::kdl::KdlValue::String(abs_str.to_string());
                        if let Some(fmt) = entry.format_mut() {
                            fmt.value_repr = val.to_string();
                        }
                        *entry.value_mut() = val;
                    }
                }
            }
        }
        if let Some(children) = node.children_mut() {
            rewrite_relative_schema_paths(children, inc_dir);
        }
    }
}

/// Whether `doc` contains any `include` directive at top level or inside any nested `cmd` block.
pub(crate) fn doc_has_includes(doc: &KdlDocument) -> bool {
    doc.nodes().iter().any(|node| {
        node.name().value() == "include" || node.children().is_some_and(doc_has_includes)
    })
}

/// Recursively inline `include file="..."` nodes inside `doc`, including inside `cmd { ... }` blocks.
/// Tracks the active recursion `stack` so cyclic includes return a clean diagnostic while diamond includes succeed.
/// Returns `Ok(true)` if any `include` was expanded.
pub(crate) fn inline_includes_in_doc(
    doc: &mut KdlDocument,
    base_dir: &Path,
    owner: &Path,
    texts: &Texts,
    stack: &mut Vec<PathBuf>,
) -> Result<bool, Diagnostic> {
    let mut changed = false;
    let mut out = Vec::with_capacity(doc.nodes().len());
    for mut node in std::mem::take(doc.nodes_mut()) {
        if node.name().value() == "include"
            && let Some(file) = node
                .entries()
                .iter()
                .find(|e| e.name().is_some_and(|n| n.value() == "file"))
                .and_then(|e| e.value().as_string())
        {
            let p = Path::new(file);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                base_dir.join(p)
            };
            let target = normalize_path(&joined);
            if let Some(pos) = stack.iter().position(|seen| seen == &target) {
                let chain = stack[pos..]
                    .iter()
                    .chain(std::iter::once(&target))
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                return Err(Diagnostic::new(owner, format!("cyclic include: {chain}")));
            }
            let inc_text = texts
                .get(&target)
                .cloned()
                .or_else(|| fs::read_to_string(&target).ok());
            if let Some(inc_text) = inc_text
                && let Ok(mut inc_doc) = inc_text.parse::<KdlDocument>()
            {
                let inc_dir = target.parent().unwrap_or(base_dir).to_path_buf();
                if inc_dir != base_dir {
                    rewrite_relative_schema_paths(&mut inc_doc, &inc_dir);
                }
                stack.push(target);
                inline_includes_in_doc(&mut inc_doc, &inc_dir, owner, texts, stack)?;
                stack.pop();
                for mut inc_node in inc_doc.nodes_mut().drain(..) {
                    ensure_node_newline(&mut inc_node);
                    out.push(inc_node);
                }
                changed = true;
                continue;
            }
        }
        if let Some(children) = node.children_mut()
            && inline_includes_in_doc(children, base_dir, owner, texts, stack)?
        {
            changed = true;
        }
        out.push(node);
    }
    *doc.nodes_mut() = out;
    Ok(changed)
}

/// Harvest `HeaderNode`s (annotations + `nusage-decode`) from `nodes` into `headers` as `extra_nodes`, recursing into `cmd { ... }` blocks and replacing shadowed subcommand metadata in Usage's effective precedence order.
pub(crate) fn collect_extra_headers(
    nodes: &[KdlNode],
    parent: &crate::CommandPath,
    parent_cmd: &usage::SpecCommand,
    source_path: &Path,
    text: &str,
    line_of: &impl Fn(usize) -> usize,
    headers: &mut BTreeMap<crate::CommandPath, Header>,
) {
    for node in nodes {
        let name = node.name().value();
        if name == "include" || is_nusage_extension_node(name) {
            continue;
        }
        if name == "cmd" {
            let Some(cmd_name) = string_arg(node, 0) else {
                continue;
            };
            let cmd_path = parent.child(&cmd_name);
            let Some(sub_cmd) = parent_cmd.subcommands.get(&cmd_name) else {
                continue;
            };
            let entry = headers.entry(cmd_path.clone()).or_insert_with(|| Header {
                path: source_path.to_path_buf(),
                declaration_span: None,
                alias_spans: Vec::new(),
                nodes: Vec::new(),
                extra_nodes: Vec::new(),
                about: sub_cmd.help.clone(),
                about_long: sub_cmd.help_long.clone(),
            });
            // Usage replaces an earlier `cmd` block with a later declaration of the same name.
            entry.extra_nodes.clear();
            entry.about = sub_cmd.help.clone();
            entry.about_long = sub_cmd.help_long.clone();
            if let Some(children) = node.children() {
                collect_extra_headers(
                    children.nodes(),
                    &cmd_path,
                    sub_cmd,
                    source_path,
                    text,
                    line_of,
                    headers,
                );
            }
            continue;
        }
        if let Some(header) = headers.get_mut(parent) {
            header.extra_nodes.push(header_node(node, text, line_of));
        }
    }
}

/// Inline relative `include file="..."` inside KDL against `template_dir` (including inside `cmd { ... }` blocks) so `usage` resolves them cleanly when the KDL is prepended or evaluated in another directory.
pub(crate) fn inline_template_includes(
    kdl: &str,
    template_dir: &Path,
    owner: &Path,
    texts: &Texts,
    stack: &mut Vec<PathBuf>,
) -> Result<String, Diagnostic> {
    let Ok(mut doc) = kdl.parse::<KdlDocument>() else {
        return Ok(kdl.to_string());
    };
    if !inline_includes_in_doc(&mut doc, template_dir, owner, texts, stack)? {
        return Ok(kdl.to_string());
    }
    Ok(doc.to_string())
}

fn collect_nusage_decodes(
    nodes: &[KdlNode],
    parent: &crate::CommandPath,
    path: &Path,
    line_of: &impl Fn(usize) -> usize,
    out: &mut Vec<(crate::CommandPath, String, String, usize)>,
) -> Result<(), Diagnostic> {
    for node in nodes {
        match node.name().value() {
            "cmd" => {
                let cmd_name = string_arg(node, 0).ok_or_else(|| {
                    Diagnostic::new(path, "a `cmd` node needs a name")
                        .at_line(line_of(node.span().offset()))
                })?;
                if let Some(children) = node.children() {
                    collect_nusage_decodes(
                        children.nodes(),
                        &parent.child(&cmd_name),
                        path,
                        line_of,
                        out,
                    )?;
                }
            }
            "output" => {
                let Some(children) = node.children() else {
                    continue;
                };
                let mut found = None;
                for child in children.nodes() {
                    if child.name().value() != DECODE {
                        continue;
                    }
                    let line = line_of(child.span().offset());
                    let pipeline = string_arg(child, 0).ok_or_else(|| {
                        Diagnostic::new(path, format!("`{DECODE}` requires a pipeline string"))
                            .at_line(line)
                    })?;
                    if found.is_some() {
                        return Err(Diagnostic::new(
                            path,
                            format!("duplicate `{DECODE}` on `output`"),
                        )
                        .at_line(line));
                    }
                    found = Some((pipeline, line));
                }
                if let Some((pipeline, line)) = found {
                    let output_name = string_arg(node, 0).ok_or_else(|| {
                        Diagnostic::new(path, "an `output` node needs a name")
                            .at_line(line_of(node.span().offset()))
                    })?;
                    out.push((parent.clone(), output_name, pipeline, line));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn apply_nusage_decodes(
    decodes: Vec<(crate::CommandPath, String, String, usize)>,
    headers: &mut BTreeMap<crate::CommandPath, Header>,
) {
    for (cmd_path, output_name, pipeline, line) in decodes {
        let Some(header) = headers.get_mut(&cmd_path) else {
            continue;
        };
        if let Some(existing) = header
            .nodes
            .iter_mut()
            .chain(&mut header.extra_nodes)
            .rfind(|node| node.name == "output" && node.first.as_deref() == Some(&output_name))
        {
            existing.decode = Some(pipeline);
        } else {
            header.extra_nodes.push(HeaderNode {
                members: Vec::new(),
                name: "output".to_string(),
                text: format!("output {output_name:?} {{ {DECODE} {pipeline:?} }}"),
                first: Some(output_name),
                ty: None,
                nested_arg_ty: None,
                decode: Some(pipeline),
                line,
            });
        }
    }
}

pub(crate) fn script_text(path: &Path, texts: &Texts) -> Result<String, Diagnostic> {
    match texts.get(path) {
        Some(text) => Ok(text.clone()),
        None => fs::read_to_string(path)
            .map_err(|err| Diagnostic::new(path, format!("cannot read: {err}"))),
    }
}

struct ReadOptions<'a> {
    require_shebang: bool,
    allow_sidecar: bool,
    base_dir: Option<&'a Path>,
    allow_missing: bool,
}

fn read(
    path: &Path,
    subcommand: Option<&str>,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<ScriptHeader, Diagnostic> {
    read_source(
        path,
        subcommand,
        texts,
        context,
        script_text(path, texts)?,
        ReadOptions {
            require_shebang: true,
            allow_sidecar: true,
            base_dir: None,
            allow_missing: false,
        },
    )
}

pub(crate) fn declaration_header(
    path: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
    require_shebang: bool,
) -> Result<ScriptHeader, Diagnostic> {
    read_source(
        path,
        None,
        texts,
        context,
        script_text(path, texts)?,
        ReadOptions {
            require_shebang,
            allow_sidecar: true,
            base_dir: None,
            allow_missing: true,
        },
    )
}

pub(crate) fn declaration_inline_header(
    path: &Path,
    source: &str,
    base_dir: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<ScriptHeader, Diagnostic> {
    read_source(
        path,
        None,
        texts,
        context,
        source.to_string(),
        ReadOptions {
            require_shebang: false,
            allow_sidecar: false,
            base_dir: Some(base_dir),
            allow_missing: true,
        },
    )
}

fn read_source(
    path: &Path,
    subcommand: Option<&str>,
    texts: &Texts,
    context: Option<&SpecContext>,
    source: String,
    options: ReadOptions<'_>,
) -> Result<ScriptHeader, Diagnostic> {
    // As usage reads a script: the hidden spec beside it when there is one, in place of its
    // header, else its header. Check the sidecar before requiring a `#!` shebang on the script.
    let used_sidecar = options
        .allow_sidecar
        .then(|| sidecar(path, texts))
        .flatten();
    let nusage_lines = extract_nusage_lines(path, &source)?;
    let (spec_path_ref, spec_source, lines) = match &used_sidecar {
        Some((file, text)) => {
            let lines = text
                .lines()
                .enumerate()
                .map(|(index, line)| (index + 1, line))
                .collect();
            (file.as_path(), text.as_str(), lines)
        }
        None => {
            let header = extract(path, &source, options.require_shebang)?;
            (path, source.as_str(), header)
        }
    };
    // Keep both starts. Joining trimmed directives loses indentation, skipped comments and CRLFs.
    let mut offsets = Vec::with_capacity(lines.len());
    let mut own_kdl = String::new();
    for &(line, text) in &lines {
        let start = text.as_ptr().addr() - spec_source.as_ptr().addr();
        offsets.push((own_kdl.len(), line, start));
        own_kdl.push_str(text);
        own_kdl.push('\n');
    }
    let first_line = lines.first().map(|(line, _)| *line).unwrap_or(1);
    let own_doc: KdlDocument = own_kdl.parse().map_err(|err| {
        Diagnostic::new(spec_path_ref, format!("header is not valid KDL: {err}"))
            .at_line(first_line)
    })?;
    let location = |offset: usize| {
        let index = offsets.partition_point(|(start, _, _)| *start <= offset);
        match offsets[..index].last() {
            Some(&(start, line, byte)) => (line, byte + (offset - start)),
            None => (first_line, offset),
        }
    };
    let line_of = |offset: usize| location(offset).0;
    if used_sidecar.is_none() {
        reject_nusage_nodes_in_usage_header(own_doc.nodes(), spec_path_ref, &line_of)?;
    }
    let nodes: Vec<HeaderNode> = own_doc
        .nodes()
        .iter()
        .filter(|node| !is_nusage_extension_node(node.name().value()))
        .map(|node| header_node(node, &own_kdl, line_of))
        .collect();

    let spec_dir = options
        .base_dir
        .unwrap_or_else(|| spec_path_ref.parent().unwrap_or(Path::new(".")));

    // If the script has `#MISE extends="<template>"`, require explicitly supplied template facts
    // instead of privately discovering Mise workspaces or silently dropping the inherited contract.
    let mut kdl = String::new();
    let mut missing_template = None;
    let mut tpl_inlined: Option<String> = None;
    let extends = script_mise_extends(&source);
    if options.allow_missing
        && extends
            .as_ref()
            .is_some_and(|(name, _)| !context.is_some_and(|ctx| ctx.templates.contains_key(name)))
    {
        missing_template = extends;
    } else if let Some((template_name, extends_line)) = extends {
        let Some(ctx) = context else {
            return Err(Diagnostic::new(
                path,
                format!(
                    "`#MISE extends=\"{template_name}\"` requires Mise template inheritance context; standalone nusage does not privately discover Mise config files — supply resolved template facts or invoke through native Mise"
                ),
            )
            .at_line(extends_line));
        };
        let Some(template) = ctx.templates.get(&template_name) else {
            return Err(Diagnostic::new(
                path,
                format!(
                    "`#MISE extends=\"{template_name}\"` was not found in the supplied Mise template context"
                ),
            )
            .at_line(extends_line));
        };
        let mut tpl_stack = Vec::new();
        let tpl_dir = template.source_dir.as_deref().unwrap_or(spec_dir);
        let inlined = inline_template_includes(
            &template.usage,
            tpl_dir,
            spec_path_ref,
            texts,
            &mut tpl_stack,
        )?;
        kdl.push_str(&inlined);
        if !kdl.ends_with('\n') {
            kdl.push('\n');
        }
        tpl_inlined = Some(inlined);
    }
    let template_prefix_len = kdl.len();
    // Inline relative `include`s in the KDL fed to `usage` so flags declared before `include`
    // (including flags inherited via `#MISE extends`) are never overwritten by `usage-lib`'s include merge,
    // while `header.nodes` keeps the verbatim `include` directives.
    let mut own_stack = vec![normalize_path(spec_path_ref)];
    let inlined_own =
        inline_template_includes(&own_kdl, spec_dir, spec_path_ref, texts, &mut own_stack)?;
    kdl.push_str(&inlined_own);

    let mut merged_doc: KdlDocument = kdl.parse().map_err(|err| {
        Diagnostic::new(spec_path_ref, format!("header is not valid KDL: {err}"))
            .at_line(first_line)
    })?;
    let merged_line_of = |offset: usize| {
        if inlined_own == own_kdl && offset >= template_prefix_len {
            line_of(offset - template_prefix_len)
        } else {
            kdl[..offset.min(kdl.len())].matches('\n').count() + 1
        }
    };
    let mut output_args = crate::args::lift(&mut merged_doc, spec_path_ref, &merged_line_of)?;
    let mut effects = crate::effect::lift(&mut merged_doc, spec_path_ref, &merged_line_of)?;
    let mut inputs = crate::input::lift(&mut merged_doc, spec_path_ref, &[], &merged_line_of)?;
    let mut requirements = crate::require::lift(&mut merged_doc, spec_path_ref, &merged_line_of)?;
    let mut errors = crate::errors::lift(&mut merged_doc, spec_path_ref, &[], &merged_line_of)?;
    let mut for_usage = merged_doc.clone();
    let stripped_decodes = strip_decodes(&mut for_usage);
    let lifted_any = !output_args.is_empty()
        || !effects.is_empty()
        || !inputs.is_empty()
        || !requirements.is_empty()
        || !errors.is_empty()
        || stripped_decodes;
    let usage_kdl = if lifted_any {
        for_usage.to_string()
    } else {
        kdl.clone()
    };

    // Parse `#NUSAGE` extension lines from the script itself, validating that only `nusage-*`
    // extension nodes appear there so `#USAGE` remains canonical for Mise and raw `usage`.
    let mut nusage_decodes = Vec::new();
    if !nusage_lines.is_empty() {
        let mut nusage_offsets = Vec::with_capacity(nusage_lines.len());
        let mut nusage_kdl = String::new();
        for (line, text) in &nusage_lines {
            nusage_offsets.push((nusage_kdl.len(), *line));
            nusage_kdl.push_str(text);
            nusage_kdl.push('\n');
        }
        let nusage_first_line = nusage_lines.first().map(|(l, _)| *l).unwrap_or(1);
        let mut nusage_doc: KdlDocument = nusage_kdl.parse().map_err(|err| {
            Diagnostic::new(path, format!("`#NUSAGE` header is not valid KDL: {err}"))
                .at_line(nusage_first_line)
        })?;
        let nusage_line_of = |offset: usize| {
            nusage_offsets
                .iter()
                .take_while(|(start, _)| *start <= offset)
                .last()
                .map(|(_, line)| *line)
                .unwrap_or(nusage_first_line)
        };
        validate_nusage_only_nodes(nusage_doc.nodes(), path, &nusage_line_of)?;
        collect_nusage_decodes(
            nusage_doc.nodes(),
            &crate::CommandPath::root(),
            path,
            &nusage_line_of,
            &mut nusage_decodes,
        )?;
        let n_output_args = crate::args::lift(&mut nusage_doc, path, &nusage_line_of)?;
        let n_effects = crate::effect::lift(&mut nusage_doc, path, &nusage_line_of)?;
        let n_inputs = crate::input::lift(&mut nusage_doc, path, &[], &nusage_line_of)?;
        let n_requirements = crate::require::lift(&mut nusage_doc, path, &nusage_line_of)?;
        let n_errors = crate::errors::lift(&mut nusage_doc, path, &[], &nusage_line_of)?;
        for (p, by_output) in n_output_args {
            output_args.entry(p).or_default().extend(by_output);
        }
        effects.extend(n_effects);
        inputs.extend(n_inputs);
        for (p, reqs) in n_requirements {
            requirements.entry(p).or_default().extend(reqs);
        }
        for (p, errs) in n_errors {
            errors.entry(p).or_default().extend(errs);
        }
    }

    let rejected = |err: usage::error::UsageErr| {
        Diagnostic::new(spec_path_ref, format!("usage rejects the header: {err}"))
            .at_line(first_line)
    };
    let (spec, cmd, about, about_long) = match subcommand {
        None => {
            let mut spec =
                usage::Spec::parse_str_with_path(&usage_kdl, spec_path_ref).map_err(rejected)?;
            // A name usage takes from the file is the sidecar's; the script's is the default.
            let file_name = spec_path_ref
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            for field in [&mut spec.name, &mut spec.bin] {
                if field == file_name {
                    field.clear();
                }
            }
            let cmd = spec.cmd.clone();
            let (about, about_long) = (spec.about.clone(), spec.about_long.clone());
            (spec, cmd, about, about_long)
        }
        Some(name) => {
            for node in for_usage.nodes_mut() {
                match node.name().value() {
                    "about" => node.set_name("help"),
                    "long_about" => node.set_name("long_help"),
                    _ => {}
                }
            }
            let wrapped = format!("name \"_\"\nbin \"_\"\ncmd {name:?} {{\n{for_usage}}}\n");
            let spec =
                usage::Spec::parse_str_with_path(&wrapped, spec_path_ref).map_err(rejected)?;
            let cmd = spec.cmd.subcommands.get(name).cloned().ok_or_else(|| {
                Diagnostic::new(spec_path_ref, "usage did not read the header as a command")
            })?;
            let (about, about_long) = (cmd.help.clone(), cmd.help_long.clone());
            (spec, cmd, about, about_long)
        }
    };
    let root = crate::CommandPath::root();
    let byte_of = |offset| location(offset).1;
    let mut all_headers = BTreeMap::new();
    all_headers.insert(
        root.clone(),
        Header {
            path: spec_path_ref.to_path_buf(),
            declaration_span: None,
            alias_spans: crate::tree::alias_spans(own_doc.nodes(), &byte_of),
            nodes,
            extra_nodes: Vec::new(),
            about,
            about_long,
        },
    );
    crate::tree::collect_cmd_headers(
        own_doc.nodes(),
        &root,
        &cmd,
        spec_path_ref,
        &own_kdl,
        &line_of,
        &mut all_headers,
    )?;
    crate::tree::set_command_spans(own_doc.nodes(), &root, &byte_of, &mut all_headers);
    if tpl_inlined.is_some() || doc_has_includes(&own_doc) {
        collect_extra_headers(
            merged_doc.nodes(),
            &root,
            &cmd,
            spec_path_ref,
            &kdl,
            &merged_line_of,
            &mut all_headers,
        );
    }
    apply_nusage_decodes(nusage_decodes, &mut all_headers);
    let granted = crate::secret::granted(&source);
    crate::secret::refuse_parameters(&cmd, &root, &granted, &requirements, &all_headers)?;
    let header = all_headers.remove(&root).expect("root header was inserted");
    Ok(ScriptHeader {
        missing_template,
        header,
        kdl: usage_kdl,
        spec,
        cmd,
        nested: all_headers,
        output_args,
        errors,
        inputs,
        effects,
        requirements,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_of(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nusage-spec-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// As usage reads a script: the hidden spec beside it, in place of its header, which declarations then name; and a relative `include` in either, from the file it is in.
    #[test]
    fn a_sidecar_stands_in_for_the_header_and_includes_are_relative() {
        let dir = dir_of("sidecar");
        let script = dir.join("greet.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE arg \"<ignored>\"\n$usage\n",
        )
        .unwrap();
        fs::write(dir.join("common.kdl"), "flag \"--loud\"\n").unwrap();
        let sidecar = dir.join(".greet.nu.usage.kdl");
        fs::write(
            &sidecar,
            "arg (int)\"<times>\"\ninclude file=\"common.kdl\"\n",
        )
        .unwrap();
        let read = read_header(&script).unwrap();
        assert_eq!(read.header.path, sidecar);
        assert_eq!(
            read.cmd
                .args
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            ["times"]
        );
        assert_eq!(read.header.nodes[0].value_type(), Some("int"));
        assert!(read.cmd.flags.iter().any(|f| f.name == "loud"));
        assert!(read.spec.name.is_empty(), "{}", read.spec.name);
        fs::remove_file(&sidecar).unwrap();
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE include file=\"common.kdl\"\n$usage\n",
        )
        .unwrap();
        let read = read_header(&script).unwrap();
        assert_eq!(read.header.path, script);
        assert!(read.cmd.flags.iter().any(|f| f.name == "loud"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn command_spans_follow_the_open_header_or_sidecar() {
        let script = PathBuf::from("spans.nu");
        let inline = concat!(
            "#!/usr/bin/env nus\r\n",
            "# 🖋\r\n",
            "#USAGE    cmd \"grüp\" {\r\n",
            "#\r\n",
            "#[USAGE]    cmd \"添\" { alias \"å\" \"x\" hide=#true }   \r\n",
            "# [USAGE] }\r\n",
        );
        let mut texts = Texts::from([(script.clone(), inline.to_string())]);
        let outer = crate::CommandPath::root().child("grüp");
        let inner = outer.child("添");
        let read = read_header_in(&script, &texts).unwrap();
        assert!(read.header.declaration_span.is_none());
        let group = &read.nested[&outer];
        assert_eq!(&inline[group.declaration_span.clone().unwrap()], "\"grüp\"");
        let cmd = &read.nested[&inner];
        assert_eq!(cmd.path, script);
        assert_eq!(&inline[cmd.declaration_span.clone().unwrap()], "\"添\"");
        assert_eq!(
            cmd.alias_spans
                .iter()
                .map(|s| &inline[s.clone()])
                .collect::<Vec<_>>(),
            ["\"å\"", "\"x\""]
        );

        let sidecar = script.with_file_name(".spans.nu.usage.kdl");
        let spec = "// 🖋\r\ncmd \"grüp\" {\r\n  cmd 添 { alias s }\r\n}\r\n";
        texts.insert(sidecar.clone(), spec.to_string());
        let read = read_header_in(&script, &texts).unwrap();
        let cmd = &read.nested[&inner];
        assert_eq!(cmd.path, sidecar);
        assert_eq!(&spec[cmd.declaration_span.clone().unwrap()], "添");
        assert_eq!(&spec[cmd.alias_spans[0].clone()], "s");
    }

    fn header_of(source: &str) -> ScriptHeader {
        let dir = std::env::temp_dir().join(format!("nusage-spec-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.nu", source.len()));
        fs::write(&path, source).unwrap();
        read_header(&path).unwrap()
    }

    #[test]
    fn keeps_node_text_and_annotations() {
        let script = header_of(
            "#!/usr/bin/env nus\n\
             #USAGE name \"t\"\n\
             #USAGE bin \"t\"\n\
             #USAGE about \"Test\"\n\
             #USAGE arg (datetime)\"<since>\" help=\"After\"\n\
             #USAGE flag \"--limit\" default=\"10\" { arg (int)\"<n>\" }\n\
             #USAGE output (\"list<string>\")\"nuon\" default=#true\n\
             \n\
             $usage\n",
        );
        let header = &script.header;
        let names: Vec<_> = header.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["name", "bin", "about", "arg", "flag", "output"]);
        let arg = &header.nodes[3];
        assert_eq!(arg.text, "arg (datetime)\"<since>\" help=\"After\"");
        assert_eq!(arg.value_type(), Some("datetime"));
        assert_eq!(arg.first.as_deref(), Some("<since>"));
        assert_eq!(arg.line, 5);
        let flag = &header.nodes[4];
        assert_eq!(flag.value_type(), Some("int"));
        assert_eq!(flag.first.as_deref(), Some("--limit"));
        let output = &header.nodes[5];
        assert_eq!(output.value_type(), Some("list<string>"));
        assert_eq!(header.about.as_deref(), Some("Test"));
        assert_eq!(script.spec.bin, "t");
        assert_eq!(script.spec.cmd.args[0].name, "since");
    }

    #[test]
    fn needs_a_shebang() {
        let dir = std::env::temp_dir();
        let path = dir.join("nusage-spec-noshebang.nu");
        fs::write(&path, "#USAGE bin \"t\"\n").unwrap();
        let err = read_header(&path).unwrap_err();
        assert!(err.message.contains("shebang"), "{err}");
    }

    #[test]
    fn preserves_type_annotations_across_include_and_supplied_mise_extends() {
        let dir = dir_of("mise-extends");
        let conf = dir.join(".config").join("mise").join("conf.d");
        let tasks = dir.join(".config").join("mise").join("tasks").join("fs");
        fs::create_dir_all(&conf).unwrap();
        fs::create_dir_all(&tasks).unwrap();
        fs::write(conf.join("shared.usage.kdl"), "flag (int)\"--limit <n>\"\n").unwrap();
        let script = tasks.join("file.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#MISE extends=\"file\"\n#USAGE include file=\"../../conf.d/shared.usage.kdl\"\n#USAGE flag \"--content <text>\"\n",
        )
        .unwrap();

        let mut ctx = SpecContext::default();
        ctx.templates.insert(
            "file".into(),
            crate::mise::SuppliedTemplate {
                usage: "arg (path)\"<path>\"\nflag \"--assert\"\n".into(),
                source_dir: Some(conf.clone()),
            },
        );
        let read = read_header_with_context(&script, &Texts::new(), Some(&ctx)).unwrap();
        assert_eq!(
            read.cmd
                .args
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
            ["path"]
        );
        let flag_names: Vec<_> = read.cmd.flags.iter().map(|f| f.name.as_str()).collect();
        assert!(flag_names.contains(&"assert"), "{flag_names:?}");
        assert!(flag_names.contains(&"limit"), "{flag_names:?}");
        assert!(flag_names.contains(&"content"), "{flag_names:?}");

        let path_node = read
            .header
            .all_nodes()
            .find(|n| n.name == "arg" && n.first.as_deref() == Some("<path>"))
            .unwrap();
        assert_eq!(path_node.value_type(), Some("path"));
        let limit_node = read
            .header
            .all_nodes()
            .find(|n| n.name == "flag" && n.first.as_deref() == Some("--limit <n>"))
            .unwrap();
        assert_eq!(limit_node.value_type(), Some("int"));

        // Explicit context that omits the requested template fails with a clear diagnostic.
        let empty_ctx = SpecContext::default();
        let missing = read_header_with_context(&script, &Texts::new(), Some(&empty_ctx))
            .expect_err("explicit context missing template must fail instead of silently dropping");
        assert!(missing.message.contains("not found"), "{missing}");
        assert_eq!(missing.line, Some(2));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nusage_header_lines_keep_usage_canonical_and_reject_misplaced_nodes() {
        let dir = dir_of("nusage-header");
        let good = dir.join("nullable-in.nu");
        fs::write(
            &good,
            "#!/usr/bin/env nus\n\
             #MISE description=\"Nullable hook\"\n\
             #USAGE output (int)\"result\" default=#true\n\
             #NUSAGE nusage-input (\"oneof<record<x: int>, nothing>\")\"payload\" framing=\"json\" required=#true\n\
             #NUSAGE nusage-require \"hook-event\"\n\
             if $in == null { 0 } else { $in.x }\n",
        )
        .unwrap();
        let read = read_header(&good).unwrap();
        assert_eq!(read.spec.outputs.len(), 1);
        assert_eq!(read.spec.outputs[0].name, "result");
        assert!(read.spec.outputs[0].default);
        assert!(!read.kdl.contains("nusage-input"));
        let inp = crate::input::effective_input(&read.inputs, &crate::CommandPath::root()).unwrap();
        assert_eq!(inp.name, "payload");
        assert_eq!(inp.framing.as_deref(), Some("json"));
        assert!(inp.required);
        let reqs =
            crate::require::effective_requirements(&read.requirements, &crate::CommandPath::root());
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].capability, "hook-event");

        // Reject `nusage-input` placed in `#USAGE` where Mise/Usage would choke on it.
        let bad_in_usage = dir.join("bad-usage.nu");
        fs::write(
            &bad_in_usage,
            "#!/usr/bin/env nus\n#USAGE nusage-input \"payload\"\n$in\n",
        )
        .unwrap();
        let err = read_header(&bad_in_usage).unwrap_err();
        assert!(err.message.contains("#NUSAGE"), "{err}");

        // Reject standard Usage nodes duplicated in `#NUSAGE`.
        let bad_in_nusage = dir.join("bad-nusage.nu");
        fs::write(
            &bad_in_nusage,
            "#!/usr/bin/env nus\n#NUSAGE flag \"--foo\"\n$usage\n",
        )
        .unwrap();
        let err = read_header(&bad_in_nusage).unwrap_err();
        assert!(err.message.contains("declare `flag` in `#USAGE`"), "{err}");

        // Reject `#NUSAGE` interleaved between two `#USAGE` lines (breaks Mise's contiguous block).
        let bad_interleaved = dir.join("bad-interleaved.nu");
        fs::write(
            &bad_interleaved,
            "#!/usr/bin/env nus\n#USAGE flag \"--a\"\n#NUSAGE nusage-input \"x\"\n#USAGE flag \"--b\"\n$usage\n",
        )
        .unwrap();
        let err = read_header(&bad_interleaved).unwrap_err();
        assert!(err.message.contains("interleave"), "{err}");

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mise_extends_does_not_privately_discover_mise_workspace() {
        let dir = dir_of("mise-extends-no-private-discovery");
        let conf = dir.join(".config").join("mise").join("conf.d");
        let tasks = dir.join(".config").join("mise").join("tasks").join("fs");
        fs::create_dir_all(&conf).unwrap();
        fs::create_dir_all(&tasks).unwrap();
        fs::write(
            conf.join("file.toml"),
            "[task_templates.file]\nusage = \"\"\"\nflag \"--assert\"\n\"\"\"\n",
        )
        .unwrap();
        let script = tasks.join("file.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#MISE extends=\"file\"\n#USAGE flag \"--content <text>\"\n",
        )
        .unwrap();

        // Standalone `read_header` must NOT privately discover Mise configs or silently drop `#MISE extends`.
        let err = read_header(&script).expect_err(
            "standalone read_header must diagnose unresolved #MISE extends instead of privately scanning mise configs",
        );
        assert!(err.message.contains("extends"), "{err}");

        // Valid control: standalone script without `#MISE extends` still works independently of Mise.
        let standalone = tasks.join("standalone.nu");
        fs::write(
            &standalone,
            "#!/usr/bin/env nus\n#USAGE flag \"--content <text>\"\n",
        )
        .unwrap();
        let ok = read_header(&standalone).unwrap();
        assert_eq!(ok.cmd.flags.len(), 1);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inline_script_headers_work_without_shebang_or_sidecar() {
        let dir = dir_of("inline-header");
        let sidecar = dir.join(".<inline>.usage.kdl");
        // Windows has no such file name.
        if cfg!(unix) {
            fs::write(&sidecar, "flag \"--from-sidecar\"\n").unwrap();
        }

        // Line 1 `#MISE extends` without a shebang is detected.
        assert_eq!(
            script_mise_extends("#MISE extends=\"base\"\nprint ok\n"),
            Some(("base".into(), 1))
        );

        let src = "#USAGE arg \"<name>\"\n#NUSAGE nusage-error \"Oops\"\nprint $usage.args.name\n";
        let assembled = crate::declare_inline_script(src, &dir, &SpecContext::default()).unwrap();
        assert_eq!(assembled.spec.bin, "nus");
        assert_eq!(assembled.spec.cmd.args.len(), 1);
        assert_eq!(assembled.spec.cmd.args[0].name, "name");
        assert!(assembled.spec.cmd.flags.is_empty());
        assert_eq!(
            assembled.errors(&crate::CommandPath::root()).unwrap().len(),
            1
        );

        // Plain inline script with `#USAGE` after code does not treat it as a header.
        let plain = "let x = 1\n#USAGE flag \"--ignored\"\n$x\n";
        let assembled_plain =
            crate::declare_inline_script(plain, &dir, &SpecContext::default()).unwrap();
        assert!(assembled_plain.spec.cmd.flags.is_empty());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_script_run_on_its_own_declares_without_a_shebang() {
        let dir = dir_of("declare-script");
        let path = dir.join("greet.nu");
        let declares = |source: &str| declares_usage(&path, source, &Texts::new());
        let source = "#USAGE arg \"<name>\"\n$usage.args.name\n";
        fs::write(&path, source).unwrap();
        let context = SpecContext::default();
        let assembled = crate::declare_script(&path, &Texts::new(), &context).unwrap();
        assert_eq!(assembled.spec.bin, "greet");
        assert_eq!(assembled.spec.cmd.args[0].name, "name");
        assert!(crate::declare_in(&path, &Texts::new(), &context).is_err());

        assert!(declares(source));
        assert!(declares("#NUSAGE nusage-error \"Oops\"\n1\n"));
        assert!(declares("#MISE extends=\"base\"\n1\n"));
        // A header line in the body is no header.
        assert!(!declares(
            "#!/usr/bin/env nu\nlet s = '\n#USAGE arg \"<x>\"\n'\n"
        ));
        fs::write(dir.join(".greet.nu.usage.kdl"), "arg \"<n>\"\n").unwrap();
        assert!(declares("1\n"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extract_stops_at_first_code_line_and_sidecar_needs_no_shebang() {
        let dir = dir_of("extract-sidecar");
        let body_comment = dir.join("body.nu");
        fs::write(
            &body_comment,
            "#!/usr/bin/env nus\nlet x = 1\n#USAGE flag \"--late\"\n$x\n",
        )
        .unwrap();
        let read = read_header(&body_comment).unwrap();
        assert!(read.cmd.flags.is_empty(), "{:?}", read.cmd.flags);

        // Sidecar stands in for a script that has no shebang.
        let plain = dir.join("plain.nu");
        let sidecar_path = dir.join(".plain.nu.usage.kdl");
        fs::write(&plain, "echo hi\n").unwrap();
        fs::write(&sidecar_path, "arg (int)\"<count>\"\n").unwrap();
        let read = read_header(&plain).unwrap();
        assert_eq!(read.header.path, sidecar_path);
        assert_eq!(read.cmd.args[0].name, "count");
        assert_eq!(read.header.nodes[0].value_type(), Some("int"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn own_output_type_in_honors_sidecars_includes_and_texts() {
        let dir = dir_of("own-output-type");
        let shared = dir.join("shared.kdl");
        let script = dir.join("task.nu");
        let sidecar_path = dir.join(".task.nu.usage.kdl");
        let mut texts = Texts::new();
        texts.insert(
            shared.clone(),
            "output (\"record<id: int>\")\"json\" default=#true\n".into(),
        );
        texts.insert(
            script.clone(),
            "#!/usr/bin/env nus\n#USAGE include file=\"shared.kdl\"\n".into(),
        );
        assert_eq!(
            own_output_type_in(&script, &texts).as_deref(),
            Some("record<id: int>")
        );

        // Sidecar without shebang on the script itself overrides the header.
        texts.insert(script.clone(), "{ id: 1 }\n".into());
        texts.insert(
            sidecar_path,
            "output (\"list<string>\")\"nuon\" default=#true\n".into(),
        );
        assert_eq!(
            own_output_type_in(&script, &texts).as_deref(),
            Some("list<string>")
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nusage_header_allows_output_args_and_decode() {
        let dir = dir_of("nusage-output-ext");
        let script = dir.join("ext.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n\
             #USAGE output (\"list<int>\")\"text\" default=#true\n\
             #NUSAGE output \"text\" {\n\
             #NUSAGE     nusage-args \"--plain\"\n\
             #NUSAGE     nusage-decode \"lines | each { into int }\"\n\
             #NUSAGE }\n\
             echo 1\n",
        )
        .unwrap();
        let read = read_header(&script).unwrap();
        assert_eq!(
            read.output_args
                .get(&crate::CommandPath::root())
                .and_then(|m| m.get("text"))
                .map(Vec::as_slice),
            Some(["--plain".to_string()].as_slice())
        );
        let out_node = read
            .header
            .command_nodes()
            .find(|n| n.name == "output" && n.first.as_deref() == Some("text"))
            .unwrap();
        assert_eq!(out_node.value_type(), Some("list<int>"));
        assert_eq!(
            out_node.decode.as_deref(),
            Some("lines | each { into int }")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn includes_inside_cmd_and_template_subcommands_preserve_annotations_and_decode() {
        let dir = dir_of("nested-include-template");
        let shared = dir.join("shared.kdl");
        fs::write(
            &shared,
            "flag (int)\"--limit <n>\"\noutput (\"list<string>\")\"text\" default=#true {\n    nusage-decode \"lines\"\n}\n",
        )
        .unwrap();
        let script = dir.join("tool.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n\
             #MISE extends=\"base\"\n\
             #USAGE cmd \"list\" {\n\
             #USAGE     include file=\"shared.kdl\"\n\
             #USAGE }\n",
        )
        .unwrap();
        let mut ctx = SpecContext::default();
        ctx.templates.insert(
            "base".into(),
            crate::mise::SuppliedTemplate {
                usage: "cmd \"status\" {\n    arg (path)\"<root>\"\n    output (\"record<ok: bool>\")\"json\" default=#true\n}\n".into(),
                source_dir: Some(dir.clone()),
            },
        );
        let read = read_header_with_context(&script, &Texts::new(), Some(&ctx)).unwrap();

        let list = &read.nested[&crate::CommandPath::root().child("list")];
        let limit = list
            .command_nodes()
            .find(|n| n.name == "flag" && n.first.as_deref() == Some("--limit <n>"))
            .unwrap();
        assert_eq!(limit.value_type(), Some("int"));
        let out = list
            .command_nodes()
            .find(|n| n.name == "output" && n.first.as_deref() == Some("text"))
            .unwrap();
        assert_eq!(out.value_type(), Some("list<string>"));
        assert_eq!(out.decode.as_deref(), Some("lines"));

        let status = &read.nested[&crate::CommandPath::root().child("status")];
        let root_arg = status
            .command_nodes()
            .find(|n| n.name == "arg" && n.first.as_deref() == Some("<root>"))
            .unwrap();
        assert_eq!(root_arg.value_type(), Some("path"));
        let status_out = status
            .command_nodes()
            .find(|n| n.name == "output" && n.first.as_deref() == Some("json"))
            .unwrap();
        assert_eq!(status_out.value_type(), Some("record<ok: bool>"));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cyclic_includes_fail_cleanly_while_diamond_includes_preserve_annotations() {
        let dir = dir_of("include-cycle-diamond");
        let a = dir.join("a.kdl");
        let b = dir.join("b.kdl");
        let cyc_script = dir.join("cyc.nu");
        fs::write(&a, "include file=\"b.kdl\"\n").unwrap();
        fs::write(&b, "include file=\"a.kdl\"\n").unwrap();
        fs::write(
            &cyc_script,
            "#!/usr/bin/env nus\n#USAGE include file=\"a.kdl\"\n",
        )
        .unwrap();
        let err = read_header(&cyc_script).unwrap_err();
        assert!(err.message.contains("cyclic include"), "{err}");

        // Legitimate diamond include (`root` -> `left`/`right` -> `common`) succeeds on both branches.
        let common = dir.join("common.kdl");
        let left = dir.join("left.kdl");
        let right = dir.join("right.kdl");
        let diamond_script = dir.join("diamond.nu");
        fs::write(&common, "flag (int)\"--limit <n>\"\n").unwrap();
        fs::write(
            &left,
            "cmd \"left\" {\n    include file=\"common.kdl\"\n}\n",
        )
        .unwrap();
        fs::write(
            &right,
            "cmd \"right\" {\n    include file=\"common.kdl\"\n}\n",
        )
        .unwrap();
        fs::write(
            &diamond_script,
            "#!/usr/bin/env nus\n#USAGE include file=\"left.kdl\"\n#USAGE include file=\"right.kdl\"\n",
        )
        .unwrap();
        let read = read_header(&diamond_script).unwrap();
        for branch in ["left", "right"] {
            let hdr = &read.nested[&crate::CommandPath::root().child(branch)];
            let flag = hdr
                .command_nodes()
                .rfind(|n| n.name == "flag" && n.first.as_deref() == Some("--limit <n>"))
                .unwrap();
            assert_eq!(flag.value_type(), Some("int"), "{branch}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn included_relative_schema_path_serializes_and_resolves() {
        let dir = dir_of("included-rel-schema");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            sub.join("item.schema.json"),
            r#"{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}"#,
        )
        .unwrap();
        fs::write(
            sub.join("shared.kdl"),
            "output \"json\" framing=\"json\" default=#true {\n    schema file=\"item.schema.json\"\n}\n",
        )
        .unwrap();
        let script = dir.join("tool.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE include file=\"sub/shared.kdl\"\n",
        )
        .unwrap();
        let read = read_header(&script).unwrap();
        let out = read
            .spec
            .outputs
            .iter()
            .chain(&read.cmd.outputs)
            .find(|o| o.name == "json")
            .expect("json output");
        assert!(
            out.schema
                .as_deref()
                .is_some_and(|s| s.contains("\"integer\"")),
            "expected resolved schema from sub/item.schema.json, got: {:?}",
            out.schema
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
