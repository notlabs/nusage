use std::collections::{BTreeMap, BTreeSet};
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
    /// Iterate the command's own nodes followed by nodes expanded from `include` and `#MISE extends`.
    pub fn all_nodes(&self) -> impl Iterator<Item = &HeaderNode> {
        self.nodes
            .iter()
            .chain(&self.extra_nodes)
            .flat_map(|node| std::iter::once(node).chain(&node.members))
    }

    /// Find the `flag` [`HeaderNode`] declaring `flag` across all nodes in two passes.
    ///
    /// 1. Exact canonical `flag.name` match (`HeaderNode::matches_flag_name`).
    /// 2. Unambiguous `--long` alias match (`HeaderNode::matches_flag_long_alias`, returning `None` when multiple flags share an alias).
    pub fn find_flag_node(&self, flag: &usage::SpecFlag) -> Option<&HeaderNode> {
        select_flag_node(self.all_nodes(), flag)
    }

    /// Find the `flag` [`HeaderNode`] declaring `flag` scoped strictly to clause members (`is_clause = true`) or top-level nodes (`is_clause = false`), using the same two-pass canonical-name then unambiguous-long-alias matching as [`Header::find_flag_node`].
    pub fn find_scoped_flag_node(
        &self,
        flag: &usage::SpecFlag,
        is_clause: bool,
    ) -> Option<&HeaderNode> {
        if is_clause {
            select_flag_node(
                self.nodes
                    .iter()
                    .chain(&self.extra_nodes)
                    .filter(|node| node.name == "clause")
                    .flat_map(|node| &node.members),
                flag,
            )
        } else {
            select_flag_node(self.nodes.iter().chain(&self.extra_nodes), flag)
        }
    }
}

/// Select the `flag` [`HeaderNode`] declaring `flag` with two-pass precedence.
///
/// 1. Exact canonical `flag.name` match only.
/// 2. Fallback `--long` alias match only when Pass 1 finds zero matches and the alias identifies a single unambiguous declaration.
fn select_flag_node<'a>(
    nodes: impl IntoIterator<Item = &'a HeaderNode>,
    flag: &usage::SpecFlag,
) -> Option<&'a HeaderNode> {
    let mut alias_match: Option<&'a HeaderNode> = None;
    let mut alias_ambiguous = false;
    for node in nodes {
        if node.matches_flag_name(flag) {
            return Some(node);
        }
        if !alias_ambiguous && node.matches_flag_long_alias(flag) {
            if alias_match.is_some() {
                alias_ambiguous = true;
                alias_match = None;
            } else {
                alias_match = Some(node);
            }
        }
    }
    alias_match
}

/// Canonical Usage identity parsed from a complete `arg` or `flag` KDL node (including child nodes such as `value_names`, `sigil`, and `alias`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum NodeIdentity {
    Arg { name: String },
    Flag { name: String, long: Vec<String> },
}

fn parse_node_identity(name: &str, text: &str) -> Option<NodeIdentity> {
    match name {
        "arg" => {
            let spec = text.parse::<usage::Spec>().ok()?;
            let arg = spec.cmd.args.into_iter().next()?;
            Some(NodeIdentity::Arg { name: arg.name })
        }
        "flag" => {
            let spec = text.parse::<usage::Spec>().ok()?;
            let flag = spec.cmd.flags.into_iter().next()?;
            Some(NodeIdentity::Flag {
                name: flag.name,
                long: flag.long,
            })
        }
        _ => None,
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
    /// Canonical Usage identity parsed from the complete KDL node text.
    identity: Option<NodeIdentity>,
}

impl HeaderNode {
    /// The annotation that types this node's value: a flag's nested `arg` wins over the flag itself, so both `flag (int)"--n <n>"` and `flag "--n" { arg (int)"<n>" }` work.
    pub fn value_type(&self) -> Option<&str> {
        self.nested_arg_ty.as_deref().or(self.ty.as_deref())
    }

    /// Canonical Usage flag name parsed from this `flag` node, when available.
    pub fn canonical_flag_name(&self) -> Option<&str> {
        match &self.identity {
            Some(NodeIdentity::Flag { name, .. }) => Some(name.as_str()),
            _ => None,
        }
    }

    /// Whether this `flag` header node matches `flag` by exact canonical `flag.name`.
    pub fn matches_flag_name(&self, flag: &usage::SpecFlag) -> bool {
        if self.name != "flag" {
            return false;
        }
        if let Some(name) = self.canonical_flag_name() {
            return name == flag.name;
        }
        let Some(first) = self.first.as_deref() else {
            return false;
        };
        first
            .parse::<usage::SpecFlag>()
            .is_ok_and(|decl| decl.name == flag.name)
    }

    /// Whether this `flag` header node shares a `--long` alias with `flag`.
    ///
    /// Never matches two distinct flags solely because they share a `-s` short alias (e.g. `-p --port` vs `-p --path`).
    pub fn matches_flag_long_alias(&self, flag: &usage::SpecFlag) -> bool {
        if self.name != "flag" || flag.long.is_empty() {
            return false;
        }
        if let Some(NodeIdentity::Flag { long, .. }) = &self.identity {
            return long
                .iter()
                .any(|alias| flag.long.iter().any(|candidate| candidate == alias));
        }
        let Some(first) = self.first.as_deref() else {
            return false;
        };
        let Ok(decl) = first.parse::<usage::SpecFlag>() else {
            return false;
        };
        decl.long
            .iter()
            .any(|long| flag.long.iter().any(|candidate| candidate == long))
    }

    /// Whether this `arg` header node declares `arg`, matching by canonical [`usage::SpecArg`] identity.
    pub fn matches_arg(&self, arg: &usage::SpecArg) -> bool {
        if self.name != "arg" {
            return false;
        }
        if let Some(NodeIdentity::Arg { name }) = &self.identity {
            return name == &arg.name;
        }
        let Some(first) = self.first.as_deref() else {
            return false;
        };
        let Ok(decl) = first.parse::<usage::SpecArg>() else {
            return false;
        };
        let name = arg
            .sigil
            .as_deref()
            .and_then(|sigil| decl.name.strip_prefix(sigil))
            .unwrap_or(&decl.name);
        name == arg.name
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
        if let Some(rest) = nusage_header_line(line) {
            if seen_usage {
                seen_nusage_after_usage = true;
            }
            lines.push((index + 1, rest.trim().to_string()));
        } else if header_line(line).is_some() {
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

fn is_nusage_extension_node(name: &str) -> bool {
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
        return Err(Diagnostic::new(
            path,
            format!(
                "`#NUSAGE` only accepts nusage extension nodes (`{}`, `{}`, `{}`, `{}`); declare `{name}` in `#USAGE`",
                crate::input::NODE,
                crate::errors::NODE,
                crate::effect::NODE,
                crate::require::NODE,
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

/// The header lines of a script, each with its 1-based line number, as usage reads them: a shebang first, then `#USAGE` lines, blank comment lines allowed between them, stopping at the first other line.
/// Another tool's directives belong before the first `#USAGE` line, where usage passes over them too.
fn extract<'a>(path: &Path, source: &'a str) -> Result<Vec<(usize, &'a str)>, Diagnostic> {
    if !source.starts_with("#!") {
        return Err(Diagnostic::new(
            path,
            "a script's usage header is only read after a shebang line; add `#!/usr/bin/env nus`",
        )
        .at_line(1));
    }
    let mut lines = Vec::new();
    let mut started = false;
    for (index, line) in source.lines().enumerate() {
        if let Some(rest) = header_line(line) {
            started = true;
            lines.push((index + 1, rest.trim()));
        } else if started {
            if blank_comment(line) {
                continue;
            }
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
    let name = node.name().value().to_string();
    let text = source[start..end].trim().to_string();
    let identity = parse_node_identity(&name, &text);
    HeaderNode {
        members: if name == "clause" {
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
        name,
        text,
        first: string_arg(node, 0),
        ty: first_arg_ty(node),
        nested_arg_ty: nested_arg_ty(node),
        decode: decode_of(node),
        line: line_of(start),
        identity,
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
    // Plain Nu modules are discovered through `use`. Only scripts declare
    // commands by their filename. Still diagnose a misplaced Usage header.
    if !source.starts_with("#!")
        && !source
            .lines()
            .any(|line| header_line(line).is_some() || nusage_header_line(line).is_some())
        && sidecar(path, texts).is_none()
    {
        return Ok(None);
    }
    read_source(path, Some(name), texts, context, source, true).map(Some)
}

/// Read the script's own declared `#USAGE output (<type>)` annotation directly without resolving `#MISE extends`.
/// Prefers the output marked `default=#true` when multiple outputs are declared.
pub fn own_output_type(path: &Path) -> Option<String> {
    let source = fs::read_to_string(path).ok()?;
    let lines = extract(path, &source).ok()?;
    let mut kdl = String::new();
    for (_, text) in lines {
        kdl.push_str(text);
        kdl.push('\n');
    }
    let doc: KdlDocument = kdl.parse().ok()?;
    let mut fallback = None;
    for node in doc.nodes() {
        if node.name().value() == "output"
            && let Some(ty) = node
                .entries()
                .iter()
                .find(|e| e.name().is_none())
                .and_then(|e| e.ty())
        {
            let is_default = node
                .get("default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_default {
                return Some(ty.value().to_string());
            }
            if node.get("select").is_none() && fallback.is_none() {
                fallback = Some(ty.value().to_string());
            }
        }
    }
    fallback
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
    let mut mise_toml = String::new();
    let mut extends_line = None;
    for (idx, line) in source.lines().enumerate().skip(1) {
        let trimmed = line.trim();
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
    toml::from_str::<toml::Value>(&mise_toml)
        .ok()
        .and_then(|v| {
            v.get("extends")
                .and_then(|e| e.as_str())
                .map(|name| (name.to_string(), extends_line.unwrap_or(2)))
        })
}

/// Expand `include file="..."` nodes recursively to collect `HeaderNode`s (preserving KDL type annotations) and, when `inline_kdl` is true, produce self-contained KDL whose relative includes have already been resolved.
pub(crate) fn expand_included_nodes(
    doc: &KdlDocument,
    base_dir: &Path,
    texts: &Texts,
    visited: &mut BTreeSet<PathBuf>,
    extra: &mut Vec<HeaderNode>,
) {
    for node in doc.nodes() {
        if node.name().value() != "include" {
            continue;
        }
        let Some(file) = node
            .entries()
            .iter()
            .find(|e| e.name().is_some_and(|n| n.value() == "file"))
            .and_then(|e| e.value().as_string())
        else {
            continue;
        };
        let target = {
            let p = Path::new(file);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                base_dir.join(p)
            };
            std::path::absolute(&joined).unwrap_or(joined)
        };
        if !visited.insert(target.clone()) {
            continue;
        }
        let text = match texts.get(&target) {
            Some(t) => t.clone(),
            None => match fs::read_to_string(&target) {
                Ok(t) => t,
                Err(_) => continue,
            },
        };
        let Ok(inc_doc) = text.parse::<KdlDocument>() else {
            continue;
        };
        let line_of = |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1;
        for inc_node in inc_doc.nodes() {
            if inc_node.name().value() != "include" {
                extra.push(header_node(inc_node, &text, line_of));
            }
        }
        let inc_dir = target.parent().unwrap_or(base_dir);
        expand_included_nodes(&inc_doc, inc_dir, texts, visited, extra);
    }
}

/// Inline relative `include file="..."` inside a template's KDL against `template_dir` so `usage` resolves them cleanly when the template KDL is prepended to a script in another directory.
fn inline_template_includes(
    kdl: &str,
    template_dir: &Path,
    texts: &Texts,
    visited: &mut BTreeSet<PathBuf>,
) -> String {
    let Ok(doc) = kdl.parse::<KdlDocument>() else {
        return kdl.to_string();
    };
    let mut out = String::new();
    for node in doc.nodes() {
        let span = node.span();
        let text = kdl[span.offset()..span.offset() + span.len()].trim();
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
                template_dir.join(p)
            };
            let target = std::path::absolute(&joined).unwrap_or(joined);
            if visited.insert(target.clone()) {
                let inc_text = texts
                    .get(&target)
                    .cloned()
                    .or_else(|| fs::read_to_string(&target).ok());
                if let Some(inc_text) = inc_text {
                    let inc_dir = target.parent().unwrap_or(template_dir);
                    out.push_str(&inline_template_includes(
                        &inc_text, inc_dir, texts, visited,
                    ));
                    out.push('\n');
                    continue;
                }
            }
        }
        out.push_str(text);
        out.push('\n');
    }
    out
}

pub(crate) fn script_text(path: &Path, texts: &Texts) -> Result<String, Diagnostic> {
    match texts.get(path) {
        Some(text) => Ok(text.clone()),
        None => fs::read_to_string(path)
            .map_err(|err| Diagnostic::new(path, format!("cannot read: {err}"))),
    }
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
        false,
    )
}

pub(crate) fn declaration_header(
    path: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<ScriptHeader, Diagnostic> {
    read_source(path, None, texts, context, script_text(path, texts)?, true)
}

fn read_source(
    path: &Path,
    subcommand: Option<&str>,
    texts: &Texts,
    context: Option<&SpecContext>,
    source: String,
    allow_missing: bool,
) -> Result<ScriptHeader, Diagnostic> {
    let header = extract(path, &source)?;
    let nusage_lines = extract_nusage_lines(path, &source)?;
    // As usage reads a script: the hidden spec beside it when there is one, in place of its
    // header, else its header. Either is read with its own path, which a relative `include`
    // is relative to.
    let used_sidecar = sidecar(path, texts);
    let (spec_path_ref, spec_source, lines) = match &used_sidecar {
        Some((file, text)) => {
            let lines = text
                .lines()
                .enumerate()
                .map(|(index, line)| (index + 1, line))
                .collect();
            (file.as_path(), text.as_str(), lines)
        }
        None => (path, source.as_str(), header),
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

    let mut extra_nodes = Vec::new();
    let mut visited = BTreeSet::new();
    if let Ok(abs) = std::path::absolute(spec_path_ref) {
        visited.insert(abs);
    }
    let spec_dir = spec_path_ref.parent().unwrap_or(Path::new("."));
    expand_included_nodes(&own_doc, spec_dir, texts, &mut visited, &mut extra_nodes);

    // If the script has `#MISE extends="<template>"`, require explicitly supplied template facts
    // instead of privately discovering Mise workspaces or silently dropping the inherited contract.
    let mut kdl = String::new();
    let mut missing_template = None;
    let extends = script_mise_extends(&source);
    if allow_missing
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
        let mut tpl_visited = BTreeSet::new();
        let tpl_dir = template.source_dir.as_deref().unwrap_or(spec_dir);
        let inlined = inline_template_includes(&template.usage, tpl_dir, texts, &mut tpl_visited);
        if let Ok(tpl_doc) = inlined.parse::<KdlDocument>() {
            let tpl_line_of =
                |offset: usize| inlined[..offset.min(inlined.len())].matches('\n').count() + 1;
            for node in tpl_doc.nodes() {
                if node.name().value() != "include" {
                    extra_nodes.push(header_node(node, &inlined, tpl_line_of));
                }
            }
        }
        kdl.push_str(&inlined);
        if !kdl.ends_with('\n') {
            kdl.push('\n');
        }
    }
    // Inline relative `include`s in the KDL fed to `usage` so flags declared before `include`
    // (including flags inherited via `#MISE extends`) are never overwritten by `usage-lib`'s include merge,
    // while `header.nodes` keeps the verbatim `include` directives.
    let mut own_visited = BTreeSet::new();
    if let Ok(abs) = std::path::absolute(spec_path_ref) {
        own_visited.insert(abs);
    }
    let inlined_own = inline_template_includes(&own_kdl, spec_dir, texts, &mut own_visited);
    kdl.push_str(&inlined_own);

    let mut merged_doc: KdlDocument = kdl.parse().map_err(|err| {
        Diagnostic::new(spec_path_ref, format!("header is not valid KDL: {err}"))
            .at_line(first_line)
    })?;
    let output_args = crate::args::lift(&mut merged_doc, spec_path_ref)?;
    let mut effects = crate::effect::lift(&mut merged_doc, spec_path_ref)?;
    let mut inputs = crate::input::lift(&mut merged_doc, spec_path_ref, &[])?;
    let mut requirements = crate::require::lift(&mut merged_doc, spec_path_ref)?;
    let mut errors = crate::errors::lift(&mut merged_doc, spec_path_ref, &[])?;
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
        let n_effects = crate::effect::lift(&mut nusage_doc, path)?;
        let n_inputs = crate::input::lift(&mut nusage_doc, path, &[])?;
        let n_requirements = crate::require::lift(&mut nusage_doc, path)?;
        let n_errors = crate::errors::lift(&mut nusage_doc, path, &[])?;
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
    let mut nested = BTreeMap::new();
    crate::tree::collect_cmd_headers(
        own_doc.nodes(),
        &crate::CommandPath::root(),
        &cmd,
        spec_path_ref,
        &own_kdl,
        &line_of,
        &mut nested,
    )?;
    let byte_of = |offset| location(offset).1;
    crate::tree::set_command_spans(
        own_doc.nodes(),
        &crate::CommandPath::root(),
        &byte_of,
        &mut nested,
    );
    Ok(ScriptHeader {
        missing_template,
        header: Header {
            path: spec_path_ref.to_path_buf(),
            declaration_span: None,
            alias_spans: crate::tree::alias_spans(own_doc.nodes(), &byte_of),
            nodes,
            extra_nodes,
            about,
            about_long,
        },
        kdl: usage_kdl,
        spec,
        cmd,
        nested,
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
    fn header_node_matches_arg_uses_canonical_usage_spec_arg_identity() {
        let parse_single = |kdl: &str| {
            let doc: KdlDocument = kdl.parse().unwrap();
            let node = doc.nodes().first().unwrap();
            header_node(node, kdl, |_| 1)
        };

        let arg = usage::SpecArg::builder().name("limit").var(true).build();
        for spelling in [
            "[limit]...",
            "[limit...]",
            "<limit...>",
            "<limit>...",
            "[limit]…",
            "<limit>…",
            "[limit…]",
            "<limit…>",
            "[-- limit...]",
            "-- [limit...]",
        ] {
            let node = parse_single(&format!("arg (int)\"{spelling}\""));
            assert!(
                node.matches_arg(&arg),
                "expected `{spelling}` to match `limit`"
            );
        }

        let sigil_spec: usage::Spec = r#"arg (int)"[@rev]" sigil="@""#.parse().unwrap();
        let sigil_node = parse_single(r#"arg (int)"[@rev]" sigil="@""#);
        assert!(sigil_node.matches_arg(&sigil_spec.cmd.args[0]));

        // Single and multiple `value_names` override Usage's canonical `arg.name`.
        for (label, kdl, expected_name) in [
            (
                "single-value-name",
                r#"arg (int)"<limit>" { value_names "COUNT" }"#,
                "COUNT",
            ),
            (
                "multiple-value-names",
                r#"arg (int)"<pair>" { value_names "FROM" "TO" }"#,
                "FROM",
            ),
            (
                "sigil-prop-and-value-names",
                r#"arg (int)"[@rev]" sigil="@" { value_names "REV" }"#,
                "REV",
            ),
            (
                "sigil-child-and-value-names",
                r#"arg (int)"[@rev]" { sigil "@"; value_names "REV" }"#,
                "REV",
            ),
        ] {
            let spec: usage::Spec = kdl.parse().unwrap();
            let parsed_arg = &spec.cmd.args[0];
            assert_eq!(parsed_arg.name, expected_name, "{label}");
            let node = parse_single(kdl);
            assert!(
                node.matches_arg(parsed_arg),
                "{label}: expected full KDL node `{kdl}` to match canonical arg `{}`",
                parsed_arg.name
            );
            assert_eq!(node.value_type(), Some("int"), "{label}");
        }

        // Flag matching runs in two distinct passes: exact canonical `flag.name` first, then
        // unambiguous `--long` alias fallback. Distinct flags sharing a long alias or `-s` short
        // alias never cross-match.
        let alias_kdl = r#"flag (int)"-p --port <n>" { alias "--listen-port" }"#;
        let alias_spec: usage::Spec = alias_kdl.parse().unwrap();
        let alias_node = parse_single(alias_kdl);
        assert_eq!(alias_node.canonical_flag_name(), Some("port"));
        assert!(alias_node.matches_flag_name(&alias_spec.cmd.flags[0]));
        let alt_long = usage::SpecFlag::builder().long("listen-port").build();
        assert!(!alias_node.matches_flag_name(&alt_long));
        assert!(alias_node.matches_flag_long_alias(&alt_long));
        let same_short_other_long = usage::SpecFlag::builder().short('p').long("path").build();
        assert!(!alias_node.matches_flag_name(&same_short_other_long));
        assert!(!alias_node.matches_flag_long_alias(&same_short_other_long));

        let shared_kdl = r#"
flag (string)"--left <x>" { alias "--value" }
flag (int)"--right <x>" { alias "--value" }
"#;
        let shared_spec: usage::Spec = shared_kdl.parse().unwrap();
        let shared_doc: KdlDocument = shared_kdl.parse().unwrap();
        let shared_header = Header {
            path: PathBuf::from("shared.usage.kdl"),
            declaration_span: None,
            alias_spans: Vec::new(),
            nodes: shared_doc
                .nodes()
                .iter()
                .map(|node| header_node(node, shared_kdl, |_| 1))
                .collect(),
            extra_nodes: Vec::new(),
            about: None,
            about_long: None,
        };
        let left = shared_spec
            .cmd
            .flags
            .iter()
            .find(|f| f.name == "left")
            .unwrap();
        let right = shared_spec
            .cmd
            .flags
            .iter()
            .find(|f| f.name == "right")
            .unwrap();
        assert_eq!(
            shared_header
                .find_flag_node(left)
                .and_then(HeaderNode::value_type),
            Some("string")
        );
        assert_eq!(
            shared_header
                .find_flag_node(right)
                .and_then(HeaderNode::value_type),
            Some("int")
        );
        // An ambiguous long-alias-only lookup returns None rather than selecting the first flag.
        let ambiguous = usage::SpecFlag::builder().long("value").build();
        assert_eq!(shared_header.find_flag_node(&ambiguous), None);
        // An unambiguous long-alias-only lookup falls back cleanly when Pass 1 finds no exact match.
        let single_header = Header {
            nodes: vec![alias_node],
            ..shared_header
        };
        assert_eq!(
            single_header
                .find_flag_node(&alt_long)
                .and_then(HeaderNode::value_type),
            Some("int")
        );
    }
}
