//! The HTTP target: one `export def` per command of a service described by a spec with an HTTP mapping beside it.
//! The commands are named as a binary's are, `<name> <command>` with `main` for the root, so `use <name>.nu *` names them as the spec does.
//! A wrapper's body hands `nus request` what the mapping says the call sends, the path parameters, query and headers from its typed parameters and the body from its input, a JSON one held to its schema first, and decodes the response as a binary wrapper decodes an output, with the same helper and the same hold to the schema when decoding fails.
//! The root says where the service is.

use nusage_model::{
    Auth, Body, Command, CommandTree, ErrorMatcher, Execution, Location, ParamKind, Request,
    Service,
};
use nusage_nu::{CommandName, Def, Expr, Ident, Item, Module, Params, Stmt, SyntaxError, Type};

use crate::binary::{
    CompletionSpec, DECODED, HELPERS, RESULT_HELPERS, call, decode_stages, defect_expr, err_record,
    err_value_expr, needs_decoded, needs_result_helpers, ok_record, ok_value_expr, spec_completer,
};
use crate::body_fields::body_fields;
use crate::common::{Target, aliases, attr_usage_alias, doc_of, nu_params, usage_attrs};

/// Time limits and diagnostics shared with the protocols that send HTTP requests.
pub(crate) const TRANSPORT: &str = include_str!("http-transport.nu");
/// The helpers that make a request, carried by every HTTP service module.
const REQUEST: &str = include_str!("http-helpers.nu");
/// Structured status+body request helper carried when any command declares `nusage-error`.
const REQUEST_RAW: &str = include_str!("http-result-helpers.nu");
/// The check of a body, carried when any command sends JSON with a schema.
const CHECKED_BODY: &str = include_str!("http-body-helpers.nu");

/// The module for a service: the helpers, then a wrapper per command.
pub fn module(tree: &CommandTree, spec: Option<CompletionSpec>) -> Result<Module, SyntaxError> {
    let service = tree.service.as_ref().ok_or_else(|| {
        SyntaxError("the HTTP target wraps a spec with an HTTP mapping".to_string())
    })?;
    let mut items = vec![
        Item::Verbatim(HELPERS.to_string()),
        Item::Verbatim(crate::trace::SPAN.to_string()),
        Item::Verbatim(TRANSPORT.to_string()),
        Item::Verbatim(REQUEST.to_string()),
    ];
    if tree.commands.iter().any(Command::has_errors) {
        items.push(Item::Verbatim(REQUEST_RAW.to_string()));
    }
    let sends_checked = |command: &Command| match &command.execution {
        Execution::Request(request) => json_schema(request).is_some(),
        _ => false,
    };
    if tree.commands.iter().any(sends_checked) {
        items.push(Item::Verbatim(CHECKED_BODY.to_string()));
    }
    if let Some(spec) = spec {
        items.push(Item::Verbatim(spec_completer(&tree.bin, spec)));
    }
    if needs_decoded(tree) {
        items.push(Item::Verbatim(DECODED.to_string()));
    }
    if needs_result_helpers(tree) {
        items.push(Item::Verbatim(RESULT_HELPERS.to_string()));
    }
    for command in &tree.commands {
        let def = wrapper(tree, service, command)
            .map_err(|err| SyntaxError(format!("`{} {}`: {err}", tree.bin, command.path)))?;
        let aliases = aliases(tree, command, &def.name)?;
        items.push(Item::Def(def));
        items.extend(aliases);
    }
    Ok(Module {
        preamble: vec![attr_usage_alias()?],
        items,
    })
}

/// The schema that the body of a request is held to: the one of a JSON body, `application/json` or a `+json` type.
fn json_schema(request: &Request) -> Option<&str> {
    let body = request.body.as_ref()?;
    let media = body.media.split(';').next()?.trim().to_ascii_lowercase();
    let json = media == "application/json" || media.ends_with("+json");
    body.schema.as_deref().filter(|_| json)
}

fn wrapper(tree: &CommandTree, service: &Service, command: &Command) -> Result<Def, SyntaxError> {
    let name = if command.path.is_root() {
        "main".to_string()
    } else {
        format!("{} {}", tree.bin, command.path)
    };
    let params = command
        .positionals
        .iter()
        .chain(command.flags.iter())
        .map(|param| nu_params(param, Target::Service))
        .collect::<Result<Vec<_>, _>>()?
        .concat();
    let base = match &service.base {
        Some(base) => Expr::Str(base.clone()),
        None => Expr::Raw("null".to_string()),
    };
    let request = match &command.execution {
        Execution::Request(request) => request,
        Execution::Service => {
            // The root: where the service is, as the wrappers find it.
            return Ok(Def {
                export: true,
                doc: doc_of(command),
                attrs: usage_attrs(command)?,
                name: CommandName::new(name)?,
                params: Params::new(params)?,
                io: Some((Type::new("nothing")?, Type::new("string")?)),
                body: vec![Stmt::Pipeline(vec![call(
                    "nus base",
                    vec![Expr::Str(tree.bin.clone()), base],
                )?])],
            });
        }
        Execution::Script(_)
        | Execution::Group
        | Execution::Handler { .. }
        | Execution::External
        | Execution::Graphql(_)
        | Execution::Rpc(_)
        | Execution::Mcp(_)
        | Execution::Grpc(_) => {
            return Err(SyntaxError(
                "not a request of the service; the HTTP target only wraps those".to_string(),
            ));
        }
    };
    let input = match &request.body {
        Some(Body {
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
        Some(Body { ty: None, .. }) => Type::new("any")?,
        None => Type::new("nothing")?,
    };
    let output = match command.result_type() {
        Some(output) => Type::new(output.as_str())?,
        None if command.structured.is_some() => Type::new("any")?,
        None => Type::new("string")?,
    };
    let schema = match json_schema(request) {
        Some(schema) => Some(
            serde_json::from_str::<serde_json::Value>(schema)
                .map_err(|err| SyntaxError(format!("the schema of the request body: {err}")))?,
        ),
        None => None,
    };
    let mut doc = doc_of(command);
    if let Some(schema) = &schema {
        // The first paragraph is the description, so there has to be one.
        if doc.is_empty() {
            let method = request.method.to_uppercase();
            doc.push(vec![format!("{method} {}", request.path)]);
        }
        doc.push(body_fields(schema));
    }
    // A `let` does not pass the wrapper's input on, so the body is bound before the response is.
    // One with a schema is held to it there, before anything is sent.
    let mut stmts = Vec::new();
    let mut carried = Ident::new("in")?;
    let binds_response = command.has_errors()
        || command
            .structured
            .as_ref()
            .is_some_and(|structured| structured.schema.is_some());
    if schema.is_some() || (request.body.is_some() && binds_response) {
        let input = Expr::Var(carried);
        let value = match &schema {
            Some(schema) => {
                let check = call("nus checked-body", vec![Expr::Str(schema.to_string())])?;
                Expr::Pipeline(vec![input, check])
            }
            None => input,
        };
        // Not the name of a parameter, which the request carries as well.
        let mut name = "body".to_string();
        while request.params.iter().any(|wire| wire.var == name) {
            name.push('_');
        }
        carried = Ident::new(name)?;
        stmts.push(Stmt::Let {
            name: carried.clone(),
            value,
        });
    }
    // When `nusage-error` variants are declared, capture status + body via `nus request-raw` so
    // 2xx becomes `Ok`, declared statuses become `Err`, and undeclared statuses or schema
    // mismatches raise a `Defect` (`error make`).
    if command.has_errors() {
        let resp = Ident::new("resp")?;
        stmts.push(Stmt::Let {
            name: resp.clone(),
            value: call(
                "nus request-raw",
                vec![request_record(
                    tree, service, command, base, request, carried,
                )?],
            )?,
        });
        let resp_body = Expr::Cell {
            var: resp.clone(),
            path: vec!["body".into()],
        };
        let mut arms = Vec::with_capacity(command.errors.len() + 2);
        let ok_val = if command.structured.is_none()
            && command.output.as_ref().map(|t| t.as_str()) == Some("binary")
        {
            Expr::Pipeline(vec![resp_body.clone(), call("into binary", vec![])?])
        } else {
            ok_value_expr(resp_body.clone(), command.structured.as_ref())?
        };
        arms.push(("200..299".to_string(), ok_record(ok_val)));
        // Order: exact status codes first, then 1XX/3XX/4XX/5XX classes, then `default` fallback.
        let mut exact_variants = Vec::new();
        let mut class_variants = Vec::new();
        let mut default_variant = None;
        for variant in &command.errors {
            match &variant.matcher {
                Some(ErrorMatcher::HttpStatus { status }) => {
                    exact_variants.push((status.to_string(), variant));
                }
                Some(ErrorMatcher::HttpStatusClass { class }) => {
                    class_variants.push((format!("{class}00..{class}99"), variant));
                }
                Some(ErrorMatcher::HttpDefault) => {
                    default_variant = Some(variant);
                }
                _ => {
                    return Err(SyntaxError(format!(
                        "HTTP error `{}` requires a status code, class (4XX/5XX), or `default` matcher",
                        variant.tag
                    )));
                }
            }
        }
        for (pattern, variant) in exact_variants.into_iter().chain(class_variants) {
            let data = err_value_expr(resp_body.clone(), variant)?;
            arms.push((pattern, err_record(&variant.tag, data)));
        }
        if let Some(variant) = default_variant {
            let data = err_value_expr(resp_body.clone(), variant)?;
            arms.push(("_".to_string(), err_record(&variant.tag, data)));
        } else {
            arms.push((
                "$status".to_string(),
                defect_expr(
                    r#"$"($resp.method | str uppercase) ($resp.url) answered undeclared status ($status)\n($resp.body)""#,
                )?,
            ));
        }
        stmts.push(Stmt::Pipeline(vec![Expr::Match {
            scrutinee: Box::new(Expr::Cell {
                var: resp,
                path: vec!["status".into()],
            }),
            arms,
        }]));
    } else {
        let run = call(
            "nus request",
            vec![request_record(
                tree, service, command, base, request, carried,
            )?],
        )?;
        // Then the decoding, as a binary wrapper's.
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
                stmts.push(Stmt::Let {
                    name: text,
                    value: run,
                });
                stmts.push(Stmt::Pipeline(vec![call("nus decoded", args)?]));
            }
            Some(structured) => {
                let mut stages = vec![run];
                stages.extend(decode_stages(structured)?);
                stmts.push(Stmt::Pipeline(stages));
            }
            None if output.as_str() == "binary" => {
                stmts.push(Stmt::Pipeline(vec![run, call("into binary", vec![])?]));
            }
            None => stmts.push(Stmt::Pipeline(vec![run])),
        }
    }
    Ok(Def {
        export: true,
        doc,
        attrs: usage_attrs(command)?,
        name: CommandName::new(name)?,
        params: Params::new(params)?,
        io: Some((input, output)),
        body: stmts,
    })
}

/// What `nus request` is handed: the service and where it is, how it authenticates, the method and path, and the parameters by where they go, each as the variable that carries it; the body as `carried`, the input or the variable bound to it, with its media type, when the call sends one.
fn request_record(
    tree: &CommandTree,
    service: &Service,
    command: &Command,
    base: Expr,
    request: &Request,
    carried: Ident,
) -> Result<Expr, SyntaxError> {
    let auths = service
        .auths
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
        .collect();
    let at = |location: Location| -> Result<Expr, SyntaxError> {
        request
            .params
            .iter()
            .filter(|wire| wire.location == location)
            .map(|wire| {
                let var = Ident::new(&wire.var)?;
                let param = command
                    .positionals
                    .iter()
                    .chain(command.flags.iter())
                    .find(|p| p.var == wire.var);
                let expr = match param {
                    Some(p) if p.kind == ParamKind::Switch => {
                        if let Some(neg) = &p.negate {
                            let neg_var = Ident::new(neg.replace('-', "_"))?;
                            Expr::Raw(format!(
                                "(if ${} {{ true }} else if ${} {{ false }} else {{ null }})",
                                var.as_str(),
                                neg_var.as_str()
                            ))
                        } else {
                            Expr::Raw(format!("(if ${} {{ true }} else {{ null }})", var.as_str()))
                        }
                    }
                    _ => Expr::Var(var),
                };
                Ok((wire.name.clone(), expr))
            })
            .collect::<Result<Vec<_>, SyntaxError>>()
            .map(Expr::Record)
    };
    let mut fields = vec![
        ("service".to_string(), Expr::Str(tree.bin.clone())),
        ("base".to_string(), base),
        ("auth".to_string(), Expr::List(auths)),
        ("method".to_string(), Expr::Str(request.method.clone())),
        ("path".to_string(), Expr::Str(request.path.clone())),
        ("params".to_string(), at(Location::Path)?),
        ("query".to_string(), at(Location::Query)?),
        ("headers".to_string(), at(Location::Header)?),
        ("cookies".to_string(), at(Location::Cookie)?),
    ];
    if let Some(body) = &request.body {
        fields.push(("body".to_string(), Expr::Var(carried)));
        fields.push(("media".to_string(), Expr::Str(body.media.clone())));
    }
    Ok(Expr::Record(fields))
}
