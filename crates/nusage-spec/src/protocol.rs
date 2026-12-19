//! Protocol wire mappings beside a canonical `.usage.kdl` spec:
//!
//! - `.http.kdl` (OpenAPI / REST — delegated to [`crate::http`])
//! - `.graphql.kdl` (GraphQL over HTTP)
//! - `.rpc.kdl` (OpenRPC / JSON-RPC 2.0 / ACP over HTTP, stdio, or WebSocket)
//! - `.mcp.kdl` (MCP via `rmcp` over stdio or Streamable HTTP)
//! - `.grpc.kdl` (gRPC / Protobuf via `tonic` + `prost-reflect`)
//!
//! The `.usage.kdl` file remains pure Usage KDL that every Usage tool can parse, lint, and complete.
//! Each sidecar holds only the wire binding metadata that Usage's grammar has no vocabulary for.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use usage::kdl::{KdlDocument, KdlNode};

use crate::effect::{EffectKind, EffectSpec};
use crate::http::{
    Auth, Http, bool_prop, first_arg, parse_auth, prop, read_http, read_schema_file,
};
use crate::{CommandPath, Diagnostic};

/// Any protocol sidecar mapping recognized by `nusage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    Http(Http),
    Graphql(Graphql),
    Rpc(Rpc),
    Mcp(Mcp),
    Grpc(Grpc),
}

impl Protocol {
    /// Derive a fallback static effect for a command when no explicit `nusage-effect` is declared.
    pub fn effect(&self, path: &CommandPath) -> Option<EffectSpec> {
        match self {
            Protocol::Http(http) => http
                .commands
                .get(path)
                .map(|req| EffectSpec::from_http_method(&req.method)),
            Protocol::Graphql(gql) => gql.commands.get(path).map(|op| {
                let kind = match op.operation.as_str() {
                    "mutation" => EffectKind::Mutate,
                    _ => EffectKind::Observe,
                };
                EffectSpec {
                    kind,
                    authority: "network".to_string(),
                    reads: Vec::new(),
                    writes: Vec::new(),
                }
            }),
            Protocol::Rpc(_) | Protocol::Mcp(_) | Protocol::Grpc(_) => None,
        }
    }
}

/// Read a protocol mapping sidecar, detecting the protocol from an explicit `protocol "..."` root node or from the filename extension (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.mcp.kdl`, `.grpc.kdl`).
pub fn read_protocol(file: &Path) -> Result<Protocol, Diagnostic> {
    let text = fs::read_to_string(file)
        .map_err(|err| Diagnostic::new(file, format!("cannot read: {err}")))?;
    let doc: KdlDocument = text
        .parse()
        .map_err(|err| Diagnostic::new(file, format!("not valid KDL: {err}")))?;
    let explicit = doc
        .nodes()
        .iter()
        .find(|n| n.name().value() == "protocol")
        .and_then(first_arg);
    let kind = match explicit.as_deref() {
        Some(k) => k.to_ascii_lowercase(),
        None => detect_from_filename(file).ok_or_else(|| {
            Diagnostic::new(
                file,
                "cannot infer protocol from filename (expected .http.kdl, .graphql.kdl, .rpc.kdl, .mcp.kdl, or .grpc.kdl, or a `protocol \"...\"` node)",
            )
        })?,
    };
    match kind.as_str() {
        "http" => Ok(Protocol::Http(read_http(file)?)),
        "graphql" => Ok(Protocol::Graphql(parse_graphql(&doc, &text, file)?)),
        "rpc" | "openrpc" | "jsonrpc" | "acp" => Ok(Protocol::Rpc(parse_rpc(&doc, &text, file)?)),
        "mcp" => Ok(Protocol::Mcp(parse_mcp(&doc, &text, file)?)),
        "grpc" | "proto" | "protobuf" => Ok(Protocol::Grpc(parse_grpc(&doc, &text, file)?)),
        other => Err(Diagnostic::new(
            file,
            format!("unsupported protocol `{other}` (expected http, graphql, rpc, mcp, or grpc)"),
        )),
    }
}

fn detect_from_filename(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    for (suffix, proto) in [
        (".http.kdl", "http"),
        (".graphql.kdl", "graphql"),
        (".rpc.kdl", "rpc"),
        (".openrpc.kdl", "rpc"),
        (".mcp.kdl", "mcp"),
        (".grpc.kdl", "grpc"),
    ] {
        if name.ends_with(suffix) {
            return Some(proto.to_string());
        }
    }
    None
}

/// Split a `cmd "a b"` string into a nested [`CommandPath`] under `parent`.
fn cmd_path(parent: &CommandPath, name: &str) -> CommandPath {
    let mut path = parent.clone();
    for part in name.split_whitespace() {
        path = path.child(part);
    }
    path
}

// ============================================================================
// GraphQL (.graphql.kdl)
// ============================================================================

/// A GraphQL service mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graphql {
    pub endpoint: Option<String>,
    pub auths: Vec<Auth>,
    pub commands: BTreeMap<CommandPath, GraphqlOp>,
}

/// One GraphQL command mapping: either a typed schema/document operation or a raw `query` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphqlOp {
    /// `"query"` or `"mutation"`.
    pub operation: String,
    /// Optional explicit GraphQL `operationName` sent in multi-operation documents.
    pub operation_name: Option<String>,
    /// Root field name extracted from `.data.<field>` (absent for multi-root or raw queries).
    pub field: Option<String>,
    /// GraphQL operation template; may contain `__SELECTION__` replaced at runtime.
    pub document: Option<String>,
    /// Default selection set substituted for `__SELECTION__` when no `--fields` override is given.
    pub default_selection: Option<String>,
    /// Named selectable sub-field fragments (`--select <key>` → appended to default selection).
    pub selections: BTreeMap<String, String>,
    /// Usage flag name for repeatable `--select` field additions.
    pub select_flag: Option<String>,
    /// Usage flag name for raw `--fields` selection override.
    pub fields_flag: Option<String>,
    /// Whether this command is a raw ad-hoc GraphQL query runner.
    pub raw: bool,
    /// Usage arg name carrying raw query text (when `raw == true`).
    pub query_arg: Option<String>,
    /// Usage flag name carrying raw JSON variables (when `raw == true`).
    pub variables_flag: Option<String>,
    /// GraphQL `$variable` bindings from Usage flags/args.
    pub vars: Vec<ParamBinding>,
    /// Optional GraphQL InputObject `$variable` populated from `$in` pipeline body.
    pub body_var: Option<BodyBinding>,
}

/// Wire binding from a GraphQL/RPC/MCP/gRPC parameter name to a Usage flag or arg.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamBinding {
    /// Wire parameter name (e.g. `serviceName`, `sessionId`, `query`).
    pub wire: String,
    /// Usage name of the flag or positional arg.
    pub param: String,
    /// Whether this binding targets a positional (`arg=`) rather than a flag (`flag=`).
    pub is_arg: bool,
    /// Whether string flag values should be parsed as JSON objects/arrays on the wire (`json=#true`).
    pub json: bool,
}

/// Optional `$in` pipeline body binding with JSON Schema validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyBinding {
    /// Optional wire parameter name to place `$in` under (when `None`, `$in` is the whole object).
    pub wire: Option<String>,
    /// JSON Schema text loaded from disk.
    pub schema: Option<String>,
    /// Whether `$in` is required.
    pub required: bool,
    /// Optional 0-based parameter index for positional (`by-position`) RPC calls.
    pub index: Option<usize>,
}

fn parse_graphql(doc: &KdlDocument, text: &str, file: &Path) -> Result<Graphql, Diagnostic> {
    let line_of = |node: &KdlNode| text[..node.span().offset()].matches('\n').count() + 1;
    let mut gql = Graphql {
        endpoint: None,
        auths: Vec::new(),
        commands: BTreeMap::new(),
    };
    for node in doc.nodes() {
        let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
        match node.name().value() {
            "protocol" => {}
            "endpoint" | "base" => {
                gql.endpoint =
                    Some(first_arg(node).ok_or_else(|| at("`endpoint` names no URL".into()))?);
            }
            "auth" => gql.auths.push(parse_auth(node, file, &line_of)?),
            "cmd" => parse_graphql_cmd(
                node,
                &CommandPath::root(),
                file,
                &line_of,
                &mut gql.commands,
            )?,
            other => return Err(at(format!("`{other}` is not a node of a GraphQL mapping"))),
        }
    }
    Ok(gql)
}

fn parse_graphql_cmd(
    node: &KdlNode,
    parent: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
    out: &mut BTreeMap<CommandPath, GraphqlOp>,
) -> Result<(), Diagnostic> {
    let at = |n: &KdlNode, what: String| Diagnostic::new(file, what).at_line(line_of(n));
    let name = first_arg(node).ok_or_else(|| at(node, "`cmd` names no command".into()))?;
    let path = cmd_path(parent, &name);
    let raw = bool_prop(node, "raw");
    let operation = prop(node, "operation").unwrap_or_else(|| "query".to_string());
    let operation_name = prop(node, "operation_name");
    let field = prop(node, "field");
    let mut op = GraphqlOp {
        operation,
        operation_name,
        field,
        document: None,
        default_selection: None,
        selections: BTreeMap::new(),
        select_flag: None,
        fields_flag: None,
        raw,
        query_arg: None,
        variables_flag: None,
        vars: Vec::new(),
        body_var: None,
    };
    let mut has_children_cmds = false;
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        match child.name().value() {
            "document" => {
                op.document =
                    Some(first_arg(child).ok_or_else(|| {
                        at(child, format!("`{path}`: `document` missing string"))
                    })?);
            }
            "default_selection" => {
                op.default_selection = Some(first_arg(child).ok_or_else(|| {
                    at(
                        child,
                        format!("`{path}`: `default_selection` missing string"),
                    )
                })?);
            }
            "select" => {
                let mut args = child
                    .entries()
                    .iter()
                    .filter(|e| e.name().is_none())
                    .filter_map(|e| e.value().as_string().map(str::to_string));
                let key = args
                    .next()
                    .ok_or_else(|| at(child, format!("`{path}`: `select` missing field key")))?;
                let frag = args.next().ok_or_else(|| {
                    at(
                        child,
                        format!("`{path}`: `select \"{key}\"` missing selection fragment"),
                    )
                })?;
                op.selections.insert(key, frag);
            }
            "select_flag" => {
                op.select_flag = first_arg(child);
            }
            "fields_flag" => {
                op.fields_flag = first_arg(child);
            }
            "query_arg" => {
                op.query_arg = first_arg(child);
            }
            "variables_flag" => {
                op.variables_flag = first_arg(child);
            }
            "var" => {
                op.vars
                    .push(parse_param_binding(child, &path, file, line_of)?);
            }
            "body_var" => {
                let wire = first_arg(child);
                let schema = read_schema_file(child, file, &path, line_of)?;
                let required = bool_prop(child, "required");
                op.body_var = Some(BodyBinding {
                    wire,
                    schema,
                    required,
                    index: None,
                });
            }
            "cmd" => {
                has_children_cmds = true;
                parse_graphql_cmd(child, &path, file, line_of, out)?;
            }
            other => {
                return Err(at(
                    child,
                    format!("`{path}`: `{other}` is not a node of a GraphQL command"),
                ));
            }
        }
    }
    if op.raw || op.document.is_some() || !has_children_cmds {
        if !op.raw && op.document.is_none() {
            return Err(at(
                node,
                format!("`{path}`: GraphQL command requires `document` or `raw=#true`"),
            ));
        }
        if out.insert(path.clone(), op).is_some() {
            return Err(at(node, format!("`{path}` is mapped twice")));
        }
    }
    Ok(())
}

// ============================================================================
// OpenRPC / JSON-RPC 2.0 / ACP (.rpc.kdl)
// ============================================================================

/// Transport used by a JSON-RPC 2.0 / OpenRPC / ACP service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcTransport {
    Http,
    Stdio,
    Ws,
}

/// Framing used for stdio JSON-RPC 2.0 streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RpcFraming {
    Ndjson,
    ContentLength,
}

/// How JSON-RPC 2.0 params are packed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ParamStructure {
    ByName,
    ByPosition,
    Either,
}

/// A JSON-RPC 2.0 / OpenRPC / ACP / CDP service mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rpc {
    pub transport: RpcTransport,
    pub endpoint: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub framing: RpcFraming,
    pub omit_jsonrpc: bool,
    pub auths: Vec<Auth>,
    pub commands: BTreeMap<CommandPath, RpcOp>,
}

/// One JSON-RPC 2.0 method binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcOp {
    pub method: String,
    pub param_structure: ParamStructure,
    pub notification: bool,
    pub streaming: bool,
    pub event: bool,
    pub params: Vec<ParamBinding>,
    pub body: Option<BodyBinding>,
}

fn parse_rpc(doc: &KdlDocument, text: &str, file: &Path) -> Result<Rpc, Diagnostic> {
    let line_of = |node: &KdlNode| text[..node.span().offset()].matches('\n').count() + 1;
    let mut rpc = Rpc {
        transport: RpcTransport::Http,
        endpoint: None,
        command: None,
        args: Vec::new(),
        framing: RpcFraming::Ndjson,
        omit_jsonrpc: false,
        auths: Vec::new(),
        commands: BTreeMap::new(),
    };
    for node in doc.nodes() {
        let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
        match node.name().value() {
            "protocol" => {}
            "transport" => {
                let val = first_arg(node).ok_or_else(|| at("`transport` names no value".into()))?;
                rpc.transport = match val.as_str() {
                    "http" => RpcTransport::Http,
                    "stdio" => RpcTransport::Stdio,
                    "ws" | "websocket" => RpcTransport::Ws,
                    other => {
                        return Err(at(format!(
                            "unsupported RPC transport `{other}` (expected http, stdio, or ws)"
                        )));
                    }
                };
            }
            "endpoint" | "base" => {
                rpc.endpoint =
                    Some(first_arg(node).ok_or_else(|| at("`endpoint` names no URL".into()))?);
            }
            "command" => {
                rpc.command = Some(
                    first_arg(node).ok_or_else(|| at("`command` names no executable".into()))?,
                );
            }
            "arg" => {
                rpc.args
                    .push(first_arg(node).ok_or_else(|| at("`arg` names no value".into()))?);
            }
            "framing" => {
                let val = first_arg(node).ok_or_else(|| at("`framing` names no value".into()))?;
                rpc.framing = match val.as_str() {
                    "ndjson" | "jsonl" => RpcFraming::Ndjson,
                    "content-length" | "lsp" => RpcFraming::ContentLength,
                    other => {
                        return Err(at(format!(
                            "unsupported RPC framing `{other}` (expected ndjson or content-length)"
                        )));
                    }
                };
            }
            "omit_jsonrpc" | "cdp" => {
                rpc.omit_jsonrpc = node
                    .entries()
                    .iter()
                    .find(|e| e.name().is_none())
                    .and_then(|e| e.value().as_bool())
                    .unwrap_or(true);
            }
            "auth" => rpc.auths.push(parse_auth(node, file, &line_of)?),
            "cmd" => parse_rpc_cmd(
                node,
                &CommandPath::root(),
                file,
                &line_of,
                &mut rpc.commands,
            )?,
            other => return Err(at(format!("`{other}` is not a node of an RPC mapping"))),
        }
    }
    Ok(rpc)
}

fn parse_rpc_cmd(
    node: &KdlNode,
    parent: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
    out: &mut BTreeMap<CommandPath, RpcOp>,
) -> Result<(), Diagnostic> {
    let at = |n: &KdlNode, what: String| Diagnostic::new(file, what).at_line(line_of(n));
    let name = first_arg(node).ok_or_else(|| at(node, "`cmd` names no command".into()))?;
    let path = cmd_path(parent, &name);
    let method = prop(node, "method");
    let param_structure = match prop(node, "param_structure").as_deref() {
        Some("by-position") => ParamStructure::ByPosition,
        Some("either") => ParamStructure::Either,
        _ => ParamStructure::ByName,
    };
    let notification = bool_prop(node, "notification");
    let streaming = bool_prop(node, "streaming");
    let event = bool_prop(node, "event");
    let mut params = Vec::new();
    let mut body = None;
    let mut has_children_cmds = false;
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        match child.name().value() {
            "param" => params.push(parse_param_binding(child, &path, file, line_of)?),
            "body" => {
                let schema = read_schema_file(child, file, &path, line_of)?;
                let required = bool_prop(child, "required");
                let index = int_prop(child, "index");
                body = Some(BodyBinding {
                    wire: None,
                    schema,
                    required,
                    index,
                });
            }
            "body_param" => {
                let wire = first_arg(child).ok_or_else(|| {
                    at(child, format!("`{path}`: `body_param` names no parameter"))
                })?;
                let schema = read_schema_file(child, file, &path, line_of)?;
                let required = bool_prop(child, "required");
                let index = int_prop(child, "index");
                body = Some(BodyBinding {
                    wire: Some(wire),
                    schema,
                    required,
                    index,
                });
            }
            "cmd" => {
                has_children_cmds = true;
                parse_rpc_cmd(child, &path, file, line_of, out)?;
            }
            other => {
                return Err(at(
                    child,
                    format!("`{path}`: `{other}` is not a node of an RPC command"),
                ));
            }
        }
    }
    if let Some(method) = method {
        if out
            .insert(
                path.clone(),
                RpcOp {
                    method,
                    param_structure,
                    notification,
                    streaming,
                    event,
                    params,
                    body,
                },
            )
            .is_some()
        {
            return Err(at(node, format!("`{path}` is mapped twice")));
        }
    } else if !has_children_cmds {
        return Err(at(node, format!("`{path}` has no `method=`")));
    }
    Ok(())
}

// ============================================================================
// MCP via rmcp (.mcp.kdl)
// ============================================================================

/// Transport used by an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    Stdio,
    Http,
    #[serde(rename = "webmcp")]
    WebMcp,
}

/// Kind of MCP operation bound to a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpOpKind {
    Tool,
    ResourcesList,
    ResourceTemplatesList,
    ResourceRead,
    PromptsList,
    Prompt,
}

/// An MCP server mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mcp {
    pub transport: McpTransport,
    pub endpoint: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub session_id: Option<String>,
    pub auths: Vec<Auth>,
    pub commands: BTreeMap<CommandPath, McpOp>,
}

/// One MCP command binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpOp {
    pub kind: McpOpKind,
    /// Tool or prompt name on the MCP server.
    pub target: Option<String>,
    /// Usage arg/flag carrying the resource URI (for `ResourceRead`).
    pub uri_param: Option<String>,
    pub args: Vec<ParamBinding>,
    pub body: Option<BodyBinding>,
}

fn parse_mcp(doc: &KdlDocument, text: &str, file: &Path) -> Result<Mcp, Diagnostic> {
    let line_of = |node: &KdlNode| text[..node.span().offset()].matches('\n').count() + 1;
    let mut mcp = Mcp {
        transport: McpTransport::Stdio,
        endpoint: None,
        command: None,
        args: Vec::new(),
        session_id: None,
        auths: Vec::new(),
        commands: BTreeMap::new(),
    };
    for node in doc.nodes() {
        let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
        match node.name().value() {
            "protocol" => {}
            "transport" => {
                let val = first_arg(node).ok_or_else(|| at("`transport` names no value".into()))?;
                mcp.transport = match val.as_str() {
                    "stdio" => McpTransport::Stdio,
                    "http" | "streamable-http" => McpTransport::Http,
                    "webmcp" | "cdp" => McpTransport::WebMcp,
                    other => {
                        return Err(at(format!(
                            "unsupported MCP transport `{other}` (expected stdio, http, or webmcp)"
                        )));
                    }
                };
            }
            "endpoint" | "base" => {
                mcp.endpoint =
                    Some(first_arg(node).ok_or_else(|| at("`endpoint` names no URL".into()))?);
            }
            "command" => {
                mcp.command = Some(
                    first_arg(node).ok_or_else(|| at("`command` names no executable".into()))?,
                );
            }
            "arg" => {
                mcp.args
                    .push(first_arg(node).ok_or_else(|| at("`arg` names no value".into()))?);
            }
            "session_id" => {
                mcp.session_id =
                    Some(first_arg(node).ok_or_else(|| at("`session_id` names no value".into()))?);
            }
            "auth" => mcp.auths.push(parse_auth(node, file, &line_of)?),
            "cmd" => parse_mcp_cmd(
                node,
                &CommandPath::root(),
                file,
                &line_of,
                &mut mcp.commands,
            )?,
            other => return Err(at(format!("`{other}` is not a node of an MCP mapping"))),
        }
    }
    Ok(mcp)
}

fn parse_mcp_cmd(
    node: &KdlNode,
    parent: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
    out: &mut BTreeMap<CommandPath, McpOp>,
) -> Result<(), Diagnostic> {
    let at = |n: &KdlNode, what: String| Diagnostic::new(file, what).at_line(line_of(n));
    let name = first_arg(node).ok_or_else(|| at(node, "`cmd` names no command".into()))?;
    let path = cmd_path(parent, &name);
    let kind_prop = prop(node, "kind");
    let target = prop(node, "target");
    let uri_param = prop(node, "uri_arg").or_else(|| prop(node, "uri_flag"));
    let mut args = Vec::new();
    let mut body = None;
    let mut has_children_cmds = false;
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        match child.name().value() {
            "arg" | "param" => args.push(parse_param_binding(child, &path, file, line_of)?),
            "body" => {
                let schema = read_schema_file(child, file, &path, line_of)?;
                let required = bool_prop(child, "required");
                body = Some(BodyBinding {
                    wire: None,
                    schema,
                    required,
                    index: None,
                });
            }
            "cmd" => {
                has_children_cmds = true;
                parse_mcp_cmd(child, &path, file, line_of, out)?;
            }
            other => {
                return Err(at(
                    child,
                    format!("`{path}`: `{other}` is not a node of an MCP command"),
                ));
            }
        }
    }
    if let Some(kind_str) = kind_prop {
        let kind = match kind_str.as_str() {
            "tool" => McpOpKind::Tool,
            "resources_list" => McpOpKind::ResourcesList,
            "resource_templates_list" => McpOpKind::ResourceTemplatesList,
            "resource_read" => McpOpKind::ResourceRead,
            "prompts_list" => McpOpKind::PromptsList,
            "prompt" => McpOpKind::Prompt,
            other => {
                return Err(at(
                    node,
                    format!("`{path}`: unsupported MCP kind `{other}`"),
                ));
            }
        };
        if out
            .insert(
                path.clone(),
                McpOp {
                    kind,
                    target,
                    uri_param,
                    args,
                    body,
                },
            )
            .is_some()
        {
            return Err(at(node, format!("`{path}` is mapped twice")));
        }
    } else if !has_children_cmds {
        return Err(at(node, format!("`{path}` has no `kind=`")));
    }
    Ok(())
}

// ============================================================================
// Protobuf / gRPC (.grpc.kdl)
// ============================================================================

/// gRPC streaming cardinality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GrpcStreaming {
    Unary,
    Server,
    Client,
    Bidi,
}

/// A gRPC / Protobuf service mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grpc {
    pub endpoint: Option<String>,
    /// Path to compiled Protobuf `FileDescriptorSet` (`.binpb`), resolved relative to `.grpc.kdl`.
    pub descriptor: Option<String>,
    /// Whether to fall back to live gRPC Server Reflection when `descriptor` is absent.
    pub reflection: bool,
    pub auths: Vec<Auth>,
    pub commands: BTreeMap<CommandPath, GrpcOp>,
}

/// One gRPC RPC binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcOp {
    pub service: String,
    pub method: String,
    pub request: String,
    pub response: String,
    pub streaming: GrpcStreaming,
    pub fields: Vec<ParamBinding>,
    pub body: Option<BodyBinding>,
}

fn parse_grpc(doc: &KdlDocument, text: &str, file: &Path) -> Result<Grpc, Diagnostic> {
    let line_of = |node: &KdlNode| text[..node.span().offset()].matches('\n').count() + 1;
    let mut grpc = Grpc {
        endpoint: None,
        descriptor: None,
        reflection: false,
        auths: Vec::new(),
        commands: BTreeMap::new(),
    };
    for node in doc.nodes() {
        let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
        match node.name().value() {
            "protocol" => {}
            "endpoint" | "base" => {
                grpc.endpoint =
                    Some(first_arg(node).ok_or_else(|| at("`endpoint` names no URL".into()))?);
            }
            "descriptor" => {
                let rel = first_arg(node).ok_or_else(|| at("`descriptor` names no path".into()))?;
                let resolved = file.parent().unwrap_or_else(|| Path::new(".")).join(&rel);
                grpc.descriptor = Some(resolved.to_string_lossy().into_owned());
            }
            "reflection" => {
                grpc.reflection = node
                    .entries()
                    .iter()
                    .find(|e| e.name().is_none())
                    .and_then(|e| e.value().as_bool())
                    .unwrap_or(true);
            }
            "auth" => grpc.auths.push(parse_auth(node, file, &line_of)?),
            "cmd" => parse_grpc_cmd(
                node,
                &CommandPath::root(),
                file,
                &line_of,
                &mut grpc.commands,
            )?,
            other => return Err(at(format!("`{other}` is not a node of a gRPC mapping"))),
        }
    }
    Ok(grpc)
}

fn parse_grpc_cmd(
    node: &KdlNode,
    parent: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
    out: &mut BTreeMap<CommandPath, GrpcOp>,
) -> Result<(), Diagnostic> {
    let at = |n: &KdlNode, what: String| Diagnostic::new(file, what).at_line(line_of(n));
    let name = first_arg(node).ok_or_else(|| at(node, "`cmd` names no command".into()))?;
    let path = cmd_path(parent, &name);
    let service = prop(node, "service");
    let method = prop(node, "method");
    let request = prop(node, "request");
    let response = prop(node, "response");
    let streaming = match prop(node, "streaming").as_deref() {
        Some("server") => GrpcStreaming::Server,
        Some("client") => GrpcStreaming::Client,
        Some("bidi") => GrpcStreaming::Bidi,
        _ => GrpcStreaming::Unary,
    };
    let mut fields = Vec::new();
    let mut body = None;
    let mut has_children_cmds = false;
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        match child.name().value() {
            "field" | "param" => fields.push(parse_param_binding(child, &path, file, line_of)?),
            "body" => {
                let schema = read_schema_file(child, file, &path, line_of)?;
                let required = bool_prop(child, "required");
                body = Some(BodyBinding {
                    wire: None,
                    schema,
                    required,
                    index: None,
                });
            }
            "cmd" => {
                has_children_cmds = true;
                parse_grpc_cmd(child, &path, file, line_of, out)?;
            }
            other => {
                return Err(at(
                    child,
                    format!("`{path}`: `{other}` is not a node of a gRPC command"),
                ));
            }
        }
    }
    if let (Some(service), Some(method)) = (service, method) {
        let request = request.ok_or_else(|| at(node, format!("`{path}` has no `request=`")))?;
        let response = response.ok_or_else(|| at(node, format!("`{path}` has no `response=`")))?;
        if out
            .insert(
                path.clone(),
                GrpcOp {
                    service,
                    method,
                    request,
                    response,
                    streaming,
                    fields,
                    body,
                },
            )
            .is_some()
        {
            return Err(at(node, format!("`{path}` is mapped twice")));
        }
    } else if !has_children_cmds {
        return Err(at(
            node,
            format!("`{path}` requires `service=` and `method=`"),
        ));
    }
    Ok(())
}

fn parse_param_binding(
    child: &KdlNode,
    path: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
) -> Result<ParamBinding, Diagnostic> {
    let at = |what: String| Diagnostic::new(file, what).at_line(line_of(child));
    let wire = first_arg(child).ok_or_else(|| {
        at(format!(
            "`{path}`: `{}` names no wire parameter",
            child.name().value()
        ))
    })?;
    let json = bool_prop(child, "json");
    if let Some(flag) = prop(child, "flag") {
        Ok(ParamBinding {
            wire,
            param: flag,
            is_arg: false,
            json,
        })
    } else if let Some(arg) = prop(child, "arg") {
        Ok(ParamBinding {
            wire,
            param: arg,
            is_arg: true,
            json,
        })
    } else {
        Err(at(format!(
            "`{path}`: `{} \"{wire}\"` requires `flag=` or `arg=`",
            child.name().value()
        )))
    }
}

fn int_prop(node: &KdlNode, name: &str) -> Option<usize> {
    node.get(name)
        .and_then(|value| value.as_integer())
        .and_then(|n| usize::try_from(n).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_webmcp_transport() {
        for transport in ["webmcp", "cdp"] {
            let kdl = format!(
                "transport \"{transport}\"\nendpoint \"ws://127.0.0.1:9222/devtools/browser\"\ncmd \"click\" kind=\"tool\" target=\"click\"\n"
            );
            let doc: KdlDocument = kdl.parse().unwrap();
            let mcp = parse_mcp(&doc, &kdl, Path::new("browser.mcp.kdl")).unwrap();
            assert_eq!(mcp.transport, McpTransport::WebMcp);
            assert_eq!(
                toml::Value::try_from(mcp.transport).unwrap(),
                toml::Value::String("webmcp".into())
            );
        }
    }
}
