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
    collect_extra_headers, declaration_header, declaration_inline_header, declares_usage,
    doc_has_includes, header_node, inline_includes_in_doc, is_nusage_extension_node, names_nusage,
    read_subcommand_header_in, script_text, strip_decodes,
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
        Self {
            spec,
            source: Source::Binary,
            headers,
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

    /// Effective `nusage-effect` for `path`: prefers an explicit `nusage-effect` on `path`, else Usage's native `effect=` on `path` (when no HTTP/protocol mapping gives network authority), else the nearest ancestor's `nusage-effect`, else the HTTP or protocol mapping's derived effect.
    pub fn effect(&self, path: &CommandPath) -> Option<EffectSpec> {
        if let Some(found) = self.effects.get(path) {
            return Some(found.clone());
        }
        let http_effect = self
            .http
            .as_ref()
            .and_then(|http| http.commands.get(path))
            .map(|req| EffectSpec::from_http_method(&req.method));
        let proto_effect = self.protocol.as_ref().and_then(|proto| proto.effect(path));
        if http_effect.is_none()
            && proto_effect.is_none()
            && let Some(usage_eff) =
                command_at(&self.spec.cmd, path).and_then(SpecCommand::max_effect)
        {
            return Some(EffectSpec::from_usage_effect(usage_eff));
        }
        let mut words = path.words().to_vec();
        while words.pop().is_some() {
            if let Some(found) = self.effects.get(&CommandPath(words.clone())) {
                return Some(found.clone());
            }
        }
        http_effect.or(proto_effect)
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
    attach_http(
        &mut assembled,
        source,
        overlays,
        crate::http::read_http(http)?,
    )?;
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
        crate::protocol::Protocol::Http(http) => {
            attach_http(&mut assembled, source, overlays, http)?
        }
        other => assembled.protocol = Some(other),
    }
    Ok(assembled)
}

fn attach_http(
    assembled: &mut Assembled,
    source: &Path,
    overlays: &[PathBuf],
    http: crate::http::Http,
) -> Result<(), Diagnostic> {
    if overlays.is_empty() {
        for (path, entries) in crate::http::sibling_requirements(source)? {
            assembled
                .requirements
                .entry(path)
                .or_default()
                .extend(entries);
        }
    }
    assembled.http = Some(http);
    Ok(())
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

/// [`declare_in`] for a script file run on its own, as its own root, whose header counts without a shebang.
pub fn declare_script(
    source: &Path,
    texts: &Texts,
    context: &SpecContext,
) -> Result<Assembled, Diagnostic> {
    let script = declaration_header(source, texts, Some(context), false)?;
    let mut out = assemble_single_header(source, script, None, texts)?;
    out.apply_supplied(context, None)?;
    Ok(out)
}

/// Read declarations from an inline Nushell script without requiring a shebang or touching disk.
pub fn declare_inline_script(
    source: &str,
    base_dir: &Path,
    context: &SpecContext,
) -> Result<Assembled, Diagnostic> {
    let abs_dir = std::path::absolute(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    let anchor = abs_dir.join("<inline>");
    let texts = Texts::from([(anchor.clone(), source.to_string())]);
    let script = declaration_inline_header(&anchor, source, &abs_dir, &texts, Some(context))?;
    let mut out = assemble_single_header(&anchor, script, Some("nus"), &texts)?;
    out.apply_supplied(context, None)?;
    Ok(out)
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
            assemble_spec_text(source, script_text(source, texts)?, overlays, texts)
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
    // Each file is held to its own secrets when it is read; this is for what a group requires.
    crate::secret::refuse_parameters(&spec.cmd, &root, &BTreeSet::new(), &requirements, &headers)?;
    Ok(Assembled {
        unresolved,
        spec,
        source,
        headers,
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
    let script = declaration_header(path, texts, context, true)?;
    assemble_single_header(path, script, None, texts)
}

fn assemble_single_header(
    path: &Path,
    script: crate::ScriptHeader,
    default_bin: Option<&str>,
    texts: &Texts,
) -> Result<Assembled, Diagnostic> {
    let mut spec = script.spec.clone();
    if spec.name.is_empty() {
        let name = match default_bin {
            Some(bin) => bin.to_string(),
            None => file_stem(path)?,
        };
        spec.name = name.clone();
        spec.bin = name;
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
    Ok(Assembled {
        unresolved,
        spec,
        source,
        headers,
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
        &Texts::new(),
    )
}

/// A spec file: the root's declaration is its top-level nodes, each `cmd` node is a command whose declaration is its children.
fn assemble_spec_text(
    path: &Path,
    text: String,
    overlays: &[PathBuf],
    texts: &Texts,
) -> Result<Assembled, Diagnostic> {
    let mut doc: KdlDocument = text
        .parse()
        .map_err(|err| Diagnostic::new(path, format!("not valid KDL: {err}")))?;
    // Overlay entries have spans in a different file. Only index declarations in this file.
    let original = doc.clone();
    for overlay in overlays {
        let overlay_text = script_text(overlay, texts)?;
        let overlay_doc: KdlDocument = overlay_text
            .parse()
            .map_err(|err| Diagnostic::new(overlay, format!("not valid KDL: {err}")))?;
        crate::overlay::merge(&mut doc, &overlay_doc);
    }
    let mut doc_text = text;
    if !overlays.is_empty() {
        doc_text = doc.to_string();
        doc = doc_text.parse::<KdlDocument>().map_err(|err| {
            Diagnostic::new(path, format!("the overlays merged into invalid KDL: {err}"))
        })?;
    }
    let overlay_dirs: Vec<PathBuf> = overlays
        .iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    let base_dir = path.parent().unwrap_or(Path::new("."));
    let has_includes = doc_has_includes(&doc);

    let (
        output_args,
        effects,
        requirements,
        inputs,
        errors,
        header_text,
        header_doc,
        expanded_for_headers,
        usage_text,
    ) = if has_includes {
        let mut expanded = doc.clone();
        let mut inc_stack = Vec::new();
        if let Ok(abs) = std::path::absolute(path) {
            inc_stack.push(abs);
        }
        inline_includes_in_doc(&mut expanded, base_dir, path, texts, &mut inc_stack)?;
        let expanded_text = expanded.to_string();
        let mut expanded_doc: KdlDocument = expanded_text.parse().map_err(|err| {
            Diagnostic::new(
                path,
                format!("expanded includes produced invalid KDL: {err}"),
            )
        })?;
        let exp_line_of = |offset: usize| {
            expanded_text[..offset.min(expanded_text.len())]
                .matches('\n')
                .count()
                + 1
        };
        let output_args = crate::args::lift(&mut expanded_doc, path, &exp_line_of)?;
        let effects = crate::effect::lift(&mut expanded_doc, path, &exp_line_of)?;
        let requirements = crate::require::lift(&mut expanded_doc, path, &exp_line_of)?;
        let inputs = crate::input::lift(&mut expanded_doc, path, &overlay_dirs, &exp_line_of)?;
        let errors = crate::errors::lift(&mut expanded_doc, path, &overlay_dirs, &exp_line_of)?;
        let mut for_usage = expanded_doc.clone();
        strip_decodes(&mut for_usage);
        let usage_text = for_usage.to_string();

        // Strip `nusage-args` / `nusage-*` from `doc` so `header.nodes` mirrors the spec's own nodes cleanly while preserving `include` and `nusage-decode`.
        let doc_line_of =
            |offset: usize| doc_text[..offset.min(doc_text.len())].matches('\n').count() + 1;
        let own_args = crate::args::lift(&mut doc, path, &doc_line_of)?;
        let own_eff = crate::effect::lift(&mut doc, path, &doc_line_of)?;
        let own_req = crate::require::lift(&mut doc, path, &doc_line_of)?;
        let own_in = crate::input::lift(&mut doc, path, &overlay_dirs, &doc_line_of)?;
        let own_err = crate::errors::lift(&mut doc, path, &overlay_dirs, &doc_line_of)?;
        let (header_text, header_doc) = if own_args.is_empty()
            && own_eff.is_empty()
            && own_req.is_empty()
            && own_in.is_empty()
            && own_err.is_empty()
        {
            (doc_text, doc)
        } else {
            let rendered = doc.to_string();
            let parsed = rendered.parse::<KdlDocument>().map_err(|err| {
                Diagnostic::new(path, format!("header re-rendered into invalid KDL: {err}"))
            })?;
            (rendered, parsed)
        };
        (
            output_args,
            effects,
            requirements,
            inputs,
            errors,
            header_text,
            header_doc,
            Some((expanded_text, expanded_doc)),
            usage_text,
        )
    } else {
        let doc_line_of =
            |offset: usize| doc_text[..offset.min(doc_text.len())].matches('\n').count() + 1;
        let output_args = crate::args::lift(&mut doc, path, &doc_line_of)?;
        let effects = crate::effect::lift(&mut doc, path, &doc_line_of)?;
        let requirements = crate::require::lift(&mut doc, path, &doc_line_of)?;
        let inputs = crate::input::lift(&mut doc, path, &overlay_dirs, &doc_line_of)?;
        let errors = crate::errors::lift(&mut doc, path, &overlay_dirs, &doc_line_of)?;
        let (header_text, header_doc) = if output_args.is_empty()
            && effects.is_empty()
            && requirements.is_empty()
            && inputs.is_empty()
            && errors.is_empty()
        {
            (doc_text, doc)
        } else {
            let merged = doc.to_string();
            let parsed = merged.parse::<KdlDocument>().map_err(|err| {
                Diagnostic::new(path, format!("the overlays merged into invalid KDL: {err}"))
            })?;
            (merged, parsed)
        };
        let mut for_usage = header_doc.clone();
        let usage_text = if strip_decodes(&mut for_usage) {
            for_usage.to_string()
        } else {
            header_text.clone()
        };
        (
            output_args,
            effects,
            requirements,
            inputs,
            errors,
            header_text,
            header_doc,
            None,
            usage_text,
        )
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
    let line_of = |offset: usize| {
        header_text[..offset.min(header_text.len())]
            .matches('\n')
            .count()
            + 1
    };
    let mut headers = BTreeMap::new();
    let root_nodes: Vec<_> = header_doc
        .nodes()
        .iter()
        .filter(|node| {
            node.name().value() != "cmd" && !is_nusage_extension_node(node.name().value())
        })
        .map(|node| header_node(node, &header_text, line_of))
        .collect();
    headers.insert(
        CommandPath::root(),
        Header {
            path: path.to_path_buf(),
            declaration_span: None,
            alias_spans: Vec::new(),
            nodes: root_nodes,
            extra_nodes: Vec::new(),
            about: spec.about.clone(),
            about_long: spec.about_long.clone(),
        },
    );
    collect_cmd_headers(
        header_doc.nodes(),
        &CommandPath::root(),
        &spec.cmd,
        path,
        &header_text,
        &line_of,
        &mut headers,
    )?;
    set_command_spans(original.nodes(), &CommandPath::root(), &|i| i, &mut headers);
    if let Some((expanded_text, expanded_doc)) = expanded_for_headers {
        let exp_line_of = |offset: usize| {
            expanded_text[..offset.min(expanded_text.len())]
                .matches('\n')
                .count()
                + 1
        };
        collect_extra_headers(
            expanded_doc.nodes(),
            &CommandPath::root(),
            &spec.cmd,
            path,
            &expanded_text,
            &exp_line_of,
            &mut headers,
        );
    }
    // A spec's `mount` runs the binary for the mounted commands; here they are unknown, and
    // the node rides along as an attribute like any other.
    fill_headers(&spec.cmd, &CommandPath::root(), path, &mut headers);
    Ok(Assembled {
        unresolved: Vec::new(),
        spec,
        source: Source::Binary,
        headers,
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
    declaration_header(&mod_nu, texts, context, true)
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

/// Whether `dir` is a nusage command tree: it holds a `mod.nu` whose shebang names `nus` or that declares a usage interface (including a sidecar or a header missing its shebang).
pub fn is_command_tree_in(dir: &Path, texts: &Texts) -> bool {
    let mod_nu = dir.join("mod.nu");
    let source = match texts.get(&mod_nu) {
        Some(text) => std::borrow::Cow::Borrowed(text.as_str()),
        None => match fs::read_to_string(&mod_nu) {
            Ok(text) => std::borrow::Cow::Owned(text),
            Err(_) => return false,
        },
    };
    names_nusage(&source) || declares_usage(&mod_nu, &source, texts)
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
        } else if entry.is_dir() && is_command_tree_in(&entry, texts) {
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
            self.resolve_mounts()?;
            self.finish_scripts()?;
        }
        Ok(self)
    }

    /// Adopt the exact commands Usage expanded along one invocation.
    /// A mount may depend on prefix flags and can itself contain deferred providers.
    pub fn apply_route(&mut self, commands: &[SpecCommand]) -> Result<(), Diagnostic> {
        self.apply_route_with_mounts(commands, &BTreeMap::new())
    }

    /// [`Self::apply_route`], harvesting mounted KDL annotations, decodes, and `nusage-*` metadata from `mount_outputs`.
    pub fn apply_route_with_mounts(
        &mut self,
        commands: &[SpecCommand],
        mount_outputs: &BTreeMap<String, String>,
    ) -> Result<(), Diagnostic> {
        if !commands.iter().any(|c| !c.mounts.is_empty()) {
            return Ok(());
        }
        let file = self.headers[&CommandPath::root()].path.clone();
        let mut route_sites = Vec::new();
        let mut path = CommandPath::root();
        let mut current = &mut self.spec.cmd;
        for (index, cmd) in commands.iter().enumerate() {
            if index != 0 {
                path = path.child(&cmd.name);
                current = current.subcommands.get_mut(&cmd.name).ok_or_else(|| {
                    Diagnostic::new(&file, format!("missing routed command `{}`", cmd.name))
                })?;
            }
            if !cmd.mounts.is_empty() {
                let expanded = cmd.flags_from_mount
                    || cmd.subcommands.values().any(|sub| sub.mounted)
                    || cmd.args.len() != current.args.len()
                    || cmd.flags.len() != current.flags.len()
                    || cmd.subcommands.len() != current.subcommands.len();
                if expanded {
                    for mount in &cmd.mounts {
                        route_sites.push((path.clone(), mount.run.clone()));
                    }
                    current.clone_from(cmd);
                }
            }
        }
        self.spec.restamp();
        if !mount_outputs.is_empty() && !route_sites.is_empty() {
            let mut parsed_mounts: HashMap<String, ParsedMount> = HashMap::new();
            let mut pending: Vec<String> = route_sites.iter().map(|(_, run)| run.clone()).collect();
            while let Some(run) = pending.pop() {
                if parsed_mounts.contains_key(&run) {
                    continue;
                }
                let Some(raw) = mount_outputs.get(&run) else {
                    continue;
                };
                let parsed = parse_mounted_kdl(&file, &run, raw)?;
                for (_, nested_run) in &parsed.nested_mounts {
                    pending.push(nested_run.clone());
                }
                parsed_mounts.insert(run, parsed);
            }
            check_mount_cycles_in_map(&route_sites, &parsed_mounts, &file)?;
            self.harvest_parsed_mounts(&route_sites, &parsed_mounts, &file);
        }
        self.finish_scripts()
    }

    /// Reject cyclic mount graphs among supplied outputs before handing them to Usage.
    pub fn check_supplied_mount_cycles(
        &self,
        mount_outputs: &BTreeMap<String, String>,
    ) -> Result<(), Diagnostic> {
        if mount_outputs.is_empty() {
            return Ok(());
        }
        let file = self.headers[&CommandPath::root()].path.clone();
        let mut sites = Vec::new();
        mount_sites_in(&self.spec.cmd, &CommandPath::root(), &mut sites);
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (run, raw) in mount_outputs {
            if let Ok(doc) = raw.parse::<KdlDocument>() {
                let mut nested = Vec::new();
                kdl_mount_sites(doc.nodes(), &CommandPath::root(), &mut nested);
                edges.insert(
                    run.clone(),
                    nested.into_iter().map(|(_, next)| next).collect(),
                );
            }
        }
        check_mount_cycle_edges(&sites, &edges, &file)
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

    /// Run each mount provider once, lifting `nusage-*` extensions and harvesting KDL annotations/decodes before Usage joins the specs.
    fn resolve_mounts(&mut self) -> Result<(), Diagnostic> {
        let file = self.headers[&CommandPath::root()].path.clone();
        let mut parsed_mounts: HashMap<String, ParsedMount> = HashMap::new();
        let mut pending = mounts_in(&self.spec.cmd);
        while let Some(run) = pending.pop() {
            if parsed_mounts.contains_key(&run) {
                continue;
            }
            let output = run_mount(&run)
                .map_err(|why| Diagnostic::new(&file, format!("mount `{run}`: {why}")))?;
            let parsed = parse_mounted_kdl(&file, &run, &output)?;
            let mounted: usage::Spec = parsed.usage_kdl.parse().map_err(|err| {
                Diagnostic::new(
                    &file,
                    format!("mount `{run}` gave no spec usage reads: {err}"),
                )
            })?;
            pending.extend(mounts_in(&mounted.cmd));
            for (_, nested_run) in &parsed.nested_mounts {
                pending.push(nested_run.clone());
            }
            parsed_mounts.insert(run, parsed);
        }
        if parsed_mounts.is_empty() {
            return Ok(());
        }
        self.apply_parsed_mounts(&parsed_mounts, &file, "usage cannot join the mounts")
    }

    fn apply_parsed_mounts(
        &mut self,
        parsed_mounts: &HashMap<String, ParsedMount>,
        file: &Path,
        error_prefix: &str,
    ) -> Result<(), Diagnostic> {
        let default_outranks_root = self.spec.default_subcommand.is_some()
            && !self.spec.cmd.mounts.iter().any(|m| m.overrides_default);
        let mut sites = Vec::new();
        mount_sites_in(&self.spec.cmd, &CommandPath::root(), &mut sites);
        let active_sites: Vec<(CommandPath, String)> = sites
            .into_iter()
            .filter(|(path, _)| !(default_outranks_root && path.is_root()))
            .collect();
        check_mount_cycles_in_map(&active_sites, parsed_mounts, file)?;
        let usage_outputs: HashMap<String, String> = parsed_mounts
            .iter()
            .map(|(run, parsed)| (run.clone(), parsed.usage_kdl.clone()))
            .collect();
        self.spec
            .resolve_mount_outputs(&usage_outputs)
            .map_err(|err| Diagnostic::new(file, format!("{error_prefix}: {err}")))?;
        self.harvest_parsed_mounts(&active_sites, parsed_mounts, file);
        Ok(())
    }

    fn clear_subtree_meta(&mut self, prefix: &CommandPath) {
        let keep = |p: &CommandPath| !p.words().starts_with(prefix.words());
        self.output_args.retain(|p, _| keep(p));
        self.effects.retain(|p, _| keep(p));
        self.requirements.retain(|p, _| keep(p));
        self.inputs.retain(|p, _| keep(p));
        self.errors.retain(|p, _| keep(p));
    }

    /// Harvest mounted metadata in Usage's effective DFS precedence order (later declaration wins).
    fn harvest_parsed_mounts(
        &mut self,
        sites: &[(CommandPath, String)],
        parsed_mounts: &HashMap<String, ParsedMount>,
        file: &Path,
    ) {
        for (mount_path, run) in sites {
            self.harvest_one_mount(mount_path, run, parsed_mounts, file);
        }
    }

    fn harvest_one_mount(
        &mut self,
        mount_path: &CommandPath,
        run: &str,
        parsed_mounts: &HashMap<String, ParsedMount>,
        file: &Path,
    ) {
        let Some(parsed) = parsed_mounts.get(run) else {
            return;
        };
        let source_path = self
            .headers
            .get(mount_path)
            .or_else(|| self.headers.get(&CommandPath::root()))
            .map(|h| h.path.clone())
            .unwrap_or_else(|| file.to_path_buf());
        // A later mount declaring `cmd "<name>"` replaces any earlier subcommand metadata.
        for node in parsed.doc.nodes() {
            if node.name().value() == "cmd"
                && let Some(name) = node.get(0).and_then(|v| v.as_string())
            {
                self.clear_subtree_meta(&mount_path.child(name));
            }
        }
        insert_nested_output_args(mount_path, &parsed.output_args, &mut self.output_args);
        insert_nested_effects(mount_path, &parsed.effects, &mut self.effects);
        insert_nested_requirements(mount_path, &parsed.requirements, &mut self.requirements);
        insert_nested_inputs(mount_path, &parsed.inputs, &mut self.inputs);
        insert_nested_errors(mount_path, &parsed.errors, &mut self.errors);
        if let Some(mount_cmd) = command_at(&self.spec.cmd, mount_path).cloned() {
            self.headers
                .entry(mount_path.clone())
                .or_insert_with(|| Header {
                    path: source_path.clone(),
                    declaration_span: None,
                    alias_spans: Vec::new(),
                    nodes: Vec::new(),
                    extra_nodes: Vec::new(),
                    about: mount_cmd.help.clone(),
                    about_long: mount_cmd.help_long.clone(),
                });
            let line_of = |offset: usize| {
                parsed.raw_text[..offset.min(parsed.raw_text.len())]
                    .matches('\n')
                    .count()
                    + 1
            };
            collect_extra_headers(
                parsed.doc.nodes(),
                mount_path,
                &mount_cmd,
                &source_path,
                &parsed.raw_text,
                &line_of,
                &mut self.headers,
            );
        }
        for (rel_path, nested_run) in &parsed.nested_mounts {
            let target_path = rel_path
                .words()
                .iter()
                .fold(mount_path.clone(), |p, word| p.child(word));
            self.harvest_one_mount(&target_path, nested_run, parsed_mounts, file);
        }
    }

    /// Resolve declared mounts from supplied output alone and report missing facts.
    /// A selected command limits discovery to the scopes on its route.
    pub fn apply_supplied(
        &mut self,
        context: &SpecContext,
        selected: Option<&CommandPath>,
    ) -> Result<(), Diagnostic> {
        // Usage joins complete sets of mounts. Keep incomplete sites intact
        // so its argv parser can report exactly which provider a route needs.
        let mut deferred = BTreeMap::new();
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
            }
        }
        if !context.mount_outputs.is_empty() {
            let root_file = self.headers[&CommandPath::root()].path.clone();
            let mut parsed_mounts: HashMap<String, ParsedMount> = HashMap::new();
            let mut pending = mounts_in(&self.spec.cmd);
            while let Some(run) = pending.pop() {
                if parsed_mounts.contains_key(&run) {
                    continue;
                }
                let Some(raw) = context.mount_outputs.get(&run) else {
                    continue;
                };
                let parsed = parse_mounted_kdl(&root_file, &run, raw)?;
                for (_, nested_run) in &parsed.nested_mounts {
                    pending.push(nested_run.clone());
                }
                parsed_mounts.insert(run, parsed);
            }
            if !parsed_mounts.is_empty() {
                self.apply_parsed_mounts(
                    &parsed_mounts,
                    &root_file,
                    "cannot resolve supplied mounts",
                )?;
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
        self.finish_scripts()?;
        let mut seen_task_types: BTreeSet<(CommandPath, String)> = BTreeSet::new();
        for (path, header) in &self.headers {
            for (name, line) in header_task_types(header) {
                if !context.task_types.contains_key(&name)
                    && seen_task_types.insert((path.clone(), name.clone()))
                {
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
        for (path, input) in &self.inputs {
            let Some(raw) = input.ty.as_deref() else {
                continue;
            };
            let file = self
                .headers
                .get(path)
                .or_else(|| self.headers.get(&CommandPath::root()))
                .map(|h| h.path.clone())
                .unwrap_or_default();
            let mut refs = Vec::new();
            collect_task_types_in_expr(raw, input.line, &mut refs);
            for (name, line) in refs {
                if !context.task_types.contains_key(&name)
                    && seen_task_types.insert((path.clone(), name.clone()))
                {
                    self.unresolved.push(Dependency {
                        command: path.clone(),
                        file: file.clone(),
                        line: Some(line),
                        kind: DependencyKind::TaskType,
                        name,
                    });
                }
            }
        }
        Ok(())
    }
}

struct ParsedMount {
    raw_text: String,
    doc: KdlDocument,
    usage_kdl: String,
    output_args: OutputArgs,
    effects: CommandEffects,
    requirements: CommandRequirements,
    inputs: CommandInputs,
    errors: CommandErrors,
    nested_mounts: Vec<(CommandPath, String)>,
}

fn kdl_mount_sites(nodes: &[KdlNode], parent: &CommandPath, out: &mut Vec<(CommandPath, String)>) {
    for node in nodes {
        match node.name().value() {
            "mount" => {
                if let Some(run) = node.get("run").and_then(|v| v.as_string()) {
                    out.push((parent.clone(), run.to_string()));
                }
            }
            "cmd" => {
                if let Some(name) = node.get(0).and_then(|v| v.as_string())
                    && let Some(children) = node.children()
                {
                    kdl_mount_sites(children.nodes(), &parent.child(name), out);
                }
            }
            _ => {}
        }
    }
}

fn mount_sites_in(cmd: &SpecCommand, path: &CommandPath, out: &mut Vec<(CommandPath, String)>) {
    for mount in &cmd.mounts {
        out.push((path.clone(), mount.run.clone()));
    }
    for (name, sub) in &cmd.subcommands {
        mount_sites_in(sub, &path.child(name), out);
    }
}

fn parse_mounted_kdl(file: &Path, run: &str, raw_kdl: &str) -> Result<ParsedMount, Diagnostic> {
    let mut doc: KdlDocument = raw_kdl
        .parse()
        .map_err(|err| Diagnostic::new(file, format!("mount `{run}` gave invalid KDL: {err}")))?;
    let line_of = |offset: usize| raw_kdl[..offset.min(raw_kdl.len())].matches('\n').count() + 1;
    let mut nested_mounts = Vec::new();
    kdl_mount_sites(doc.nodes(), &CommandPath::root(), &mut nested_mounts);
    let original_doc = doc.clone();
    let output_args = crate::args::lift(&mut doc, file, &line_of)?;
    let effects = crate::effect::lift(&mut doc, file, &line_of)?;
    let requirements = crate::require::lift(&mut doc, file, &line_of)?;
    let inputs = crate::input::lift(&mut doc, file, &[], &line_of)?;
    let errors = crate::errors::lift(&mut doc, file, &[], &line_of)?;
    let stripped = strip_decodes(&mut doc);
    let lifted_any = !output_args.is_empty()
        || !effects.is_empty()
        || !requirements.is_empty()
        || !inputs.is_empty()
        || !errors.is_empty()
        || stripped;
    let usage_kdl = if lifted_any {
        doc.to_string()
    } else {
        raw_kdl.to_string()
    };
    Ok(ParsedMount {
        raw_text: raw_kdl.to_string(),
        doc: original_doc,
        usage_kdl,
        output_args,
        effects,
        requirements,
        inputs,
        errors,
        nested_mounts,
    })
}

/// The `run` of each mount on the command and on the commands below it.
fn mounts_in(cmd: &SpecCommand) -> Vec<String> {
    cmd.mounts
        .iter()
        .map(|mount| mount.run.clone())
        .chain(cmd.subcommands.values().flat_map(mounts_in))
        .collect()
}

fn check_mount_cycles_in_map(
    sites: &[(CommandPath, String)],
    parsed_mounts: &HashMap<String, ParsedMount>,
    file: &Path,
) -> Result<(), Diagnostic> {
    let edges: HashMap<String, Vec<String>> = parsed_mounts
        .iter()
        .map(|(run, parsed)| {
            (
                run.clone(),
                parsed
                    .nested_mounts
                    .iter()
                    .map(|(_, next)| next.clone())
                    .collect(),
            )
        })
        .collect();
    check_mount_cycle_edges(sites, &edges, file)
}

fn check_mount_cycle_edges(
    sites: &[(CommandPath, String)],
    edges: &HashMap<String, Vec<String>>,
    file: &Path,
) -> Result<(), Diagnostic> {
    fn visit(
        run: &str,
        edges: &HashMap<String, Vec<String>>,
        stack: &mut Vec<String>,
        file: &Path,
    ) -> Result<(), Diagnostic> {
        if let Some(pos) = stack.iter().position(|s| s == run) {
            let mut chain: Vec<&str> = stack[pos..].iter().map(String::as_str).collect();
            chain.push(run);
            return Err(Diagnostic::new(
                file,
                format!("cyclic mount: {}", chain.join(" -> ")),
            ));
        }
        let Some(nexts) = edges.get(run) else {
            return Ok(());
        };
        stack.push(run.to_string());
        for next in nexts {
            visit(next, edges, stack, file)?;
        }
        stack.pop();
        Ok(())
    }
    let mut stack = Vec::new();
    for (_, run) in sites {
        visit(run, edges, &mut stack, file)?;
    }
    Ok(())
}

fn strip_unresolved_child_mounts(
    nodes: &mut Vec<KdlNode>,
    in_child_cmd: bool,
    resolved: &BTreeSet<String>,
) {
    nodes.retain(|node| {
        if in_child_cmd
            && node.name().value() == "mount"
            && let Some(run) = node.get("run").and_then(|v| v.as_string())
        {
            return resolved.contains(run);
        }
        true
    });
    for node in nodes.iter_mut() {
        let child_cmd = in_child_cmd || node.name().value() == "cmd";
        if let Some(children) = node.children_mut() {
            strip_unresolved_child_mounts(children.nodes_mut(), child_cmd, resolved);
        }
    }
}

/// Sanitize mounted KDL for `usage-lib` (lifting `nusage-*` extensions and stripping `nusage-decode`), returning the cleaned KDL and any nested `(relative_path, run)` mounts declared inside it.
/// When `keep_child_mounts` is `Some(resolved)`, nested `mount` nodes inside child `cmd` blocks whose `run` is not in `resolved` are temporarily omitted so live routing stays lazy across sibling commands.
pub fn sanitize_mount_kdl_for_usage(
    file: &Path,
    run: &str,
    raw_kdl: &str,
    keep_child_mounts: Option<&BTreeSet<String>>,
) -> Result<(String, Vec<(CommandPath, String)>), Diagnostic> {
    let parsed = parse_mounted_kdl(file, run, raw_kdl)?;
    let usage_kdl = if let Some(resolved) = keep_child_mounts
        && parsed
            .nested_mounts
            .iter()
            .any(|(p, r)| !p.is_root() && !resolved.contains(r))
    {
        let mut doc: KdlDocument = parsed.usage_kdl.parse().map_err(|err| {
            Diagnostic::new(file, format!("mount `{run}` gave invalid KDL: {err}"))
        })?;
        strip_unresolved_child_mounts(doc.nodes_mut(), false, resolved);
        doc.to_string()
    } else {
        parsed.usage_kdl
    };
    Ok((usage_kdl, parsed.nested_mounts))
}

/// Execute a mount command, splicing any prefix global flags after the first shell token as Usage does.
pub fn run_mount_command(run: &str, prefix_flags: &[String]) -> Result<String, String> {
    let cmd = if prefix_flags.is_empty() {
        run.to_string()
    } else {
        let mut tokens =
            usage::shell_words::split(run).map_err(|err| format!("invalid shell syntax: {err}"))?;
        if !tokens.is_empty() {
            tokens.splice(1..1, prefix_flags.iter().cloned());
        }
        usage::shell_words::join(tokens)
    };
    run_mount(&cmd)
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
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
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

fn record_field_type(entry: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for (i, ch) in entry.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ':' if depth == 0 => return Some(entry[i + 1..].trim()),
            _ => {}
        }
    }
    None
}

fn collect_task_types_in_expr(raw: &str, line: usize, out: &mut Vec<(String, usize)>) {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    if is_task_type_name(unquoted) {
        out.push((unquoted.to_string(), line));
        return;
    }
    if let Some(inner) = trimmed
        .strip_prefix("list<")
        .and_then(|s| s.strip_suffix('>'))
    {
        collect_task_types_in_expr(inner, line, out);
    } else if let Some(inner) = trimmed
        .strip_prefix("oneof<")
        .and_then(|s| s.strip_suffix('>'))
    {
        for member in split_type_args(inner) {
            collect_task_types_in_expr(member, line, out);
        }
    } else if let Some(inner) = trimmed
        .strip_prefix("record<")
        .or_else(|| trimmed.strip_prefix("table<"))
        .and_then(|s| s.strip_suffix('>'))
    {
        for field in split_type_args(inner) {
            if let Some(field_ty) = record_field_type(field) {
                collect_task_types_in_expr(field_ty, line, out);
            }
        }
    }
}

/// Collect unique colon-scoped task-backed KDL type references `(task_name, file, line)` declared on `arg`, `flag`, `output`, or `nusage-input` across `assembled`.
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
    for (path, input) in &assembled.inputs {
        let Some(raw) = input.ty.as_deref() else {
            continue;
        };
        let file = assembled
            .headers
            .get(path)
            .or_else(|| assembled.headers.get(&CommandPath::root()))
            .map(|h| h.path.clone())
            .unwrap_or_default();
        let mut refs = Vec::new();
        collect_task_types_in_expr(raw, input.line, &mut refs);
        for (name, line) in refs {
            if seen.insert(name.clone()) {
                out.push((name, file.clone(), line));
            }
        }
    }
    out
}

fn header_task_types(header: &Header) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for node in header.all_nodes() {
        if !matches!(
            node.name.as_str(),
            "arg" | "flag" | "output" | crate::input::NODE
        ) {
            continue;
        }
        let Some(raw) = node.value_type().map(str::trim) else {
            continue;
        };
        collect_task_types_in_expr(raw, node.line, &mut out);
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

    #[cfg(unix)]
    #[test]
    fn mounts_preserve_annotations_decodes_and_nusage_extensions_live_and_supplied() {
        let dir =
            std::env::temp_dir().join(format!("nusage-spec-mount-meta-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mount_kdl = concat!(
            "cmd \"build\" {\n",
            "    flag (int)\"--jobs <n>\"\n",
            "    nusage-effect \"write\" authority=\"workspace\"\n",
            "    nusage-require \"toolchain\"\n",
            "    nusage-input (\"demo:payload\")\"spec\" framing=\"json\"\n",
            "    nusage-error \"BuildFailed\" code=2\n",
            "    output (\"list<string>\")\"text\" default=#true {\n",
            "        nusage-args \"--plain\"\n",
            "        nusage-decode \"lines\"\n",
            "    }\n",
            "}\n",
        );
        let mount_file = dir.join("mounted.kdl");
        fs::write(&mount_file, mount_kdl).unwrap();
        let run = format!("cat '{}'", mount_file.display());
        let script = dir.join("mod.nu");
        fs::write(
            &script,
            format!("#!/usr/bin/env nus\n#USAGE cmd \"run\" {{ mount run={run:?} }}\n$usage\n"),
        )
        .unwrap();

        let build_path = CommandPath(vec!["run".into(), "build".into()]);
        let check = |assembled: &Assembled| {
            let hdr = &assembled.headers[&build_path];
            let jobs = hdr
                .command_nodes()
                .find(|n| n.name == "flag" && n.first.as_deref() == Some("--jobs <n>"))
                .expect("mounted flag header node preserved");
            assert_eq!(jobs.value_type(), Some("int"));
            let out = hdr
                .command_nodes()
                .find(|n| n.name == "output" && n.first.as_deref() == Some("text"))
                .expect("mounted output header node preserved");
            assert_eq!(out.value_type(), Some("list<string>"));
            assert_eq!(out.decode.as_deref(), Some("lines"));
            assert_eq!(
                assembled.output_args(&build_path, "text"),
                Some(["--plain".to_string()].as_slice())
            );
            assert_eq!(
                assembled.effect(&build_path).unwrap().kind,
                crate::effect::EffectKind::Write
            );
            assert_eq!(assembled.requirements(&build_path).len(), 1);
            assert_eq!(
                assembled.requirements(&build_path)[0].capability,
                "toolchain"
            );
            assert_eq!(assembled.input(&build_path).unwrap().name, "spec");
            assert_eq!(assembled.errors(&build_path).unwrap().len(), 1);
        };

        let live = assemble(&script).unwrap();
        check(&live);

        let mut ctx = SpecContext::default();
        ctx.mount_outputs.insert(run, mount_kdl.to_string());
        let supplied = declare_in(&script, &Texts::new(), &ctx).unwrap();
        check(&supplied);
        assert!(
            supplied
                .unresolved
                .iter()
                .any(|d| d.kind == DependencyKind::TaskType && d.name == "demo:payload"),
            "mounted nusage-input task type should be tracked: {:?}",
            supplied.unresolved
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn assemble_spec_text_honors_texts_for_includes_and_cmd_includes() {
        let dir = std::path::absolute("/virtual-nusage-spec-texts").unwrap();
        let main = dir.join("tool.usage.kdl");
        let shared = dir.join("shared.kdl");
        let inc_cmd = dir.join("sub.kdl");
        let mut texts = Texts::new();
        texts.insert(shared, "flag (int)\"--limit <n>\"\n".into());
        texts.insert(
            inc_cmd,
            "cmd \"list\" {\n    output (\"list<string>\")\"json\" framing=\"json\"\n}\n".into(),
        );
        texts.insert(
            main.clone(),
            "name \"tool\"\nbin \"tool\"\ninclude file=\"sub.kdl\"\ncmd \"search\" {\n    include file=\"shared.kdl\"\n}\n".into(),
        );
        let assembled = assemble_in(&main, &texts).unwrap();
        let list = &assembled.headers[&CommandPath(vec!["list".into()])];
        let out = list
            .command_nodes()
            .find(|n| n.name == "output" && n.first.as_deref() == Some("json"))
            .unwrap();
        assert_eq!(out.value_type(), Some("list<string>"));

        let search = &assembled.headers[&CommandPath(vec!["search".into()])];
        let limit = search
            .command_nodes()
            .find(|n| n.name == "flag" && n.first.as_deref() == Some("--limit <n>"))
            .unwrap();
        assert_eq!(limit.value_type(), Some("int"));
    }

    #[test]
    fn task_type_refs_cover_list_record_output_and_nusage_input_without_false_positives() {
        let file = PathBuf::from("types.usage.kdl");
        let spec = concat!(
            "name \"t\"\n",
            "bin \"t\"\n",
            "arg (\"list<demo:item>\")\"<items>\"\n",
            "flag (\"record<name:string, owner:demo:user, tags:list<//pkg/sub:tag>>\")\"--meta <m>\"\n",
            "nusage-input (\"oneof<demo:in_ty, nothing>\")\"body\" framing=\"json\"\n",
            "output (\"table<id: int, val: demo:out_ty>\")\"json\" default=#true\n",
        );
        let texts = Texts::from([(file.clone(), spec.to_string())]);
        let assembled = assemble_in(&file, &texts).unwrap();
        let names: Vec<String> = task_type_refs(&assembled)
            .into_iter()
            .map(|(n, _, _)| n)
            .collect();
        assert_eq!(
            names,
            vec![
                "demo:item",
                "demo:user",
                "//pkg/sub:tag",
                "demo:out_ty",
                "demo:in_ty",
            ]
        );
    }

    #[test]
    fn assembled_effect_propagates_usage_spec_command_effect() {
        let spec = concat!(
            "name \"demo\"\n",
            "bin \"demo\"\n",
            "nusage-effect \"read\" authority=\"workspace\"\n",
            "cmd \"inspect\" effect=\"read\"\n",
            "cmd \"purge\" effect=\"destructive\"\n",
            "cmd \"logs\" {\n",
            "    flag \"--clear\" effect=\"destructive\"\n",
            "}\n",
            "cmd \"inherit\"\n",
        );
        let assembled = assemble_text("demo", spec).unwrap();
        assert_eq!(
            assembled
                .effect(&CommandPath(vec!["inspect".into()]))
                .unwrap()
                .kind,
            crate::effect::EffectKind::Read
        );
        assert_eq!(
            assembled
                .effect(&CommandPath(vec!["purge".into()]))
                .unwrap()
                .kind,
            crate::effect::EffectKind::Mutate
        );
        assert_eq!(
            assembled
                .effect(&CommandPath(vec!["logs".into()]))
                .unwrap()
                .kind,
            crate::effect::EffectKind::Mutate
        );
        assert_eq!(
            assembled
                .effect(&CommandPath(vec!["inherit".into()]))
                .unwrap()
                .kind,
            crate::effect::EffectKind::Read
        );
    }

    #[test]
    fn cyclic_mounts_fail_cleanly_while_diamond_mounts_succeed() {
        let dir = std::env::temp_dir().join(format!("nusage-mount-cycle-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("tool.nu");
        fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE mount run=\"A\"\n$usage\n",
        )
        .unwrap();

        // Direct self-cycle `A -> A` must return a clean diagnostic, not stack-overflow.
        let mut cyc = SpecContext::default();
        cyc.mount_outputs
            .insert("A".into(), "mount run=\"A\"\n".into());
        let err = declare_in(&script, &Texts::new(), &cyc).unwrap_err();
        assert!(err.message.contains("cyclic mount"), "{err}");

        // Indirect cycle `A -> B -> A` must also return a clean diagnostic.
        let mut cyc2 = SpecContext::default();
        cyc2.mount_outputs
            .insert("A".into(), "mount run=\"B\"\n".into());
        cyc2.mount_outputs
            .insert("B".into(), "mount run=\"A\"\n".into());
        let err2 = declare_in(&script, &Texts::new(), &cyc2).unwrap_err();
        assert!(err2.message.contains("cyclic mount"), "{err2}");

        // Legitimate diamond mount (`cmd left` and `cmd right` both mount `shared`) succeeds.
        let diamond_script = dir.join("diamond.nu");
        fs::write(
            &diamond_script,
            "#!/usr/bin/env nus\n#USAGE cmd \"left\" { mount run=\"shared\" }\n#USAGE cmd \"right\" { mount run=\"shared\" }\n$usage\n",
        )
        .unwrap();
        let mut diamond = SpecContext::default();
        diamond
            .mount_outputs
            .insert("shared".into(), "flag (int)\"--jobs <n>\"\n".into());
        let assembled = declare_in(&diamond_script, &Texts::new(), &diamond).unwrap();
        for branch in ["left", "right"] {
            let hdr = &assembled.headers[&CommandPath(vec![branch.into()])];
            let flag = hdr
                .command_nodes()
                .rfind(|n| n.name == "flag" && n.first.as_deref() == Some("--jobs <n>"))
                .unwrap();
            assert_eq!(flag.value_type(), Some("int"), "{branch}");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
