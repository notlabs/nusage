use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{Span, Type};
use nusage_spec::mise::{MiseWorkspace, ResolvedTask};
use nusage_spec::{
    Assembled, CommandPath, Diagnostic, ErrorChannel, ErrorMatcher, ErrorSpec, Header, HeaderNode,
    InputSpec, Source,
};
use usage::{SpecArg, SpecCommand, SpecComplete, SpecFlag, SpecOutput};

use crate::{
    Body, Command, CommandTree, Completer, Conversion, Decoder, Encoder, ErrorVariant, Execution,
    Framing, GraphqlCall, GrpcCall, InputReplacement, McpCall, NuType, Param, ParamKind,
    ProtocolService, Request, ResolvedBody, ResolvedParam, RpcCall, Service, Structured,
    StructuredError, StructuredInput, TaskType, Value, Wire,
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
    let providers: BTreeSet<&CommandPath> =
        assembled.providers.iter().map(|p| &p.provider).collect();
    let completers: BTreeMap<(&CommandPath, &str), &CommandPath> = assembled
        .providers
        .iter()
        .map(|p| ((&p.consumer, p.param.as_str()), &p.provider))
        .collect();
    let ctx = Context {
        assembled,
        providers,
        completers,
    };
    let mut commands = Vec::new();
    ctx.visit(&assembled.spec.cmd, CommandPath::root(), &[], &mut commands)?;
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
    assembled: &'a Assembled,
    providers: BTreeSet<&'a CommandPath>,
    completers: BTreeMap<(&'a CommandPath, &'a str), &'a CommandPath>,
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

        // A command declares its positionals at the top level or in its clause, not both. A
        // clause repeats, so its one positional is the def's rest parameter, each instance an
        // item; a clause of several positionals is declared once, as a `def` is flat.
        let repeats = cmd
            .clause
            .as_ref()
            .is_some_and(|clause| clause.args.len() == 1);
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
            .map(|(arg, clause)| self.positional(arg, here, clause, clause && repeats))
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
            let mut tail = self.positional(&args, here, false, false)?;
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
            let declares = |level: &Level<'_>, name: &str| {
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
                    .any(|flag| flag.name == name)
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
                    let flag = available.remove(index);
                    // A hidden flag is not the module's; a builtin one, `--help`, is Nushell's.
                    if flag.hide || flag.builtin {
                        continue;
                    }
                    // The flag usage accepts is the deepest declaration of the name, a
                    // subcommand's over an inherited global's: its annotation and completer
                    // are read there, in the position of the first declaration.
                    let owner = chain
                        .iter()
                        .rev()
                        .find(|level| declares(level, &declared.name))
                        .unwrap_or(level);
                    let mut param = self.flag_param(&flag, *owner)?;
                    param.inherited = owner.path != &path;
                    param.clause = clause;
                    flags.push(param);
                }
            }
            // Anything usage adds beyond the declarations, such as a flagset's.
            for flag in &available {
                if flag.hide || flag.builtin {
                    continue;
                }
                flags.push(self.flag_param(flag, here)?);
            }
            flags
        };

        // The outputs usage resolves for this command: the spec's, merged by name with each
        // command's down the chain, hidden ones removed. A script's value is what its default
        // output describes; a binary can be asked for any of its outputs, and the annotation
        // of each is on its declaration: the deepest command declaring an output by that
        // name, else the spec's top level.
        let outputs = usage::effective_outputs_ref(&self.assembled.spec, cmds.iter().copied());
        let (output, structured, flags) = match &execution {
            Execution::Script(_) => {
                let select = usage::effective_select_ref(&self.assembled.spec, &cmds);
                let (output, structured) = script_output(&outputs, select.as_deref(), &chain)
                    .map_err(|message| Diagnostic::new(&header.path, message))?;
                (output, structured, flags)
            }
            _ => {
                let select = usage::effective_select_ref(&self.assembled.spec, &cmds);
                let args = |name: &str| self.assembled.output_args(&path, name);
                let structured = structured_output(&outputs, select.as_deref(), &args, &chain)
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
                    .filter(|flag| !selectors.iter().any(|selector| flag_named(flag, selector)))
                    .collect();
                let output = match &structured {
                    Some(structured) => structured.ty.clone(),
                    None => Some(NuType("string".into())),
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
        // What usage hides is not a command of the module; `^tool` still runs it.
        for (name, sub) in first.into_iter().chain(rest) {
            if sub.hide {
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

    /// A positional as declared at `level`; `repeats` makes it the rest parameter whatever usage says, for a clause's.
    fn positional(
        &self,
        arg: &SpecArg,
        level: Level<'_>,
        clause: bool,
        repeats: bool,
    ) -> Result<Param, Diagnostic> {
        let node = arg_node(level.header, arg);
        let found = self.completer_for(arg, level, &arg.name)?;
        let (ty, task_types) = resolve_param_type(
            node.and_then(|n| n.value_type()),
            arg,
            &found,
            level.header,
            node,
        )?;
        let kind = if arg.var || repeats {
            ParamKind::Rest
        } else if arg.required {
            ParamKind::Required
        } else {
            ParamKind::Optional
        };
        let default = match kind {
            ParamKind::Rest => None,
            _ => arg
                .default
                .first()
                .map(|text| param_default(text, &ty, !task_types.is_empty(), level.header, node))
                .transpose()?,
        };
        let key = snake(&arg.name);
        Ok(Param {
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

    /// A flag as declared at `level`, the command that declares it.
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
                crate::Location::Query | crate::Location::Header => flags,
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
                        Some(required_columns(&shape.ty).map_err(|why| {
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
                    Some(required_columns(&shape.ty).map_err(|why| {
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
            }))
        };

        match proto {
            nusage_spec::protocol::Protocol::Http(_) => unreachable!(),
            nusage_spec::protocol::Protocol::Graphql(gql) => match gql.commands.get(path) {
                Some(op) => Ok(Execution::Graphql(GraphqlCall {
                    operation: op.operation.clone(),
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

    fn flag_param(&self, flag: &SpecFlag, level: Level<'_>) -> Result<Param, Diagnostic> {
        let node = flag_node(level.header, flag);
        let long = flag.long.first().cloned();
        let short = flag.short.first().copied();
        let (kind, ty, task_types, default, completer) = match (&flag.arg, flag.count, flag.var) {
            (None, true, _) => (
                ParamKind::Count,
                NuType("int".into()),
                Vec::new(),
                Some(Value::int(0, Span::unknown())),
                None,
            ),
            (None, false, _) => {
                let ty = NuType("bool".into());
                let default = flag
                    .default
                    .first()
                    .map(|text| typed_default(text, &ty, level.header, node))
                    .transpose()?;
                (ParamKind::Switch, ty, Vec::new(), default, None)
            }
            (Some(arg), _, repeated) => {
                let found = self.completer_for(arg, level, &flag.name)?;
                let (ty, task_types) = resolve_param_type(
                    node.and_then(|n| n.value_type()),
                    arg,
                    &found,
                    level.header,
                    node,
                )?;
                let completer = found.map(|(completer, _)| completer);
                // A flag given several times, or one taking several values, is a list.
                if repeated || arg.var {
                    // Nu applies an inline choice to the whole list. The binary
                    // completer replaces just the element under the cursor.
                    let completer = match (&self.assembled.source, completer) {
                        (Source::Binary, Some(Completer::Inline(_))) => Some(Completer::Spec),
                        (_, other) => other,
                    };
                    let defaults = flag
                        .default
                        .iter()
                        .map(|text| {
                            param_default(text, &ty, !task_types.is_empty(), level.header, node)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    (
                        ParamKind::Repeated,
                        ty,
                        task_types,
                        Some(Value::list(defaults, Span::unknown())),
                        completer,
                    )
                } else {
                    let default = flag
                        .default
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
            clause: false,
        })
    }

    /// The completer for an argument.
    /// In order: a provider in the tree, static `choices`, `choices run=`, then a `complete` node on the arg, on the command, or at the top level.
    fn completer_for(
        &self,
        arg: &SpecArg,
        level: Level<'_>,
        param: &str,
    ) -> Result<Found, Diagnostic> {
        let Level { path, cmd, header } = level;
        if let Some(provider) = self.completers.get(&(path, param)) {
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

/// A usage name as a Nushell identifier: every run of characters an identifier cannot hold becomes one `_`, letters are lowercased (`dry-run` is `dry_run`, `TOOL@VERSION` is `tool_version`), and a leading digit gets one in front. usage's own `snake_case` does the same for its SDKs; it is a copy, since usage keeps it private.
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

/// True when a type token is a colon-scoped mise task name (e.g. `env:bin`, `fs:file`, `forge:issue`).
fn is_task_type_name(token: &str) -> bool {
    let trimmed = token.trim();
    !trimmed.is_empty()
        && trimmed.contains(':')
        && !trimmed.contains('<')
        && !trimmed.contains('>')
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_'))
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
) -> Result<(NuType, Vec<TaskType>), Diagnostic> {
    let Some(raw) = raw_ty.map(str::trim) else {
        return Ok((NuType(conventional_type(arg, found)), Vec::new()));
    };
    if is_task_type_name(raw) {
        let (tt, nu_ty) = resolve_task_type(raw, header, node)?;
        return Ok((NuType(nu_ty), vec![tt]));
    }
    if let Some(inner) = raw.strip_prefix("oneof<").and_then(|s| s.strip_suffix('>')) {
        let members = split_type_args(inner);
        if members.iter().any(|m| is_task_type_name(m)) {
            let mut task_types = Vec::new();
            let mut nu_members = Vec::new();
            for m in members {
                if is_task_type_name(m) {
                    let (tt, nu_ty) = resolve_task_type(m, header, node)?;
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
) -> Result<(TaskType, String), Diagnostic> {
    let at = |msg: String| {
        let d = Diagnostic::new(&header.path, msg);
        match node {
            Some(n) => d.at_line(n.line),
            None => d,
        }
    };
    let workspace = MiseWorkspace::discover(&header.path).ok_or_else(|| {
        at(format!(
            "task type `{task_name}` requires an enclosing mise workspace"
        ))
    })?;
    let resolved = workspace.resolve_task(task_name).ok_or_else(|| {
        at(format!(
            "task type `{task_name}` does not resolve to a mise task in {}",
            workspace.root.display()
        ))
    })?;
    match resolved {
        ResolvedTask::File { path } => {
            let nu_ty = file_task_return_type(&path).unwrap_or_else(|| "string".to_string());
            Ok((
                TaskType {
                    task: task_name.to_string(),
                    module: path,
                    kind_arg: None,
                },
                nu_ty,
            ))
        }
        ResolvedTask::Template {
            task,
            module,
            usage,
            ..
        } => {
            let nu_ty = usage
                .as_deref()
                .and_then(kdl_output_type)
                .or_else(|| file_task_return_type(&module))
                .unwrap_or_else(|| "record".to_string());
            Ok((
                TaskType {
                    task,
                    module,
                    kind_arg: Some(task_name.to_string()),
                },
                nu_ty,
            ))
        }
    }
}

fn file_task_return_type(path: &std::path::Path) -> Option<String> {
    if let Ok(sh) = nusage_spec::read_header(path)
        && let Some(ty) = sh
            .header
            .all_nodes()
            .find(|n| n.name == "output")
            .and_then(|n| n.value_type())
    {
        return Some(ty.to_string());
    }
    let source = std::fs::read_to_string(path).ok()?;
    nusage_nu::exported_return_type(&source, "parse")
}

fn kdl_output_type(kdl: &str) -> Option<String> {
    let doc: usage::kdl::KdlDocument = kdl.parse().ok()?;
    for node in doc.nodes() {
        if node.name().value() == "output"
            && let Some(ty) = node
                .entries()
                .iter()
                .find(|e| e.name().is_none())
                .and_then(|e| e.ty())
        {
            return Some(ty.value().to_string());
        }
    }
    None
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

fn arg_node<'a>(header: &'a Header, arg: &SpecArg) -> Option<&'a HeaderNode> {
    header.all_nodes().find(|node| {
        node.name == "arg"
            && node
                .first
                .as_deref()
                .map(|first| placeholder_name(first) == arg.name)
                .unwrap_or(false)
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

fn flag_node<'a>(header: &'a Header, flag: &SpecFlag) -> Option<&'a HeaderNode> {
    header.all_nodes().find(|node| {
        node.name == "flag"
            && node.first.as_deref().is_some_and(|first| {
                first.split_whitespace().any(|word| {
                    flag.long.iter().any(|long| word == format!("--{long}"))
                        || flag.short.iter().any(|short| word == format!("-{short}"))
                })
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
        .all_nodes()
        .find(|node| node.name == "output" && node.first.as_deref() == Some(name))
}

/// The annotation on the declaration of the named output in effect, which is nusage's own and usage ignores.
fn output_annotation(chain: &[Level<'_>], name: &str) -> Option<NuType> {
    output_node(chain, name)
        .and_then(|node| node.value_type())
        .map(|ty| NuType(ty.to_string()))
}

/// How the output is decoded, when it is: the `nusage-decode` pipeline its declaration states, else Nushell's reader for its media type, else `from json` for the JSON framings.
fn decoder_of(output: &SpecOutput, chain: &[Level<'_>]) -> Option<Decoder> {
    if let Some(pipeline) = output_node(chain, &output.name).and_then(|node| node.decode.clone()) {
        return Some(Decoder::Pipeline(pipeline));
    }
    let objects = output.framing == usage::Framing::Jsonl;
    let reader = match output.media_type.as_deref().and_then(crate::reader_for) {
        Some(reader) => reader,
        None if objects || output.framing == usage::Framing::Json => "json",
        None => return None,
    };
    Some(Decoder::From {
        format: reader.to_string(),
        objects,
    })
}

/// Whether a selector word, `--json` or `-j`, names the flag.
fn flag_named(flag: &Param, selector: &str) -> bool {
    let name = selector.trim_start_matches('-');
    flag.long.as_deref() == Some(name)
        || (name.chars().count() == 1 && flag.short == name.chars().next())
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
            .find(|o| o.framing == usage::Framing::Json)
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
        .find(|o| o.framing == usage::Framing::Json)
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
    let framing = match output.framing {
        usage::Framing::Json => Framing::Json,
        usage::Framing::Jsonl => Framing::Jsonl,
        usage::Framing::Text => Framing::Text,
    };
    let decoder = match decoder_of(output, chain) {
        Some(decoder) if !decoder.is_json() => {
            return Err(format!(
                "output `{}` has a schema, which describes JSON, but is not decoded by `from json`; annotate its Nushell type instead",
                output.name
            ));
        }
        Some(decoder) => decoder,
        None => Decoder::From {
            format: "json".to_string(),
            objects: framing == Framing::Jsonl,
        },
    };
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

/// The structured output a wrapper asks for, among those that have a decoder: the default output, else the first `json` output that is selectable, else the first selectable one; `None` for a text command.
/// An output is selectable when its `nusage-args` say how to ask for it, it is the default, has its own `select` switch, or the command has a `select` flag whose value names it.
fn structured_output<'a>(
    outputs: &[SpecOutput],
    command_select: Option<&str>,
    nusage_args: &dyn Fn(&str) -> Option<&'a [String]>,
    chain: &[Level<'_>],
) -> Result<Option<Structured>, String> {
    let framing_of = |output: &SpecOutput| match output.framing {
        usage::Framing::Json => Framing::Json,
        usage::Framing::Jsonl => Framing::Jsonl,
        usage::Framing::Text => Framing::Text,
    };
    let args_of = |output: &SpecOutput| -> Option<Vec<String>> {
        if let Some(words) = nusage_args(&output.name) {
            Some(words.to_vec())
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
            let decoder = decoder_of(output, chain)?;
            args_of(output).map(|args| (output, args, decoder))
        })
    };
    let chosen = candidates()
        .find(|(output, _, _)| output.default)
        .or_else(|| candidates().find(|(output, _, _)| output.framing == usage::Framing::Json))
        .or_else(|| candidates().next());
    let Some((output, args, decoder)) = chosen else {
        return Ok(None);
    };
    // The type: the output's schema, which usage carries, else the annotation on its
    // declaration, which is nusage's own and says the same thing in Nushell's words.
    let annotation = output_annotation(chain, &output.name);
    let (ty, fills, conversions) = match (&output.schema, annotation) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "output `{}` has both a schema and a type annotation; declare one",
                output.name
            ));
        }
        (Some(_), None) if !decoder.is_json() => {
            return Err(format!(
                "output `{}` has a schema, which describes JSON, but is not decoded by `from json`; annotate its Nushell type instead",
                output.name
            ));
        }
        (Some(schema), None) => {
            let shape = nushell_schema::shape(schema)
                .map_err(|why| format!("the schema of output `{}`: {why}", output.name))?;
            // A schema describes one document; JSON lines are a list of them, a table when
            // they are objects, and the fills and conversions apply to every row.
            let ty = match framing_of(output) {
                Framing::Jsonl => match shape.ty.0.strip_prefix("record<") {
                    Some(rest) => NuType(format!("table<{rest}")),
                    None => NuType(format!("list<{}>", shape.ty.0)),
                },
                _ => shape.ty,
            };
            (Some(ty), shape.fills, shape.conversions)
        }
        (None, Some(ty)) => {
            let conversions = conversions_for(&ty)?;
            (Some(ty), Vec::new(), conversions)
        }
        (None, None) => (None, Vec::new(), Vec::new()),
    };
    Ok(Some(Structured {
        name: output.name.clone(),
        schema: output.schema.clone(),
        args,
        framing: framing_of(output),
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

    let framing = match spec.framing.as_deref() {
        Some("json") => Framing::Json,
        Some("jsonl") => Framing::Jsonl,
        Some("text") => Framing::Text,
        None if spec.schema.is_some() => Framing::Json,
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

    let ty = if let Some(schema) = &spec.schema {
        if framing == Framing::Text {
            return Err(at(
                "has a JSON schema, so framing cannot be `text`".to_string()
            ));
        }
        let shape =
            nushell_schema::shape(schema).map_err(|why| at(format!("the schema: {why}")))?;
        let req_ty =
            required_columns(&shape.ty).map_err(|why| at(format!("the schema type: {why}")))?;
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
                    f.long.as_deref() == Some(clean)
                        || f.usage_name == clean
                        || f.key == clean
                        || f.var == clean
                        || (clean.chars().count() == 1 && f.short == clean.chars().next())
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
            | (Execution::Request(_), Some(ErrorMatcher::HttpStatus { .. }))
            | (Execution::Rpc(_), Some(ErrorMatcher::RpcCode { .. }))
            | (Execution::Grpc(_), Some(ErrorMatcher::GrpcStatus { .. }))
            | (Execution::Script(_), None) => {}
            (Execution::External, None) => {
                return Err(at(
                    spec,
                    "a binary command error must declare `code=<1..=255>`".to_string(),
                ));
            }
            (Execution::External, Some(_)) => {
                return Err(at(
                    spec,
                    "a binary command error must match an exit `code`, not an HTTP/RPC/gRPC status"
                        .to_string(),
                ));
            }
            (Execution::Request(_), _) => {
                return Err(at(
                    spec,
                    "an HTTP command error must declare a non-2xx `status=<code>`".to_string(),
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
            (Execution::Script(_), Some(_)) => {
                return Err(at(
                    spec,
                    "a script `#NUSAGE nusage-error` declares a propagated/returned tag without a wire matcher"
                        .to_string(),
                ));
            }
            (Execution::Graphql(_) | Execution::Mcp(_), _) => {
                return Err(at(
                    spec,
                    "wire error matchers are supported on binary, HTTP, JSON-RPC, gRPC, and script commands"
                        .to_string(),
                ));
            }
            (Execution::Service, _) => unreachable!(),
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

        let framing = match spec.framing.as_deref() {
            Some("json") => Framing::Json,
            Some("jsonl") => Framing::Jsonl,
            Some("text") => Framing::Text,
            None if spec.schema.is_some() => Framing::Json,
            None => Framing::Text,
            Some(other) => {
                return Err(at(spec, format!("unknown framing `{other}`")));
            }
        };

        let decoder = if let Some(pipeline) = &spec.decode {
            Some(Decoder::Pipeline(pipeline.clone()))
        } else {
            let objects = framing == Framing::Jsonl;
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
                    let conv = conversions_for(&nu_ty).map_err(|why| at(spec, why))?;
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
                None if matches!(execution, Execution::Script(_)) => NuType("any".into()),
                None if matches!(execution, Execution::Rpc(_)) => {
                    NuType("record<code: int, message: string, data: any>".into())
                }
                None if matches!(execution, Execution::Grpc(_)) => {
                    NuType("record<status: string, message: string>".into())
                }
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
    collect_conversions(&parsed, Vec::new(), Vec::new(), &mut out, ty)?;
    Ok(out)
}

/// `tables` is where the path so far crosses a table below the top, by prefix length.
fn collect_conversions(
    ty: &Type,
    path: Vec<String>,
    tables: Vec<usize>,
    out: &mut Vec<Conversion>,
    declared: &NuType,
) -> Result<(), String> {
    let converted = match ty {
        Type::Date => Some("datetime"),
        Type::Duration => Some("duration"),
        Type::Filesize => Some("filesize"),
        Type::Binary => Some("binary"),
        _ => None,
    };
    if let Some(into) = converted {
        out.push(Conversion {
            path,
            ty: into.to_string(),
            unit: None,
            nullable: Vec::new(),
            tables,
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
                collect_conversions(column_ty, path, tables.clone(), out, declared)?;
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
        Type::Date | Type::Duration | Type::Filesize | Type::Binary => true,
        Type::Record(columns) | Type::Table(columns) => {
            columns.iter().any(|(_, ty)| needs_conversion(ty))
        }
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
    let value = value_from_text(text, ty).map_err(|err| at(format!("default {err}")))?;
    let nu_type = nusage_nu::Type::new(ty.as_str()).map_err(|err| at(err.to_string()))?;
    nusage_nu::check_default(&nu_type, &value).map_err(|err| at(err.to_string()))?;
    Ok(value)
}

/// A value of the parameter's type from the text usage holds for it, a default or a word of argv: the text itself for a string type, else the text read as NUON.
pub fn value_from_text(text: &str, ty: &NuType) -> Result<Value, String> {
    let span = Span::unknown();
    if matches!(ty.as_str(), "string" | "path" | "glob" | "directory") {
        return Ok(Value::string(text, span));
    }
    nuon::from_nuon(text, Some(span))
        .map_err(|err| format!("{text:?} does not read as a `{}`: {err}", ty.as_str()))
}

/// The type a signature reads from the annotation: nu-parser keeps its type parser private, so the annotation is parsed as the type of a parameter.
/// The type with the optional columns of its record, or of its table's rows, left out: what a schema requires of an input.
/// Nushell holds a record to every field its type names and lets it carry more, so a caller passes the optional properties it has and none it does not; the fields a schema does not require are `oneof<T, nothing>` in the shape.
fn required_columns(ty: &NuType) -> Result<NuType, String> {
    let parsed = parse_type(ty)?;
    let optional = |column: &Type| match column {
        Type::OneOf(members) => members.iter().any(|member| *member == Type::Nothing),
        _ => false,
    };
    let kept = |columns: &nu_protocol::CollectionColumns<Type>| {
        columns
            .iter()
            .filter(|(_, column)| !optional(column))
            .cloned()
            .collect::<nu_protocol::CollectionColumns<Type>>()
    };
    let narrowed = match &parsed {
        Type::Record(columns) => Type::Record(kept(columns)),
        Type::Table(columns) => Type::Table(kept(columns)),
        _ => return Ok(ty.clone()),
    };
    Ok(NuType(narrowed.to_string()))
}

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
}
