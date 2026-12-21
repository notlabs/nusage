//! Code generation for non-HTTP protocol services: GraphQL, OpenRPC/JSON-RPC 2.0/ACP, MCP (`rmcp`), and gRPC/Protobuf (`tonic` + `prost-reflect`).
//!
//! Each generated module keeps the exact same Nushell interface contract as `http.rs` and `binary.rs`: `<bin> <cmd>` definitions with typed flags/args, `$in` typed input records, static/dynamic Usage completions, and `nus decoded` / `nus validate` output decoding.

use nusage_model::{
    Auth, Command, CommandTree, ErrorMatcher, Execution, GraphqlCall, GrpcCall, McpCall, McpOpKind,
    ParamStructure, ProtocolService, ResolvedBody, ResolvedParam, RpcCall, RpcFraming,
    RpcTransport,
};
use nusage_nu::{CommandName, Def, Expr, Ident, Item, Module, Params, Stmt, SyntaxError, Type};

use crate::binary::{
    CompletionSpec, DECODED, HELPERS, RESULT_HELPERS, call, decode_stages, defect_expr, err_record,
    err_value_expr, escape_nu_interp, needs_decoded, needs_result_helpers, ok_record,
    ok_value_expr, spec_completer,
};
use crate::common::{Target, attr_usage_alias, doc_of, nu_params, usage_attrs};

const GRAPHQL_HELPERS: &str = include_str!("graphql-helpers.nu");
const RPC_HELPERS: &str = include_str!("rpc-helpers.nu");
const RPC_RESULT_HELPERS: &str = include_str!("rpc-result-helpers.nu");
const MCP_HELPERS: &str = include_str!("mcp-helpers.nu");
const GRPC_HELPERS: &str = include_str!("grpc-helpers.nu");
const GRPC_RESULT_HELPERS: &str = include_str!("grpc-result-helpers.nu");

/// Render a Nushell module for any non-HTTP protocol service.
pub fn module(tree: &CommandTree, spec: Option<CompletionSpec>) -> Result<Module, SyntaxError> {
    let proto = tree.protocol.as_ref().ok_or_else(|| {
        SyntaxError("the protocol target wraps a spec with a protocol mapping".to_string())
    })?;
    let mut items = vec![Item::Verbatim(HELPERS.to_string())];
    if let Some(spec) = spec {
        items.push(Item::Verbatim(spec_completer(&tree.bin, spec)));
    }
    items.push(Item::Verbatim(
        match proto {
            ProtocolService::Graphql { .. } => GRAPHQL_HELPERS,
            ProtocolService::Rpc { .. } => RPC_HELPERS,
            ProtocolService::Mcp { .. } => MCP_HELPERS,
            ProtocolService::Grpc { .. } => GRPC_HELPERS,
        }
        .to_string(),
    ));
    if tree.commands.iter().any(Command::has_errors) {
        match proto {
            ProtocolService::Rpc { .. } => {
                items.push(Item::Verbatim(RPC_RESULT_HELPERS.to_string()))
            }
            ProtocolService::Grpc { .. } => {
                items.push(Item::Verbatim(GRPC_RESULT_HELPERS.to_string()))
            }
            _ => {}
        }
    }
    if needs_decoded(tree) {
        items.push(Item::Verbatim(DECODED.to_string()));
    }
    if needs_result_helpers(tree) {
        items.push(Item::Verbatim(RESULT_HELPERS.to_string()));
    }
    for command in &tree.commands {
        let def = wrapper(tree, proto, command)
            .map_err(|err| SyntaxError(format!("`{} {}`: {err}", tree.bin, command.path)))?;
        items.push(Item::Def(def));
    }
    Ok(Module {
        preamble: vec![attr_usage_alias()?],
        items,
    })
}

fn wrapper(
    tree: &CommandTree,
    proto: &ProtocolService,
    command: &Command,
) -> Result<Def, SyntaxError> {
    let name = if command.path.is_root() {
        "main".to_string()
    } else {
        format!("{} {}", tree.bin, command.path)
    };
    let params = command
        .positionals
        .iter()
        .chain(command.flags.iter())
        .map(|param| nu_params(param, Target::Binary))
        .collect::<Result<Vec<_>, _>>()?
        .concat();

    if matches!(command.execution, Execution::Service) {
        let info = match proto {
            ProtocolService::Graphql { endpoint, .. } => call(
                "nus gql-endpoint",
                vec![Expr::Str(tree.bin.clone()), opt_str(endpoint)],
            )?,
            ProtocolService::Rpc {
                transport: RpcTransport::Stdio,
                command: cmd,
                ..
            } => Expr::Str(cmd.clone().unwrap_or_else(|| tree.bin.clone())),
            ProtocolService::Rpc { endpoint, .. } => call(
                "nus rpc-endpoint",
                vec![Expr::Str(tree.bin.clone()), opt_str(endpoint)],
            )?,
            ProtocolService::Mcp {
                endpoint,
                command: cmd,
                ..
            } => Expr::Str(
                endpoint
                    .clone()
                    .or_else(|| cmd.clone())
                    .unwrap_or_else(|| tree.bin.clone()),
            ),
            ProtocolService::Grpc { endpoint, .. } => call(
                "nus grpc-endpoint",
                vec![Expr::Str(tree.bin.clone()), opt_str(endpoint)],
            )?,
        };
        return Ok(Def {
            export: true,
            doc: doc_of(command),
            attrs: usage_attrs(command)?,
            name: CommandName::new(name)?,
            params: Params::new(params)?,
            io: Some((Type::new("nothing")?, Type::new("string")?)),
            body: vec![Stmt::Pipeline(vec![info])],
        });
    }

    let body_binding: Option<&ResolvedBody> = match &command.execution {
        Execution::Graphql(c) => c.body_var.as_ref(),
        Execution::Rpc(c) => c.body.as_ref(),
        Execution::Mcp(c) => c.body.as_ref(),
        Execution::Grpc(c) => c.body.as_ref(),
        _ => None,
    };
    let input = match body_binding {
        Some(ResolvedBody {
            ty: Some(ty),
            required,
            ..
        }) => {
            if *required {
                Type::new(ty.as_str())?
            } else {
                Type::new(format!("oneof<{}, nothing>", ty.as_str()))?
            }
        }
        Some(ResolvedBody { ty: None, .. }) => Type::new("any")?,
        None => Type::new("nothing")?,
    };
    let output = match command.result_type() {
        Some(output) => Type::new(output.as_str())?,
        None => Type::new("string")?,
    };

    let build_invoke = |carried: Ident| -> Result<Expr, SyntaxError> {
        match (&command.execution, proto) {
            (Execution::Graphql(gql_call), ProtocolService::Graphql { endpoint, auths }) => call(
                "nus graphql",
                vec![graphql_record(tree, endpoint, auths, gql_call, carried)?],
            ),
            (
                Execution::Rpc(rpc_call),
                ProtocolService::Rpc {
                    transport,
                    endpoint,
                    command: cmd,
                    args,
                    framing,
                    omit_jsonrpc,
                    auths,
                },
            ) => call(
                "nus rpc-invoke",
                vec![rpc_record(
                    tree,
                    *transport,
                    endpoint,
                    cmd,
                    args,
                    *framing,
                    *omit_jsonrpc,
                    auths,
                    rpc_call,
                    carried,
                )?],
            ),
            (
                Execution::Mcp(mcp_call),
                ProtocolService::Mcp {
                    transport,
                    endpoint,
                    command: cmd,
                    args,
                    auths,
                },
            ) => call(
                "nus mcp-invoke",
                vec![mcp_record(
                    tree, *transport, endpoint, cmd, args, auths, mcp_call, carried,
                )?],
            ),
            (
                Execution::Grpc(grpc_call),
                ProtocolService::Grpc {
                    endpoint,
                    descriptor,
                    reflection,
                    auths,
                },
            ) => call(
                "nus grpc-invoke",
                vec![grpc_record(
                    tree,
                    endpoint,
                    descriptor,
                    *reflection,
                    auths,
                    grpc_call,
                    command
                        .structured
                        .as_ref()
                        .is_some_and(|s| s.framing == nusage_model::Framing::Jsonl),
                    carried,
                )?],
            ),
            _ => Err(SyntaxError(
                "command execution does not match the module's protocol service".to_string(),
            )),
        }
    };

    let body = if command.has_errors() {
        let mut stmts = Vec::new();
        let carried = if body_binding.is_some() {
            let bound = Ident::new("body")?;
            stmts.push(Stmt::Let {
                name: bound.clone(),
                value: Expr::Var(Ident::new("in")?),
            });
            bound
        } else {
            Ident::new("in")?
        };
        let outcome = Ident::new("outcome")?;
        let outcome_ok = Expr::Cell {
            var: outcome.clone(),
            path: vec!["ok".into()],
        };
        let outcome_result = Expr::Cell {
            var: outcome.clone(),
            path: vec!["result".into()],
        };
        let outcome_error = Expr::Cell {
            var: outcome.clone(),
            path: vec!["error".into()],
        };
        let ok_expr = ok_record(ok_value_expr(outcome_result, command.structured.as_ref())?);

        match (&command.execution, proto) {
            (
                Execution::Rpc(rpc_call),
                ProtocolService::Rpc {
                    transport,
                    endpoint,
                    command: cmd,
                    args,
                    framing,
                    omit_jsonrpc,
                    auths,
                },
            ) => {
                stmts.push(Stmt::Let {
                    name: outcome,
                    value: call(
                        "nus rpc-invoke-outcome",
                        vec![rpc_record(
                            tree,
                            *transport,
                            endpoint,
                            cmd,
                            args,
                            *framing,
                            *omit_jsonrpc,
                            auths,
                            rpc_call,
                            carried,
                        )?],
                    )?,
                });
                let rpc_err = Ident::new("rpc_err")?;
                let mut arms = Vec::with_capacity(command.errors.len() + 1);
                for variant in &command.errors {
                    let Some(ErrorMatcher::RpcCode { code }) = &variant.matcher else {
                        return Err(SyntaxError(format!(
                            "JSON-RPC error `{}` requires an `rpc_code` matcher",
                            variant.tag
                        )));
                    };
                    let data = if variant.structured.is_some() {
                        err_value_expr(
                            Expr::Raw("($rpc_err | get --optional data | to json -r)".into()),
                            variant,
                        )?
                    } else {
                        Expr::Raw(
                            "{code: ($rpc_err | get --optional code | default 0), message: ($rpc_err | get --optional message | default \"\"), data: ($rpc_err | get --optional data)}"
                                .into(),
                        )
                    };
                    arms.push((code.to_string(), err_record(&variant.tag, data)));
                }
                let method_label = escape_nu_interp(&rpc_call.method);
                arms.push((
                    "$code".to_string(),
                    defect_expr(&format!(
                        r#"$"JSON-RPC error ($code) in {method_label}: ($rpc_err | get --optional message | default ($rpc_err | to json -r))""#
                    ))?,
                ));
                let err_branch = Expr::Block(vec![
                    Stmt::Let {
                        name: rpc_err,
                        value: outcome_error,
                    },
                    Stmt::Pipeline(vec![Expr::Match {
                        scrutinee: Box::new(Expr::Raw(
                            "($rpc_err | get --optional code | default 0)".into(),
                        )),
                        arms,
                    }]),
                ]);
                stmts.push(Stmt::Pipeline(vec![Expr::If {
                    cond: Box::new(outcome_ok),
                    then: Box::new(ok_expr),
                    otherwise: Box::new(err_branch),
                }]));
                stmts
            }
            (
                Execution::Grpc(grpc_call),
                ProtocolService::Grpc {
                    endpoint,
                    descriptor,
                    reflection,
                    auths,
                },
            ) => {
                stmts.push(Stmt::Let {
                    name: outcome,
                    value: call(
                        "nus grpc-invoke-outcome",
                        vec![grpc_record(
                            tree,
                            endpoint,
                            descriptor,
                            *reflection,
                            auths,
                            grpc_call,
                            command
                                .structured
                                .as_ref()
                                .is_some_and(|s| s.framing == nusage_model::Framing::Jsonl),
                            carried,
                        )?],
                    )?,
                });
                let grpc_err = Ident::new("grpc_err")?;
                let mut arms = Vec::with_capacity(command.errors.len() + 1);
                for variant in &command.errors {
                    let Some(ErrorMatcher::GrpcStatus { status }) = &variant.matcher else {
                        return Err(SyntaxError(format!(
                            "gRPC error `{}` requires a `grpc_status` matcher",
                            variant.tag
                        )));
                    };
                    let data = if variant.structured.is_some() {
                        err_value_expr(
                            Expr::Raw("($grpc_err | get --optional message | default \"\")".into()),
                            variant,
                        )?
                    } else {
                        Expr::Raw(
                            "{status: ($grpc_err | get --optional status | default \"UNKNOWN\"), message: ($grpc_err | get --optional message | default \"\")}"
                                .into(),
                        )
                    };
                    arms.push((format!("{status:?}"), err_record(&variant.tag, data)));
                }
                let rpc_label =
                    escape_nu_interp(&format!("{}/{}", grpc_call.service, grpc_call.method));
                arms.push((
                    "$status".to_string(),
                    defect_expr(&format!(
                        r#"$"gRPC error ($status) in {rpc_label}: ($grpc_err | get --optional message | default "")""#
                    ))?,
                ));
                let err_branch = Expr::Block(vec![
                    Stmt::Let {
                        name: grpc_err,
                        value: outcome_error,
                    },
                    Stmt::Pipeline(vec![Expr::Match {
                        scrutinee: Box::new(Expr::Raw(
                            "($grpc_err | get --optional status | default \"UNKNOWN\")".into(),
                        )),
                        arms,
                    }]),
                ]);
                stmts.push(Stmt::Pipeline(vec![Expr::If {
                    cond: Box::new(outcome_ok),
                    then: Box::new(ok_expr),
                    otherwise: Box::new(err_branch),
                }]));
                stmts
            }
            _ => {
                return Err(SyntaxError(
                    "wire `nusage-error` codegen on protocol modules is supported for JSON-RPC and gRPC commands"
                        .to_string(),
                ));
            }
        }
    } else {
        match &command.structured {
            Some(structured) if structured.schema.is_some() => {
                let schema: serde_json::Value =
                    serde_json::from_str(structured.schema.as_deref().unwrap_or_default())
                        .map_err(|err| SyntaxError(format!("the output's schema: {err}")))?;
                let text = Ident::new("text")?;
                let mut args = vec![
                    Expr::Var(text.clone()),
                    Expr::Str(schema.to_string()),
                    Expr::Closure(Box::new(Expr::Pipeline(decode_stages(structured)?))),
                ];
                if structured.framing == nusage_model::Framing::Jsonl {
                    args.push(Expr::Str("--lines".into()));
                }
                let mut stmts = Vec::new();
                let carried = if body_binding.is_some() {
                    let bound = Ident::new("body")?;
                    stmts.push(Stmt::Let {
                        name: bound.clone(),
                        value: Expr::Var(Ident::new("in")?),
                    });
                    bound
                } else {
                    Ident::new("in")?
                };
                stmts.push(Stmt::Let {
                    name: text,
                    value: build_invoke(carried)?,
                });
                stmts.push(Stmt::Pipeline(vec![call("nus decoded", args)?]));
                stmts
            }
            Some(structured) => {
                let mut stmts = Vec::new();
                let carried = if body_binding.is_some() {
                    let bound = Ident::new("body")?;
                    stmts.push(Stmt::Let {
                        name: bound.clone(),
                        value: Expr::Var(Ident::new("in")?),
                    });
                    bound
                } else {
                    Ident::new("in")?
                };
                let mut stages = vec![build_invoke(carried)?];
                stages.extend(decode_stages(structured)?);
                stmts.push(Stmt::Pipeline(stages));
                stmts
            }
            None => vec![Stmt::Pipeline(vec![build_invoke(Ident::new("in")?)?])],
        }
    };

    Ok(Def {
        export: true,
        doc: doc_of(command),
        attrs: usage_attrs(command)?,
        name: CommandName::new(name)?,
        params: Params::new(params)?,
        io: Some((input, output)),
        body,
    })
}

fn opt_str(val: &Option<String>) -> Expr {
    match val {
        Some(s) => Expr::Str(s.clone()),
        None => Expr::Raw("null".to_string()),
    }
}

fn auths_expr(auths: &[Auth]) -> Expr {
    Expr::List(
        auths
            .iter()
            .map(|auth| {
                let (kind, name) = match auth {
                    Auth::Bearer => ("bearer", None),
                    Auth::Basic => ("basic", None),
                    Auth::Header(name) => ("header", Some(name)),
                    Auth::Query(name) => ("query", Some(name)),
                    Auth::Other(kind) => (kind.as_str(), None),
                };
                let mut fields = vec![("kind".to_string(), Expr::Str(kind.to_string()))];
                if let Some(name) = name {
                    fields.push(("name".to_string(), Expr::Str(name.clone())));
                }
                Expr::Record(fields)
            })
            .collect(),
    )
}

fn param_record(bindings: &[ResolvedParam]) -> Result<Expr, SyntaxError> {
    bindings
        .iter()
        .map(|b| Ok((b.wire.clone(), Expr::Var(Ident::new(&b.var)?))))
        .collect::<Result<Vec<_>, SyntaxError>>()
        .map(Expr::Record)
}

fn graphql_record(
    tree: &CommandTree,
    endpoint: &Option<String>,
    auths: &[Auth],
    op: &GraphqlCall,
    carried: Ident,
) -> Result<Expr, SyntaxError> {
    let mut fields = vec![
        ("service".to_string(), Expr::Str(tree.bin.clone())),
        ("endpoint".to_string(), opt_str(endpoint)),
        ("auth".to_string(), auths_expr(auths)),
        (
            "raw".to_string(),
            Expr::Raw(if op.raw { "true" } else { "false" }.to_string()),
        ),
    ];
    if let Some(field) = &op.field {
        fields.push(("field".to_string(), Expr::Str(field.clone())));
    }
    if op.raw {
        if let Some(qv) = &op.query_var {
            fields.push(("query".to_string(), Expr::Var(Ident::new(qv)?)));
        }
        if let Some(vv) = &op.variables_var {
            fields.push(("raw_variables".to_string(), Expr::Var(Ident::new(vv)?)));
        }
    } else {
        if let Some(doc) = &op.document {
            fields.push(("document".to_string(), Expr::Str(doc.clone())));
        }
        if let Some(def_sel) = &op.default_selection {
            fields.push(("default_selection".to_string(), Expr::Str(def_sel.clone())));
        }
        if !op.selections.is_empty() {
            let sel_fields = op
                .selections
                .iter()
                .map(|(k, v)| (k.clone(), Expr::Str(v.clone())))
                .collect();
            fields.push(("selections".to_string(), Expr::Record(sel_fields)));
        }
        if let Some(sv) = &op.select_var {
            fields.push(("selected".to_string(), Expr::Var(Ident::new(sv)?)));
        }
        if let Some(fv) = &op.fields_var {
            fields.push(("fields".to_string(), Expr::Var(Ident::new(fv)?)));
        }
        fields.push(("vars".to_string(), param_record(&op.vars)?));
        if let Some(body) = &op.body_var {
            fields.push(("body".to_string(), Expr::Var(carried)));
            if let Some(wire) = &body.wire {
                fields.push(("body_var".to_string(), Expr::Str(wire.clone())));
            }
        }
    }
    Ok(Expr::Record(fields))
}

#[allow(clippy::too_many_arguments)]
fn rpc_record(
    tree: &CommandTree,
    transport: RpcTransport,
    endpoint: &Option<String>,
    command: &Option<String>,
    args: &[String],
    framing: RpcFraming,
    omit_jsonrpc: bool,
    auths: &[Auth],
    op: &RpcCall,
    carried: Ident,
) -> Result<Expr, SyntaxError> {
    let transport_str = match transport {
        RpcTransport::Http => "http",
        RpcTransport::Stdio => "stdio",
        RpcTransport::Ws => "ws",
    };
    let framing_str = match framing {
        RpcFraming::Ndjson => "ndjson",
        RpcFraming::ContentLength => "content-length",
    };
    let structure_str = match op.param_structure {
        ParamStructure::ByName => "by-name",
        ParamStructure::ByPosition => "by-position",
    };
    let mut fields = vec![
        ("service".to_string(), Expr::Str(tree.bin.clone())),
        (
            "transport".to_string(),
            Expr::Str(transport_str.to_string()),
        ),
        ("endpoint".to_string(), opt_str(endpoint)),
        ("command".to_string(), opt_str(command)),
        (
            "args".to_string(),
            Expr::List(args.iter().cloned().map(Expr::Str).collect()),
        ),
        ("framing".to_string(), Expr::Str(framing_str.to_string())),
        (
            "omit_jsonrpc".to_string(),
            Expr::Raw(if omit_jsonrpc { "true" } else { "false" }.to_string()),
        ),
        ("auth".to_string(), auths_expr(auths)),
        ("method".to_string(), Expr::Str(op.method.clone())),
        (
            "param_structure".to_string(),
            Expr::Str(structure_str.to_string()),
        ),
        (
            "notification".to_string(),
            Expr::Raw(if op.notification { "true" } else { "false" }.to_string()),
        ),
    ];
    match op.param_structure {
        ParamStructure::ByName => {
            fields.push(("params".to_string(), param_record(&op.params)?));
        }
        ParamStructure::ByPosition => {
            let list = op
                .params
                .iter()
                .map(|p| Ok(Expr::Var(Ident::new(&p.var)?)))
                .collect::<Result<Vec<_>, SyntaxError>>()?;
            fields.push(("param_list".to_string(), Expr::List(list)));
        }
    }
    if let Some(body) = &op.body {
        fields.push(("body".to_string(), Expr::Var(carried)));
        if let Some(wire) = &body.wire {
            fields.push(("body_param".to_string(), Expr::Str(wire.clone())));
        }
    }
    Ok(Expr::Record(fields))
}

#[allow(clippy::too_many_arguments)]
fn mcp_record(
    tree: &CommandTree,
    transport: nusage_model::McpTransport,
    endpoint: &Option<String>,
    command: &Option<String>,
    cmd_args: &[String],
    auths: &[Auth],
    op: &McpCall,
    carried: Ident,
) -> Result<Expr, SyntaxError> {
    let transport_str = match transport {
        nusage_model::McpTransport::Stdio => "stdio",
        nusage_model::McpTransport::Http => "http",
    };
    let kind_str = match op.kind {
        McpOpKind::Tool => "tool",
        McpOpKind::ResourcesList => "resources_list",
        McpOpKind::ResourceRead => "resource_read",
        McpOpKind::PromptsList => "prompts_list",
        McpOpKind::Prompt => "prompt",
    };
    let mut fields = vec![
        ("service".to_string(), Expr::Str(tree.bin.clone())),
        (
            "transport".to_string(),
            Expr::Str(transport_str.to_string()),
        ),
        ("endpoint".to_string(), opt_str(endpoint)),
        ("command".to_string(), opt_str(command)),
        (
            "cmd_args".to_string(),
            Expr::List(cmd_args.iter().cloned().map(Expr::Str).collect()),
        ),
        ("auth".to_string(), auths_expr(auths)),
        ("kind".to_string(), Expr::Str(kind_str.to_string())),
        ("args".to_string(), param_record(&op.args)?),
    ];
    if let Some(target) = &op.target {
        fields.push(("target".to_string(), Expr::Str(target.clone())));
    }
    if let Some(uri_var) = &op.uri_var {
        fields.push(("uri".to_string(), Expr::Var(Ident::new(uri_var)?)));
    }
    if op.body.is_some() {
        fields.push(("body".to_string(), Expr::Var(carried)));
    }
    Ok(Expr::Record(fields))
}

#[allow(clippy::too_many_arguments)]
fn grpc_record(
    tree: &CommandTree,
    endpoint: &Option<String>,
    descriptor: &Option<String>,
    reflection: bool,
    auths: &[Auth],
    op: &GrpcCall,
    jsonl: bool,
    carried: Ident,
) -> Result<Expr, SyntaxError> {
    let streaming_str = match op.streaming {
        nusage_model::GrpcStreaming::Unary => "unary",
        nusage_model::GrpcStreaming::Server => "server",
        nusage_model::GrpcStreaming::Client => "client",
        nusage_model::GrpcStreaming::Bidi => "bidi",
    };
    let mut fields = vec![
        ("service_name".to_string(), Expr::Str(tree.bin.clone())),
        ("endpoint".to_string(), opt_str(endpoint)),
        ("descriptor".to_string(), opt_str(descriptor)),
        (
            "reflection".to_string(),
            Expr::Raw(if reflection { "true" } else { "false" }.to_string()),
        ),
        ("auth".to_string(), auths_expr(auths)),
        ("service".to_string(), Expr::Str(op.service.clone())),
        ("method".to_string(), Expr::Str(op.method.clone())),
        (
            "streaming".to_string(),
            Expr::Str(streaming_str.to_string()),
        ),
        ("fields".to_string(), param_record(&op.fields)?),
    ];
    if jsonl {
        fields.push(("jsonl".to_string(), Expr::Raw("true".to_string())));
    }
    if op.body.is_some() {
        fields.push(("body".to_string(), Expr::Var(carried)));
    }
    Ok(Expr::Record(fields))
}
