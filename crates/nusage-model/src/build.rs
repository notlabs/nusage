use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{CompareTypes, Span, Type};
use nusage_spec::{
    Assembled, CommandPath, Diagnostic, ErrorChannel, ErrorMatcher, ErrorSpec, Header, HeaderNode,
    InputSpec, ProviderKind, Source, SpecContext,
};
use usage::{SpecArg, SpecCommand, SpecComplete, SpecFlag, SpecOutput};

use crate::{
    AncestorUsage, Body, Command, CommandTree, CommandUsage, Completer, Conversion, Decoder,
    Encoder, ErrorVariant, Execution, Framing, GraphqlCall, GrpcCall, InputReplacement, McpCall,
    NuType, OutputContract, OutputHints, Param, ParamKind, ParamUsage, ProtocolService, Request,
    ResolvedBody, ResolvedParam, RpcCall, Service, Structured, StructuredError, StructuredInput,
    TaskType, Value, Wire,
};

/// Header nodes that have a native place in the module and so do not become attributes.
const NATIVE_NODES: &[&str] = &[
    "name",
    "bin",
    "about",
    "long_about",
    "about_long",
    "about_md",
];

/// Build the command model from an assembled spec.
pub fn model(assembled: &Assembled) -> Result<CommandTree, Diagnostic> {
    model_with_context(assembled, None)
}

/// Build the command model from an assembled spec with explicitly supplied host facts (`SpecContext`).
pub fn model_with_context(
    assembled: &Assembled,
    spec_context: Option<&SpecContext>,
) -> Result<CommandTree, Diagnostic> {
    model_with_handlers(
        assembled,
        spec_context,
        &nusage_spec::Texts::new(),
        &mut Vec::new(),
    )
}

/// Keep resolved signatures available to the editor even while a member is misspelled.
pub fn model_with_handlers(
    assembled: &Assembled,
    spec_context: Option<&SpecContext>,
    texts: &nusage_spec::Texts,
    handlers: &mut Vec<crate::HandlerView>,
) -> Result<CommandTree, Diagnostic> {
    build(assembled, spec_context, texts, handlers, false)
}

/// Keep the public Usage signature so callers can select an output even when a typed reader can choose one automatically.
pub fn task_model(assembled: &Assembled, context: &SpecContext) -> Result<CommandTree, Diagnostic> {
    build(
        assembled,
        Some(context),
        &nusage_spec::Texts::new(),
        &mut Vec::new(),
        true,
    )
}

fn build(
    assembled: &Assembled,
    spec_context: Option<&SpecContext>,
    texts: &nusage_spec::Texts,
    handlers: &mut Vec<crate::HandlerView>,
    public_task: bool,
) -> Result<CommandTree, Diagnostic> {
    let providers: BTreeSet<&CommandPath> =
        assembled.providers.iter().map(|p| &p.provider).collect();
    let completers = assembled
        .providers
        .iter()
        .map(|p| (p.key(), &p.provider))
        .collect();
    let ctx = Context {
        public_task,
        assembled,
        providers,
        completers,
        spec_context,
        texts,
    };
    let mut commands = Vec::new();
    ctx.visit(&assembled.spec.cmd, CommandPath::root(), &[], &mut commands)?;
    crate::dispatch::resolve(assembled, &mut commands, texts, handlers)?;
    let protocol = assembled.protocol.as_ref().map(|p| match p {
        nusage_spec::protocol::Protocol::Http(_) => unreachable!("HTTP stored in assembled.http"),
        nusage_spec::protocol::Protocol::Graphql(g) => ProtocolService::Graphql {
            endpoint: g.endpoint.clone(),
            auths: g.auths.clone(),
        },
        nusage_spec::protocol::Protocol::Rpc(r) => ProtocolService::Rpc {
            transport: r.transport,
            endpoint: r.endpoint.clone(),
            command: r.command.clone(),
            args: r.args.clone(),
            framing: r.framing,
            omit_jsonrpc: r.omit_jsonrpc,
            auths: r.auths.clone(),
        },
        nusage_spec::protocol::Protocol::Mcp(m) => ProtocolService::Mcp {
            transport: m.transport,
            endpoint: m.endpoint.clone(),
            command: m.command.clone(),
            args: m.args.clone(),
            session_id: m.session_id.clone(),
            auths: m.auths.clone(),
        },
        nusage_spec::protocol::Protocol::Grpc(g) => ProtocolService::Grpc {
            endpoint: g.endpoint.clone(),
            descriptor: g.descriptor.clone(),
            reflection: g.reflection,
            auths: g.auths.clone(),
        },
    });
    Ok(CommandTree {
        unresolved: assembled.unresolved.clone(),
        bin: assembled.spec.bin.clone(),
        commands,
        service: assembled.http.as_ref().map(|http| Service {
            base: http.base.clone(),
            auths: http.auths.clone(),
        }),
        protocol,
    })
}

struct Context<'a> {
    public_task: bool,
    assembled: &'a Assembled,
    providers: BTreeSet<&'a CommandPath>,
    completers: BTreeMap<(&'a CommandPath, ProviderKind, &'a str), &'a CommandPath>,
    spec_context: Option<&'a SpecContext>,
    texts: &'a nusage_spec::Texts,
}

/// A command with its path and declaration; a chain of them runs from the root down.
#[derive(Clone, Copy)]
struct Level<'a> {
    path: &'a CommandPath,
    cmd: &'a SpecCommand,
    header: &'a Header,
}

/// A completer and, when usage declared one, the `complete type=` it carries.
type Found = Option<(Completer, Option<String>)>;

impl From<&SpecCommand> for CommandUsage {
    fn from(cmd: &SpecCommand) -> Self {
        Self {
            aliases: Vec::new(),
            outputs: Vec::new(),
            output_hints: BTreeMap::new(),
            select: None,
            hidden: cmd.hide,
            groups: cmd.groups.clone(),
            hidden_flags: Vec::new(),
            ancestors: Vec::new(),
            clause: cmd.clause.clone(),
            available_if: cmd.available_if.clone(),
            unknown_flags: cmd.unknown_flags,
            subcommand_required: cmd.subcommand_required,
            arg_required_else_help: cmd.arg_required_else_help,
            args_override_self: cmd.args_override_self,
            subcommand_negates_reqs: cmd.subcommand_negates_reqs,
            args_conflicts_with_subcommands: cmd.args_conflicts_with_subcommands,
            subcommand_precedence_over_arg: cmd.subcommand_precedence_over_arg,
            allow_missing_positional: cmd.allow_missing_positional,
            dont_delimit_trailing_values: cmd.dont_delimit_trailing_values,
            external_subcommand: cmd.external_subcommand,
            restart_token: cmd.restart_token.clone(),
        }
    }
}

// Usage waives positive requirements on descent only for the declaring command
// that opted into subcommand_negates_reqs. Conflicts and exclusivity still apply.
fn waive_requirements(flag: &mut SpecFlag) {
    flag.required = false;
    flag.required_if.clear();
    flag.required_if_eq.clear();
    flag.required_if_eq_all.clear();
    flag.required_unless.clear();
    flag.required_unless_all.clear();
    flag.requires.clear();
    flag.requires_if.clear();
}

/// The aliases of `cmd` that Usage resolves to it under `parent`: a sibling's name, then the first declaration of an alias, comes before the rest.
fn selecting_aliases(parent: &SpecCommand, cmd: &SpecCommand) -> Vec<String> {
    let mut aliases: Vec<String> = Vec::new();
    for alias in cmd.aliases.iter().chain(&cmd.hidden_aliases) {
        let selects = parent
            .find_subcommand(alias)
            .is_some_and(|found| found.name == cmd.name);
        if selects && *alias != cmd.name && !aliases.contains(alias) {
            aliases.push(alias.clone());
        }
    }
    aliases
}

impl CommandUsage {
    fn for_path(cmd: &SpecCommand, ancestors: &[Level<'_>]) -> Self {
        let mut usage = Self::from(cmd);
        usage.hidden |= ancestors.iter().any(|parent| parent.cmd.hide);
        if let Some(parent) = ancestors.last() {
            usage.aliases = selecting_aliases(parent.cmd, cmd);
        }
        let mut groups = Vec::new();
        for parent in ancestors {
            groups.extend(parent.cmd.groups.iter().cloned().map(|mut group| {
                group.required &= !parent.cmd.subcommand_negates_reqs;
                group
            }));
        }
        groups.append(&mut usage.groups);
        usage.groups = groups;

        // Usage's available_flags covers the selected command. For parent-only
        // relationship targets, parse::ancestor_flags stops at the mount and
        // keeps the innermost declaration of each name.
        let mut names: BTreeSet<_> = cmd.flags.iter().map(|f| &f.name).collect();
        let mut in_scope = true;
        for parent in ancestors.iter().rev() {
            in_scope &= !cmd.mounted || parent.cmd.mounted;
            let mut flags: Vec<_> = parent
                .cmd
                .flags
                .iter()
                .filter(|flag| {
                    in_scope && names.insert(&flag.name) && !flag.global && !flag.builtin
                })
                .cloned()
                .collect();
            let mut args = parent.cmd.args.clone();
            if parent.cmd.subcommand_negates_reqs {
                flags.iter_mut().for_each(waive_requirements);
                for arg in &mut args {
                    arg.required = false;
                    arg.required_if.clear();
                    arg.required_if_eq.clear();
                    arg.required_if_eq_all.clear();
                    arg.required_unless.clear();
                    arg.required_unless_all.clear();
                    arg.requires.clear();
                }
            }
            if !flags.is_empty() || !args.is_empty() {
                usage.ancestors.push(AncestorUsage {
                    path: parent.path.clone(),
                    flags,
                    args,
                });
            }
        }
        usage.ancestors.reverse();
        usage
    }
}

impl Context<'_> {
    fn visit(
        &self,
        cmd: &SpecCommand,
        path: CommandPath,
        ancestors: &[Level<'_>],
        out: &mut Vec<Command>,
    ) -> Result<(), Diagnostic> {
        let header = self.assembled.headers.get(&path).ok_or_else(|| {
            Diagnostic::new(
                self.source_path(),
                format!("`{path}` has no declaration; assembly should have recorded one"),
            )
        })?;
        let execution = match &self.assembled.source {
            Source::Scripts { .. } => {
                let body = self.assembled.body(&path).ok_or_else(|| {
                    Diagnostic::new(
                        &header.path,
                        format!(
                            "`{path}` has no script: a command an `include` adds to a script \
                             tree has nothing to run"
                        ),
                    )
                })?;
                Execution::Script(body.to_path_buf())
            }
            Source::Binary => Execution::External,
        };
        let is_provider = self.providers.contains(&path);
        let here = Level {
            path: &path,
            cmd,
            header,
        };
        let chain: Vec<Level<'_>> = ancestors.iter().copied().chain([here]).collect();
        let cmds: Vec<&SpecCommand> = chain.iter().map(|level| level.cmd).collect();
        let mut usage = CommandUsage::for_path(cmd, ancestors);

        // The clause repeats. Each member keeps its declared cardinality within the row.
        let mut positionals = cmd
            .args
            .iter()
            .map(|arg| (arg, false))
            .chain(
                cmd.clause
                    .iter()
                    .flat_map(|clause| clause.args.iter())
                    .map(|arg| (arg, true)),
            )
            .map(|(arg, clause)| self.positional(arg, here, clause))
            .collect::<Result<Vec<_>, _>>()?;

        // A binary mount supplies its subcommands in the caller's directory. Keep
        // their argv open and let Usage discover them at completion time.
        if matches!(execution, Execution::External)
            && !cmd.mounts.is_empty()
            && cmd.args.is_empty()
            && cmd.clause.is_none()
        {
            let args = SpecArg::builder()
                .name("args")
                .var(true)
                .double_dash(usage::SpecDoubleDashChoices::Automatic)
                .build();
            let mut tail = self.positional(&args, here, false)?;
            tail.usage = None;
            tail.completer = Some(Completer::Spec);
            positionals.push(tail);
        }

        // The flags usage resolves for this command: its own, and the globals above it merged
        // by name, as the parser accepts them. usage lists them by name; here they go in
        // declaration order, the root's first. Each is built where it is declared, so its
        // annotation and completer are read from the right declaration.
        let flags = if is_provider {
            Vec::new()
        } else {
            let mut available = usage::available_flags(&cmds);
            let mut flags = Vec::new();
            let declares = |level: &Level<'_>, effective: &usage::SpecFlag| {
                level
                    .cmd
                    .flags
                    .iter()
                    .chain(
                        level
                            .cmd
                            .clause
                            .iter()
                            .flat_map(|clause| clause.flags.iter()),
                    )
                    .any(|flag| flag.name == effective.name && flag.global == effective.global)
            };
            for level in &chain {
                let declared = level.cmd.flags.iter().map(|flag| (flag, false)).chain(
                    level
                        .cmd
                        .clause
                        .iter()
                        .flat_map(|clause| clause.flags.iter())
                        .map(|flag| (flag, true)),
                );
                for (declared, clause) in declared {
                    let Some(index) = available.iter().position(|f| f.name == declared.name) else {
                        continue;
                    };
                    let mut flag = available.remove(index);
                    if flag.builtin {
                        continue;
                    }
                    // A local redeclaration can add aliases to a global while
                    // Usage keeps the inherited argument and its provider.
                    let owner = if clause {
                        level
                    } else {
                        chain
                            .iter()
                            .rev()
                            .find(|level| declares(level, &flag))
                            .unwrap_or(level)
                    };
                    if owner.path != &path && owner.cmd.subcommand_negates_reqs {
                        waive_requirements(Arc::make_mut(&mut flag));
                    }
                    if flag.hide && !clause {
                        usage.hidden_flags.push(Arc::unwrap_or_clone(flag));
                        continue;
                    }
                    let mut param = self.flag_param(&flag, *owner, clause)?;
                    param.inherited = owner.path != &path;
                    flags.push(param);
                }
            }
            // Anything usage adds beyond the declarations, such as a flagset's.
            for flag in available {
                if flag.hide && !flag.builtin {
                    usage.hidden_flags.push(Arc::unwrap_or_clone(flag));
                } else if !flag.builtin {
                    flags.push(self.flag_param(&flag, here, false)?);
                }
            }
            flags
        };

        // The outputs usage resolves for this command: the spec's, merged by name with each
        // command's down the chain, hidden ones removed. A script's value is what its default
        // output describes; a binary can be asked for any of its outputs, and the annotation
        // of each is on its declaration: the deepest command declaring an output by that
        // name, else the spec's top level.
        let outputs = usage::effective_outputs_ref(&self.assembled.spec, cmds.iter().copied());
        for out in &outputs {
            let node = output_node(&chain, &out.name);
            let args = self.assembled.output_args(&path, &out.name);
            let hints = OutputHints {
                ty: node
                    .and_then(HeaderNode::value_type)
                    .map(|name| NuType(name.to_owned())),
                decoder: node
                    .and_then(|node| node.decode.clone())
                    .map(Decoder::Pipeline),
                args: args.map(<[_]>::to_vec),
                selector: args
                    .map(|words| selector_flags(&cmds, words))
                    .unwrap_or_default(),
            };
            if hints.ty.is_some() || hints.decoder.is_some() || hints.args.is_some() {
                usage.output_hints.insert(out.name.clone(), hints);
            }
        }
        let (output, structured, flags) = match &execution {
            Execution::Script(_) | Execution::Handler { .. } => {
                check_usage_keys(
                    here,
                    "args",
                    &positionals,
                    usage
                        .ancestors
                        .iter()
                        .flat_map(|a| &a.args)
                        .map(|arg| &arg.name),
                )?;
                check_usage_keys(
                    here,
                    "flags",
                    &flags,
                    usage
                        .hidden_flags
                        .iter()
                        .chain(usage.ancestors.iter().flat_map(|a| &a.flags))
                        .map(|flag| &flag.name),
                )?;
                let select = usage::effective_select_ref(&self.assembled.spec, &cmds);
                let (output, structured) = script_output(&outputs, select.as_deref(), &chain)
                    .map_err(|message| Diagnostic::new(&header.path, message))?;
                (output, structured, flags)
            }
            _ => {
                let select = usage::effective_select_ref(&self.assembled.spec, &cmds);
                let args = |name: &str| self.assembled.output_args(&path, name);
                let structured =
                    structured_output(&outputs, select.as_deref(), &usage.output_hints, false)
                        .map_err(|message| Diagnostic::new(&header.path, message))?;
                // The wrapper owns the selectors: a flag that picks an output is not a
                // parameter, since the wrapper asks for its structured output itself and the
                // binary alone, `^tool`, gives the others. That is every flag an output's
                // `nusage-args` names too, `--template` in `--template json(self)`.
                let named: Vec<&str> = outputs
                    .iter()
                    .filter_map(|output| args(&output.name))
                    .flatten()
                    .filter_map(|word| nusage_spec::flag_word(word))
                    .collect();
                let selectors: Vec<&str> = outputs
                    .iter()
                    .filter_map(|output| output.select.as_deref())
                    .chain(select.as_deref())
                    .chain(named)
                    .collect();
                let flags = flags
                    .into_iter()
                    .filter(|flag| {
                        self.public_task
                            || !selectors.iter().any(|selector| flag_named(flag, selector))
                    })
                    .collect();
                let output = match &structured {
                    Some(structured) => structured.ty.clone(),
                    None => default_output(&outputs)
                        .and_then(|out| {
                            output_annotation(&chain, &out.name).or_else(|| {
                                out.media_type
                                    .as_deref()
                                    .filter(|mt| is_binary_media_type(mt))
                                    .map(|_| NuType("binary".into()))
                            })
                        })
                        .or_else(|| Some(NuType("string".into()))),
                };
                (output, structured, flags)
            }
        };

        disambiguate_positionals(&mut positionals, &flags);

        if is_provider {
            if !positionals.is_empty() || !cmd.flags.is_empty() {
                let line = header
                    .nodes
                    .iter()
                    .find(|node| matches!(node.name.as_str(), "arg" | "flag"))
                    .map(|node| node.line)
                    .unwrap_or(1);
                return Err(Diagnostic::new(
                    &header.path,
                    "a completion provider cannot declare parameters: Nushell binds only the \
                     completion token when it calls a completer, so any flag or argument would \
                     be unbound",
                )
                .at_line(line));
            }
            match &output {
                Some(ty) if ty.as_str().starts_with("list<") => {}
                _ => {
                    return Err(Diagnostic::new(
                        &header.path,
                        "a completion provider must declare its output as a list, for example \
                         `output (\"list<string>\")\"nuon\" default=#true`",
                    ));
                }
            }
        }

        // With a mapping, a binary's command is a call of the service, resolved now that
        // the parameters are known.
        let has_visible_subs = cmd.subcommands.values().any(|sub| !sub.hide);
        let execution = match (&execution, &self.assembled.http, &self.assembled.protocol) {
            (Execution::External, Some(http), _) => match http.commands.get(&path) {
                Some(request) => Execution::Request(self.request(
                    request,
                    &path,
                    &positionals,
                    &flags,
                    header,
                )?),
                None if path.is_root() || has_visible_subs => Execution::Service,
                None => {
                    return Err(Diagnostic::new(
                        &header.path,
                        format!("`{path}` has no request in the HTTP mapping"),
                    ));
                }
            },
            (Execution::External, None, Some(proto)) => self.protocol_execution(
                proto,
                &path,
                has_visible_subs,
                &positionals,
                &flags,
                header,
            )?,
            _ => execution,
        };

        let raw_errors = self.assembled.errors(&path)?;
        let errors = lower_errors(&raw_errors, &execution, &path, header)?;
        let input = match self.assembled.input(&path) {
            Some(spec) => lower_input(&spec, &execution, &positionals, &flags, &path, header)?,
            None => None,
        };
        let requirements = self.assembled.requirements(&path);

        let attributes = header
            .nodes
            .iter()
            .filter(|node| !NATIVE_NODES.contains(&node.name.as_str()))
            .map(|node| node.text.clone())
            .collect();

        out.push(Command {
            path: path.clone(),
            usage: CommandUsage {
                outputs,
                select: usage::effective_select_ref(&self.assembled.spec, &cmds),
                unknown_flags: cmds
                    .iter()
                    .rev()
                    .find_map(|cmd| cmd.unknown_flags)
                    .or(self.assembled.spec.unknown_flags),
                ..usage
            },
            about: header.about.clone(),
            about_long: header.about_long.clone(),
            clause: cmd.clause.as_ref().map(|clause| clause.name.clone()),
            positionals,
            flags,
            output,
            structured,
            attributes,
            execution,
            effect: self.assembled.effect(&path),
            requirements,
            input,
            errors,
            is_provider,
        });

        let (first, rest): (Vec<_>, Vec<_>) = cmd
            .subcommands
            .iter()
            .partition(|(name, _)| self.providers.contains(&path.child(name)));
        // A hidden script still needs an implementation. External commands
        // can be invoked directly through the binary.
        for (name, sub) in first.into_iter().chain(rest) {
            if sub.hide && matches!(self.assembled.source, Source::Binary) {
                continue;
            }
            self.visit(sub, path.child(name), &chain, out)?;
        }
        Ok(())
    }

    fn source_path(&self) -> std::path::PathBuf {
        self.assembled
            .headers
            .get(&CommandPath::root())
            .map(|header| header.path.clone())
            .unwrap_or_default()
    }

    /// Keep a deferred task argument in its wire representation until its module is available.
    /// The dependency remains visible on the tree.
    fn declared_type<'n>(&self, level: Level<'_>, node: Option<&'n HeaderNode>) -> Option<&'n str> {
        let node = node?;
        if self.assembled.unresolved.iter().any(|d| {
            d.kind == nusage_spec::DependencyKind::TaskType
                && &d.command == level.path
                && d.line == Some(node.line)
        }) {
            return Some("string");
        }
        node.value_type()
    }

    /// A positional as declared at `level`.
    fn positional(
        &self,
        arg: &SpecArg,
        level: Level<'_>,
        clause: bool,
    ) -> Result<Param, Diagnostic> {
        let node = arg_node(level.header, arg, clause);
        let found = self.completer_for(arg, level, ProviderKind::Arg, &arg.name)?;
        let (ty, task_types) = resolve_param_type(
            self.declared_type(level, node),
            arg,
            &found,
            level.header,
            node,
            self.spec_context,
            self.texts,
        )?;
        let kind = if arg.var {
            ParamKind::Rest
        } else if arg.required {
            ParamKind::Required
        } else {
            ParamKind::Optional
        };
        let default = match kind {
            // Usage only fills positional defaults outside clause instances.
            _ if clause => None,
            ParamKind::Rest if !arg.default.is_empty() => Some(list_default(
                &arg.default,
                arg.delimiter,
                &ty,
                !task_types.is_empty(),
                level.header,
                node,
            )?),
            ParamKind::Rest => None,
            _ => arg
                .default
                .first()
                .map(|text| param_default(text, &ty, !task_types.is_empty(), level.header, node))
                .transpose()?,
        };
        let key = snake(&arg.name);
        Ok(Param {
            usage: Some(ParamUsage::Arg(Box::new(arg.clone()))),
            usage_name: arg.name.clone(),
            double_dash: arg.double_dash.clone(),
            require_equals: false,
            var: variable(&key),
            key,
            kind,
            ty,
            task_types,
            long: None,
            short: None,
            completer: found.map(|(completer, _)| completer),
            default,
            negate: None,
            doc: arg.help.clone(),
            inherited: false,
            clause,
        })
    }

    /// The mapping's request for the command, each parameter on the wire resolved to the variable of the positional or flag that carries it, and the body's input type read from its schema.
    fn request(
        &self,
        mapped: &nusage_spec::http::Request,
        path: &CommandPath,
        positionals: &[Param],
        flags: &[Param],
        header: &Header,
    ) -> Result<Request, Diagnostic> {
        let mut params = Vec::new();
        for wire in &mapped.params {
            let among = match wire.location {
                crate::Location::Path => positionals,
                crate::Location::Query | crate::Location::Header | crate::Location::Cookie => flags,
            };
            let param = among
                .iter()
                .find(|param| param.usage_name == wire.param)
                .ok_or_else(|| {
                    Diagnostic::new(
                        &header.path,
                        format!(
                            "`{path}`: the HTTP mapping sends `{}` as parameter `{}`, which the                              spec does not declare",
                            wire.name, wire.param
                        ),
                    )
                })?;
            params.push(Wire {
                location: wire.location,
                name: wire.name.clone(),
                var: param.var.clone(),
            });
        }
        let body = match &mapped.body {
            Some(body) => {
                let ty = match &body.schema {
                    Some(schema) => {
                        let shape = nushell_schema::shape(schema).map_err(|why| {
                            Diagnostic::new(
                                &header.path,
                                format!("`{path}`: the schema of the request body: {why}"),
                            )
                        })?;
                        let mut read_only = BTreeSet::new();
                        if let Ok(schema) = serde_json::from_str(schema) {
                            read_only_fields(&schema, &schema, &mut read_only);
                        }
                        Some(required_columns(&shape.ty, &read_only).map_err(|why| {
                            Diagnostic::new(
                                &header.path,
                                format!("`{path}`: the type of the request body: {why}"),
                            )
                        })?)
                    }
                    None => None,
                };
                Some(Body {
                    media: body.media.clone(),
                    ty,
                    schema: body.schema.clone(),
                    required: body.required,
                })
            }
            None => None,
        };
        Ok(Request {
            method: mapped.method.clone(),
            path: mapped.path.clone(),
            params,
            body,
        })
    }

    fn protocol_execution(
        &self,
        proto: &nusage_spec::protocol::Protocol,
        path: &CommandPath,
        has_visible_subs: bool,
        positionals: &[Param],
        flags: &[Param],
        header: &Header,
    ) -> Result<Execution, Diagnostic> {
        let lookup = |name: &str, is_arg: bool| -> Result<String, Diagnostic> {
            let list = if is_arg { positionals } else { flags };
            list.iter()
                .find(|p| p.usage_name == name)
                .or_else(|| {
                    // Fallback across both when mapping didn't distinguish arg vs flag.
                    positionals
                        .iter()
                        .chain(flags.iter())
                        .find(|p| p.usage_name == name)
                })
                .map(|p| p.var.clone())
                .ok_or_else(|| {
                    Diagnostic::new(
                        &header.path,
                        format!("`{path}`: protocol mapping names parameter `{name}`, which the spec does not declare"),
                    )
                })
        };
        let resolve_bindings = |bindings: &[nusage_spec::protocol::ParamBinding]| -> Result<Vec<ResolvedParam>, Diagnostic> {
            bindings
                .iter()
                .map(|b| {
                    Ok(ResolvedParam {
                        wire: b.wire.clone(),
                        var: lookup(&b.param, b.is_arg)?,
                        json: b.json,
                    })
                })
                .collect()
        };
        let resolve_body = |body: &Option<nusage_spec::protocol::BodyBinding>| -> Result<Option<ResolvedBody>, Diagnostic> {
            let Some(body) = body else {
                return Ok(None);
            };
            let ty = match &body.schema {
                Some(schema) => {
                    let shape = nushell_schema::shape(schema).map_err(|why| {
                        Diagnostic::new(
                            &header.path,
                            format!("`{path}`: the schema of the request body: {why}"),
                        )
                    })?;
                    Some(required_columns(&shape.ty, &BTreeSet::new()).map_err(|why| {
                        Diagnostic::new(
                            &header.path,
                            format!("`{path}`: the type of the request body: {why}"),
                        )
                    })?)
                }
                None => None,
            };
            Ok(Some(ResolvedBody {
                wire: body.wire.clone(),
                ty,
                required: body.required,
                index: body.index,
            }))
        };

        match proto {
            nusage_spec::protocol::Protocol::Http(_) => unreachable!(),
            nusage_spec::protocol::Protocol::Graphql(gql) => match gql.commands.get(path) {
                Some(op) => Ok(Execution::Graphql(GraphqlCall {
                    operation: op.operation.clone(),
                    operation_name: op.operation_name.clone(),
                    field: op.field.clone(),
                    document: op.document.clone(),
                    default_selection: op.default_selection.clone(),
                    selections: op.selections.clone(),
                    select_var: op
                        .select_flag
                        .as_deref()
                        .map(|f| lookup(f, false))
                        .transpose()?,
                    fields_var: op
                        .fields_flag
                        .as_deref()
                        .map(|f| lookup(f, false))
                        .transpose()?,
                    raw: op.raw,
                    query_var: op
                        .query_arg
                        .as_deref()
                        .map(|a| lookup(a, true))
                        .transpose()?,
                    variables_var: op
                        .variables_flag
                        .as_deref()
                        .map(|f| lookup(f, false))
                        .transpose()?,
                    vars: resolve_bindings(&op.vars)?,
                    body_var: resolve_body(&op.body_var)?,
                })),
                None if path.is_root() || has_visible_subs => Ok(Execution::Service),
                None => Err(Diagnostic::new(
                    &header.path,
                    format!("`{path}` has no operation in the GraphQL mapping"),
                )),
            },
            nusage_spec::protocol::Protocol::Rpc(rpc) => match rpc.commands.get(path) {
                Some(op) => Ok(Execution::Rpc(RpcCall {
                    method: op.method.clone(),
                    param_structure: op.param_structure,
                    notification: op.notification,
                    streaming: op.streaming,
                    event: op.event,
                    params: resolve_bindings(&op.params)?,
                    body: resolve_body(&op.body)?,
                })),
                None if path.is_root() || has_visible_subs => Ok(Execution::Service),
                None => Err(Diagnostic::new(
                    &header.path,
                    format!("`{path}` has no method in the RPC mapping"),
                )),
            },
            nusage_spec::protocol::Protocol::Mcp(mcp) => match mcp.commands.get(path) {
                Some(op) => Ok(Execution::Mcp(McpCall {
                    kind: op.kind,
                    target: op.target.clone(),
                    uri_var: op
                        .uri_param
                        .as_deref()
                        .map(|a| lookup(a, true))
                        .transpose()?,
                    args: resolve_bindings(&op.args)?,
                    body: resolve_body(&op.body)?,
                })),
                None if path.is_root() || has_visible_subs => Ok(Execution::Service),
                None => Err(Diagnostic::new(
                    &header.path,
                    format!("`{path}` has no binding in the MCP mapping"),
                )),
            },
            nusage_spec::protocol::Protocol::Grpc(grpc) => match grpc.commands.get(path) {
                Some(op) => Ok(Execution::Grpc(GrpcCall {
                    service: op.service.clone(),
                    method: op.method.clone(),
                    request: op.request.clone(),
                    response: op.response.clone(),
                    streaming: op.streaming,
                    fields: resolve_bindings(&op.fields)?,
                    body: resolve_body(&op.body)?,
                })),
                None if path.is_root() || has_visible_subs => Ok(Execution::Service),
                None => Err(Diagnostic::new(
                    &header.path,
                    format!("`{path}` has no RPC in the gRPC mapping"),
                )),
            },
        }
    }

    /// A flag as declared at `level`, the command that declares it.
    fn flag_param(
        &self,
        flag: &Arc<SpecFlag>,
        level: Level<'_>,
        clause: bool,
    ) -> Result<Param, Diagnostic> {
        let node = flag_node(level.header, flag, clause);
        let long = flag.long.first().cloned();
        let short = flag.short.first().copied();
        // Usage parses a valueless flag's fallback as a boolean, including for counts.
        let switch = flag
            .default
            .first()
            .map(|s| Param::TRUE_FALLBACKS.contains(&s.as_str()));
        let (kind, ty, task_types, default, completer) = match (&flag.arg, flag.count, flag.var) {
            (None, true, _) => {
                let count = if flag.var {
                    flag.default.len() as i64
                } else {
                    i64::from(switch.unwrap_or_default())
                };
                (
                    ParamKind::Count,
                    NuType("int".into()),
                    Vec::new(),
                    Some(Value::int(count, Span::unknown())),
                    None,
                )
            }
            (None, false, _) => {
                let ty = NuType("bool".into());
                let default = switch.map(|on| Value::bool(on, Span::unknown()));
                (ParamKind::Switch, ty, Vec::new(), default, None)
            }
            (Some(arg), _, repeated) => {
                let found = self.completer_for(arg, level, ProviderKind::Flag, &flag.name)?;
                let (ty, task_types) = resolve_param_type(
                    self.declared_type(level, node),
                    arg,
                    &found,
                    level.header,
                    node,
                    self.spec_context,
                    self.texts,
                )?;
                let completer = found.map(|(completer, _)| completer);
                let defaults = if flag.default.is_empty() {
                    &arg.default
                } else {
                    &flag.default
                };
                // A flag given several times, or one taking several values, is a list.
                if repeated || arg.var {
                    // Nu applies an inline choice to the whole list. The binary
                    // completer replaces just the element under the cursor.
                    let completer = match (&self.assembled.source, completer) {
                        (Source::Binary, Some(Completer::Inline(_))) => Some(Completer::Spec),
                        (_, other) => other,
                    };
                    let default = list_default(
                        defaults,
                        arg.delimiter,
                        &ty,
                        !task_types.is_empty(),
                        level.header,
                        node,
                    )?;
                    (
                        ParamKind::Repeated,
                        ty,
                        task_types,
                        Some(default),
                        completer,
                    )
                } else {
                    let default = defaults
                        .first()
                        .map(|text| {
                            param_default(text, &ty, !task_types.is_empty(), level.header, node)
                        })
                        .transpose()?;
                    (ParamKind::Valued, ty, task_types, default, completer)
                }
            }
        };
        let key = snake(&flag.name);
        let var = flag_variable(long.as_deref(), &flag.name);
        Ok(Param {
            usage: Some(ParamUsage::Flag(Arc::clone(flag))),
            usage_name: flag.name.clone(),
            double_dash: usage::SpecDoubleDashChoices::Optional,
            require_equals: flag.require_equals,
            var,
            key,
            kind,
            ty,
            task_types,
            long,
            short,
            completer,
            default,
            negate: flag
                .negate
                .as_deref()
                .map(|negate| negate.trim_start_matches('-').to_string()),
            doc: flag.help.clone(),
            inherited: false,
            clause,
        })
    }

    /// The completer for an argument.
    /// In order: a provider in the tree, `choices run=`, static `choices`, then a `complete` node on the arg, on the command, or at the top level.
    fn completer_for(
        &self,
        arg: &SpecArg,
        level: Level<'_>,
        kind: ProviderKind,
        param: &str,
    ) -> Result<Found, Diagnostic> {
        let Level { path, cmd, header } = level;
        if let Some(provider) = self.completers.get(&(path, kind, param)) {
            return Ok(Some((Completer::Command((*provider).clone()), None)));
        }
        if let Some(choices) = &arg.choices {
            if choices.run.is_some() {
                return Ok(Some((Completer::Spec, None)));
            }
            if choices.env().is_some() {
                return Err(Diagnostic::new(
                    &header.path,
                    "`choices env=` is not supported yet",
                ));
            }
            if !choices.choices.is_empty() {
                return Ok(Some((Completer::Inline(choices.choices.clone()), None)));
            }
        }
        // A `complete` on the argument, or one naming it, as usage resolves them.
        match self.assembled.spec.completer(cmd, arg) {
            Some(complete) => Ok(spec_completer(complete, &self.assembled.source)),
            None => Ok(None),
        }
    }
}

/// A `complete` node: usage completes it, for binaries and scripts (`run=` or `type=`).
fn spec_completer(complete: &SpecComplete, source: &Source) -> Found {
    let ty = complete.type_.clone();
    match source {
        Source::Binary => Some((Completer::Spec, ty)),
        Source::Scripts { .. } if complete.run.is_some() => Some((Completer::Spec, ty)),
        Source::Scripts { .. } => ty.map(|ty| (Completer::Spec, Some(ty))),
    }
}

/// A usage name as a Nushell identifier: every run of characters an identifier cannot hold, between two it keeps, becomes one `_`, letters are lowercased (`dry-run` is `dry_run`, `TOOL@VERSION` is `tool_version`), and a leading digit gets one in front. usage's own `snake_case` does the same for its SDKs; it is a copy, since usage keeps it private.
fn snake(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !out.is_empty() {
                out.push('_');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// The script record also contains hidden and parent values supplied on the way to a command.
/// Distinct Usage names must stay distinct within each record, even when Nu variables differ.
fn check_usage_keys<'a>(
    level: Level<'_>,
    field: &str,
    params: &'a [Param],
    extras: impl Iterator<Item = &'a String>,
) -> Result<(), Diagnostic> {
    let mut keys = BTreeMap::new();
    // Usage resolves a shadowed ancestor by name. Two parameters in the selected
    // command, however, would each attempt to create the very same record field.
    let declared = params.iter().map(|p| (&p.usage_name, p.key.clone(), true));
    for (name, key, declared) in declared.chain(extras.map(|name| (name, snake(name), false))) {
        if let Some(other) = keys.insert(key.clone(), name)
            && (declared || other != name)
        {
            return Err(Diagnostic::new(
                &level.header.path,
                format!(
                    "`{}` binds both `{other}` and `{name}` to `$usage.{field}.{key}`",
                    level.cmd.name
                ),
            ));
        }
    }
    Ok(())
}

/// The Nushell variable for a key: the key, unless Nushell reserves it, then with `_`.
fn variable(key: &str) -> String {
    if nusage_nu::reserved_variable(key) {
        format!("{key}_")
    } else {
        key.to_string()
    }
}

/// Disambiguate a positional variable name against names already claimed by flags or earlier positionals.
/// Nushell 0.117+ rejects a `def` whose positional parameter shares a name with a `--flag`.
pub fn disambiguate_var(var: &str, taken: &mut std::collections::HashSet<String>) -> String {
    if taken.insert(var.to_string()) {
        return var.to_string();
    }
    let base = var.trim_end_matches('_');
    let mut candidate = format!("{base}_arg");
    let mut idx = 2usize;
    while nusage_nu::reserved_variable(&candidate) || !taken.insert(candidate.clone()) {
        candidate = format!("{base}_arg_{idx}");
        idx += 1;
    }
    candidate
}

/// Disambiguate positional variable names that collide with a flag or earlier positional on the same command.
fn disambiguate_positionals(positionals: &mut [Param], flags: &[Param]) {
    let mut taken: std::collections::HashSet<String> =
        flags.iter().map(|flag| flag.var.clone()).collect();
    for pos in positionals.iter_mut() {
        pos.var = disambiguate_var(&pos.var, &mut taken);
    }
}

/// How a usage name is spelled in Nushell: the `$usage` key and the variable, as [`Param::key`] and [`Param::var`] describe them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identifier {
    pub key: String,
    pub var: String,
}

pub fn identifier(usage_name: &str) -> Identifier {
    let key = snake(usage_name);
    Identifier {
        var: variable(&key),
        key,
    }
}

/// The Nushell variable a flag binds: its `--long` spelling (or usage name when short-only), with `-` replaced by `_` and ASCII case preserved (Nushell binds `--Z` to `$Z` and `--Foo-Bar` to `$Foo_Bar`), plus a trailing `_` when Nushell reserves the name.
pub fn flag_variable(long: Option<&str>, usage_name: &str) -> String {
    let raw = long.unwrap_or(usage_name).replace('-', "_");
    variable(&raw)
}

/// usage's conventions: `<file>` and `<dir>` complete as paths, as does an argument whose `complete type=` says so.
fn conventional_type(arg: &SpecArg, found: &Found) -> String {
    let typed = found
        .as_ref()
        .and_then(|(_, ty)| ty.as_deref())
        .map(|ty| ty.split(':').next().unwrap_or(ty));
    match (arg.name.as_str(), typed) {
        (_, Some("file" | "path" | "dir")) => "path",
        ("file" | "dir" | "path", _) => "path",
        _ => "string",
    }
    .to_string()
}

/// Split top-level comma-separated members inside `oneof<...>`, respecting nested `<...>`.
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

/// Resolve a KDL parameter type annotation: either a plain Nushell type, a task-backed type `(scope:task)` (`ReturnType<task<scope:task>>`), or a `oneof<...>` containing task types.
fn resolve_param_type(
    raw_ty: Option<&str>,
    arg: &SpecArg,
    found: &Found,
    header: &Header,
    node: Option<&HeaderNode>,
    spec_context: Option<&SpecContext>,
    texts: &nusage_spec::Texts,
) -> Result<(NuType, Vec<TaskType>), Diagnostic> {
    let Some(raw) = raw_ty.map(str::trim) else {
        return Ok((NuType(conventional_type(arg, found)), Vec::new()));
    };
    if nusage_spec::is_task_type_name(raw) {
        let (tt, nu_ty) = resolve_task_type(raw, header, node, spec_context, texts)?;
        return Ok((NuType(nu_ty), vec![tt]));
    }
    if let Some(inner) = raw.strip_prefix("oneof<").and_then(|s| s.strip_suffix('>')) {
        let members = split_type_args(inner);
        if members.iter().any(|m| nusage_spec::is_task_type_name(m)) {
            let mut task_types = Vec::new();
            let mut nu_members = Vec::new();
            for m in members {
                if nusage_spec::is_task_type_name(m) {
                    let (tt, nu_ty) = resolve_task_type(m, header, node, spec_context, texts)?;
                    task_types.push(tt);
                    if !nu_members.contains(&nu_ty) {
                        nu_members.push(nu_ty);
                    }
                } else {
                    let owned = m.to_string();
                    if !nu_members.contains(&owned) {
                        nu_members.push(owned);
                    }
                }
            }
            let combined = if nu_members.len() == 1 {
                nu_members.remove(0)
            } else {
                format!("oneof<{}>", nu_members.join(", "))
            };
            return Ok((NuType(combined), task_types));
        }
    }
    Ok((NuType(raw.to_string()), Vec::new()))
}

fn resolve_task_type(
    task_name: &str,
    header: &Header,
    node: Option<&HeaderNode>,
    spec_context: Option<&SpecContext>,
    texts: &nusage_spec::Texts,
) -> Result<(TaskType, String), Diagnostic> {
    let at = |msg: String| {
        let d = Diagnostic::new(&header.path, msg);
        match node {
            Some(n) => d.at_line(n.line),
            None => d,
        }
    };
    let context = spec_context.ok_or_else(|| {
        at(format!(
            "task type `{task_name}` requires Mise task resolution or explicit `task_types` context"
        ))
    })?;
    let supplied = context.task_types.get(task_name).ok_or_else(|| {
        at(format!(
            "task type `{task_name}` was not found in the supplied Mise task context"
        ))
    })?;
    let provider = TaskType::from_module_in(task_name, supplied, texts).map_err(at)?;
    let ty = provider.output.clone();
    Ok((provider, ty))
}

impl TaskType {
    /// Check the provider's interface without running it.
    /// The selected export determines the result type even when the CLI returns an entire catalog.
    pub fn from_module(
        task: &str,
        supplied: &nusage_spec::SuppliedTaskType,
    ) -> Result<Self, String> {
        Self::from_module_in(task, supplied, &nusage_spec::Texts::new())
    }

    /// [`Self::from_module`], honoring editor `texts` (and sidecars/includes via [`nusage_spec::own_output_type_in`]).
    pub fn from_module_in(
        task: &str,
        supplied: &nusage_spec::SuppliedTaskType,
        texts: &nusage_spec::Texts,
    ) -> Result<Self, String> {
        let module = std::path::absolute(&supplied.module).map_err(|why| why.to_string())?;
        let source = match texts.get(&module).or_else(|| texts.get(&supplied.module)) {
            Some(text) => text.clone(),
            None => std::fs::read_to_string(&module).map_err(|why| {
                format!(
                    "task type {task} module {} cannot be read: {why}",
                    module.display()
                )
            })?,
        };
        let exports = nusage_nu::task_exports(&module, &source)
            .map_err(|why| format!("task type {task} module {}: {why}", module.display()))?;
        if supplied.kind_arg.is_some() && !exports.shared {
            return Err(format!(
                "task type {task}: kind_arg requires a two-argument export"
            ));
        }
        let kind_arg = exports
            .shared
            .then(|| supplied.kind_arg.clone().unwrap_or_else(|| task.to_owned()));
        let mut output = exports.result.to_string();
        // Preserve the more specific syntax shape (e.g. path over string) for
        // legacy parse converters, but never override a contradictory signature.
        let declared = supplied.return_type.clone().or_else(|| {
            (exports.lookup == "parse")
                .then(|| nusage_spec::own_output_type_in(&module, texts))
                .flatten()
        });
        if let Some(ty) = declared {
            if nu_type(&NuType(ty.clone()))? != exports.result {
                return Err(format!(
                    "task type {task}: declared {ty} does not match {} result {output}",
                    exports.lookup
                ));
            }
            if matches!(ty.as_str(), "path" | "directory" | "glob") {
                output = ty;
            }
        }
        Ok(Self {
            task: task.to_string(),
            module,
            kind_arg,
            lookup: exports.lookup,
            output,
            search: exports.search.map(|ty| ty.to_string()),
        })
    }
}

fn param_default(
    text: &str,
    ty: &NuType,
    is_task_type: bool,
    header: &Header,
    node: Option<&HeaderNode>,
) -> Result<Value, Diagnostic> {
    if is_task_type {
        // Task-backed defaults are raw string inputs resolved by the task's `parse` at runtime.
        return Ok(Value::string(text, Span::unknown()));
    }
    typed_default(text, ty, header, node)
}

/// Usage splits each fallback before converting or validating the individual values.
fn list_default(
    defaults: &[String],
    delimiter: Option<char>,
    ty: &NuType,
    is_task_type: bool,
    header: &Header,
    node: Option<&HeaderNode>,
) -> Result<Value, Diagnostic> {
    let items = defaults
        .iter()
        .flat_map(|text| text.split(|c| Some(c) == delimiter))
        .map(|text| param_default(text, ty, is_task_type, header, node))
        .collect::<Result<_, _>>()?;
    Ok(Value::list(items, Span::unknown()))
}

fn arg_node<'a>(header: &'a Header, arg: &SpecArg, clause: bool) -> Option<&'a HeaderNode> {
    let mut nodes: Box<dyn DoubleEndedIterator<Item = &'a HeaderNode> + 'a> = if clause {
        Box::new(header.clause_nodes())
    } else {
        Box::new(header.command_nodes())
    };
    nodes.rfind(|node| {
        node.name == "arg"
            && node.first.as_deref().is_some_and(|first| {
                first
                    .parse::<SpecArg>()
                    .map(|parsed| parsed.name == arg.name)
                    .unwrap_or_else(|_| placeholder_name(first) == arg.name)
            })
    })
}

/// `<file>...`, `[file]`, `<-- file>`, `file` → `file`.
fn placeholder_name(first: &str) -> String {
    first
        .trim()
        .trim_end_matches("...")
        .trim_matches(|c| c == '<' || c == '>' || c == '[' || c == ']')
        .trim_start_matches("-- ")
        .trim()
        .to_string()
}

fn flag_node<'a>(header: &'a Header, flag: &SpecFlag, clause: bool) -> Option<&'a HeaderNode> {
    let mut nodes: Box<dyn DoubleEndedIterator<Item = &'a HeaderNode> + 'a> = if clause {
        Box::new(header.clause_nodes())
    } else {
        Box::new(header.command_nodes())
    };
    nodes.rfind(|node| {
        node.name == "flag"
            && node.first.as_deref().is_some_and(|first| {
                if let Ok(parsed) = first.parse::<SpecFlag>() {
                    parsed.name == flag.name
                        || parsed.long.iter().any(|l| flag.long.contains(l))
                        || parsed.short.iter().any(|s| flag.short.contains(s))
                } else {
                    first.split_whitespace().any(|word| {
                        flag.long.iter().any(|long| word == format!("--{long}"))
                            || flag.short.iter().any(|short| word == format!("-{short}"))
                    })
                }
            })
    })
}

/// The output a command produces unasked: the default one, else the only one.
fn default_output(outputs: &[SpecOutput]) -> Option<&SpecOutput> {
    outputs
        .iter()
        .find(|output| output.default)
        .or_else(|| (outputs.len() == 1).then(|| &outputs[0]))
}

/// The declaration of the named output in effect: the deepest command in the chain that declares an output by that name, else the root, whose declaration holds the spec's top-level outputs.
fn output_node<'a>(chain: &[Level<'a>], name: &str) -> Option<&'a HeaderNode> {
    let declaring = chain
        .iter()
        .rev()
        .find(|level| level.cmd.outputs.iter().any(|output| output.name == name))
        .or_else(|| chain.first())?;
    declaring
        .header
        .command_nodes()
        .rfind(|node| node.name == "output" && node.first.as_deref() == Some(name))
}

/// The annotation on the declaration of the named output in effect, which is nusage's own and usage ignores.
fn output_annotation(chain: &[Level<'_>], name: &str) -> Option<NuType> {
    output_node(chain, name)
        .and_then(|node| node.value_type())
        .map(|ty| NuType(ty.to_string()))
}

/// Whether an HTTP/binary `media_type` carries raw bytes rather than UTF-8 text.
fn is_binary_media_type(media: &str) -> bool {
    let base = media
        .split(';')
        .next()
        .unwrap_or(media)
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "application/octet-stream"
            | "application/pdf"
            | "application/zip"
            | "application/gzip"
            | "application/wasm"
    ) || base.starts_with("image/")
        || base.starts_with("audio/")
        || base.starts_with("video/")
        || base.starts_with("font/")
}

/// How the output is decoded, when it is: the `nusage-decode` pipeline its declaration states, else Nushell's reader for its explicit `media_type`, else `from json` for explicit JSON framings, else Nushell's reader for a well-known bare format name (`nuon`, `json`, `jsonl`, `yaml`, `toml`, `csv`, `tsv`, `xml`).
/// An explicit undecodable `media_type` (such as `text/plain` or `application/octet-stream`) suppresses bare-name fallback.
fn decoder_of(output: &SpecOutput, chain: &[Level<'_>]) -> Option<Decoder> {
    if let Some(pipeline) = output_node(chain, &output.name).and_then(|node| node.decode.clone()) {
        return Some(Decoder::Pipeline(pipeline));
    }
    if let Some(mt) = output.media_type.as_deref() {
        if let Some(reader) = crate::reader_for(mt) {
            let objects = output.framing == usage::Framing::Jsonl || crate::is_jsonl_media_type(mt);
            return Some(Decoder::From {
                format: reader.to_string(),
                objects,
            });
        }
        if matches!(output.framing, usage::Framing::Json | usage::Framing::Jsonl) {
            return Some(Decoder::From {
                format: "json".to_string(),
                objects: output.framing == usage::Framing::Jsonl,
            });
        }
        return None;
    }
    match output.framing {
        usage::Framing::Json => Some(Decoder::From {
            format: "json".to_string(),
            objects: false,
        }),
        usage::Framing::Jsonl => Some(Decoder::From {
            format: "json".to_string(),
            objects: true,
        }),
        usage::Framing::Text => {
            crate::reader_for_name(&output.name).map(|(format, objects)| Decoder::From {
                format: format.to_string(),
                objects,
            })
        }
    }
}

fn effective_framing(output: &SpecOutput, decoder: Option<&Decoder>) -> Framing {
    match output.framing {
        usage::Framing::Json => Framing::Json,
        usage::Framing::Jsonl => Framing::Jsonl,
        usage::Framing::Text => match decoder {
            Some(Decoder::From { format, objects }) if format == "json" => {
                if *objects {
                    Framing::Jsonl
                } else {
                    Framing::Json
                }
            }
            _ => Framing::Text,
        },
    }
}

/// Whether a selector word, `--json`, `-j`, or any alias on the flag, names the flag.
fn flag_named(flag: &Param, selector: &str) -> bool {
    flag.matches_flag_name(selector)
}

/// The output contract of a script: either derived from its default `output` schema/annotation, or carrying a secondary selectable schema-backed output (e.g. `select="--json"`) without altering the script's default return type or stripping its selector flags.
fn script_output(
    outputs: &[SpecOutput],
    command_select: Option<&str>,
    chain: &[Level<'_>],
) -> Result<(Option<NuType>, Option<Structured>), String> {
    let select_args = |output: &SpecOutput| -> Vec<String> {
        if output.default {
            Vec::new()
        } else if let Some(switch) = &output.select {
            vec![switch.clone()]
        } else if let Some(flag) = command_select {
            vec![flag.to_string(), output.name.clone()]
        } else {
            Vec::new()
        }
    };
    if let Some(out) = default_output(outputs) {
        let annotation = output_annotation(chain, &out.name);
        if out.schema.is_some() {
            let structured = schema_structured(out, Vec::new(), chain)?;
            return Ok((structured.ty.clone(), Some(structured)));
        }
        let secondary = outputs
            .iter()
            .filter(|o| o.name != out.name && o.schema.is_some())
            .find(|o| effective_framing(o, decoder_of(o, chain).as_ref()) == Framing::Json)
            .or_else(|| {
                outputs
                    .iter()
                    .find(|o| o.name != out.name && o.schema.is_some())
            });
        let structured = match secondary {
            Some(other) => Some(schema_structured(other, select_args(other), chain)?),
            None => None,
        };
        return Ok((annotation, structured));
    }
    let chosen = outputs
        .iter()
        .filter(|o| o.schema.is_some())
        .find(|o| effective_framing(o, decoder_of(o, chain).as_ref()) == Framing::Json)
        .or_else(|| outputs.iter().find(|o| o.schema.is_some()));
    match chosen {
        Some(out) => Ok((None, Some(schema_structured(out, select_args(out), chain)?))),
        None => Ok((None, None)),
    }
}

fn schema_structured(
    output: &SpecOutput,
    args: Vec<String>,
    chain: &[Level<'_>],
) -> Result<Structured, String> {
    if output_annotation(chain, &output.name).is_some() {
        return Err(format!(
            "output `{}` has both a schema and a type annotation; declare one",
            output.name
        ));
    }
    let schema = output
        .schema
        .as_deref()
        .expect("schema_structured requires output.schema");
    let decoder = match decoder_of(output, chain) {
        Some(decoder) => decoder,
        None => Decoder::From {
            format: "json".to_string(),
            objects: output.framing == usage::Framing::Jsonl,
        },
    };
    let framing = effective_framing(output, Some(&decoder));
    let shape = nushell_schema::shape(schema)
        .map_err(|why| format!("the schema of output `{}`: {why}", output.name))?;
    let ty = match framing {
        Framing::Jsonl => match shape.ty.0.strip_prefix("record<") {
            Some(rest) => NuType(format!("table<{rest}")),
            None => NuType(format!("list<{}>", shape.ty.0)),
        },
        _ => shape.ty,
    };
    Ok(Structured {
        name: output.name.clone(),
        schema: Some(schema.to_string()),
        args,
        framing,
        decoder,
        ty: Some(ty),
        fills: shape.fills,
        conversions: shape.conversions,
    })
}

/// Select a reader for a parsed invocation.
/// Request a different format only when the caller omitted the selector.
pub fn invocation_output(
    spec: &usage::Spec,
    parsed: &usage::parse::ParseOutput,
) -> Result<Option<Structured>, String> {
    let outputs = usage::effective_outputs(spec, &parsed.cmds);
    let select = usage::effective_select(spec, &parsed.cmds);
    automatic_output(&outputs, select.as_deref(), &BTreeMap::new(), parsed)
}

enum Selection<'a> {
    Omitted,
    Chosen(&'a SpecOutput),
    Unresolved,
}

/// Bind the declaration's selector words in isolation. Only its explicit flags count.
fn selector_flags(
    cmds: &[&SpecCommand],
    words: &[String],
) -> Vec<(Arc<SpecFlag>, usage::parse::ParseValue)> {
    let mut spec = usage::Spec::default();
    spec.cmd.flags = usage::available_flags(cmds)
        .into_iter()
        .map(Arc::unwrap_or_clone)
        .collect();
    let mut argv = vec![String::new()];
    argv.extend_from_slice(words);
    SpecContext::default()
        .offline_parser(&spec)
        .with_env(Default::default())
        .explain_refused(&argv)
        .map(|out| out.flags.into_iter().collect())
        .unwrap_or_default()
}

// Usage's ParseValue has no PartialEq. Keep lists and scalar values distinct.
fn same_value(left: &usage::parse::ParseValue, right: &usage::parse::ParseValue) -> bool {
    use usage::parse::ParseValue::*;
    match (left, right) {
        (Bool(a), Bool(b)) => a == b,
        (String(a), String(b)) => a == b,
        (MultiBool(a), MultiBool(b)) => a == b,
        (MultiString(a), MultiString(b)) => a == b,
        _ => false,
    }
}

/// Argument and environment values win even when they equal the default.
fn selector_value<'a>(
    parsed: &'a usage::parse::ParseOutput,
    flag: &Arc<SpecFlag>,
    include_defaults: bool,
) -> Option<&'a usage::parse::ParseValue> {
    if !include_defaults
        && parsed
            .flag_origins
            .get(flag)
            .is_some_and(|origins| origins.as_slice() == [usage::parse::ValueOrigin::Default])
    {
        return None;
    }
    parsed.flags.get(flag)
}

/// Only an omitted selector allows automatic format negotiation.
/// Explicitly requesting the default is still a selection.
fn selection<'a>(
    outputs: &'a [SpecOutput],
    select: Option<&str>,
    hints: &BTreeMap<String, OutputHints>,
    parsed: &usage::parse::ParseOutput,
    include_defaults: bool,
) -> Selection<'a> {
    use usage::parse::ParseValue;
    let supplied =
        |name: &str| selector_value(parsed, parsed.available_flags.get(name)?, include_defaults);
    let mut selected = None;
    if let Some(value) = select.and_then(supplied) {
        let ParseValue::String(name) = value else {
            return Selection::Unresolved;
        };
        selected = Some(name.as_str());
    }
    let mut custom_supplied = false;
    for output in outputs {
        if let Some(value) = output.select.as_deref().and_then(supplied) {
            if include_defaults && matches!(value, ParseValue::Bool(false)) {
                continue;
            }
            if selected.is_some() || !matches!(value, ParseValue::Bool(true)) {
                return Selection::Unresolved;
            }
            selected = Some(&output.name);
        }
        if let Some(hint) = hints.get(&output.name).filter(|h| !h.selector.is_empty()) {
            let mut matches = true;
            for (flag, expected) in &hint.selector {
                let value = selector_value(parsed, flag, include_defaults);
                custom_supplied |= value.is_some();
                matches &= value.is_some_and(|v| same_value(v, expected));
            }
            if matches {
                if selected.is_some_and(|name| name != output.name) {
                    return Selection::Unresolved;
                }
                selected = Some(&output.name);
            }
        }
    }
    let Some(name) = selected else {
        // A partial or different selector must not be overwritten by a wrapper.
        if custom_supplied && !include_defaults {
            return Selection::Unresolved;
        }
        return Selection::Omitted;
    };
    outputs
        .iter()
        .find(|o| o.name == name)
        .map_or(Selection::Unresolved, Selection::Chosen)
}

fn automatic_output(
    outputs: &[SpecOutput],
    select: Option<&str>,
    hints: &BTreeMap<String, OutputHints>,
    parsed: &usage::parse::ParseOutput,
) -> Result<Option<Structured>, String> {
    match selection(outputs, select, hints, parsed, false) {
        Selection::Chosen(output) => {
            return structured_output(std::slice::from_ref(output), None, hints, true);
        }
        Selection::Unresolved => return Ok(None),
        Selection::Omitted => {}
    }
    let mut output = structured_output(outputs, select, hints, false)?;
    if let Some(reader) = &mut output {
        selector_spelling(&mut reader.args, parsed);
    }
    Ok(output)
}

fn selector_spelling(args: &mut Vec<String>, parsed: &usage::parse::ParseOutput) {
    if let [flag, value] = args.as_slice()
        && parsed
            .available_flags
            .get(flag)
            .is_some_and(|f| f.require_equals)
    {
        *args = vec![format!("{flag}={value}")];
    }
}

impl Command {
    fn selection(
        &self,
        parsed: &usage::parse::ParseOutput,
        include_defaults: bool,
    ) -> Selection<'_> {
        selection(
            &self.usage.outputs,
            self.usage.select.as_deref(),
            &self.usage.output_hints,
            parsed,
            include_defaults,
        )
    }

    /// Propose the wrapper's selector only when the caller left it open.
    pub fn wrapper_selector(&self, parsed: &usage::parse::ParseOutput) -> Option<Vec<String>> {
        let reader = self.structured.as_ref()?;
        if reader.args.is_empty()
            || !matches!(self.execution, Execution::External)
            || !matches!(self.selection(parsed, false), Selection::Omitted)
        {
            return None;
        }
        let mut args = reader.args.clone();
        selector_spelling(&mut args, parsed);
        Some(args)
    }

    /// What an invocation already selects, without adding any arguments.
    pub fn selected_output(&self, parsed: &usage::parse::ParseOutput) -> Option<&SpecOutput> {
        // An explicit format switch can coexist with a fallback on the
        // command-wide selector. Only consult fallbacks after explicit choices.
        if let Selection::Chosen(output) = self.selection(parsed, false) {
            return Some(output);
        }
        match self.selection(parsed, true) {
            Selection::Chosen(output) => Some(output),
            Selection::Unresolved => None,
            Selection::Omitted => default_output(&self.usage.outputs),
        }
    }

    /// The reader a consumer could negotiate, before checking a proposed argv.
    pub fn automatic_output(
        &self,
        parsed: &usage::parse::ParseOutput,
    ) -> Result<Option<Structured>, String> {
        automatic_output(
            &self.usage.outputs,
            self.usage.select.as_deref(),
            &self.usage.output_hints,
            parsed,
        )
    }

    /// Recover an alternative's type and reader without evaluating a custom decoder.
    pub fn output_details(
        &self,
        output: &SpecOutput,
        parsed: &usage::parse::ParseOutput,
    ) -> OutputHints {
        let mut hints = self
            .usage
            .output_hints
            .get(&output.name)
            .cloned()
            .unwrap_or_default();
        if hints.args.is_none() {
            let mut effective = SpecCommand::default();
            effective.select.clone_from(&self.usage.select);
            if let Some(selector) = output.select_argv(&effective) {
                let mut args = selector.argv();
                selector_spelling(&mut args, parsed);
                hints.args = Some(args);
            }
        }
        if let Some(chosen) = self.structured.as_ref().filter(|s| s.name == output.name) {
            hints.ty = chosen.ty.clone();
            hints.decoder = Some(chosen.decoder.clone());
        } else if output.schema.is_some()
            && let Ok(reader) = schema_structured(output, Vec::new(), &[])
        {
            hints.ty = reader.ty;
            hints.decoder.get_or_insert(reader.decoder);
        }
        if hints.decoder.is_none() {
            hints.decoder = decoder_of(output, &[]);
        }
        hints
    }

    /// Resolve one declared `output` alternative into its unified [`OutputContract`].
    pub fn output_contract(&self, output: &SpecOutput) -> Result<OutputContract, String> {
        let hints = self.usage.output_hints.get(&output.name);
        let decoder = hints
            .and_then(|h| h.decoder.clone())
            .or_else(|| decoder_of(output, &[]));
        let framing = effective_framing(output, decoder.as_ref());
        let annotation = hints.and_then(|h| h.ty.clone());
        let (ty, fills, conversions) = match (&output.schema, annotation) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "output `{}` has both a schema and a type annotation; declare one",
                    output.name
                ));
            }
            (Some(schema), None) => {
                let shape = nushell_schema::shape(schema)
                    .map_err(|why| format!("the schema of output `{}`: {why}", output.name))?;
                let ty = match framing {
                    Framing::Jsonl => match shape.ty.0.strip_prefix("record<") {
                        Some(rest) => NuType(format!("table<{rest}")),
                        None => NuType(format!("list<{}>", shape.ty.0)),
                    },
                    _ => shape.ty,
                };
                (Some(ty), shape.fills, shape.conversions)
            }
            (None, Some(ty)) => {
                let conversions = match &decoder {
                    None => Vec::new(),
                    Some(Decoder::From { format, .. }) if format == "nuon" => {
                        parse_type(&ty).map_err(|err| {
                            format!("`{}` is not a Nushell type: {err}", ty.as_str())
                        })?;
                        Vec::new()
                    }
                    Some(_) if self.execution.script().is_some() => {
                        conversions_for(&ty).unwrap_or_default()
                    }
                    Some(_) => conversions_for(&ty)?,
                };
                (Some(ty), Vec::new(), conversions)
            }
            (None, None) => (None, Vec::new(), Vec::new()),
        };
        let decoder = if output.schema.is_some() && decoder.is_none() {
            Some(Decoder::From {
                format: "json".to_string(),
                objects: framing == Framing::Jsonl,
            })
        } else {
            decoder
        };
        let selector = hints
            .map(|h| {
                h.selector
                    .iter()
                    .map(|(flag, pv)| self.selector_condition(flag, pv))
                    .collect()
            })
            .unwrap_or_default();
        Ok(OutputContract {
            name: output.name.clone(),
            ty,
            schema: output.schema.clone(),
            framing,
            decoder,
            default: output.default,
            select: output.select.clone(),
            selector,
            fills,
            conversions,
        })
    }

    /// Lower one `(SpecFlag, ParseValue)` pair from `OutputHints.selector` (`nusage-args`) into a [`SelectorCondition`].
    fn selector_condition(
        &self,
        flag: &SpecFlag,
        value: &usage::parse::ParseValue,
    ) -> crate::SelectorCondition {
        use usage::parse::ParseValue;
        let span = Span::unknown();
        let param = self.flags.iter().find(|p| {
            p.usage_name == flag.name
                || flag
                    .long
                    .iter()
                    .chain(&flag.hidden_aliases)
                    .any(|l| p.matches_flag_name(l))
                || flag
                    .short
                    .iter()
                    .chain(&flag.hidden_short_aliases)
                    .any(|s| p.matches_flag_name(&s.to_string()))
        });
        let flag_key = param
            .map(|p| p.key.clone())
            .unwrap_or_else(|| identifier(&flag.name).key);
        let expected = match value {
            ParseValue::Bool(b) => {
                if param.is_some_and(|p| p.kind == ParamKind::Count) {
                    Value::int(if *b { 1 } else { 0 }, span)
                } else {
                    Value::bool(*b, span)
                }
            }
            ParseValue::MultiBool(bs) => {
                if param.is_some_and(|p| p.kind == ParamKind::Count) {
                    Value::int(bs.iter().filter(|b| **b).count() as i64, span)
                } else {
                    Value::list(bs.iter().map(|b| Value::bool(*b, span)).collect(), span)
                }
            }
            ParseValue::String(s) => param
                .and_then(|p| value_from_text(s, &p.ty).ok())
                .unwrap_or_else(|| Value::string(s.clone(), span)),
            ParseValue::MultiString(ss) => Value::list(
                ss.iter()
                    .map(|s| {
                        param
                            .and_then(|p| value_from_text(s, &p.ty).ok())
                            .unwrap_or_else(|| Value::string(s.clone(), span))
                    })
                    .collect(),
                span,
            ),
        };
        let default_val = match param {
            Some(p) => match &p.default {
                Some(v) => v.clone(),
                None => match p.kind {
                    ParamKind::Switch => Value::bool(false, span),
                    ParamKind::Count => Value::int(0, span),
                    ParamKind::Repeated | ParamKind::Rest => Value::list(Vec::new(), span),
                    _ => Value::nothing(span),
                },
            },
            None => Value::nothing(span),
        };
        let non_default = expected != default_val;
        crate::SelectorCondition {
            flag_key,
            expected,
            non_default,
        }
    }

    /// Resolve a CLI flag selector word (such as `--json` or `-f`) to its `$usage.flags` key and bound default value.
    pub fn selector_flag_info(&self, selector: &str) -> Option<(String, Value)> {
        let span = Span::unknown();
        let param = self.flags.iter().find(|f| f.matches_flag_name(selector))?;
        let default_val = match &param.default {
            Some(v) => v.clone(),
            None => match param.kind {
                ParamKind::Switch => Value::bool(false, span),
                ParamKind::Count => Value::int(0, span),
                ParamKind::Repeated | ParamKind::Rest => Value::list(Vec::new(), span),
                _ => Value::nothing(span),
            },
        };
        Some((param.key.clone(), default_val))
    }

    /// Resolve the active [`OutputContract`] from a bound JSON `$usage.flags` map using the same selector semantics and precedence as [`Self::selected_output`] (`output.select`, `nusage-args`, command-wide `select`, and default fallback).
    pub fn select_contract_from_flags(
        &self,
        flags: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Option<OutputContract>, String> {
        let contracts = self.all_output_contracts()?;
        if contracts.is_empty() {
            return Ok(None);
        }
        let Some(flags) = flags else {
            return Ok(contracts
                .iter()
                .find(|c| c.default)
                .or_else(|| (contracts.len() == 1).then(|| &contracts[0]))
                .cloned());
        };

        let json_eq_nu = |actual: &serde_json::Value, expected: &Value| -> bool {
            match (actual, expected) {
                (serde_json::Value::Null, Value::Nothing { .. }) => true,
                (serde_json::Value::Bool(a), Value::Bool { val: b, .. }) => a == b,
                (serde_json::Value::Number(a), Value::Int { val: b, .. }) => a.as_i64() == Some(*b),
                (serde_json::Value::Number(a), Value::Float { val: b, .. }) => {
                    a.as_f64() == Some(*b)
                }
                (serde_json::Value::String(a), Value::String { val: b, .. }) => a == b,
                (serde_json::Value::Array(a), Value::List { vals: b, .. }) => {
                    a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|(x, y)| match (x, y) {
                            (serde_json::Value::Bool(xb), Value::Bool { val: yb, .. }) => xb == yb,
                            (serde_json::Value::Number(xn), Value::Int { val: yn, .. }) => {
                                xn.as_i64() == Some(*yn)
                            }
                            (serde_json::Value::String(xs), Value::String { val: ys, .. }) => {
                                xs == ys
                            }
                            _ => false,
                        })
                }
                _ => false,
            }
        };

        let cmd_select = self
            .usage
            .select
            .as_deref()
            .and_then(|s| self.selector_flag_info(s));

        // Mirror `selection(..., include_defaults: false)` then `selection(..., include_defaults: true)`.
        for include_defaults in [false, true] {
            let mut selected: Option<&str> = None;
            let mut unresolved = false;

            if let Some((select_key, default_val)) = &cmd_select
                && let Some(actual) = flags.get(select_key)
                && !actual.is_null()
                && (include_defaults || !json_eq_nu(actual, default_val))
            {
                match actual.as_str() {
                    Some(name) => {
                        if contracts.iter().any(|c| c.name == name) {
                            selected = Some(name);
                        } else {
                            unresolved = true;
                        }
                    }
                    None => unresolved = true,
                }
            }

            if !unresolved {
                for contract in &contracts {
                    if let Some(switch) = contract.select.as_deref()
                        && let Some((key, default_val)) = self.selector_flag_info(switch)
                        && let Some(actual) = flags.get(&key)
                        && (include_defaults || !json_eq_nu(actual, &default_val))
                    {
                        match actual.as_bool() {
                            Some(true) => {
                                if selected.is_some_and(|name| name != contract.name) {
                                    unresolved = true;
                                    break;
                                }
                                selected = Some(&contract.name);
                            }
                            Some(false) if include_defaults => {}
                            _ => {
                                unresolved = true;
                                break;
                            }
                        }
                    }
                    if !contract.selector.is_empty() {
                        let any_explicit = contract.selector.iter().any(|cond| cond.non_default);
                        let all_match = contract.selector.iter().all(|cond| {
                            flags
                                .get(&cond.flag_key)
                                .is_some_and(|actual| json_eq_nu(actual, &cond.expected))
                        });
                        if all_match && (include_defaults || any_explicit) {
                            if selected.is_some_and(|name| name != contract.name) {
                                unresolved = true;
                                break;
                            }
                            selected = Some(&contract.name);
                        }
                    }
                }
            }

            if unresolved {
                return Ok(None);
            }
            if let Some(name) = selected {
                let chosen = name.to_string();
                return Ok(contracts.into_iter().find(|c| c.name == chosen));
            }
        }

        Ok(contracts
            .iter()
            .find(|c| c.default)
            .or_else(|| (contracts.len() == 1).then(|| &contracts[0]))
            .cloned())
    }

    /// Resolve the [`OutputContract`] selected by a parsed CLI invocation, if any.
    pub fn selected_output_contract(
        &self,
        parsed: &usage::parse::ParseOutput,
    ) -> Result<Option<OutputContract>, String> {
        self.selected_output(parsed)
            .map(|output| self.output_contract(output))
            .transpose()
    }

    /// Resolve the default [`OutputContract`] declared on this command, if any.
    pub fn default_output_contract(&self) -> Result<Option<OutputContract>, String> {
        default_output(&self.usage.outputs)
            .map(|output| self.output_contract(output))
            .transpose()
    }

    /// Resolve all declared [`OutputContract`] alternatives on this command, in declaration order.
    pub fn all_output_contracts(&self) -> Result<Vec<OutputContract>, String> {
        self.usage
            .outputs
            .iter()
            .map(|output| self.output_contract(output))
            .collect()
    }
}

/// The structured output a wrapper asks for, chosen as [`crate::Structured`] says; `None` for a text command.
/// An output is selectable when its `nusage-args` say how to ask for it, it is the default, has its own `select` switch, or the command has a `select` flag whose value names it.
fn structured_output(
    outputs: &[SpecOutput],
    command_select: Option<&str>,
    hints: &BTreeMap<String, OutputHints>,
    already_selected: bool,
) -> Result<Option<Structured>, String> {
    let args_of = |output: &SpecOutput| -> Option<Vec<String>> {
        if already_selected {
            Some(Vec::new())
        } else if let Some(words) = hints.get(&output.name).and_then(|h| h.args.as_ref()) {
            Some(words.clone())
        } else if output.default {
            Some(Vec::new())
        } else if let Some(switch) = &output.select {
            Some(vec![switch.clone()])
        } else {
            command_select.map(|flag| vec![flag.to_string(), output.name.clone()])
        }
    };
    let candidates = || {
        outputs.iter().filter_map(|output| {
            let decoder = hints
                .get(&output.name)
                .and_then(|h| h.decoder.clone())
                .or_else(|| decoder_of(output, &[]))?;
            args_of(output).map(|args| (output, args, decoder))
        })
    };
    let chosen = candidates()
        .find(|(output, _, _)| output.default)
        .or_else(|| {
            candidates().find(|(output, _, decoder)| {
                effective_framing(output, Some(decoder)) == Framing::Json
            })
        })
        .or_else(|| candidates().next());
    let Some((output, args, decoder)) = chosen else {
        return Ok(None);
    };
    let framing = effective_framing(output, Some(&decoder));
    // The type: the output's schema, which usage carries, else the annotation on its
    // declaration, which is nusage's own and says the same thing in Nushell's words.
    let annotation = hints.get(&output.name).and_then(|h| h.ty.clone());
    let (ty, fills, conversions) = match (&output.schema, annotation) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "output `{}` has both a schema and a type annotation; declare one",
                output.name
            ));
        }
        (Some(schema), None) => {
            let shape = nushell_schema::shape(schema)
                .map_err(|why| format!("the schema of output `{}`: {why}", output.name))?;
            // A schema describes one document; JSON lines are a list of them, a table when
            // they are objects, and the fills and conversions apply to every row.
            let ty = match framing {
                Framing::Jsonl => match shape.ty.0.strip_prefix("record<") {
                    Some(rest) => NuType(format!("table<{rest}")),
                    None => NuType(format!("list<{}>", shape.ty.0)),
                },
                _ => shape.ty,
            };
            (Some(ty), shape.fills, shape.conversions)
        }
        (None, Some(ty)) => {
            let conversions = match &decoder {
                Decoder::From { format, .. } if format == "nuon" => {
                    parse_type(&ty)
                        .map_err(|err| format!("`{}` is not a Nushell type: {err}", ty.as_str()))?;
                    Vec::new()
                }
                _ => conversions_for(&ty)?,
            };
            (Some(ty), Vec::new(), conversions)
        }
        (None, None) => (None, Vec::new(), Vec::new()),
    };
    Ok(Some(Structured {
        name: output.name.clone(),
        schema: output.schema.clone(),
        args,
        framing,
        decoder,
        ty,
        fills,
        conversions,
    }))
}

/// Lower a declared `nusage-input` contract onto a command, validating `replaces` targets and deriving the Nushell input type and stdin encoder.
fn lower_input(
    spec: &InputSpec,
    execution: &Execution,
    positionals: &[Param],
    flags: &[Param],
    path: &CommandPath,
    header: &Header,
) -> Result<Option<StructuredInput>, Diagnostic> {
    if spec.hide || matches!(execution, Execution::Service) {
        return Ok(None);
    }
    let at = |what: String| {
        let cmd = if path.is_root() {
            String::new()
        } else {
            format!("`{path}`: ")
        };
        let d = Diagnostic::new(&header.path, format!("{cmd}input `{}`: {what}", spec.name));
        if spec.line > 0 {
            d.at_line(spec.line)
        } else {
            d
        }
    };

    let mt_jsonl = spec
        .media_type
        .as_deref()
        .is_some_and(crate::is_jsonl_media_type);
    let framing = match spec.framing.as_deref() {
        Some("json") => Framing::Json,
        Some("jsonl") => Framing::Jsonl,
        Some("text") => Framing::Text,
        None if mt_jsonl => Framing::Jsonl,
        None if spec.schema.is_some() => Framing::Json,
        None if spec.media_type.as_deref().and_then(crate::reader_for) == Some("json") => {
            Framing::Json
        }
        None => Framing::Text,
        Some(other) => return Err(at(format!("unknown framing `{other}`"))),
    };

    let encoder = if let Some(pipeline) = &spec.encode {
        Encoder::Pipeline(pipeline.clone())
    } else if framing == Framing::Jsonl {
        Encoder::To {
            format: "json".to_string(),
            lines: true,
        }
    } else if framing == Framing::Json {
        Encoder::To {
            format: "json".to_string(),
            lines: false,
        }
    } else if let Some(format) = spec.media_type.as_deref().and_then(crate::reader_for) {
        Encoder::To {
            format: format.to_string(),
            lines: false,
        }
    } else {
        Encoder::Raw
    };

    let shape = spec
        .schema
        .as_deref()
        .map(nushell_schema::shape)
        .transpose()
        .map_err(|why| at(format!("the schema: {why}")))?;
    let ty = if let Some(shape) = &shape {
        if framing == Framing::Text {
            return Err(at(
                "has a JSON schema, so framing cannot be `text`".to_string()
            ));
        }
        let req_ty = required_columns(&shape.ty, &BTreeSet::new())
            .map_err(|why| at(format!("the schema type: {why}")))?;
        match framing {
            Framing::Jsonl => NuType(format!("list<{}>", req_ty.as_str())),
            _ => req_ty,
        }
    } else if let Some(raw_ty) = &spec.ty {
        let nu_ty = NuType(raw_ty.clone());
        parse_type(&nu_ty).map_err(|err| at(format!("`{raw_ty}` is not a Nushell type: {err}")))?;
        nu_ty
    } else if framing == Framing::Jsonl {
        NuType("list<any>".into())
    } else if framing == Framing::Json
        || spec
            .media_type
            .as_deref()
            .and_then(crate::reader_for)
            .is_some()
    {
        NuType("any".into())
    } else {
        NuType("string".into())
    };

    let replaces = match &spec.replaces {
        None => None,
        Some(raw) => {
            let found = if let Some(name) = raw.strip_prefix("arg:") {
                positionals
                    .iter()
                    .find(|p| p.usage_name == name || p.key == name || p.var == name)
            } else if let Some(name) = raw.strip_prefix("flag:") {
                let clean = name.trim_start_matches('-');
                flags.iter().find(|f| {
                    f.matches_flag_name(name)
                        || f.usage_name == clean
                        || f.key == clean
                        || f.var == clean
                })
            } else {
                None
            };
            let Some(param) = found else {
                return Err(at(format!(
                    "`replaces=\"{raw}\"` names no declared parameter on this command"
                )));
            };
            Some(InputReplacement {
                spec_ref: raw.clone(),
                var: param.var.clone(),
            })
        }
    };

    Ok(Some(StructuredInput {
        name: spec.name.clone(),
        doc: spec.help.clone(),
        schema: spec.schema.clone(),
        shape,
        framing,
        media_type: spec.media_type.clone(),
        encoder,
        ty,
        required: spec.required,
        via: spec.via.clone(),
        replaces,
    }))
}

/// Lower declared `nusage-error` variants onto a command, validating that wire matchers match the command's execution model and deriving payload types/decoders via the exact same schema pipeline as structured outputs.
fn lower_errors(
    specs: &[ErrorSpec],
    execution: &Execution,
    path: &CommandPath,
    header: &Header,
) -> Result<Vec<ErrorVariant>, Diagnostic> {
    if specs.is_empty() || matches!(execution, Execution::Service) {
        return Ok(Vec::new());
    }
    let at = |spec: &ErrorSpec, what: String| {
        let cmd = if path.is_root() {
            String::new()
        } else {
            format!("`{path}`: ")
        };
        let d = Diagnostic::new(&header.path, format!("{cmd}error `{}`: {what}", spec.tag));
        if spec.line > 0 {
            d.at_line(spec.line)
        } else {
            d
        }
    };
    let mut variants = Vec::with_capacity(specs.len());
    for spec in specs {
        match (execution, &spec.matcher) {
            (Execution::External, Some(ErrorMatcher::ExitCode { .. }))
            | (
                Execution::Request(_),
                Some(
                    ErrorMatcher::HttpStatus { .. }
                    | ErrorMatcher::HttpStatusClass { .. }
                    | ErrorMatcher::HttpDefault,
                ),
            )
            | (Execution::Rpc(_), Some(ErrorMatcher::RpcCode { .. }))
            | (Execution::Grpc(_), Some(ErrorMatcher::GrpcStatus { .. }))
            | (Execution::Graphql(_), Some(ErrorMatcher::GraphqlCode { .. }))
            | (
                Execution::Mcp(_),
                Some(ErrorMatcher::McpToolError | ErrorMatcher::RpcCode { .. }),
            )
            | (Execution::Script(_) | Execution::Handler { .. }, None) => {}
            (Execution::External, None) => {
                return Err(at(
                    spec,
                    "a binary command error must declare `code=<1..=255>`".to_string(),
                ));
            }
            (Execution::External, Some(_)) => {
                return Err(at(
                    spec,
                    "a binary command error must match an exit `code`, not an HTTP/RPC/gRPC/GraphQL/MCP status"
                        .to_string(),
                ));
            }
            (Execution::Request(_), _) => {
                return Err(at(
                    spec,
                    "an HTTP command error must declare a non-2xx `status=<code>`, `status=\"4XX\"`/`\"5XX\"`, or `status=\"default\"`"
                        .to_string(),
                ));
            }
            (Execution::Rpc(_), _) => {
                return Err(at(
                    spec,
                    "a JSON-RPC command error must declare `rpc_code=<code>`".to_string(),
                ));
            }
            (Execution::Grpc(_), _) => {
                return Err(at(
                    spec,
                    "a gRPC command error must declare `grpc_status=\"<STATUS>\"`".to_string(),
                ));
            }
            (Execution::Graphql(_), _) => {
                return Err(at(
                    spec,
                    "a GraphQL command error must declare `graphql_code=\"<CODE>\"`".to_string(),
                ));
            }
            (Execution::Mcp(_), _) => {
                return Err(at(
                    spec,
                    "an MCP command error must declare `mcp_error=#true` or `rpc_code=<code>`"
                        .to_string(),
                ));
            }
            (Execution::Script(_) | Execution::Handler { .. }, Some(_)) => {
                return Err(at(
                    spec,
                    "a script `#NUSAGE nusage-error` declares a propagated/returned tag without a wire matcher"
                        .to_string(),
                ));
            }
            (Execution::Service | Execution::Group, _) => unreachable!(),
        }

        let is_none_channel = matches!(
            spec.matcher,
            Some(ErrorMatcher::ExitCode {
                channel: ErrorChannel::None,
                ..
            })
        );
        if is_none_channel {
            variants.push(ErrorVariant {
                tag: spec.tag.clone(),
                doc: spec.help.clone(),
                matcher: spec.matcher.clone(),
                structured: None,
                payload_type: NuType("nothing".into()),
            });
            continue;
        }

        let mt_jsonl = spec
            .media_type
            .as_deref()
            .is_some_and(crate::is_jsonl_media_type);
        let framing = match spec.framing.as_deref() {
            Some("json") => Framing::Json,
            Some("jsonl") => Framing::Jsonl,
            Some("text") => Framing::Text,
            None if mt_jsonl => Framing::Jsonl,
            None if spec.schema.is_some() => Framing::Json,
            None if spec.media_type.as_deref().and_then(crate::reader_for) == Some("json") => {
                Framing::Json
            }
            None => Framing::Text,
            Some(other) => {
                return Err(at(spec, format!("unknown framing `{other}`")));
            }
        };

        let decoder = if let Some(pipeline) = &spec.decode {
            Some(Decoder::Pipeline(pipeline.clone()))
        } else {
            let objects = framing == Framing::Jsonl || mt_jsonl;
            match spec.media_type.as_deref().and_then(crate::reader_for) {
                Some(reader) => Some(Decoder::From {
                    format: reader.to_string(),
                    objects,
                }),
                None if objects || framing == Framing::Json => Some(Decoder::From {
                    format: "json".to_string(),
                    objects,
                }),
                None => None,
            }
        };

        let (structured, payload_type) = if let Some(schema) = &spec.schema {
            if framing == Framing::Text {
                return Err(at(
                    spec,
                    "has a JSON schema, so framing cannot be `text`".to_string(),
                ));
            }
            let dec = match decoder {
                Some(d) if !d.is_json() => {
                    return Err(at(
                        spec,
                        "has a schema, which describes JSON, but is not decoded by `from json`; annotate its Nushell type instead"
                            .to_string(),
                    ));
                }
                Some(d) => d,
                None => Decoder::From {
                    format: "json".to_string(),
                    objects: framing == Framing::Jsonl,
                },
            };
            let shape = nushell_schema::shape(schema)
                .map_err(|why| at(spec, format!("the schema: {why}")))?;
            let ty = match framing {
                Framing::Jsonl => match shape.ty.0.strip_prefix("record<") {
                    Some(rest) => NuType(format!("table<{rest}")),
                    None => NuType(format!("list<{}>", shape.ty.0)),
                },
                _ => shape.ty,
            };
            (
                Some(StructuredError {
                    schema: Some(schema.clone()),
                    framing,
                    decoder: dec,
                    fills: shape.fills,
                    conversions: shape.conversions,
                }),
                ty,
            )
        } else if let Some(dec) = decoder {
            let (ty, conversions) = match &spec.ty {
                Some(raw_ty) => {
                    let nu_ty = NuType(raw_ty.clone());
                    let conv = match &dec {
                        Decoder::From { format, .. } if format == "nuon" => {
                            parse_type(&nu_ty).map_err(|err| {
                                at(spec, format!("`{raw_ty}` is not a Nushell type: {err}"))
                            })?;
                            Vec::new()
                        }
                        _ => conversions_for(&nu_ty).map_err(|why| at(spec, why))?,
                    };
                    (nu_ty, conv)
                }
                None => (NuType("any".into()), Vec::new()),
            };
            (
                Some(StructuredError {
                    schema: None,
                    framing,
                    decoder: dec,
                    fills: Vec::new(),
                    conversions,
                }),
                ty,
            )
        } else {
            let ty = match &spec.ty {
                Some(raw_ty) => {
                    let nu_ty = NuType(raw_ty.clone());
                    parse_type(&nu_ty).map_err(|err| {
                        at(spec, format!("`{raw_ty}` is not a Nushell type: {err}"))
                    })?;
                    nu_ty
                }
                None if execution.script().is_some() => NuType("any".into()),
                None if matches!(execution, Execution::Rpc(_)) => {
                    NuType("record<code: int, message: string, data: any>".into())
                }
                None if matches!(execution, Execution::Grpc(_)) => {
                    NuType("record<status: string, message: string>".into())
                }
                None if matches!(execution, Execution::Graphql(_)) => {
                    NuType("record<code: string, message: string, extensions: any>".into())
                }
                None if matches!(execution, Execution::Mcp(_)) => match &spec.matcher {
                    Some(ErrorMatcher::RpcCode { .. }) => {
                        NuType("record<code: int, message: string, data: any>".into())
                    }
                    _ => NuType("record<message: string, content: any>".into()),
                },
                None => NuType("string".into()),
            };
            (None, ty)
        };

        variants.push(ErrorVariant {
            tag: spec.tag.clone(),
            doc: spec.help.clone(),
            matcher: spec.matcher.clone(),
            structured,
            payload_type,
        });
    }
    Ok(variants)
}

/// What the annotation declares that JSON cannot carry: datetimes, durations, filesizes and binary, each at the cell path where it sits, converted after decoding.
/// Inside a list there is no cell path to convert at, so such an annotation is an error, not a silent string.
fn conversions_for(ty: &NuType) -> Result<Vec<Conversion>, String> {
    let parsed =
        parse_type(ty).map_err(|err| format!("`{}` is not a Nushell type: {err}", ty.as_str()))?;
    let mut out = Vec::new();
    collect_conversions(&parsed, Vec::new(), Vec::new(), Vec::new(), &mut out, ty)?;
    Ok(out)
}

/// The conversion shared by annotated command outputs and saved Nu bindings.
pub fn nu_conversion(ty: &Type) -> Option<&'static str> {
    match ty {
        Type::Date => Some("datetime"),
        Type::Duration => Some("duration"),
        Type::Filesize => Some("filesize"),
        Type::Binary => Some("binary"),
        _ => None,
    }
}

/// `nullable` and `tables` record prefix lengths along `path` where a nullable union or nested table is crossed.
fn collect_conversions(
    ty: &Type,
    path: Vec<String>,
    nullable: Vec<usize>,
    tables: Vec<usize>,
    out: &mut Vec<Conversion>,
    declared: &NuType,
) -> Result<(), String> {
    if let Some(into) = nu_conversion(ty) {
        out.push(Conversion {
            path,
            ty: into.to_string(),
            unit: None,
            nullable,
            tables,
            steps: Vec::new(),
        });
        return Ok(());
    }
    match ty {
        Type::Record(columns) | Type::Table(columns) => {
            let mut tables = tables;
            if matches!(ty, Type::Table(_)) && !path.is_empty() {
                tables.push(path.len());
            }
            for (column, column_ty) in columns.iter() {
                let mut path = path.clone();
                path.push(column.clone());
                collect_conversions(
                    column_ty,
                    path,
                    nullable.clone(),
                    tables.clone(),
                    out,
                    declared,
                )?;
            }
        }
        Type::OneOf(members) => {
            let has_nothing = members.iter().any(|m| *m == Type::Nothing);
            let non_null: Vec<&Type> = members.iter().filter(|m| **m != Type::Nothing).collect();
            if non_null.len() == 1 {
                let mut nullable = nullable;
                if has_nothing && !nullable.contains(&path.len()) {
                    nullable.push(path.len());
                }
                collect_conversions(non_null[0], path, nullable, tables, out, declared)?;
            } else if non_null.iter().any(|m| needs_conversion(m)) {
                return Err(format!(
                    "`{}` declares a union `{ty}` containing a type that cannot be converted \
                     unambiguously after JSON decoding",
                    declared.as_str()
                ));
            }
        }
        Type::List(inner) if needs_conversion(inner) => {
            return Err(format!(
                "`{}` declares a {inner} inside a list, which cannot be converted after \
                 decoding; JSON would deliver it as text",
                declared.as_str()
            ));
        }
        _ => {}
    }
    Ok(())
}

fn needs_conversion(ty: &Type) -> bool {
    match ty {
        _ if nu_conversion(ty).is_some() => true,
        Type::Record(columns) | Type::Table(columns) => {
            columns.iter().any(|(_, ty)| needs_conversion(ty))
        }
        Type::OneOf(members) => members.iter().any(needs_conversion),
        Type::List(inner) => needs_conversion(inner),
        _ => false,
    }
}

/// Nushell's parser with its keywords, for reading a type annotation the way a signature does.
static ENGINE: LazyLock<EngineState> = LazyLock::new(nu_cmd_lang::create_default_context);

/// usage keeps every default as text; the parameter's type says how Nushell reads it.
/// A `string` or path type takes the text itself; any other type reads the text as NUON.
/// Then Nushell's parser judges the pair, as it would the signature the default is written into.
fn typed_default(
    text: &str,
    ty: &NuType,
    header: &Header,
    node: Option<&HeaderNode>,
) -> Result<Value, Diagnostic> {
    let at = |message: String| {
        let diagnostic = Diagnostic::new(&header.path, message);
        match node {
            Some(node) => diagnostic.at_line(node.line),
            None => diagnostic,
        }
    };
    let value = read_value(text, ty).map_err(|err| at(format!("default {err}")))?;
    let nu_type = nusage_nu::Type::new(ty.as_str()).map_err(|err| at(err.to_string()))?;
    nusage_nu::check_default(&nu_type, &value).map_err(|err| at(err.to_string()))?;
    Ok(value)
}

/// Read a word as a Nu literal, including the numeric widening of a float parameter.
fn read_value(text: &str, ty: &NuType) -> Result<Value, String> {
    let span = Span::unknown();
    if matches!(ty.as_str(), "string" | "path" | "glob" | "directory") {
        return Ok(Value::string(text, span));
    }
    let value = nuon::from_nuon(text, Some(span))
        .map_err(|err| format!("{text:?} does not read as a `{}`: {err}", ty.as_str()))?;
    if ty.as_str() == "float"
        && let Ok(number) = value.coerce_float()
    {
        return Ok(Value::float(number, span));
    }
    Ok(value)
}

/// Check the type of the parsed word as well as its NUON syntax.
pub fn value_from_text(text: &str, ty: &NuType) -> Result<Value, String> {
    let value = read_value(text, ty)?;
    if matches!(ty.as_str(), "string" | "path" | "glob" | "directory") {
        return Ok(value);
    }
    let expected = nu_type(ty)?;
    if !value.is_assignable_to(&expected) {
        return Err(format!("expected {expected}, got {}", value.get_type()));
    }
    Ok(value)
}

/// The type with the optional columns of its record, or of its table's rows (recursively across nested records, tables, lists, and unions), left out: what a schema requires of an input.
/// Nushell holds a record to every field its type names and lets it carry more, so a caller passes the optional properties it has and none it does not; the fields a schema does not require are `oneof<T, nothing>` in the shape.
/// Those in `read_only` are left out as well.
fn required_columns(ty: &NuType, read_only: &BTreeSet<String>) -> Result<NuType, String> {
    fn is_optional(column: &Type) -> bool {
        matches!(
            column,
            Type::OneOf(members) if members.iter().any(|member| *member == Type::Nothing)
        )
    }

    fn narrow(ty: &Type, read_only: &BTreeSet<String>) -> Type {
        match ty {
            Type::Record(columns) => Type::Record(
                columns
                    .iter()
                    .filter(|(name, column)| !is_optional(column) && !read_only.contains(name))
                    .map(|(name, column)| (name.clone(), narrow(column, read_only)))
                    .collect(),
            ),
            Type::Table(columns) => Type::Table(
                columns
                    .iter()
                    .filter(|(name, column)| !is_optional(column) && !read_only.contains(name))
                    .map(|(name, column)| (name.clone(), narrow(column, read_only)))
                    .collect(),
            ),
            Type::List(inner) => Type::List(Box::new(narrow(inner, read_only))),
            Type::OneOf(members) => Type::OneOf(
                members
                    .iter()
                    .map(|member| narrow(member, read_only))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    let parsed = parse_type(ty)?;
    let narrowed = narrow(&parsed, read_only);
    if narrowed == parsed {
        return Ok(ty.clone());
    }
    Ok(NuType(narrowed.to_string()))
}

/// The names of the fields that a schema has as `readOnly` in any place, which OpenAPI asks for in answers only.
/// The type of a body names none of them, as it only has to let every valid body in: `nus checked-body` holds each field to its place.
fn read_only_fields(
    schema: &serde_json::Value,
    root: &serde_json::Value,
    names: &mut BTreeSet<String>,
) {
    /// `depth` ends a definition that comes back to itself.
    fn read_only(field: &serde_json::Value, root: &serde_json::Value, depth: usize) -> bool {
        let target = field["$ref"]
            .as_str()
            .and_then(|reference| root.pointer(reference.strip_prefix('#')?));
        let several = field["allOf"].as_array().into_iter().flatten();
        field["readOnly"] == true
            || (depth > 0
                && several
                    .chain(target)
                    .any(|part| read_only(part, root, depth - 1)))
    }
    for (name, field) in schema["properties"].as_object().into_iter().flatten() {
        if read_only(field, root, 4) {
            names.insert(name.clone());
        }
    }
    let members = schema
        .as_object()
        .into_iter()
        .flat_map(|object| object.values());
    for member in members.chain(schema.as_array().into_iter().flatten()) {
        read_only_fields(member, root, names);
    }
}

/// The type a signature reads from the annotation: nu-parser keeps its type parser private, so the annotation is parsed as the type of a parameter.
fn parse_type(ty: &NuType) -> Result<Type, String> {
    nu_shape(ty).map(|shape| shape.to_type())
}

/// The type as Nushell's parser reads it where a parameter declares it: the syntax shape of `p: <ty>`, which is what a signature built outside Nushell, a plugin's, declares.
/// A `path` keeps its shape here, where [`nu_type`] reads it as the `string` it carries.
pub fn nu_shape(ty: &NuType) -> Result<nu_protocol::SyntaxShape, String> {
    let mut working_set = StateWorkingSet::new(&ENGINE);
    let source = format!("def __nusage_type [p: {}] {{}}", ty.as_str());
    nu_parser::parse(&mut working_set, None, source.as_bytes(), false);
    if let Some(err) = working_set.parse_errors.first() {
        return Err(err.to_string());
    }
    let decl = working_set
        .find_decl(b"__nusage_type")
        .map(|id| working_set.get_decl(id))
        .ok_or_else(|| "the parser did not define the probe".to_string())?;
    decl.signature()
        .required_positional
        .first()
        .map(|positional| positional.shape.clone())
        .ok_or_else(|| "the parser kept no parameter".to_string())
}

/// The type as Nushell's checker holds a value to it, read as [`nu_shape`] reads it.
pub fn nu_type(ty: &NuType) -> Result<Type, String> {
    parse_type(ty)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            path: "spec.kdl".into(),
            declaration_span: None,
            alias_spans: Vec::new(),
            nodes: Vec::new(),
            extra_nodes: Vec::new(),
            about: None,
            about_long: None,
        }
    }

    #[test]
    fn defaults_read_as_their_declared_type() {
        let h = header();
        let int = typed_default("10", &NuType("int".into()), &h, None).unwrap();
        assert_eq!(int, Value::test_int(10));
        let date =
            typed_default("2026-10-27T00:00:00Z", &NuType("datetime".into()), &h, None).unwrap();
        assert!(matches!(date, Value::Date { .. }));
        let text = typed_default("1", &NuType("string".into()), &h, None).unwrap();
        assert_eq!(text, Value::test_string("1"));
        let number = typed_default("1", &NuType("number".into()), &h, None).unwrap();
        assert_eq!(number, Value::test_int(1));
        // The parser's own coercions and subtyping, not a second rule.
        assert!(typed_default("1", &NuType("float".into()), &h, None).is_ok());
        assert!(typed_default("[]", &NuType("list<string>".into()), &h, None).is_ok());
        assert!(typed_default("[1 2]", &NuType("list<number>".into()), &h, None).is_ok());
        assert!(typed_default("{a: 1}", &NuType("record".into()), &h, None).is_ok());
    }

    #[test]
    fn a_default_of_the_wrong_type_is_a_diagnostic() {
        let h = header();
        let err = typed_default("latest", &NuType("datetime".into()), &h, None).unwrap_err();
        assert!(err.message.contains("datetime"), "{err:?}");
        let err = typed_default("1.5", &NuType("int".into()), &h, None).unwrap_err();
        assert!(
            err.message.contains("not a default Nushell accepts"),
            "{err:?}"
        );
        let err = typed_default("1", &NuType("widget".into()), &h, None).unwrap_err();
        assert!(err.message.contains("widget"), "{err:?}");
    }

    #[test]
    fn names_become_identifiers() {
        assert_eq!(snake("dry-run"), "dry_run");
        assert_eq!(snake("TOOL@VERSION"), "tool_version");
        assert_eq!(snake("a.b/c"), "a_b_c");
        assert_eq!(snake("1st"), "_1st");
        assert_eq!(snake("--x"), "x");
    }

    fn script_model(spec: &str) -> Result<CommandTree, Diagnostic> {
        let mut assembled = nusage_spec::assemble_text("tool", spec)?;
        assembled.source = Source::Scripts {
            bodies: BTreeMap::from([(CommandPath::root(), "tool.nu".into())]),
            modules: BTreeMap::new(),
        };
        model(&assembled)
    }

    #[test]
    fn script_defaults_follow_usage_precedence_and_split_before_typing() {
        let tree = script_model(
            r#"
bin "tool"
arg (int)"[ids]..." default="1,2" delimiter=","
flag "--size" { arg (int)"<n>" default="3" }
flag "--limit" default="4" { arg (int)"<n>" default="5" }
flag "--tags" var=#true delimiter="," { arg "<tag>" default="a,,b" }
flag "--enabled" default="TRUE"
flag "--verbose" count=#true default=#true
"#,
        )
        .unwrap();
        let cmd = &tree.commands[0];
        assert_eq!(
            cmd.positionals[0].default,
            Some(Value::test_list(vec![
                Value::test_int(1),
                Value::test_int(2)
            ]))
        );
        assert_eq!(cmd.flags[0].default, Some(Value::test_int(3)));
        assert_eq!(cmd.flags[1].default, Some(Value::test_int(4)));
        assert_eq!(
            cmd.flags[2].default,
            Some(Value::test_list(vec![
                Value::test_string("a"),
                Value::test_string(""),
                Value::test_string("b"),
            ]))
        );
        assert_eq!(cmd.flags[3].default, Some(Value::test_bool(true)));
        assert_eq!(cmd.flags[4].default, Some(Value::test_int(1)));
    }

    #[test]
    fn script_keys_must_be_unique_within_each_record() {
        for (spec, field) in [
            (r#"arg "<user-id>"; arg "<user_id>""#, "args"),
            (r#"arg "<user-id>"; arg "<user-id>""#, "args"),
            (r#"flag "--user-id"; flag "--user_id""#, "flags"),
            (r#"flag "--user-id"; flag "--user_id" hide=#true"#, "flags"),
        ] {
            let err = script_model(spec).unwrap_err();
            assert!(
                err.message.contains(&format!("$usage.{field}.user_id")),
                "{err:?}"
            );
        }
        let tree = script_model(r#"arg "<user-id>"; flag "--user_id""#).unwrap();
        let cmd = &tree.commands[0];
        assert_eq!(cmd.positionals[0].key, cmd.flags[0].key);
        assert_ne!(cmd.positionals[0].var, cmd.flags[0].var);
    }

    #[test]
    fn native_constraints_survive_signature_and_completion_lowering() {
        let spec = r#"
bin "tool"
flag "--format <fmt>" var=#true var_min=1 var_max=3 { choices "zip" "tar" strict=#false }
flag "--one" requires="--format"
flag "--two" conflicts="--one" required_if="--format"
group "source" "--one" "--two" required=#true
arg "<item>..." var_min=2 var_max=4 validate="abc" validate_error="oops"
"#;
        let assembled = nusage_spec::assemble_text("tool", spec).unwrap();
        let tree = model(&assembled).unwrap();
        let cmd = &tree.commands[0];
        let group = &cmd.usage.groups[0];
        assert!(group.required && !group.multiple);
        assert_eq!(group.members, ["--one", "--two"]);
        let Some(ParamUsage::Arg(item)) = &cmd.positionals[0].usage else {
            panic!("missing positional declaration");
        };
        assert_eq!((item.var_min, item.var_max), (Some(2), Some(4)));
        assert_eq!(item.validate.as_deref(), Some("abc"));
        assert_eq!(item.validate_error.as_deref(), Some("oops"));
        let format = &cmd.flags[0];
        assert_eq!(format.kind, ParamKind::Repeated);
        assert_eq!(format.completer, Some(Completer::Spec));
        let flags = serde_json::to_value(&cmd.flags).unwrap();
        assert_eq!(flags[0]["usage"]["var_min"], 1);
        assert_eq!(flags[0]["usage"]["var_max"], 3);
        assert_eq!(flags[0]["usage"]["arg"]["choices"]["strict"], false);
        assert_eq!(flags[1]["usage"]["requires"][0], "--format");
        assert_eq!(flags[2]["usage"]["conflicts"][0], "--one");
        assert_eq!(flags[2]["usage"]["required_if"][0], "--format");
    }

    #[test]
    fn groups_follow_the_command_chain_including_negated_requirements() {
        for negates in [false, true] {
            let spec = format!(
                r#"
bin "tool"
subcommand_negates_reqs #{negates}
flag "--online" global=#true
flag "--local" global=#true
flag "--login" global=#true required=#true
group "source" "--online" "--local" required=#true
cmd "run" {{
    flag "--fast"
    flag "--slow"
    group "speed" "--fast" "--slow" required=#true
}}
"#
            );
            let assembled = nusage_spec::assemble_text("tool", &spec).unwrap();
            let accepts = |args: &[&str]| {
                let argv = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
                usage::parse::Parser::new(&assembled.spec)
                    .without_running_commands()
                    .parse(&argv)
                    .is_ok()
            };
            let tree = model(&assembled).unwrap();
            let root = &tree.commands[0];
            let run = &tree.commands[1];
            assert!(root.usage.groups[0].required);
            assert_eq!(run.usage.groups.len(), 2);
            let source = &run.usage.groups[0];
            assert_eq!(source.members, ["--online", "--local"]);
            assert_eq!(
                source.required,
                !accepts(&["tool", "run", "--login", "--fast"])
            );
            assert_eq!(
                source.multiple,
                accepts(&["tool", "run", "--login", "--fast", "--local", "--online"])
            );
            assert!(run.usage.groups[1].required);
            let Some(ParamUsage::Flag(login)) = &run.flags[2].usage else {
                panic!()
            };
            assert_eq!(
                login.required,
                !accepts(&["tool", "run", "--local", "--fast"])
            );
            assert!(accepts(&["tool", "run", "--login", "--local", "--fast"]));
            assert_eq!(accepts(&["tool", "run", "--fast"]), negates);
        }
    }

    #[test]
    fn ancestor_positional_conditions_follow_usage_on_descent() {
        for condition in [
            r#"required_if "--publish""#,
            r#"required_if_eq "--mode" "remote""#,
            r#"required_if_eq_all "--mode" "remote" "--scope" "global""#,
            r#"required_unless "--skip""#,
            r#"required_unless_all "--skip" "--publish""#,
        ] {
            for negates in [false, true] {
                let spec = format!(
                    r#"
bin "tool"
subcommand_negates_reqs #{negates}
flag "--publish" global=#true
flag "--skip" global=#true
flag "--mode <mode>" global=#true
flag "--scope <scope>" global=#true
arg "[target]" {{
    {condition}
}}
cmd "run"
"#
                );
                let assembled = nusage_spec::assemble_text("tool", &spec).unwrap();
                let argv = [
                    "tool",
                    "run",
                    "--publish",
                    "--mode",
                    "remote",
                    "--scope",
                    "global",
                ]
                .map(String::from);
                let accepted = usage::parse::Parser::new(&assembled.spec)
                    .without_running_commands()
                    .parse(&argv)
                    .is_ok();
                assert_eq!(accepted, negates, "{condition}");
                let tree = model(&assembled).unwrap();
                let target = &tree.commands[1].usage.ancestors[0].args[0];
                assert_eq!(
                    target.required_if.is_empty()
                        && target.required_if_eq.is_empty()
                        && target.required_if_eq_all.is_empty()
                        && target.required_unless.is_empty()
                        && target.required_unless_all.is_empty(),
                    accepted,
                    "{condition}"
                );
            }
        }
    }

    #[test]
    fn hidden_relationship_targets_survive_without_becoming_nu_parameters() {
        let assembled = nusage_spec::assemble_text(
            "tool",
            r#"
bin "tool"
flag "--include" requires="--internal"
flag "--internal <token>" env="SERVICE_TOKEN" hide=#true required=#true
"#,
        )
        .unwrap();
        let argv = ["tool".to_owned(), "--include".to_owned()];
        let parse = |env| {
            usage::parse::Parser::new(&assembled.spec)
                .with_env(env)
                .parse(&argv)
        };
        assert!(parse(Default::default()).is_err());
        assert!(parse([("SERVICE_TOKEN".to_owned(), "value".to_owned())].into()).is_ok());
        let tree = model(&assembled).unwrap();
        let root = &tree.commands[0];
        assert_eq!(root.flags.len(), 1);
        let structured = serde_json::to_value(root).unwrap();
        assert_eq!(structured["flags"][0]["usage"]["requires"][0], "--internal");
        let hidden = &structured["usage"]["hidden_flags"][0];
        assert_eq!(hidden["name"], "internal");
        assert_eq!(hidden["env"], "SERVICE_TOKEN");
        assert_eq!(hidden["required"], true);
    }

    #[test]
    fn a_redeclared_flag_leaves_its_ancestor_requirement_at_the_parent() {
        let assembled = nusage_spec::assemble_text(
            "tool",
            r#"
bin "tool"
flag "--tag" required=#true hide=#true
cmd "run" {
    flag "--tag"
}
"#,
        )
        .unwrap();
        let parser = || usage::parse::Parser::new(&assembled.spec).without_running_commands();
        assert!(parser().parse(&["tool".to_string()]).is_err());
        assert!(
            parser()
                .parse(&["tool".to_string(), "run".to_string()])
                .is_ok()
        );
        let tree = model(&assembled).unwrap();
        assert!(tree.commands[0].usage.hidden_flags[0].required);
        let run = &tree.commands[1];
        assert_eq!(run.flags[0].usage_name, "tag");
        assert!(run.usage.ancestors.is_empty());
    }

    #[test]
    fn a_mounted_command_has_its_own_relationship_scope() {
        let mut assembled = nusage_spec::assemble_text(
            "tool",
            "bin \"tool\"\nflag \"--host\" required=#true hide=#true\ncmd \"run\"\n",
        )
        .unwrap();
        let argv = ["tool", "run"].map(String::from);
        for mounted in [false, true] {
            assembled.spec.cmd.subcommands["run"].mounted = mounted;
            let accepted = usage::parse::Parser::new(&assembled.spec)
                .without_running_commands()
                .parse(&argv)
                .is_ok();
            assert_eq!(accepted, mounted);
            let tree = model(&assembled).unwrap();
            assert_eq!(tree.commands[1].usage.ancestors.is_empty(), accepted);
        }
    }

    #[test]
    fn a_group_can_reference_flags_accepted_only_before_the_subcommand() {
        let assembled = nusage_spec::assemble_text(
            "tool",
            r#"
bin "tool"
flag "--internal <token>" env="SERVICE_TOKEN" hide=#true
flag "--public"
group "source" "--internal" "--public" required=#true
cmd "run" {
    flag "--include" requires="--internal"
}
"#,
        )
        .unwrap();
        let accepts = |args: &[&str], env| {
            let argv = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            usage::parse::Parser::new(&assembled.spec)
                .with_env(env)
                .parse(&argv)
                .is_ok()
        };
        assert!(accepts(&["tool", "--public", "run"], Default::default()));
        assert!(!accepts(&["tool", "run", "--public"], Default::default()));
        assert!(!accepts(&["tool", "run", "--include"], Default::default()));
        assert!(accepts(
            &["tool", "run", "--include"],
            [("SERVICE_TOKEN".to_owned(), "value".to_owned())].into()
        ));
        let tree = model(&assembled).unwrap();
        let run = &tree.commands[1];
        assert_eq!(run.flags.len(), 1);
        assert_eq!(run.flags[0].usage_name, "include");
        let structured = serde_json::to_value(&run.usage).unwrap();
        let owner = &structured["ancestors"][0];
        assert_eq!(owner["path"], serde_json::json!([]));
        assert_eq!(owner["flags"][0]["env"], "SERVICE_TOKEN");
        assert_eq!(owner["flags"][0]["hide"], true);
        assert_eq!(owner["flags"][1]["name"], "public");
        assert!(run.usage.groups[0].required);
    }

    #[test]
    fn inherited_and_clause_parameters_keep_their_own_cardinality() {
        let spec = r#"
bin "tool"
flag "-c --config <cfg>" global=#true required=#true env="MY_CFG" { env_fallback "ALT_CFG" }
cmd "run" {
    flag "--pair" { arg "<value>..." var_min=2 var_max=3 }
    flag "--hidden" hide=#true
    clause "source" separator=":::" {
        arg (path)"<name>"
        flag "--strength" { arg (float)"<strength>" }
    }
}
"#;
        let assembled = nusage_spec::assemble_text("tool", spec).unwrap();
        let tree = model(&assembled).unwrap();
        let run = &tree.commands[1];
        assert_eq!(run.flags.len(), 3);
        assert!(run.flags[0].inherited);
        let Some(ParamUsage::Flag(config)) = &run.flags[0].usage else {
            panic!("missing inherited flag");
        };
        assert!(config.required);
        assert_eq!(config.env_fallback, ["ALT_CFG"]);
        let Some(ParamUsage::Flag(pair)) = &run.flags[1].usage else {
            panic!("missing multi-value flag");
        };
        assert_eq!(run.flags[1].kind, ParamKind::Repeated);
        assert!(!pair.var);
        let arg = pair.arg.as_ref().unwrap();
        assert!(arg.var);
        assert_eq!((arg.var_min, arg.var_max), (Some(2), Some(3)));
        assert_eq!(
            run.usage.clause.as_ref().unwrap().separator.as_deref(),
            Some(":::")
        );
        assert!(run.flags[2].clause);
        assert_eq!(run.flags[2].ty.as_str(), "float");
        assert_eq!(run.positionals[0].ty.as_str(), "path");
        assert_eq!(run.positionals[0].kind, ParamKind::Required);
        assert!(
            matches!(&run.positionals[0].usage, Some(ParamUsage::Arg(a)) if a.required && !a.var)
        );
    }

    #[test]
    fn positional_colliding_with_flag_is_disambiguated() {
        let spec = r#"
name "demo"
bin "demo"
flag "-E --env <ENV>" global=#true
cmd "edit" {
    flag "--tag <TAG>"
    arg "<tag>"
    arg "<env>"
}
"#;
        let assembled = nusage_spec::assemble_text("demo", spec).unwrap();
        let tree = model(&assembled).unwrap();
        let edit = tree
            .commands
            .iter()
            .find(|c| c.path.words() == ["edit"])
            .unwrap();
        let pos_vars: Vec<&str> = edit.positionals.iter().map(|p| p.var.as_str()).collect();
        let flag_vars: Vec<&str> = edit.flags.iter().map(|f| f.var.as_str()).collect();
        assert_eq!(pos_vars, vec!["tag_arg", "env_arg"]);
        assert!(flag_vars.contains(&"tag"));
        assert!(flag_vars.contains(&"env_"));
    }

    #[test]
    fn flag_variables_preserve_case_for_nushell_bindings() {
        let spec = r#"
name "demo"
bin "demo"
cmd "run" {
    flag "-b <branch>"
    flag "-B <branch>"
    flag "-Z <flag>" var=#true
    flag "--Foo-Bar <val>"
    flag "--env <val>"
}
"#;
        let assembled = nusage_spec::assemble_text("demo", spec).unwrap();
        let tree = model(&assembled).unwrap();
        let run = tree
            .commands
            .iter()
            .find(|c| c.path.words() == ["run"])
            .unwrap();
        let vars: Vec<&str> = run.flags.iter().map(|f| f.var.as_str()).collect();
        let longs: Vec<Option<String>> = run.flags.iter().map(|f| f.nushell_long()).collect();
        assert_eq!(vars, vec!["b", "B", "Z", "Foo_Bar", "env_"]);
        assert_eq!(
            longs,
            vec![
                None,
                None,
                None,
                Some("Foo-Bar".into()),
                Some("env_".into()),
            ]
        );
    }

    #[test]
    fn conversions_follow_the_annotation() {
        let paths = |ty: &str| -> Vec<(String, String)> {
            conversions_for(&NuType(ty.into()))
                .unwrap()
                .into_iter()
                .map(|c| (c.path.join("."), c.ty))
                .collect()
        };
        assert_eq!(paths("record<ok: bool>"), vec![]);
        assert_eq!(
            paths("table<at: datetime, kind: string>"),
            vec![("at".to_string(), "datetime".to_string())]
        );
        assert_eq!(
            paths("record<meta: record<took: duration>, size: filesize>"),
            vec![
                ("meta.took".to_string(), "duration".to_string()),
                ("size".to_string(), "filesize".to_string())
            ]
        );
        assert_eq!(
            paths("datetime"),
            vec![("".to_string(), "datetime".to_string())]
        );
        assert!(conversions_for(&NuType("list<datetime>".into())).is_err());
        assert!(conversions_for(&NuType("list<string>".into())).is_ok());
        // A column of a table below the top is reached on each row, not by a cell path.
        let below = conversions_for(&NuType(
            "record<deps: table<since: datetime>, at: datetime>".into(),
        ))
        .unwrap();
        assert_eq!(
            below
                .iter()
                .map(|c| (c.path.join("."), c.tables.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("deps.since".to_string(), vec![1]),
                ("at".to_string(), vec![])
            ]
        );
        assert!(
            conversions_for(&NuType("table<at: datetime>".into())).unwrap()[0]
                .tables
                .is_empty()
        );
    }

    #[test]
    fn lowers_typed_errors_and_builds_result_union_type() {
        let spec = r#"name "tool"
bin "tool"
cmd "check" {
    output "json" framing="json" default=#true {
        schema "{\"type\":\"object\",\"required\":[\"ok\"],\"properties\":{\"ok\":{\"type\":\"boolean\"}}}"
    }
    nusage-error "ValidationFailed" code=2 channel="stdout" framing="json" {
        schema "{\"type\":\"object\",\"required\":[\"issues\"],\"properties\":{\"issues\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}}}}"
    }
    nusage-error "NotFound" code=3 channel="none"
    nusage-error "Forbidden" code=4 channel="none"
}
cmd "plain" {
    output "json" framing="json" default=#true
}
"#;
        let assembled = nusage_spec::assemble_text("tool", spec).unwrap();
        let tree = model(&assembled).unwrap();
        let check = tree
            .commands
            .iter()
            .find(|c| c.path == CommandPath::root().child("check"))
            .unwrap();
        assert_eq!(check.errors.len(), 3);
        assert_eq!(check.errors[0].tag, "ValidationFailed");
        assert_eq!(
            check.errors[0].payload_type.as_str(),
            "record<issues: list<string>>"
        );
        assert_eq!(check.errors[1].payload_type.as_str(), "nothing");
        assert_eq!(check.errors[2].payload_type.as_str(), "nothing");
        // NotFound and Forbidden share `record<_tag: string, data: nothing>`, deduplicated in oneof.
        assert_eq!(
            check.result_type().unwrap().as_str(),
            "oneof<record<_tag: string, value: record<ok: bool>>, record<_tag: string, error: oneof<record<_tag: string, data: record<issues: list<string>>>, record<_tag: string, data: nothing>>>>"
        );
        let plain = tree
            .commands
            .iter()
            .find(|c| c.path == CommandPath::root().child("plain"))
            .unwrap();
        assert!(plain.errors.is_empty());
        assert_eq!(plain.result_type(), plain.output);
    }

    #[test]
    fn rejects_mismatched_error_matcher_for_binary() {
        let spec = r#"name "tool"
bin "tool"
cmd "get" {
    nusage-error "NotFound" status=404
}
"#;
        let assembled = nusage_spec::assemble_text("tool", spec).unwrap();
        let err = model(&assembled).unwrap_err();
        assert!(err.to_string().contains("exit `code`"), "{err}");
    }

    #[test]
    fn task_backed_type_does_not_privately_discover_mise_workspace() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-model-no-private-mise-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".config/mise/conf.d")).unwrap();
        std::fs::create_dir_all(dir.join(".config/mise/tasks/env")).unwrap();
        std::fs::create_dir_all(dir.join(".config/mise/tasks/app")).unwrap();
        std::fs::write(dir.join("mise.toml"), "").unwrap();
        std::fs::write(
            dir.join(".config/mise/tasks/env/bin.nu"),
            "#!/usr/bin/env nus\n#USAGE output (path)\"nuon\" default=#true\nexport def parse [raw: string]: nothing -> path { $raw | path expand }\n",
        )
        .unwrap();
        let script = dir.join(".config/mise/tasks/app/open.nu");
        std::fs::write(
            &script,
            "#!/usr/bin/env nus\n#USAGE flag (env:bin)\"--bin <name>\"\n$usage\n",
        )
        .unwrap();

        let assembled = nusage_spec::assemble(&script).unwrap();
        let err = model(&assembled).expect_err(
            "standalone nusage_model::model must diagnose unresolved task-backed type instead of privately discovering MiseWorkspace",
        );
        assert!(err.message.contains("env:bin"), "{err}");

        // Explicit supplied facts resolve both single-task file modules and 2-arg shared template modules without Mise discovery.
        let shared = dir.join(".config/mise/lib/change.nu");
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::write(
            &shared,
            "export def parse [kind: string, raw: string]: nothing -> record<kind: string, id: string> { { kind: $kind, id: $raw } }\n",
        )
        .unwrap();
        let multi = dir.join(".config/mise/tasks/app/multi.nu");
        std::fs::write(
            &multi,
            "#!/usr/bin/env nus\n#USAGE flag (env:bin)\"--bin <name>\"\n#USAGE arg (demo:item)\"<item>\"\n$usage\n",
        )
        .unwrap();
        let mut ctx = SpecContext::default();
        ctx.task_types.insert(
            "env:bin".into(),
            nusage_spec::SuppliedTaskType {
                module: dir.join(".config/mise/tasks/env/bin.nu"),
                return_type: None,
                kind_arg: None,
            },
        );
        ctx.task_types.insert(
            "demo:item".into(),
            nusage_spec::SuppliedTaskType {
                module: shared.clone(),
                return_type: None,
                kind_arg: None,
            },
        );
        let multi_assembled = nusage_spec::assemble(&multi).unwrap();
        let tree = model_with_context(&multi_assembled, Some(&ctx)).unwrap();
        assert_eq!(tree.commands[0].flags[0].ty.as_str(), "path");
        assert_eq!(tree.commands[0].flags[0].task_types[0].kind_arg, None);
        assert_eq!(
            tree.commands[0].positionals[0].ty.as_str(),
            "record<kind: string, id: string>"
        );
        assert_eq!(
            tree.commands[0].positionals[0].task_types[0]
                .kind_arg
                .as_deref(),
            Some("demo:item")
        );

        // Missing task in an explicit context fails with an explicit diagnostic (never silently falls back).
        ctx.task_types.remove("demo:item");
        let missing = model_with_context(&multi_assembled, Some(&ctx)).unwrap_err();
        assert!(missing.message.contains("demo:item"), "{missing}");

        // Valid control: plain Nu types remain independent of Mise.
        let plain = dir.join(".config/mise/tasks/app/plain.nu");
        std::fs::write(
            &plain,
            "#!/usr/bin/env nus\n#USAGE flag (path)\"--bin <name>\"\n$usage\n",
        )
        .unwrap();
        let plain_tree = model(&nusage_spec::assemble(&plain).unwrap()).unwrap();
        assert_eq!(plain_tree.commands[0].flags[0].ty.as_str(), "path");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flag_node_uses_spec_flag_and_isolates_clause_scope() {
        let spec = concat!(
            "name \"demo\"\n",
            "bin \"demo\"\n",
            "flag (int)\"--limit=<n>\"\n",
            "flag (int)\"--opt[=<n>]\"\n",
            "flag (int)\"--tags...=<t>\"\n",
            "clause \"step\" separator=\":::\" {\n",
            "    arg (int)\"<target>\"\n",
            "    flag (float)\"--scale <n>\" env=\"STEP_SCALE\"\n",
            "}\n",
        );
        let tree = model(&nusage_spec::assemble_text("demo", spec).unwrap()).unwrap();
        let cmd = &tree.commands[0];
        let cmd_limit = cmd
            .flags
            .iter()
            .find(|f| !f.clause && f.usage_name == "limit")
            .unwrap();
        assert_eq!(cmd_limit.ty.as_str(), "int");
        assert!(cmd_limit.require_equals);

        let cmd_opt = cmd
            .flags
            .iter()
            .find(|f| !f.clause && f.usage_name == "opt")
            .unwrap();
        assert_eq!(cmd_opt.ty.as_str(), "int");

        let cmd_tags = cmd
            .flags
            .iter()
            .find(|f| !f.clause && f.usage_name == "tags")
            .unwrap();
        assert_eq!(cmd_tags.ty.as_str(), "int");

        let clause_scale = cmd
            .flags
            .iter()
            .find(|f| f.clause && f.usage_name == "scale")
            .unwrap();
        assert_eq!(clause_scale.ty.as_str(), "float");
        assert_eq!(clause_scale.env_names(), vec!["STEP_SCALE"]);

        // Scope isolation: clause_nodes() and command_nodes() never conflate identically named nodes.
        let mut hdr = header();
        hdr.nodes.push(HeaderNode {
            members: vec![HeaderNode {
                members: Vec::new(),
                name: "flag".into(),
                text: "flag (float)\"--limit <n>\"".into(),
                first: Some("--limit <n>".into()),
                ty: Some("float".into()),
                nested_arg_ty: None,
                decode: None,
                line: 2,
            }],
            name: "clause".into(),
            text: "clause \"step\"".into(),
            first: Some("step".into()),
            ty: None,
            nested_arg_ty: None,
            decode: None,
            line: 1,
        });
        hdr.nodes.push(HeaderNode {
            members: Vec::new(),
            name: "flag".into(),
            text: "flag (int)\"--limit=<n>\"".into(),
            first: Some("--limit=<n>".into()),
            ty: Some("int".into()),
            nested_arg_ty: None,
            decode: None,
            line: 4,
        });
        let parsed_flag: SpecFlag = "--limit=<n>".parse().unwrap();
        assert_eq!(
            flag_node(&hdr, &parsed_flag, false).and_then(|n| n.value_type()),
            Some("int")
        );
        assert_eq!(
            flag_node(&hdr, &parsed_flag, true).and_then(|n| n.value_type()),
            Some("float")
        );
    }

    #[test]
    fn required_columns_narrows_nested_records_tables_lists_and_unions() {
        let input = NuType(
            "record<id: int, opt: oneof<string, nothing>, meta: record<req: string, skip: oneof<int, nothing>>, items: list<record<k: string, v: oneof<bool, nothing>>>, rows: table<a: int, b: oneof<string, nothing>>, choice: oneof<record<x: int, y: oneof<int, nothing>>, string>>".into(),
        );
        let narrowed = required_columns(&input, &BTreeSet::new()).unwrap();
        assert_eq!(
            narrowed.as_str(),
            "record<id: int, meta: record<req: string>, items: list<record<k: string>>, rows: table<a: int>, choice: oneof<record<x: int>, string>>"
        );
    }

    #[test]
    fn conversions_handle_nullable_oneof_and_skip_binary_nuon() {
        let direct = conversions_for(&NuType("oneof<datetime, nothing>".into())).unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].ty, "datetime");
        assert_eq!(direct[0].nullable, vec![0]);

        let nested = conversions_for(&NuType(
            "record<meta: oneof<record<at: oneof<datetime, nothing>>, nothing>>".into(),
        ))
        .unwrap();
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].path, vec!["meta", "at"]);
        assert_eq!(nested[0].nullable, vec![1, 2]);

        assert!(conversions_for(&NuType("oneof<datetime, int>".into())).is_err());
        assert!(conversions_for(&NuType("list<oneof<datetime, nothing>>".into())).is_err());
        assert!(
            conversions_for(&NuType("oneof<string, int>".into()))
                .unwrap()
                .is_empty()
        );

        // Binary nuon outputs and nuon errors skip JSON conversions cleanly.
        let spec = concat!(
            "name \"demo\"\n",
            "bin \"demo\"\n",
            "output (\"list<datetime>\")\"nuon\" default=#true\n",
            "nusage-error \"Failed\" code=2 media_type=\"application/x-nuon\" {\n",
            "}\n",
        );
        let tree = model(&nusage_spec::assemble_text("demo", spec).unwrap()).unwrap();
        let cmd = &tree.commands[0];
        assert!(cmd.structured.as_ref().unwrap().conversions.is_empty());
        let contract = cmd.default_output_contract().unwrap().unwrap();
        assert!(contract.conversions.is_empty());
    }

    #[test]
    fn binary_defaults_aliases_list_bounds_and_jsonl_media_type() {
        let spec = concat!(
            "name \"demo\"\n",
            "bin \"demo\"\n",
            "arg (int)\"[ids]...\" default=\"1,2\" delimiter=\",\"\n",
            "flag \"--size\" { arg (int)\"<n>\" default=\"3\" }\n",
            "flag \"--tags\" var=#true delimiter=\",\" { arg \"<tag>\" default=\"a,b\" }\n",
            "flag \"--enabled\" default=\"TRUE\"\n",
            "flag \"--verbose\" count=#true default=#true\n",
            "flag \"--pair <k> <v>\" var=#true\n",
            "flag \"-j -J --json --machine\"\n",
            "output \"json\" framing=\"json\" select=\"--machine\"\n",
            "nusage-input \"events\" media_type=\"application/x-ndjson\"\n",
            "nusage-error \"StreamErr\" code=3 media_type=\"application/jsonl\"\n",
        );
        let tree = model(&nusage_spec::assemble_text("demo", spec).unwrap()).unwrap();
        let cmd = &tree.commands[0];
        assert_eq!(
            cmd.positionals[0].default,
            Some(Value::test_list(vec![
                Value::test_int(1),
                Value::test_int(2)
            ]))
        );
        let flag = |name: &str| cmd.flags.iter().find(|f| f.usage_name == name).unwrap();
        assert_eq!(flag("size").default, Some(Value::test_int(3)));
        assert_eq!(
            flag("tags").default,
            Some(Value::test_list(vec![
                Value::test_string("a"),
                Value::test_string("b"),
            ]))
        );
        assert_eq!(flag("enabled").default, Some(Value::test_bool(true)));
        assert_eq!(flag("verbose").default, Some(Value::test_int(1)));
        assert_eq!(flag("pair").list_bounds(), (Some(2), None));
        // Secondary alias `--machine` is recognized as an output selector and stripped from binary wrapper flags.
        assert!(
            !cmd.flags.iter().any(|f| f.usage_name == "json"),
            "secondary alias selector should be stripped: {:?}",
            cmd.flags.iter().map(|f| &f.usage_name).collect::<Vec<_>>()
        );
        // JSONL media type inferred in both lower_input and lower_errors when framing is omitted.
        let input = cmd.input.as_ref().unwrap();
        assert_eq!(input.framing, Framing::Jsonl);
        assert_eq!(
            input.encoder,
            Encoder::To {
                format: "json".into(),
                lines: true
            }
        );
        let err = &cmd.errors[0];
        let err_struct = err.structured.as_ref().unwrap();
        assert_eq!(err_struct.framing, Framing::Jsonl);
        assert_eq!(
            err_struct.decoder,
            Decoder::From {
                format: "json".into(),
                objects: true
            }
        );
    }

    #[test]
    fn shadowed_mounts_and_includes_use_later_declaration_precedence() {
        let dir =
            std::env::temp_dir().join(format!("nusage-model-precedence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Two mounts redeclaring `cmd "build"`: later mount wins for flag type & output decode.
        let mounted_script = dir.join("mounted.nu");
        std::fs::write(
            &mounted_script,
            "#!/usr/bin/env nus\n#USAGE mount run=\"first\"\n#USAGE mount run=\"second\"\n$usage\n",
        )
        .unwrap();
        let mut ctx = nusage_spec::SpecContext::default();
        ctx.mount_outputs.insert(
            "first".into(),
            concat!(
                "cmd \"build\" {\n",
                "    flag (int)\"--jobs <n>\"\n",
                "    output (int)\"text\" default=#true { nusage-decode \"into int\" }\n",
                "}\n",
            )
            .into(),
        );
        ctx.mount_outputs.insert(
            "second".into(),
            concat!(
                "cmd \"build\" {\n",
                "    flag (string)\"--jobs <n>\"\n",
                "    output (string)\"text\" default=#true { nusage-decode \"str trim\" }\n",
                "}\n",
            )
            .into(),
        );
        let assembled =
            nusage_spec::declare_in(&mounted_script, &nusage_spec::Texts::new(), &ctx).unwrap();
        let tree = model_with_context(&assembled, Some(&ctx)).unwrap();
        let build = tree
            .commands
            .iter()
            .find(|c| c.path.words() == ["build"])
            .expect("build command");
        let jobs = build
            .flags
            .iter()
            .find(|f| f.usage_name == "jobs")
            .expect("jobs flag");
        assert_eq!(jobs.ty.as_str(), "string");
        assert_eq!(build.output.as_ref().map(|t| t.as_str()), Some("string"));
        let out_node = assembled.headers[&nusage_spec::CommandPath(vec!["build".into()])]
            .command_nodes()
            .rfind(|n| n.name == "output" && n.first.as_deref() == Some("text"))
            .expect("output node");
        assert_eq!(out_node.decode.as_deref(), Some("str trim"));

        // 2. Two includes redeclaring `cmd "build"`: later include wins.
        let a = dir.join("a.kdl");
        let b = dir.join("b.kdl");
        let spec_file = dir.join("tool.usage.kdl");
        std::fs::write(
            &a,
            "cmd \"build\" {\n    flag (int)\"--jobs <n>\"\n    output (int)\"text\" default=#true { nusage-decode \"into int\" }\n}\n",
        )
        .unwrap();
        std::fs::write(
            &b,
            "cmd \"build\" {\n    flag (float)\"--jobs <n>\"\n    output (float)\"text\" default=#true { nusage-decode \"into float\" }\n}\n",
        )
        .unwrap();
        std::fs::write(
            &spec_file,
            "name \"tool\"\nbin \"tool\"\ninclude file=\"a.kdl\"\ninclude file=\"b.kdl\"\n",
        )
        .unwrap();
        let inc_tree = model(&nusage_spec::assemble(&spec_file).unwrap()).unwrap();
        let inc_build = inc_tree
            .commands
            .iter()
            .find(|c| c.path.words() == ["build"])
            .expect("included build command");
        assert_eq!(
            inc_build
                .flags
                .iter()
                .find(|f| f.usage_name == "jobs")
                .unwrap()
                .ty
                .as_str(),
            "float"
        );
        assert_eq!(
            inc_build.structured.as_ref().unwrap().decoder,
            Decoder::Pipeline("into float".into())
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
