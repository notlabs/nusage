//! Preview the arguments of a generated binary or service command.
//! A wrapper has no script handler, so its report never fabricates a `$usage` record.

use super::{ExplainReport, Trace};
use crate::{Diagnostic, SpecContext};
use nusage_model::{
    Auth, Command, CommandTree, Execution, GrpcStreaming, Location, McpOpKind, ParamStructure,
    ProtocolService, RpcFraming, RpcTransport, identifier,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use usage::parse::{ParseOutput, ParseValue, TokenRole};

/// Resolved request-body contract in a protocol [`WirePreview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WireBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    pub required: bool,
}

/// Resolved protocol wire preview emitted by wrapper explanations for service mappings.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum WirePreview {
    Http {
        method: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        path: String,
        resolved_path: String,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        query: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        cookies: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<WireBody>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        auths: Vec<Auth>,
    },
    Graphql {
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        operation: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        document: Option<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        variables: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<WireBody>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        auths: Vec<Auth>,
    },
    Rpc {
        transport: RpcTransport,
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        framing: RpcFraming,
        method: String,
        param_structure: ParamStructure,
        notification: bool,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        params: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<WireBody>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        auths: Vec<Auth>,
    },
    Mcp {
        transport: McpTransportPreview,
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        op: McpOpKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        uri: Option<Value>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        arguments: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<WireBody>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        auths: Vec<Auth>,
    },
    Grpc {
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        descriptor: Option<String>,
        reflection: bool,
        service: String,
        method: String,
        request: String,
        response: String,
        streaming: GrpcStreaming,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<WireBody>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        auths: Vec<Auth>,
    },
}

pub type McpTransportPreview = nusage_model::McpTransport;

fn declarations(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    if !source.is_file() || source.extension().is_none_or(|ext| ext != "kdl") {
        return Err(Diagnostic::new(
            source,
            "a wrapper requires a KDL spec file",
        ));
    }
    crate::declarations(source, overlays, mapping, Some(facts))
}

/// Resolve the same declarations for the generated signature and the editable CLI.
pub(crate) fn model_declarations(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    if !facts.mount_outputs.is_empty() {
        assembled.apply_supplied(facts, None)?;
    }
    Ok(assembled)
}

/// Use Usage's command descent, including aliases and globals before a subcommand.
/// A pre-existing selector belongs to the caller, even through a short spelling.
fn selector<'a>(
    tree: &'a CommandTree,
    out: &ParseOutput,
) -> Option<(usize, Vec<String>, &'a Command)> {
    let path = crate::route::command_path(out);
    let cmd = tree.commands.iter().find(|c| c.path == path)?;
    let args = cmd.wrapper_selector(out)?;
    // As in the generated wrapper, insert immediately after the path and before
    // any positional arguments, forwarding boundary or literal `--`.
    let after_path = out
        .tokens
        .iter()
        .rev()
        .find(|t| {
            t.roles
                .iter()
                .any(|r| matches!(r, TokenRole::Command { .. }))
        })
        .map_or(1, |t| t.index + 1);
    Some((after_path, args, cmd))
}

fn same_parse_value(left: &ParseValue, right: &ParseValue) -> bool {
    match (left, right) {
        (ParseValue::String(a), ParseValue::String(b)) => a == b,
        (ParseValue::Bool(a), ParseValue::Bool(b)) => a == b,
        (ParseValue::MultiString(a), ParseValue::MultiString(b)) => a == b,
        (ParseValue::MultiBool(a), ParseValue::MultiBool(b)) => a == b,
        _ => false,
    }
}

fn comparable_usage(
    cmd: &Command,
    out: &ParseOutput,
    selector_keys: &BTreeSet<String>,
) -> Option<Value> {
    let record = crate::interpret::usage_record(cmd, out).ok()?;
    let mut value = nusage_plugin::value::to_json(&record).ok()?;
    if let Some(flags) = value.get_mut("flags").and_then(Value::as_object_mut) {
        for key in selector_keys {
            flags.remove(key);
        }
    }
    Some(value)
}

fn validate_selector_injection(
    cmd: &Command,
    out: &ParseOutput,
    next: &ParseOutput,
    words: &[String],
) -> bool {
    if crate::route::command_path(next) != crate::route::command_path(out) {
        return false;
    }
    // Usage lists even absent flags as overridden. Losing an actual caller flag
    // occurrence matters, including a supplied false equal to omission.
    if !out.flags.keys().all(|flag| next.flags.contains_key(flag)) {
        return false;
    }
    let mut selector_names = BTreeSet::new();
    let mut selector_keys = BTreeSet::new();
    for word in words {
        let token = word.split('=').next().unwrap_or(word);
        if let Some(decl) = out.available_flags.get(token) {
            selector_names.insert(decl.name.clone());
            selector_keys.insert(identifier(&decl.name).key);
        }
    }
    if selector_names.is_empty() {
        return false;
    }
    // Verify no non-selector flag, positional, or clause value was altered or swallowed.
    if out.args.len() != next.args.len()
        || !out
            .args
            .iter()
            .all(|(k, v)| next.args.get(k).is_some_and(|nv| same_parse_value(v, nv)))
    {
        return false;
    }
    if out.clauses.len() != next.clauses.len()
        || !out.clauses.iter().all(|(name, rows)| {
            next.clauses.get(name).is_some_and(|nrows| {
                rows.len() == nrows.len()
                    && rows.iter().zip(nrows).all(|(r, nr)| {
                        r.len() == nr.len()
                            && r.iter()
                                .all(|(k, v)| nr.get(k).is_some_and(|nv| same_parse_value(v, nv)))
                    })
            })
        })
    {
        return false;
    }
    if out.clause_flags.len() != next.clause_flags.len()
        || !out.clause_flags.iter().all(|(name, rows)| {
            next.clause_flags.get(name).is_some_and(|nrows| {
                rows.len() == nrows.len()
                    && rows.iter().zip(nrows).all(|(r, nr)| {
                        r.len() == nr.len()
                            && r.iter()
                                .all(|(k, v)| nr.get(k).is_some_and(|nv| same_parse_value(v, nv)))
                    })
            })
        })
    {
        return false;
    }
    for (flag, val) in &out.flags {
        if !selector_names.contains(&flag.name)
            && !next
                .flags
                .get(flag)
                .is_some_and(|nv| same_parse_value(val, nv))
        {
            return false;
        }
    }
    for (flag, val) in &next.flags {
        if !selector_names.contains(&flag.name)
            && !out
                .flags
                .get(flag)
                .is_some_and(|ov| same_parse_value(ov, val))
        {
            return false;
        }
    }
    if let Some(original) = comparable_usage(cmd, out, &selector_keys)
        && comparable_usage(cmd, next, &selector_keys) != Some(original)
    {
        return false;
    }
    let Some(expected_output) = cmd.structured.as_ref().map(|s| s.name.as_str()) else {
        return false;
    };
    cmd.selected_output(next)
        .is_some_and(|resolved| resolved.name == expected_output)
        && cmd.wrapper_selector(next).is_none()
}

fn bound_vars(cmd: &Command, out: &ParseOutput) -> BTreeMap<String, Value> {
    let mut vars = BTreeMap::new();
    if let Ok(record) = crate::interpret::usage_record(cmd, out)
        && let Ok(Value::Object(root)) = nusage_plugin::value::to_json(&record)
    {
        let args = root.get("args").and_then(Value::as_object);
        let flags = root.get("flags").and_then(Value::as_object);
        for param in cmd.positionals.iter().filter(|p| !p.clause) {
            if let Some(val) = args.and_then(|m| m.get(&param.key))
                && !val.is_null()
            {
                vars.insert(param.var.clone(), val.clone());
            }
        }
        for param in cmd.flags.iter().filter(|p| !p.clause) {
            if let Some(val) = flags.and_then(|m| m.get(&param.key))
                && !val.is_null()
            {
                vars.insert(param.var.clone(), val.clone());
            }
        }
        return vars;
    }
    // Best-effort partial binding when another parameter had a type conversion error.
    let from_parse = |pv: &ParseValue| match pv {
        ParseValue::String(s) => Value::String(s.clone()),
        ParseValue::Bool(b) => Value::Bool(*b),
        ParseValue::MultiString(vs) => {
            Value::Array(vs.iter().cloned().map(Value::String).collect())
        }
        ParseValue::MultiBool(vs) => Value::Array(vs.iter().copied().map(Value::Bool).collect()),
    };
    for param in cmd.positionals.iter().filter(|p| !p.clause) {
        if let Some((_, pv)) = out.args.iter().find(|(a, _)| a.name == param.usage_name) {
            vars.insert(param.var.clone(), from_parse(pv));
        }
    }
    for param in cmd.flags.iter().filter(|p| !p.clause) {
        if let Some((_, pv)) = out.flags.iter().find(|(f, _)| f.name == param.usage_name) {
            vars.insert(param.var.clone(), from_parse(pv));
        }
    }
    vars
}

/// Percent-encode an HTTP path parameter to match `http-helpers.nu` (`$param.value | nus word | url encode`).
fn url_encode_path_value(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'/' | b':') {
            out.push(byte as char);
        } else {
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

fn scalar_path_value(val: &Value) -> String {
    let raw = match val {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    url_encode_path_value(&raw)
}

fn wire_preview(tree: &CommandTree, cmd: &Command, out: &ParseOutput) -> Option<WirePreview> {
    let vars = bound_vars(cmd, out);
    let resolve_params = |params: &[nusage_model::ResolvedParam]| -> BTreeMap<String, Value> {
        let mut map = BTreeMap::new();
        for p in params {
            if let Some(val) = vars.get(&p.var) {
                map.insert(p.wire.clone(), val.clone());
            }
        }
        map
    };
    let resolve_body = |body: &Option<nusage_model::ResolvedBody>, media: Option<&str>| {
        body.as_ref().map(|b| WireBody {
            media: media.map(str::to_string),
            wire: b.wire.clone(),
            ty: b.ty.as_ref().map(|t| t.0.clone()),
            required: b.required,
        })
    };
    match &cmd.execution {
        Execution::Request(req) => {
            let mut resolved_path = req.path.clone();
            let mut query = BTreeMap::new();
            let mut headers = BTreeMap::new();
            let mut cookies = BTreeMap::new();
            for wire in &req.params {
                let Some(val) = vars.get(&wire.var) else {
                    continue;
                };
                match wire.location {
                    Location::Path => {
                        resolved_path = resolved_path
                            .replace(&format!("{{{}}}", wire.name), &scalar_path_value(val));
                    }
                    Location::Query => {
                        query.insert(wire.name.clone(), val.clone());
                    }
                    Location::Header => {
                        headers.insert(wire.name.clone(), val.clone());
                    }
                    Location::Cookie => {
                        cookies.insert(wire.name.clone(), val.clone());
                    }
                }
            }
            let (base, auths) = match &tree.service {
                Some(service) => (service.base.clone(), req.auths(service).to_vec()),
                None => (None, Vec::new()),
            };
            let body = req.body.as_ref().map(|b| WireBody {
                media: Some(b.media.clone()),
                wire: None,
                ty: b.ty.as_ref().map(|t| t.0.clone()),
                required: b.required,
            });
            Some(WirePreview::Http {
                method: req.method.clone(),
                base,
                path: req.path.clone(),
                resolved_path,
                query,
                headers,
                cookies,
                body,
                auths,
            })
        }
        Execution::Graphql(call) => {
            let (endpoint, auths) = match &tree.protocol {
                Some(ProtocolService::Graphql { endpoint, auths }) => {
                    (endpoint.clone(), auths.clone())
                }
                _ => (None, Vec::new()),
            };
            let document = if call.raw {
                call.query_var
                    .as_deref()
                    .and_then(|v| vars.get(v))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                call.document.as_ref().map(|doc| {
                    if !doc.contains("__SELECTION__") {
                        return doc.clone();
                    }
                    let selection = call
                        .fields_var
                        .as_deref()
                        .and_then(|v| vars.get(v))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            let base_sel =
                                call.default_selection.as_deref().unwrap_or("__typename");
                            let mut extras = Vec::new();
                            if let Some(sel_var) = call.select_var.as_deref()
                                && let Some(val) = vars.get(sel_var)
                            {
                                let push_key = |k: &str, extras: &mut Vec<String>| {
                                    let frag =
                                        call.selections.get(k).map(String::as_str).unwrap_or(k);
                                    extras.push(frag.to_string());
                                };
                                match val {
                                    Value::Array(keys) => {
                                        for k in keys.iter().filter_map(Value::as_str) {
                                            push_key(k, &mut extras);
                                        }
                                    }
                                    Value::String(k) => push_key(k, &mut extras),
                                    _ => {}
                                }
                            }
                            let joined = extras.join(" ");
                            if base_sel.contains("__EXTRA__") {
                                base_sel.replace("__EXTRA__", &joined)
                            } else if joined.is_empty() {
                                base_sel.to_string()
                            } else {
                                format!("{base_sel} {joined}")
                            }
                        });
                    doc.replace("__SELECTION__", &selection)
                })
            };
            Some(WirePreview::Graphql {
                endpoint,
                operation: call.operation.clone(),
                field: call.field.clone(),
                document,
                variables: resolve_params(&call.vars),
                body: resolve_body(&call.body_var, Some("application/json")),
                auths,
            })
        }
        Execution::Rpc(call) => {
            let (transport, endpoint, command, args, framing, auths) = match &tree.protocol {
                Some(ProtocolService::Rpc {
                    transport,
                    endpoint,
                    command,
                    args,
                    framing,
                    auths,
                    ..
                }) => (
                    *transport,
                    endpoint.clone(),
                    command.clone(),
                    args.clone(),
                    *framing,
                    auths.clone(),
                ),
                _ => return None,
            };
            Some(WirePreview::Rpc {
                transport,
                endpoint,
                command,
                args,
                framing,
                method: call.method.clone(),
                param_structure: call.param_structure,
                notification: call.notification,
                params: resolve_params(&call.params),
                body: resolve_body(&call.body, Some("application/json")),
                auths,
            })
        }
        Execution::Mcp(call) => {
            let (transport, endpoint, command, args, auths) = match &tree.protocol {
                Some(ProtocolService::Mcp {
                    transport,
                    endpoint,
                    command,
                    args,
                    auths,
                    ..
                }) => (
                    *transport,
                    endpoint.clone(),
                    command.clone(),
                    args.clone(),
                    auths.clone(),
                ),
                _ => return None,
            };
            let uri = call.uri_var.as_deref().and_then(|v| vars.get(v)).cloned();
            Some(WirePreview::Mcp {
                transport,
                endpoint,
                command,
                args,
                op: call.kind,
                target: call.target.clone(),
                uri,
                arguments: resolve_params(&call.args),
                body: resolve_body(&call.body, Some("application/json")),
                auths,
            })
        }
        Execution::Grpc(call) => {
            let (endpoint, descriptor, reflection, auths) = match &tree.protocol {
                Some(ProtocolService::Grpc {
                    endpoint,
                    descriptor,
                    reflection,
                    auths,
                }) => (
                    endpoint.clone(),
                    descriptor.clone(),
                    *reflection,
                    auths.clone(),
                ),
                _ => return None,
            };
            Some(WirePreview::Grpc {
                endpoint,
                descriptor,
                reflection,
                service: call.service.clone(),
                method: call.method.clone(),
                request: call.request.clone(),
                response: call.response.clone(),
                streaming: call.streaming,
                fields: resolve_params(&call.fields),
                body: resolve_body(&call.body, Some("application/json")),
                auths,
            })
        }
        _ => None,
    }
}

pub(crate) fn wrapper(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    args: &[String],
    facts: &SpecContext,
) -> Result<ExplainReport, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    let spec_completers: BTreeMap<String, usage::SpecComplete> = assembled
        .spec
        .complete
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut argv = vec![assembled.spec.bin.clone()];
    argv.extend_from_slice(args);
    let original = argv.clone();
    let read = |spec: &usage::Spec, words: &[String]| {
        Trace::read(
            words,
            || facts.offline_parser(spec),
            |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
        )
    };
    assembled.check_supplied_mount_cycles(&facts.mount_outputs)?;
    let mut trace = read(&assembled.spec, &argv);
    let route_mounts = trace
        .parsed()
        .map(|out| {
            let selected = crate::route::command_path(out);
            super::collect_route_mounts(&assembled.spec.cmd, selected.words())
        })
        .unwrap_or_default();
    if let Ok(out) = &trace.result {
        assembled.apply_route_with_mounts(&out.cmds, &facts.mount_outputs)?;
    }
    let tree = nusage_model::task_model(&assembled, facts)?;
    let mut injected = 0..0;
    if let Some(out) = trace.complete()
        && let Some((at, words, cmd)) = selector(&tree, out)
    {
        // Let Usage decide whether this proposal conflicts with, overrides, or
        // alters caller inputs. A declined proposal leaves the original trace intact.
        let mut proposed = argv.clone();
        let range = at..at + words.len();
        proposed.splice(at..at, words.iter().cloned());
        let candidate = read(&assembled.spec, &proposed);
        if let Some(next) = candidate.complete()
            && validate_selector_injection(cmd, out, next, &words)
        {
            injected = range;
            argv = proposed;
            trace = candidate;
        }
    }
    let wire = trace.parsed().and_then(|out| {
        let path = crate::route::command_path(out);
        let cmd = tree.commands.iter().find(|c| c.path == path)?;
        wire_preview(&tree, cmd, out)
    });
    let mut report = trace.document(
        &argv,
        1,
        None,
        Vec::new(),
        Some(&tree),
        Some(&injected),
        &route_mounts,
        &spec_completers,
    );
    report.mode = Some("wrapper".to_string());
    report.original_argv = Some(original);
    report.injected = Some(injected.clone().collect());
    report.wire = wire;
    // All trace indices address effective argv. Wrapper-owned selector values
    // must not become explicit occurrences on the next draft edit.
    if !injected.is_empty() {
        report
            .occurrences
            .retain(|field| field.tokens.iter().all(|n| !injected.contains(n)));
    }
    Ok(report)
}
