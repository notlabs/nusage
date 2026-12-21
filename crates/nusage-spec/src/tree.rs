use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use usage::SpecCommand;
use usage::kdl::{KdlDocument, KdlEntry, KdlNode};

use crate::args::OutputArgs;
use crate::effect::{CommandEffects, EffectSpec};
use crate::errors::{CommandErrors, ErrorSpec};
use crate::header::{
    declaration_header, header_node, read_subcommand_header_in, script_text, strip_decodes,
};
use crate::input::{CommandInputs, InputSpec};
use crate::mise::SpecContext;
use crate::require::{CommandRequirements, RequirementSpec};
use crate::{Diagnostic, Header, Texts};

/// A command's place in the tree: subcommand names outermost first, empty at the root.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, serde::Serialize)]
pub struct CommandPath(pub Vec<String>);

impl CommandPath {
    pub fn root() -> Self {
        Self(Vec::new())
    }

    pub fn child(&self, name: &str) -> Self {
        let mut words = self.0.clone();
        words.push(name.to_string());
        Self(words)
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub fn words(&self) -> &[String] {
        &self.0
    }
}

impl fmt::Display for CommandPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(" "))
    }
}

/// A `choices run="./x.nu"` that names a script in the tree: that script's command supplies the completions for the parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    /// The command whose parameter is completed.
    pub consumer: CommandPath,
    /// A flag and a positional may share the same Usage name.
    pub kind: ProviderKind,
    /// The usage name of the arg or flag.
    pub param: String,
    /// The command that provides the values.
    pub provider: CommandPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderKind {
    Arg,
    Flag,
}

impl Provider {
    /// Identify a parameter at its declaration, before inheritance or routing.
    pub fn key(&self) -> (&CommandPath, ProviderKind, &str) {
        (&self.consumer, self.kind, &self.param)
    }
}

/// What runs when a command is called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Scripts: each command's body is a file.
    Scripts {
        bodies: BTreeMap<CommandPath, PathBuf>,
        /// Files that declare static subcommands, with the editor's text when available.
        modules: BTreeMap<CommandPath, String>,
    },
    /// A binary described by a spec file; Nushell runs it from `PATH`.
    Binary,
}

/// A script, a tree of scripts, or a spec file, as one usage spec plus what the spec cannot hold.
#[derive(Debug, Clone)]
pub struct Assembled {
    /// Requirements not available when reading local declarations.
    pub unresolved: Vec<Dependency>,
    /// The whole command tree. A valid usage spec, so every usage tool can read it.
    pub spec: usage::Spec,
    pub source: Source,
    /// Each command's declaration, for its node text and annotations.
    pub headers: BTreeMap<CommandPath, Header>,
    /// Command paths that declared a `mount`, retained even after supplied mount outputs clear `SpecCommand::mounts`.
    pub declared_mounts: BTreeSet<CommandPath>,
    /// Completion providers resolved to commands in the tree.
    pub providers: Vec<Provider>,
    /// The words that ask for an output where usage's `select` cannot say them: each `nusage-args`, by the command whose `output` declared it.
    pub output_args: OutputArgs,
    /// Static effect & external-authority metadata declared via `nusage-effect`, by command path.
    pub effects: CommandEffects,
    /// Declared capability requirements lifted from `nusage-require`, by command path.
    pub requirements: CommandRequirements,
    /// Declared typed pipeline inputs lifted from `nusage-input`, by command path.
    pub inputs: CommandInputs,
    /// Declared expected failure variants lifted from `nusage-error`, by command path.
    pub errors: CommandErrors,
    /// The HTTP mapping, when the spec describes an HTTP service: what each command's call sends.
    pub http: Option<crate::http::Http>,
    /// A non-HTTP protocol mapping (GraphQL, OpenRPC/JSON-RPC/ACP, MCP, gRPC/Protobuf).
    pub protocol: Option<crate::protocol::Protocol>,
}

/// A fact needed at a particular command, before any provider is invoked.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Dependency {
    pub command: CommandPath,
    pub file: PathBuf,
    pub line: Option<usize>,
    pub kind: DependencyKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    Mount,
    Template,
    TaskType,
}

impl Dependency {
    pub fn diagnostic(&self) -> Diagnostic {
        let kind = match self.kind {
            DependencyKind::Template => "#MISE extends template",
            DependencyKind::Mount => "mount",
            DependencyKind::TaskType => "task type",
        };
        let owner = if self.command.is_root() {
            "<root>".to_owned()
        } else {
            self.command.to_string()
        };
        let mut diagnostic = Diagnostic::new(
            &self.file,
            format!("unresolved {kind} `{}` for `{owner}`", self.name),
        );
        if let Some(line) = self.line {
            diagnostic = diagnostic.at_line(line);
        }
        diagnostic
    }
}

impl Assembled {
    /// Attach declaration sites to host metadata already parsed by Usage without serializing to KDL or reading includes again.
    pub fn from_resolved_spec(path: &Path, spec: usage::Spec) -> Self {
        let root = CommandPath::root();
        let mut headers = BTreeMap::new();
        headers.insert(
            root.clone(),
            Header {
                path: path.to_owned(),
                declaration_span: None,
                alias_spans: Vec::new(),
                nodes: Vec::new(),
                extra_nodes: Vec::new(),
                about: spec.about.clone(),
                about_long: spec.about_long.clone(),
            },
        );
        fill_headers(&spec.cmd, &root, path, &mut headers);
        let mut declared_mounts = BTreeSet::new();
        collect_mounted_paths(&spec.cmd, &root, &mut declared_mounts);
        Self {
            spec,
            source: Source::Binary,
            headers,
            declared_mounts,
            unresolved: Vec::new(),
            providers: Vec::new(),
            output_args: OutputArgs::new(),
            effects: CommandEffects::new(),
            requirements: CommandRequirements::new(),
            inputs: CommandInputs::new(),
            errors: CommandErrors::new(),
            http: None,
            protocol: None,
        }
    }

    /// Usage can still select the parent with `--` when a default is set.
    /// An external subcommand also executes in the parent.
    pub fn is_group(&self, path: &CommandPath) -> bool {
        matches!(self.source, Source::Scripts { .. })
            && command_at(&self.spec.cmd, path).is_some_and(|cmd| {
                cmd.subcommand_required && !cmd.subcommands.is_empty() && !cmd.external_subcommand
            })
    }

    /// The script that is the command's body, when the source is scripts.
    pub fn body(&self, path: &CommandPath) -> Option<&Path> {
        match &self.source {
            Source::Scripts { bodies, .. } => bodies.get(path).map(PathBuf::as_path),
            Source::Binary => None,
        }
    }

    /// The words that ask the command at `path` for its output `name`: the `nusage-args` of the nearest command declaring them, the command's own or an ancestor's, as an output a command declares is every command's under it.
    pub fn output_args(&self, path: &CommandPath, name: &str) -> Option<&[String]> {
        let mut words = path.words().to_vec();
        loop {
            if let Some(found) = self
                .output_args
                .get(&CommandPath(words.clone()))
                .and_then(|outputs| outputs.get(name))
            {
                return Some(found);
            }
            words.pop()?;
        }
    }

    /// Effective `nusage-effect` for `path`: inherits from the nearest ancestor declaring one, falling back to the HTTP mapping's request method when this spec describes an HTTP service.
    pub fn effect(&self, path: &CommandPath) -> Option<EffectSpec> {
        let mut words = path.words().to_vec();
        loop {
            if let Some(found) = self.effects.get(&CommandPath(words.clone())) {
                return Some(found.clone());
            }
            if words.is_empty() {
                break;
            }
            words.pop();
        }
        if let Some(effect) = self
            .http
            .as_ref()
            .and_then(|http| http.commands.get(path))
            .map(|req| EffectSpec::from_http_method(&req.method))
        {
            return Some(effect);
        }
        self.protocol.as_ref().and_then(|proto| proto.effect(path))
    }

    /// Effective `nusage-error` variants for `path`, resolving ancestor inheritance, overrides, and `hide=#true` suppressions.
    pub fn errors(&self, path: &CommandPath) -> Result<Vec<ErrorSpec>, Diagnostic> {
        let file = self
            .headers
            .get(path)
            .or_else(|| self.headers.get(&CommandPath::root()))
            .map(|h| h.path.as_path())
            .unwrap_or_else(|| Path::new("<spec>"));
        crate::errors::effective_errors(&self.errors, path, file)
    }

    /// Effective `nusage-input` contract for `path`, inheriting from ancestors unless hidden.
    pub fn input(&self, path: &CommandPath) -> Option<InputSpec> {
        crate::input::effective_input(&self.inputs, path)
    }

    /// Effective `nusage-require` capability requirements for `path`, resolving ancestor inheritance, overrides, and `hide=#true` suppressions.
    pub fn requirements(&self, path: &CommandPath) -> Vec<RequirementSpec> {
        crate::require::effective_requirements(&self.requirements, path)
    }
}

/// Assemble a single script, a directory whose `mod.nu` is the root and whose files and subdirectories (each with its own `mod.nu`) are its subcommands, or a `.kdl` spec file describing a binary.
pub fn assemble(source: &Path) -> Result<Assembled, Diagnostic> {
    assemble_with(source, &[])
}

/// [`assemble`], with overlays merged onto a spec file before usage reads it: each is a usage KDL document merged onto the spec's node by node: a node with the same name and first argument as one of the spec's is merged into it, and any other is added.
/// Scripts take no overlay; their headers are their own.
pub fn assemble_with(source: &Path, overlays: &[PathBuf]) -> Result<Assembled, Diagnostic> {
    assemble_from(source, overlays, &Texts::new(), None)
}

/// [`assemble`] for a script or script tree with explicitly supplied host facts (`SpecContext`).
pub fn assemble_with_context(
    source: &Path,
    context: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    assemble_from(source, &[], &Texts::new(), context)
}

/// [`assemble_with`], for a spec file that describes a service rather than a binary: the HTTP mapping at `http`, `<name>.http.kdl` as `openapi-usage` writes it beside the spec, says what each command's call sends.
/// See [`crate::http`].
pub fn assemble_http(
    source: &Path,
    overlays: &[PathBuf],
    http: &Path,
) -> Result<Assembled, Diagnostic> {
    let mut assembled = read_tree(source, overlays, &Texts::new(), None)?;
    if !matches!(assembled.source, Source::Binary) {
        return Err(Diagnostic::new(
            http,
            "an HTTP mapping goes with a spec file; scripts have nothing to map",
        ));
    }
    assembled.http = Some(crate::http::read_http(http)?);
    Ok(assembled)
}

/// [`assemble_with`], with any protocol sidecar mapping (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.mcp.kdl`, or `.grpc.kdl`).
pub fn assemble_protocol(
    source: &Path,
    overlays: &[PathBuf],
    protocol_file: &Path,
) -> Result<Assembled, Diagnostic> {
    let mut assembled = read_tree(source, overlays, &Texts::new(), None)?;
    if !matches!(assembled.source, Source::Binary) {
        return Err(Diagnostic::new(
            protocol_file,
            "a protocol mapping goes with a spec file; scripts have nothing to map",
        ));
    }
    match crate::protocol::read_protocol(protocol_file)? {
        crate::protocol::Protocol::Http(http) => assembled.http = Some(http),
        other => assembled.protocol = Some(other),
    }
    Ok(assembled)
}

/// [`assemble`] for a script or a tree, reading each script from the text `texts` holds for it when it holds one: as an editor has the scripts, saved or not.
pub fn assemble_in(source: &Path, texts: &Texts) -> Result<Assembled, Diagnostic> {
    assemble_from(source, &[], texts, None)
}

/// [`assemble_in`], with explicitly supplied host facts (`SpecContext`).
pub fn assemble_in_with_context(
    source: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    assemble_from(source, &[], texts, context)
}

fn assemble_from(
    source: &Path,
    overlays: &[PathBuf],
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    read_tree(source, overlays, texts, context)?.resolve_live()
}

/// Read declarations and apply supplied facts without running any command.
pub fn declare_in(
    source: &Path,
    texts: &Texts,
    context: &SpecContext,
) -> Result<Assembled, Diagnostic> {
    declarations(source, texts, context, None)
}

/// Read the declarations for a record whose canonical command is already known.
pub fn declare_for_record(
    source: &Path,
    texts: &Texts,
    context: &SpecContext,
    command: &CommandPath,
) -> Result<Assembled, Diagnostic> {
    declarations(source, texts, context, Some(command))
}

fn declarations(
    source: &Path,
    texts: &Texts,
    context: &SpecContext,
    selected: Option<&CommandPath>,
) -> Result<Assembled, Diagnostic> {
    let mut out = read_tree(source, &[], texts, Some(context))?;
    if matches!(out.source, Source::Scripts { .. }) {
        out.apply_supplied(context, selected)?;
    }
    Ok(out)
}

fn read_tree(
    source: &Path,
    overlays: &[PathBuf],
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    if source.is_file() || texts.contains_key(source) {
        return if source.extension().and_then(|ext| ext.to_str()) == Some("kdl") {
            assemble_spec_text(source, script_text(source, texts)?, overlays)
        } else if let Some(overlay) = overlays.first() {
            Err(Diagnostic::new(
                overlay,
                "an overlay applies to a spec file; a script declares its own header",
            ))
        } else {
            assemble_single(source, texts, context)
        };
    }
    if let Some(overlay) = overlays.first() {
        return Err(Diagnostic::new(
            overlay,
            "an overlay applies to a spec file; scripts declare their own headers",
        ));
    }
    if !source.is_dir() {
        return Err(Diagnostic::new(source, "not a file or a directory"));
    }
    read_directory(source, texts, context, &BTreeSet::new())
}

/// Assemble a directory with a host-selected set of deferred script files.
/// Deferring a group's `mod.nu` defers the entire group.
/// The root and its declarations are always checked together.
pub fn assemble_directory(
    source: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
    deferred: &BTreeSet<PathBuf>,
) -> Result<Assembled, Diagnostic> {
    read_directory(source, texts, context, deferred)?.resolve_live()
}

fn read_directory(
    source: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
    deferred: &BTreeSet<PathBuf>,
) -> Result<Assembled, Diagnostic> {
    let mut bodies = BTreeMap::new();
    let mut headers = BTreeMap::new();
    let mut output_args = OutputArgs::new();
    let mut effects = CommandEffects::new();
    let mut requirements = CommandRequirements::new();
    let mut inputs = CommandInputs::new();
    let mut errors = CommandErrors::new();
    let root = CommandPath::root();
    let root_header = group_header(source, texts, context)?;
    let mut unresolved = Vec::new();
    note_template(&mut unresolved, &root, &source.join("mod.nu"), &root_header);
    let mut spec = root_header.spec.clone();
    if spec.name.is_empty() {
        let name = dir_name(source)?;
        spec.name = name.clone();
        spec.bin = name;
    }
    spec.cmd.name = spec.bin.clone();
    let mut lifted = LiftedScriptMeta {
        unresolved: &mut unresolved,
        deferred,
        bodies: &mut bodies,
        headers: &mut headers,
        output_args: &mut output_args,
        effects: &mut effects,
        requirements: &mut requirements,
        inputs: &mut inputs,
        errors: &mut errors,
    };
    children(source, &root, &mut spec.cmd, &mut lifted, texts, context)?;
    bodies.insert(root.clone(), source.join("mod.nu"));
    insert_nested(&root, &root_header.nested, &mut headers);
    insert_nested_output_args(&root, &root_header.output_args, &mut output_args);
    insert_nested_effects(&root, &root_header.effects, &mut effects);
    insert_nested_requirements(&root, &root_header.requirements, &mut requirements);
    insert_nested_inputs(&root, &root_header.inputs, &mut inputs);
    insert_nested_errors(&root, &root_header.errors, &mut errors);
    let file = root_header.header.path.clone();
    headers.insert(root.clone(), root_header.header);
    let source = script_source(&mut spec, bodies, texts)?;
    fill_headers(&spec.cmd, &root, &file, &mut headers);
    let mut declared_mounts = BTreeSet::new();
    collect_mounted_paths(&spec.cmd, &root, &mut declared_mounts);
    Ok(Assembled {
        unresolved,
        spec,
        source,
        headers,
        declared_mounts,
        providers: Vec::new(),
        output_args,
        effects,
        requirements,
        inputs,
        errors,
        http: None,
        protocol: None,
    })
}

fn assemble_single(
    path: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<Assembled, Diagnostic> {
    let script = declaration_header(path, texts, context)?;
    let mut spec = script.spec.clone();
    if spec.name.is_empty() {
        let stem = file_stem(path)?;
        spec.name = stem.clone();
        spec.bin = stem;
    }
    spec.cmd.name = spec.bin.clone();
    let file = script.header.path.clone();
    let root = CommandPath::root();
    let mut unresolved = Vec::new();
    note_template(&mut unresolved, &root, path, &script);
    let mut headers = BTreeMap::from([(root.clone(), script.header)]);
    insert_nested(&root, &script.nested, &mut headers);
    let bodies = BTreeMap::from([(root.clone(), path.to_path_buf())]);
    let source = script_source(&mut spec, bodies, texts)?;
    fill_headers(&spec.cmd, &root, &file, &mut headers);
    let mut declared_mounts = BTreeSet::new();
    collect_mounted_paths(&spec.cmd, &root, &mut declared_mounts);
    Ok(Assembled {
        unresolved,
        spec,
        source,
        headers,
        declared_mounts,
        providers: Vec::new(),
        output_args: script.output_args,
        effects: script.effects,
        requirements: script.requirements,
        inputs: script.inputs,
        errors: script.errors,
        http: None,
        protocol: None,
    })
}

/// [`assemble`] for a spec given as KDL text rather than a file: `name` stands for the file, `<name>.usage.kdl`, in diagnostics and as the spec's name when the text declares none.
/// For a spec a program carries in itself, as a plugin carries the spec of the CLI it stands for.
pub fn assemble_text(name: &str, kdl: &str) -> Result<Assembled, Diagnostic> {
    assemble_spec_text(
        Path::new(&format!("{name}.usage.kdl")),
        kdl.to_string(),
        &[],
    )
}

/// A spec file: the root's declaration is its top-level nodes, each `cmd` node is a command whose declaration is its children.
fn assemble_spec_text(
    path: &Path,
    text: String,
    overlays: &[PathBuf],
) -> Result<Assembled, Diagnostic> {
    let mut doc: KdlDocument = text
        .parse()
        .map_err(|err| Diagnostic::new(path, format!("not valid KDL: {err}")))?;
    // Overlay entries have spans in a different file. Only index declarations in this file.
    let base = (!overlays.is_empty()).then(|| doc.clone());
    for overlay in overlays {
        let overlay_text = fs::read_to_string(overlay)
            .map_err(|err| Diagnostic::new(overlay, format!("cannot read: {err}")))?;
        let overlay_doc: KdlDocument = overlay_text
            .parse()
            .map_err(|err| Diagnostic::new(overlay, format!("not valid KDL: {err}")))?;
        crate::overlay::merge(&mut doc, &overlay_doc);
    }
    let overlay_dirs: Vec<PathBuf> = overlays
        .iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    let output_args = crate::args::lift(&mut doc, path)?;
    let effects = crate::effect::lift(&mut doc, path)?;
    let requirements = crate::require::lift(&mut doc, path)?;
    let inputs = crate::input::lift(&mut doc, path, &overlay_dirs)?;
    let errors = crate::errors::lift(&mut doc, path, &overlay_dirs)?;
    // With overlays, or lifted nusage-* nodes taken out, the text usage reads is the document as
    // it now is, re-parsed so that node spans are its; a diagnostic's line then counts in that
    // document rather than the file.
    let original = base.as_ref().unwrap_or(&doc);
    let rendered_doc;
    let (text, doc) = if overlays.is_empty()
        && output_args.is_empty()
        && effects.is_empty()
        && requirements.is_empty()
        && inputs.is_empty()
        && errors.is_empty()
    {
        (text, &doc)
    } else {
        let merged = doc.to_string();
        rendered_doc = merged.parse::<KdlDocument>().map_err(|err| {
            Diagnostic::new(path, format!("the overlays merged into invalid KDL: {err}"))
        })?;
        (merged, &rendered_doc)
    };
    // An output's `nusage-decode` node is nusage's: usage reads the document without it, and the
    // declarations keep it. Only a document that had one is re-rendered, so a diagnostic's
    // line counts in the file as written otherwise.
    let mut for_usage = doc.clone();
    let usage_text = if strip_decodes(&mut for_usage) {
        for_usage.to_string()
    } else {
        text.clone()
    };
    let mut spec = usage::Spec::parse_str_with_path(&usage_text, path)
        .map_err(|err| Diagnostic::new(path, format!("usage rejects the spec: {err}")))?;
    if spec.name.is_empty() {
        let stem = file_stem(path)?.trim_end_matches(".usage").to_string();
        spec.name = stem.clone();
        spec.bin = stem;
    }
    spec.cmd.name = spec.bin.clone();
    spec.restamp();
    let line_of = |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1;
    let mut headers = BTreeMap::new();
    let root_nodes: Vec<_> = doc
        .nodes()
        .iter()
        .filter(|node| node.name().value() != "cmd")
        .map(|node| header_node(node, &text, line_of))
        .collect();
    let mut root_extra = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    if let Ok(abs) = std::path::absolute(path) {
        visited.insert(abs);
    }
    crate::header::expand_included_nodes(
        doc,
        path.parent().unwrap_or(Path::new(".")),
        &Texts::new(),
        &mut visited,
        &mut root_extra,
    );
    headers.insert(
        CommandPath::root(),
        Header {
            path: path.to_path_buf(),
            declaration_span: None,
            alias_spans: Vec::new(),
            nodes: root_nodes,
            extra_nodes: root_extra,
            about: spec.about.clone(),
            about_long: spec.about_long.clone(),
        },
    );
    collect_cmd_headers(
        doc.nodes(),
        &CommandPath::root(),
        &spec.cmd,
        path,
        &text,
        &line_of,
        &mut headers,
    )?;
    set_command_spans(original.nodes(), &CommandPath::root(), &|i| i, &mut headers);
    // A spec's `mount` runs the binary for the mounted commands; here they are unknown, and
    // the node rides along as an attribute like any other.
    fill_headers(&spec.cmd, &CommandPath::root(), path, &mut headers);
    let mut declared_mounts = BTreeSet::new();
    collect_mounted_paths(&spec.cmd, &CommandPath::root(), &mut declared_mounts);
    Ok(Assembled {
        unresolved: Vec::new(),
        spec,
        source: Source::Binary,
        headers,
        declared_mounts,
        providers: Vec::new(),
        output_args,
        effects,
        requirements,
        inputs,
        errors,
        http: None,
        protocol: None,
    })
}

/// Commands usage added that the source does not declare, from an `include`, get an empty declaration: usage's own help, no annotations and no attributes.
fn fill_headers(
    cmd: &SpecCommand,
    path: &CommandPath,
    file: &Path,
    headers: &mut BTreeMap<CommandPath, Header>,
) {
    for (name, sub) in &cmd.subcommands {
        let child = path.child(name);
        headers.entry(child.clone()).or_insert_with(|| Header {
            path: file.to_path_buf(),
            declaration_span: None,
            alias_spans: Vec::new(),
            nodes: Vec::new(),
            extra_nodes: Vec::new(),
            about: sub.help.clone(),
            about_long: sub.help_long.clone(),
        });
        fill_headers(sub, &child, file, headers);
    }
}

pub(crate) fn collect_cmd_headers(
    nodes: &[KdlNode],
    parent: &CommandPath,
    parent_cmd: &SpecCommand,
    path: &Path,
    text: &str,
    line_of: &impl Fn(usize) -> usize,
    headers: &mut BTreeMap<CommandPath, Header>,
) -> Result<(), Diagnostic> {
    for node in nodes.iter().filter(|node| node.name().value() == "cmd") {
        let name = node
            .get(0)
            .and_then(|value| value.as_string())
            .ok_or_else(|| {
                Diagnostic::new(path, "a `cmd` node needs a name")
                    .at_line(line_of(node.span().offset()))
            })?;
        let cmd_path = parent.child(name);
        let cmd = parent_cmd.subcommands.get(name).ok_or_else(|| {
            Diagnostic::new(path, format!("usage did not keep the command `{cmd_path}`"))
        })?;
        let children = node.children().map(|doc| doc.nodes()).unwrap_or(&[]);
        let own_nodes = children
            .iter()
            .filter(|child| {
                !matches!(
                    child.name().value(),
                    "cmd"
                        | crate::errors::NODE
                        | crate::input::NODE
                        | crate::effect::NODE
                        | crate::require::NODE
                )
            })
            .map(|child| header_node(child, text, line_of))
            .collect();
        headers.insert(
            cmd_path.clone(),
            Header {
                path: path.to_path_buf(),
                declaration_span: None,
                alias_spans: Vec::new(),
                nodes: own_nodes,
                extra_nodes: Vec::new(),
                about: cmd.help.clone(),
                about_long: cmd.help_long.clone(),
            },
        );
        collect_cmd_headers(children, &cmd_path, cmd, path, text, line_of, headers)?;
    }
    Ok(())
}

fn entry_span(entry: &KdlEntry, byte_of: &impl Fn(usize) -> usize) -> Range<usize> {
    let span = entry.span();
    byte_of(span.offset())..byte_of(span.offset() + span.len())
}

pub(crate) fn alias_spans(
    nodes: &[KdlNode],
    byte_of: &impl Fn(usize) -> usize,
) -> Vec<Range<usize>> {
    nodes
        .iter()
        .filter(|node| node.name().value() == "alias")
        .flat_map(|node| node.entries())
        .filter(|entry| entry.name().is_none())
        .map(|entry| entry_span(entry, byte_of))
        .collect()
}

/// Read spans from the original KDL tree.
/// Re-rendering lifted nodes or applying overlays can move commands in the document that Usage reads.
pub(crate) fn set_command_spans(
    nodes: &[KdlNode],
    parent: &CommandPath,
    byte_of: &impl Fn(usize) -> usize,
    headers: &mut BTreeMap<CommandPath, Header>,
) {
    for node in nodes.iter().filter(|node| node.name().value() == "cmd") {
        let Some(entry) = node.entry(0) else {
            continue;
        };
        let Some(name) = entry.value().as_string() else {
            continue;
        };
        let path = parent.child(name);
        let children = node.children().map(|doc| doc.nodes()).unwrap_or_default();
        if let Some(header) = headers.get_mut(&path) {
            header.declaration_span = Some(entry_span(entry, byte_of));
            header.alias_spans = alias_spans(children, byte_of);
        }
        set_command_spans(children, &path, byte_of, headers);
    }
}

fn group_header(
    dir: &Path,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<crate::ScriptHeader, Diagnostic> {
    let mod_nu = dir.join("mod.nu");
    if !mod_nu.is_file() {
        return Err(Diagnostic::new(
            dir,
            "a command directory needs a `mod.nu` with the group's header",
        ));
    }
    declaration_header(&mod_nu, texts, context)
}

fn note_template(
    out: &mut Vec<Dependency>,
    path: &CommandPath,
    file: &Path,
    script: &crate::ScriptHeader,
) {
    if let Some((name, line)) = &script.missing_template {
        out.push(Dependency {
            command: path.clone(),
            file: file.into(),
            line: Some(*line),
            kind: DependencyKind::Template,
            name: name.clone(),
        });
    }
}

struct LiftedScriptMeta<'a> {
    unresolved: &'a mut Vec<Dependency>,
    deferred: &'a BTreeSet<PathBuf>,
    bodies: &'a mut BTreeMap<CommandPath, PathBuf>,
    headers: &'a mut BTreeMap<CommandPath, Header>,
    output_args: &'a mut OutputArgs,
    effects: &'a mut CommandEffects,
    requirements: &'a mut CommandRequirements,
    inputs: &'a mut CommandInputs,
    errors: &'a mut CommandErrors,
}

/// Discover script commands alongside declarations owned by the group.
/// Plain Nu modules are resolved by Nu's `export use`.
fn children(
    dir: &Path,
    parent: &CommandPath,
    group: &mut SpecCommand,
    lifted: &mut LiftedScriptMeta<'_>,
    texts: &Texts,
    context: Option<&SpecContext>,
) -> Result<(), Diagnostic> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| Diagnostic::new(dir, format!("cannot list: {err}")))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for entry in entries {
        let name = file_stem(&entry)?;
        let body = if entry.is_file() {
            if entry.extension().and_then(|ext| ext.to_str()) != Some("nu") || name == "mod" {
                continue;
            }
            entry.clone()
        } else if entry.is_dir() && entry.join("mod.nu").is_file() {
            entry.join("mod.nu")
        } else {
            continue;
        };
        if lifted.deferred.contains(&body) {
            continue;
        }
        let path = parent.child(&name);
        let Some(script) = read_subcommand_header_in(&body, &name, texts, context)? else {
            continue;
        };
        note_template(lifted.unresolved, &path, &body, &script);
        if group.subcommands.contains_key(&name) {
            // A plain Nu module re-exported by the parent implements its
            // declaration. It must not replace the parent's Usage interface.
            if lifted.bodies.contains_key(&path) || !script.kdl.trim().is_empty() {
                return Err(Diagnostic::new(
                    &body,
                    format!("duplicate declaration of command `{path}`"),
                ));
            }
            continue;
        }
        let mut cmd = script.cmd.clone();
        cmd.name = name.clone();
        if entry.is_dir() {
            children(&entry, &path, &mut cmd, lifted, texts, context)?;
        }
        lifted.bodies.insert(path.clone(), body);
        insert_nested(&path, &script.nested, lifted.headers);
        insert_nested_output_args(&path, &script.output_args, lifted.output_args);
        insert_nested_effects(&path, &script.effects, lifted.effects);
        insert_nested_requirements(&path, &script.requirements, lifted.requirements);
        insert_nested_inputs(&path, &script.inputs, lifted.inputs);
        insert_nested_errors(&path, &script.errors, lifted.errors);
        lifted.headers.insert(path, script.header);
        group.subcommands.insert(name, cmd);
    }
    Ok(())
}

fn insert_nested_output_args(at: &CommandPath, nested: &OutputArgs, output_args: &mut OutputArgs) {
    for (relative, by_output) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        output_args
            .entry(path)
            .or_default()
            .extend(by_output.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

fn insert_nested_effects(at: &CommandPath, nested: &CommandEffects, effects: &mut CommandEffects) {
    for (relative, spec) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        effects.insert(path, spec.clone());
    }
}

fn insert_nested_requirements(
    at: &CommandPath,
    nested: &CommandRequirements,
    requirements: &mut CommandRequirements,
) {
    for (relative, specs) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        requirements
            .entry(path)
            .or_default()
            .extend(specs.iter().cloned());
    }
}

fn insert_nested_inputs(at: &CommandPath, nested: &CommandInputs, inputs: &mut CommandInputs) {
    for (relative, spec) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        inputs.insert(path, spec.clone());
    }
}

/// A script's own `nusage-error` declarations, placed under its path.
fn insert_nested_errors(at: &CommandPath, nested: &CommandErrors, errors: &mut CommandErrors) {
    for (relative, specs) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        errors
            .entry(path)
            .or_default()
            .extend(specs.iter().cloned());
    }
}

/// A script's own declarations of the commands its spec declares below it, under its path.
fn insert_nested(
    at: &CommandPath,
    nested: &BTreeMap<CommandPath, Header>,
    headers: &mut BTreeMap<CommandPath, Header>,
) {
    for (relative, header) in nested {
        let path = relative
            .words()
            .iter()
            .fold(at.clone(), |path, word| path.child(word));
        headers.insert(path, header.clone());
    }
}

/// A file owns the declarations below it up to the next file.
/// Static declarations need module exports.
/// Mounted commands delegate to the script that mounted them.
fn script_source(
    spec: &mut usage::Spec,
    mut bodies: BTreeMap<CommandPath, PathBuf>,
    texts: &Texts,
) -> Result<Source, Diagnostic> {
    let mut modules = BTreeMap::new();
    for (path, file) in &bodies {
        let Some(owner) = command_at(&spec.cmd, path) else {
            continue;
        };
        if owner.subcommands.iter().any(|(name, child)| {
            !bodies.contains_key(&path.child(name))
                && (child.mounts.is_empty() || !child.subcommands.is_empty())
        }) {
            modules.insert(path.clone(), script_text(file, texts)?);
        }
    }
    spec.restamp();
    inherit_bodies(&spec.cmd, &CommandPath::root(), None, &mut bodies);
    Ok(Source::Scripts { bodies, modules })
}

fn inherit_bodies(
    cmd: &SpecCommand,
    path: &CommandPath,
    inherited: Option<&PathBuf>,
    bodies: &mut BTreeMap<CommandPath, PathBuf>,
) {
    let own = bodies.get(path).cloned().or_else(|| inherited.cloned());
    if let Some(body) = &own {
        bodies.entry(path.clone()).or_insert_with(|| body.clone());
    }
    for (name, sub) in &cmd.subcommands {
        inherit_bodies(sub, &path.child(name), own.as_ref(), bodies);
    }
}

impl Assembled {
    fn resolve_live(mut self) -> Result<Self, Diagnostic> {
        if let Some(missing) = self.unresolved.first() {
            return Err(missing.diagnostic());
        }
        if matches!(self.source, Source::Scripts { .. }) {
            let file = &self.headers[&CommandPath::root()].path;
            resolve_mounts(&mut self.spec, file)?;
            self.finish_scripts()?;
        }
        Ok(self)
    }

    /// Whether `path` declared a `mount`, even after supplied mount outputs were resolved and cleared from `SpecCommand::mounts`.
    pub fn has_mount(&self, path: &CommandPath) -> bool {
        self.declared_mounts.contains(path)
            || command_at(&self.spec.cmd, path).is_some_and(|cmd| !cmd.mounts.is_empty())
    }

    /// Adopt the exact commands Usage expanded along one invocation.
    /// A mount may depend on prefix flags and can itself contain deferred providers.
    pub fn apply_route(&mut self, commands: &[SpecCommand]) -> Result<(), Diagnostic> {
        if !commands.iter().any(|c| !c.mounts.is_empty()) {
            return Ok(());
        }
        let mut current = &mut self.spec.cmd;
        for (index, cmd) in commands.iter().enumerate() {
            if index != 0 {
                current = current.subcommands.get_mut(&cmd.name).ok_or_else(|| {
                    Diagnostic::new(
                        &self.headers[&CommandPath::root()].path,
                        format!("missing routed command `{}`", cmd.name),
                    )
                })?;
            }
            if !cmd.mounts.is_empty() {
                current.clone_from(cmd);
            }
        }
        self.spec.restamp();
        collect_mounted_paths(
            &self.spec.cmd,
            &CommandPath::root(),
            &mut self.declared_mounts,
        );
        self.finish_scripts()
    }

    fn finish_scripts(&mut self) -> Result<(), Diagnostic> {
        let root = CommandPath::root();
        let file = self.headers[&root].path.clone();
        if let Source::Scripts { bodies, .. } = &mut self.source {
            inherit_bodies(&self.spec.cmd, &root, None, bodies);
        }
        fill_headers(&self.spec.cmd, &root, &file, &mut self.headers);
        resolve_providers(self)
    }

    /// Resolve declared mounts from supplied output alone and report missing facts.
    /// A selected command limits discovery to the scopes on its route.
    pub fn apply_supplied(
        &mut self,
        context: &SpecContext,
        selected: Option<&CommandPath>,
    ) -> Result<(), Diagnostic> {
        collect_mounted_paths(
            &self.spec.cmd,
            &CommandPath::root(),
            &mut self.declared_mounts,
        );
        // Usage joins complete sets of mounts. Keep incomplete sites intact
        // so its argv parser can report exactly which provider a route needs.
        let mut deferred = BTreeMap::new();
        let mut expanded_sites: Vec<(CommandPath, Vec<String>)> = Vec::new();
        let declared_child = selected
            .and_then(|path| path.words().first())
            .is_some_and(|first| self.spec.cmd.subcommands.contains_key(first));
        for (path, header) in &self.headers {
            let Some(cmd) = path
                .words()
                .iter()
                .try_fold(&mut self.spec.cmd, |cmd, name| {
                    cmd.subcommands.get_mut(name)
                })
            else {
                continue;
            };
            // A declared first word bypasses root discovery. Descending into a
            // child, on the other hand, always applies that child's mounts.
            if selected.is_some_and(|target| !target.words().starts_with(path.words()))
                || (declared_child && path.is_root())
            {
                cmd.mounts.clear();
            }
            for mount in &cmd.mounts {
                if !context.mount_outputs.contains_key(&mount.run) {
                    self.unresolved.push(Dependency {
                        command: path.clone(),
                        file: header.path.clone(),
                        line: header
                            .all_nodes()
                            .find(|n| n.name == "mount")
                            .map(|n| n.line),
                        kind: DependencyKind::Mount,
                        name: mount.run.clone(),
                    });
                    deferred.insert(path.clone(), cmd.mounts.clone());
                }
            }
            if deferred.contains_key(path) {
                cmd.mounts.clear();
            } else if !cmd.mounts.is_empty() {
                expanded_sites.push((
                    path.clone(),
                    cmd.mounts.iter().map(|m| m.run.clone()).collect(),
                ));
            }
            for (name, line) in header_task_types(header) {
                if !context.task_types.contains_key(&name) {
                    self.unresolved.push(Dependency {
                        command: path.clone(),
                        file: header.path.clone(),
                        line: Some(line),
                        kind: DependencyKind::TaskType,
                        name,
                    });
                }
            }
        }
        if !context.mount_outputs.is_empty() {
            let outputs = context.mount_outputs.clone().into_iter().collect();
            self.spec.resolve_mount_outputs(&outputs).map_err(|why| {
                Diagnostic::new(
                    &self.headers[&CommandPath::root()].path,
                    format!("cannot resolve supplied mounts: {why}"),
                )
            })?;
            let mut seen_runs = BTreeSet::new();
            for (site, runs) in expanded_sites {
                for run in runs {
                    collect_supplied_nested_mounts(
                        &site,
                        &run,
                        &context.mount_outputs,
                        &mut self.declared_mounts,
                        &mut seen_runs,
                    );
                }
            }
        }
        for (path, mounts) in deferred {
            if let Some(cmd) = path
                .words()
                .iter()
                .try_fold(&mut self.spec.cmd, |cmd, name| {
                    cmd.subcommands.get_mut(name)
                })
            {
                cmd.mounts = mounts;
            }
        }
        self.finish_scripts()
    }
}

fn collect_mounted_paths(cmd: &SpecCommand, path: &CommandPath, out: &mut BTreeSet<CommandPath>) {
    if !cmd.mounts.is_empty() {
        out.insert(path.clone());
    }
    for (name, sub) in &cmd.subcommands {
        collect_mounted_paths(sub, &path.child(name), out);
    }
}

fn collect_supplied_nested_mounts(
    site: &CommandPath,
    run: &str,
    outputs: &BTreeMap<String, String>,
    out: &mut BTreeSet<CommandPath>,
    seen: &mut BTreeSet<(CommandPath, String)>,
) {
    if !seen.insert((site.clone(), run.to_owned())) {
        return;
    }
    let Some(raw) = outputs.get(run) else {
        return;
    };
    let Ok(mounted) = raw.parse::<usage::Spec>() else {
        return;
    };
    let mut nested = BTreeSet::new();
    collect_mounted_paths(&mounted.cmd, site, &mut nested);
    for path in &nested {
        out.insert(path.clone());
    }
    fn walk_nested(
        cmd: &SpecCommand,
        path: &CommandPath,
        outputs: &BTreeMap<String, String>,
        out: &mut BTreeSet<CommandPath>,
        seen: &mut BTreeSet<(CommandPath, String)>,
    ) {
        for mount in &cmd.mounts {
            collect_supplied_nested_mounts(path, &mount.run, outputs, out, seen);
        }
        for (name, sub) in &cmd.subcommands {
            walk_nested(sub, &path.child(name), outputs, out, seen);
        }
    }
    walk_nested(&mounted.cmd, site, outputs, out, seen);
}

/// Run each provider once and let Usage join its results.
fn resolve_mounts(spec: &mut usage::Spec, file: &Path) -> Result<(), Diagnostic> {
    let mut outputs = HashMap::new();
    let mut pending = mounts_in(&spec.cmd);
    while let Some(run) = pending.pop() {
        if outputs.contains_key(&run) {
            continue;
        }
        let output = run_mount(&run)
            .map_err(|why| Diagnostic::new(file, format!("mount `{run}`: {why}")))?;
        let mounted: usage::Spec = output.parse().map_err(|err| {
            Diagnostic::new(
                file,
                format!("mount `{run}` gave no spec usage reads: {err}"),
            )
        })?;
        pending.extend(mounts_in(&mounted.cmd));
        outputs.insert(run, output);
    }
    if outputs.is_empty() {
        return Ok(());
    }
    spec.resolve_mount_outputs(&outputs)
        .map_err(|err| Diagnostic::new(file, format!("usage cannot join the mounts: {err}")))
}

/// The `run` of each mount on the command and on the commands below it.
fn mounts_in(cmd: &SpecCommand) -> Vec<String> {
    cmd.mounts
        .iter()
        .map(|mount| mount.run.clone())
        .chain(cmd.subcommands.values().flat_map(mounts_in))
        .collect()
}

/// A mount's command, by the shell; its standard output is the spec.
fn run_mount(run: &str) -> Result<String, String> {
    let output = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/C", run]).output()
    } else {
        std::process::Command::new("sh").args(["-c", run]).output()
    }
    .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|err| err.to_string())
}

/// Resolve every `choices run="<path>.nu"` to the command whose body that path is.
fn resolve_providers(out: &mut Assembled) -> Result<(), Diagnostic> {
    let Source::Scripts { bodies, .. } = &out.source else {
        return Ok(());
    };
    let mut providers = Vec::new();
    for (path, header) in &out.headers {
        let dir = header.path.parent().unwrap_or(Path::new(""));
        let Some(cmd) = command_at(&out.spec.cmd, path) else {
            continue;
        };
        let args = cmd
            .args
            .iter()
            .chain(cmd.clause.iter().flat_map(|clause| &clause.args))
            .map(|arg| (ProviderKind::Arg, &arg.name, arg.choices.as_ref()));
        let flags = cmd
            .flags
            .iter()
            .chain(cmd.clause.iter().flat_map(|clause| &clause.flags))
            .filter_map(|flag| {
                flag.arg
                    .as_ref()
                    .map(|arg| (ProviderKind::Flag, &flag.name, arg.choices.as_ref()))
            });
        for (kind, param, choices) in args.chain(flags) {
            let Some(run) = choices.and_then(|choices| choices.run.as_deref()) else {
                continue;
            };
            if !run.ends_with(".nu") {
                continue;
            }
            let target = normalize(&dir.join(run));
            let provider = bodies
                .iter()
                .find(|(_, body)| normalize(body) == target)
                .map(|(path, _)| path.clone());
            let Some(provider) = provider else {
                continue;
            };
            providers.push(Provider {
                consumer: path.clone(),
                kind,
                param: param.clone(),
                provider,
            });
        }
    }
    out.providers = providers;
    Ok(())
}

/// The spec command at a path.
pub fn command_at<'a>(root: &'a SpecCommand, path: &CommandPath) -> Option<&'a SpecCommand> {
    path.words()
        .iter()
        .try_fold(root, |cmd, word| cmd.subcommands.get(word))
}

/// Recognize colon-scoped task names, including quoted Mise monorepo IDs such as `("//assets/models:item")`.
pub fn is_task_type_name(token: &str) -> bool {
    let part = |word: &str| {
        !word.is_empty()
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    };
    let Some((scope, name)) = token.trim().split_once(':') else {
        return false;
    };
    let scope_ok = match scope.strip_prefix("//") {
        Some(path) => path.is_empty() || path.split('/').all(part),
        None => part(scope),
    };
    scope_ok && name.split(':').all(part)
}

fn split_type_args(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Collect unique colon-scoped task-backed KDL type references `(task_name, file, line)` declared on `arg` or `flag` nodes across `assembled.headers`.
pub fn task_type_refs(assembled: &Assembled) -> Vec<(String, PathBuf, usize)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for header in assembled.headers.values() {
        for (name, line) in header_task_types(header) {
            if seen.insert(name.clone()) {
                out.push((name, header.path.clone(), line));
            }
        }
    }
    out
}

fn header_task_types(header: &Header) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for node in header.all_nodes() {
        if !matches!(node.name.as_str(), "arg" | "flag") {
            continue;
        }
        let Some(raw) = node.value_type().map(str::trim) else {
            continue;
        };
        if is_task_type_name(raw) {
            out.push((raw.to_string(), node.line));
        } else if let Some(inner) = raw.strip_prefix("oneof<").and_then(|s| s.strip_suffix('>')) {
            for member in split_type_args(inner) {
                if is_task_type_name(member) {
                    out.push((member.to_string(), node.line));
                }
            }
        }
    }
    out
}

/// A path with `.` and `..` folded, without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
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

fn file_stem(path: &Path) -> Result<String, Diagnostic> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
        .ok_or_else(|| Diagnostic::new(path, "file name is not valid UTF-8"))
}

fn dir_name(path: &Path) -> Result<String, Diagnostic> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .ok_or_else(|| Diagnostic::new(path, "directory name is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_spans_refer_to_the_open_spec_before_lifting() {
        let file = PathBuf::from("unsaved.usage.kdl");
        let spec = concat!(
            "nusage-effect \"read\" authority=\"workspace\"\n",
            "cmd \"grüp\" {\n",
            "  cmd \"添\" { alias \"a\" }\n",
            "}\n",
        );
        let texts = Texts::from([(file.clone(), spec.to_string())]);
        let tree = declare_in(&file, &texts, &SpecContext::default()).unwrap();
        let cmd = &tree.headers[&CommandPath::root().child("grüp").child("添")];
        assert_eq!(cmd.path, file);
        assert_eq!(&spec[cmd.declaration_span.clone().unwrap()], "\"添\"");
        assert_eq!(&spec[cmd.alias_spans[0].clone()], "\"a\"");
    }

    #[cfg(unix)]
    #[test]
    fn declarations_are_inert_and_supplied_mounts_keep_their_owner() {
        let dir = std::env::temp_dir().join(format!("nusage-declare-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = dir.join("mod.nu");
        let marker = dir.join("ran");
        let file = dir.join("tools.kdl");
        let run = format!("touch '{}'; cat '{}'", marker.display(), file.display());
        let inner = "printf 'cmd build'";
        let output = format!("cmd tasks {{ mount run={inner:?} }}");
        fs::write(&file, &output).unwrap();
        fs::write(
            &root,
            format!("#!/usr/bin/env nus\n#USAGE mount run={run:?}\n$usage\n"),
        )
        .unwrap();
        let mut ctx = SpecContext::default();
        let texts = Texts::new();
        let local = declare_in(&dir, &texts, &ctx).unwrap();
        assert_eq!(local.unresolved[0].name, run);
        assert_eq!(local.unresolved[0].file, root);
        assert_eq!(local.unresolved[0].line, Some(2));
        ctx.mount_outputs.insert(run, output);
        ctx.mount_outputs.insert(inner.into(), "cmd build".into());
        let supplied = declare_in(&dir, &texts, &ctx).unwrap();
        assert!(supplied.unresolved.is_empty());
        assert!(!marker.exists());
        let live = assemble(&dir).unwrap();
        let path = CommandPath(vec!["tasks".into(), "build".into()]);
        assert!(marker.exists());
        assert_eq!(supplied.body(&path), Some(root.as_path()));
        assert_eq!(supplied.source, live.source);
        assert_eq!(supplied.spec.to_string(), live.spec.to_string());
        fs::write(
            dir.join("host.nu"),
            "#!/usr/bin/env nus\n#MISE extends=\"project\"\n#USAGE arg (demo:item)\"<item>\"\n",
        )
        .unwrap();
        let partial = declare_in(&dir, &texts, &ctx).unwrap();
        assert_eq!(partial.unresolved.len(), 2);
        assert!(
            partial
                .unresolved
                .iter()
                .all(|d| d.command.words() == ["host"])
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_outputs_decode_node_stays_on_the_declaration_and_usage_never_sees_it() {
        let dir = std::env::temp_dir().join(format!("nusage-spec-tree-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wc.usage.kdl");
        fs::write(
            &path,
            "name \"wc\"\nbin \"wc\"\ncmd \"du\" {\n    output (\"table<size: filesize>\")\"text\" default=#true {\n        nusage-decode \"detect columns --no-headers\"\n    }\n}\n",
        )
        .unwrap();
        let assembled = assemble(&path).unwrap();
        let du = &assembled.headers[&CommandPath(vec!["du".into()])];
        let output = du.nodes.iter().find(|node| node.name == "output").unwrap();
        assert_eq!(
            output.decode.as_deref(),
            Some("detect columns --no-headers")
        );
        assert_eq!(output.value_type(), Some("table<size: filesize>"));
        assert!(output.text.contains("nusage-decode"));
        // usage read the spec without the node: the output is there, as text.
        let cmd = &assembled.spec.cmd.subcommands["du"];
        assert_eq!(cmd.outputs.len(), 1);
        assert_eq!(cmd.outputs[0].framing, usage::Framing::Text);
    }

    /// The commands a script's spec declares below its own, inline or by `mount`, are the script's to run: the mount's command runs, its spec joins, and each command has the script as its body; an inline command's declaration keeps its node types.
    #[cfg(unix)]
    #[test]
    fn a_scripts_own_and_mounted_commands_are_its_to_run() {
        let dir = std::env::temp_dir().join(format!("nusage-spec-mount-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let tasks = dir.join("tasks.kdl");
        fs::write(&tasks, "cmd \"build\" {\n    flag \"--release\"\n}\n").unwrap();
        let script = dir.join("tool.nu");
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env nus\n#USAGE cmd \"count\" {{ arg (int)\"<n>\" }}\n#USAGE cmd \"run\" {{ mount run=\"cat '{}'\" }}\n$usage\n",
                tasks.display()
            ),
        )
        .unwrap();
        let assembled = assemble(&script).unwrap();
        let build = CommandPath(vec!["run".into(), "build".into()]);
        let run = &assembled.spec.cmd.subcommands["run"].subcommands["build"];
        assert!(run.flags.iter().any(|flag| flag.name == "release"));
        for path in [
            CommandPath::root(),
            CommandPath(vec!["count".into()]),
            build.clone(),
        ] {
            assert_eq!(assembled.body(&path), Some(script.as_path()), "{path}");
        }
        let count = &assembled.headers[&CommandPath(vec!["count".into()])];
        assert_eq!(count.nodes[0].value_type(), Some("int"));
        assert!(assembled.headers.contains_key(&build));
        fs::write(&script, "#!/usr/bin/env nus\n#USAGE mount run=\"exit 3\"\n").unwrap();
        let failed = assemble(&script).unwrap_err().to_string();
        assert!(failed.contains("mount `exit 3`"), "{failed}");
        fs::remove_dir_all(dir).unwrap();
    }
}
