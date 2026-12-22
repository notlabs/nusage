//! Persistent Nushell plugin commands backed by a single shared [`ClientPool`].
//!
//! Each command's signature is derived automatically from [`crate::cli::Nusage::to_kdl()`], so calling `nus rpc call`, `nus mcp call`, `nus proto encode`, `nus grpc call`, or `nus ws send` inside Nushell uses the live in-process connection/session pool when `nu_plugin_nus` is registered, and falls back to the `nus` CLI binary when it is not.

use std::collections::BTreeMap;
use std::path::PathBuf;

use nusage_client::ClientPool;
use nusage_client::grpc::GrpcCallStream;
use nusage_client::jsonrpc::Target as RpcTarget;
use nusage_client::mcp::McpTarget;
use nusage_client::ws::{WsFrame, WsKey};
use nusage_plugin::nu_plugin::{Plugin, PluginCommand};
use nusage_plugin::nu_protocol::{
    ByteStream, ByteStreamType, LabeledError, ListStream, PipelineData, ShellError, Signals, Span,
    Type, Value,
};
use nusage_plugin::{Adapter, Args, CommandTree, Context, Declared, Run, value};
use serde_json::Value as JsonValue;

use crate::client_common::{
    build_mcp_target as build_mcp_target_shared, build_rpc_target as build_rpc_target_shared,
    build_ws_key as build_ws_key_shared, clamp_events_after, clamp_events_limit, clamp_wait_after,
    clamp_wait_timeout, clamp_ws_count, clamp_ws_timeout, grpc_call_envelope, mcp_call_value,
    mcp_exec_dispatch, mcp_mount_renderer, parse_headers_json as parse_headers_json_shared,
    rpc_call_value,
};

fn err_at(msg: impl Into<String>, span: Span) -> LabeledError {
    LabeledError::new(msg.into()).with_label("this call", span)
}

#[allow(clippy::result_large_err)]
fn jsonl_byte_stream<T: serde::Serialize + Send + 'static>(
    mut rx: tokio::sync::mpsc::Receiver<Result<T, nusage_client::Error>>,
    span: Span,
) -> PipelineData {
    let iter = std::iter::from_fn(move || {
        rx.blocking_recv().map(|item| match item {
            Ok(v) => serde_json::to_string(&v)
                .map(|mut line| {
                    line.push('\n');
                    line
                })
                .map_err(|e| ShellError::from(err_at(e.to_string(), span))),
            Err(e) => Err(ShellError::from(err_at(e.to_string(), span))),
        })
    });
    PipelineData::byte_stream(
        ByteStream::from_result_iter(iter, span, Signals::empty(), ByteStreamType::String),
        None,
    )
}

fn req_flag_str(args: &Args, name: &str) -> Result<String, LabeledError> {
    args.get_flag::<String>(name)?
        .ok_or_else(|| err_at(format!("missing required flag `--{name}`"), args.head))
}

fn parse_headers_json(args: &Args) -> Result<BTreeMap<String, String>, LabeledError> {
    let raw = args.get_flag::<String>("headers-json")?;
    parse_headers_json_shared(raw.as_deref()).map_err(|e| err_at(e, args.head))
}

fn input_to_json(input: PipelineData, span: Span) -> Result<JsonValue, LabeledError> {
    match input {
        PipelineData::Empty => Ok(JsonValue::Null),
        PipelineData::Value(Value::String { val, .. }, _) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                Ok(JsonValue::Null)
            } else {
                serde_json::from_str(trimmed)
                    .map_err(|e| err_at(format!("input text is not valid JSON: {e}"), span))
            }
        }
        PipelineData::Value(other, _) => value::to_json(&other),
        PipelineData::ByteStream(stream, _) => {
            let text = stream.into_string()?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(JsonValue::Null)
            } else {
                serde_json::from_str(trimmed)
                    .map_err(|e| err_at(format!("input stream is not valid JSON: {e}"), span))
            }
        }
        PipelineData::ListStream(stream, _) => {
            let mut items = Vec::new();
            for item in stream {
                items.push(value::to_json(&item)?);
            }
            Ok(JsonValue::Array(items))
        }
    }
}

fn input_to_bytes(input: PipelineData, span: Span) -> Result<Vec<u8>, LabeledError> {
    match input {
        PipelineData::Empty => Ok(Vec::new()),
        PipelineData::Value(Value::Binary { val, .. }, _) => Ok(val.to_vec()),
        PipelineData::Value(Value::String { val, .. }, _) => Ok(val.into_bytes()),
        PipelineData::ByteStream(stream, _) => stream.into_bytes().map_err(LabeledError::from),
        other => Err(err_at(
            format!("expected binary input, got {}", other.get_type()),
            span,
        )),
    }
}

fn json_output(val: JsonValue, raw: bool, span: Span) -> Result<PipelineData, LabeledError> {
    if raw {
        let text = serde_json::to_string(&val).map_err(|e| err_at(e.to_string(), span))?;
        Ok(PipelineData::value(Value::string(text, span), None))
    } else {
        Ok(PipelineData::value(value::from_json(val, span), None))
    }
}

fn build_rpc_target(args: &Args) -> Result<RpcTarget, LabeledError> {
    let transport = req_flag_str(args, "transport")?;
    let target = req_flag_str(args, "target")?;
    let args_json = args.get_flag::<String>("args-json")?;
    let headers_json = args.get_flag::<String>("headers-json")?;
    let framing = args.get_flag::<String>("framing")?;
    let no_jsonrpc = args.has_flag("no-jsonrpc");
    build_rpc_target_shared(
        &transport,
        &target,
        args_json.as_deref(),
        framing.as_deref(),
        headers_json.as_deref(),
        no_jsonrpc,
    )
    .map_err(|e| err_at(e, args.head))
}

fn build_mcp_target(args: &Args) -> Result<McpTarget, LabeledError> {
    let transport = req_flag_str(args, "transport")?;
    let target = req_flag_str(args, "target")?;
    let args_json = args.get_flag::<String>("args-json")?;
    let headers_json = args.get_flag::<String>("headers-json")?;
    let session_id = args.get_flag::<String>("session-id")?;
    build_mcp_target_shared(
        &transport,
        &target,
        args_json.as_deref(),
        headers_json.as_deref(),
        session_id.as_deref(),
    )
    .map_err(|e| err_at(e, args.head))
}

fn build_ws_key(args: &Args) -> Result<WsKey, LabeledError> {
    let url = req_flag_str(args, "url")?;
    let headers_json = args.get_flag::<String>("headers-json")?;
    build_ws_key_shared(url, headers_json.as_deref()).map_err(|e| err_at(e, args.head))
}

// ============================================================================
// Persistent Plugin Command Adapters
// ============================================================================

/// All persistent protocol-client plugin commands backed by one shared [`ClientPool`].
#[derive(Clone)]
pub struct ClientCommands {
    pool: ClientPool,
    rpc_call: Declared,
    rpc_stream: Declared,
    rpc_notify: Declared,
    rpc_events: Declared,
    rpc_wait_event: Declared,
    rpc_sessions: Declared,
    rpc_close: Declared,
    ws_send: Declared,
    ws_recv: Declared,
    ws_sessions: Declared,
    ws_close: Declared,
    mcp_call: Declared,
    mcp_spec: Declared,
    mcp_exec: Declared,
    mcp_resources: Declared,
    mcp_resource_templates: Declared,
    mcp_read_resource: Declared,
    mcp_prompts: Declared,
    mcp_prompt: Declared,
    mcp_complete: Declared,
    mcp_sessions: Declared,
    mcp_close: Declared,
    proto_encode: Declared,
    proto_decode: Declared,
    grpc_call: Declared,
    grpc_services: Declared,
}

impl ClientCommands {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        Self::with_pool(tree, pool)
    }

    pub fn with_pool(tree: &CommandTree, pool: ClientPool) -> Result<Self, String> {
        let any_io = vec![
            (Type::Any, Some(Type::Any)),
            (Type::Nothing, Some(Type::Any)),
        ];
        let list_str = Type::List(Box::new(Type::String));
        Ok(Self {
            pool,
            rpc_call: Declared::new(tree, &["rpc", "call"], any_io.clone())?,
            rpc_stream: Declared::new(tree, &["rpc", "stream"], any_io.clone())?,
            rpc_notify: Declared::new(
                tree,
                &["rpc", "notify"],
                vec![
                    (Type::Any, Some(Type::Nothing)),
                    (Type::Nothing, Some(Type::Nothing)),
                ],
            )?,
            rpc_events: Declared::new(
                tree,
                &["rpc", "events"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?
            .with_int_flags(&["after", "limit"])?,
            rpc_wait_event: Declared::new(
                tree,
                &["rpc", "wait-event"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?
            .with_int_flags(&["after", "timeout-ms"])?,
            rpc_sessions: Declared::new(
                tree,
                &["rpc", "sessions"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            rpc_close: Declared::new(
                tree,
                &["rpc", "close"],
                vec![(Type::Nothing, Some(Type::Int))],
            )?,
            ws_send: Declared::new(
                tree,
                &["ws", "send"],
                vec![
                    (Type::Any, Some(Type::Nothing)),
                    (Type::Nothing, Some(Type::Nothing)),
                ],
            )?,
            ws_recv: Declared::new(
                tree,
                &["ws", "recv"],
                vec![(Type::Nothing, Some(Type::List(Box::new(Type::Any))))],
            )?
            .with_int_flags(&["count", "timeout-ms"])?,
            ws_sessions: Declared::new(
                tree,
                &["ws", "sessions"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            ws_close: Declared::new(
                tree,
                &["ws", "close"],
                vec![(Type::Nothing, Some(Type::Int))],
            )?,
            mcp_call: Declared::new(tree, &["mcp", "call"], any_io.clone())?,
            mcp_spec: Declared::new(
                tree,
                &["mcp", "spec"],
                vec![(Type::Nothing, Some(Type::String))],
            )?,
            mcp_exec: Declared::new(tree, &["mcp", "exec"], any_io.clone())?,
            mcp_resources: Declared::new(
                tree,
                &["mcp", "resources"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            mcp_resource_templates: Declared::new(
                tree,
                &["mcp", "resource-templates"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            mcp_read_resource: Declared::new(
                tree,
                &["mcp", "read-resource"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            mcp_prompts: Declared::new(
                tree,
                &["mcp", "prompts"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            mcp_prompt: Declared::new(tree, &["mcp", "prompt"], any_io.clone())?,
            mcp_complete: Declared::new(
                tree,
                &["mcp", "complete"],
                vec![(Type::Nothing, Some(list_str.clone()))],
            )?,
            mcp_sessions: Declared::new(
                tree,
                &["mcp", "sessions"],
                vec![(Type::Nothing, Some(Type::Any))],
            )?,
            mcp_close: Declared::new(
                tree,
                &["mcp", "close"],
                vec![(Type::Nothing, Some(Type::Int))],
            )?,
            proto_encode: Declared::new(
                tree,
                &["proto", "encode"],
                vec![(Type::Any, Some(Type::Binary))],
            )?,
            proto_decode: Declared::new(
                tree,
                &["proto", "decode"],
                vec![(Type::Binary, Some(Type::Any))],
            )?,
            grpc_call: Declared::new(tree, &["grpc", "call"], any_io)?,
            grpc_services: Declared::new(
                tree,
                &["grpc", "services"],
                vec![(Type::Nothing, Some(list_str))],
            )?,
        })
    }

    pub fn adapters<P: Plugin + 'static>(&self) -> Vec<Box<dyn PluginCommand<Plugin = P>>> {
        let p = &self.pool;
        vec![
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_call.clone(),
                pool: p.clone(),
                kind: Kind::RpcCall,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_stream.clone(),
                pool: p.clone(),
                kind: Kind::RpcStream,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_notify.clone(),
                pool: p.clone(),
                kind: Kind::RpcNotify,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_events.clone(),
                pool: p.clone(),
                kind: Kind::RpcEvents,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_wait_event.clone(),
                pool: p.clone(),
                kind: Kind::RpcWaitEvent,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_sessions.clone(),
                pool: p.clone(),
                kind: Kind::RpcSessions,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.rpc_close.clone(),
                pool: p.clone(),
                kind: Kind::RpcClose,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.ws_send.clone(),
                pool: p.clone(),
                kind: Kind::WsSend,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.ws_recv.clone(),
                pool: p.clone(),
                kind: Kind::WsRecv,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.ws_sessions.clone(),
                pool: p.clone(),
                kind: Kind::WsSessions,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.ws_close.clone(),
                pool: p.clone(),
                kind: Kind::WsClose,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_call.clone(),
                pool: p.clone(),
                kind: Kind::McpCall,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_spec.clone(),
                pool: p.clone(),
                kind: Kind::McpSpec,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_exec.clone(),
                pool: p.clone(),
                kind: Kind::McpExec,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_resources.clone(),
                pool: p.clone(),
                kind: Kind::McpResources,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_resource_templates.clone(),
                pool: p.clone(),
                kind: Kind::McpResourceTemplates,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_read_resource.clone(),
                pool: p.clone(),
                kind: Kind::McpReadResource,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_prompts.clone(),
                pool: p.clone(),
                kind: Kind::McpPrompts,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_prompt.clone(),
                pool: p.clone(),
                kind: Kind::McpPrompt,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_complete.clone(),
                pool: p.clone(),
                kind: Kind::McpComplete,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_sessions.clone(),
                pool: p.clone(),
                kind: Kind::McpSessions,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.mcp_close.clone(),
                pool: p.clone(),
                kind: Kind::McpClose,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.proto_encode.clone(),
                pool: p.clone(),
                kind: Kind::ProtoEncode,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.proto_decode.clone(),
                pool: p.clone(),
                kind: Kind::ProtoDecode,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.grpc_call.clone(),
                pool: p.clone(),
                kind: Kind::GrpcCall,
            })),
            Box::new(Adapter::new(Cmd {
                decl: self.grpc_services.clone(),
                pool: p.clone(),
                kind: Kind::GrpcServices,
            })),
        ]
    }
}

#[derive(Clone, Copy)]
enum Kind {
    RpcCall,
    RpcStream,
    RpcNotify,
    RpcEvents,
    RpcWaitEvent,
    RpcSessions,
    RpcClose,
    WsSend,
    WsRecv,
    WsSessions,
    WsClose,
    McpCall,
    McpSpec,
    McpExec,
    McpResources,
    McpResourceTemplates,
    McpReadResource,
    McpPrompts,
    McpPrompt,
    McpComplete,
    McpSessions,
    McpClose,
    ProtoEncode,
    ProtoDecode,
    GrpcCall,
    GrpcServices,
}

#[derive(Clone)]
struct Cmd {
    decl: Declared,
    pool: ClientPool,
    kind: Kind,
}

impl Run for Cmd {
    fn declared(&self) -> &Declared {
        &self.decl
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let raw = args.has_flag("raw");
        let pool = match cx.cwd() {
            Ok(cwd) => self.pool.with_cwd(PathBuf::from(cwd)),
            Err(_) => self.pool.clone(),
        };
        match self.kind {
            Kind::RpcCall => {
                let target = build_rpc_target(args)?;
                let method = req_flag_str(args, "method")?;
                let session_id = args.get_flag::<String>("session-id")?;
                let envelope = args.has_flag("envelope");
                let params = input_to_json(input, span)?;
                let outcome = pool.block_on(pool.rpc_call_with_session(
                    &target,
                    &method,
                    params,
                    session_id.as_deref(),
                ));
                let res = rpc_call_value(outcome, envelope).map_err(|e| err_at(e, span))?;
                json_output(res, raw, span)
            }
            Kind::RpcStream => {
                let target = build_rpc_target(args)?;
                let method = req_flag_str(args, "method")?;
                let session_id = args.get_flag::<String>("session-id")?;
                let jsonl = args.has_flag("jsonl");
                let params = input_to_json(input, span)?;
                if jsonl {
                    let mut rx = pool
                        .block_on(pool.rpc_call_streaming_channel(
                            &target,
                            &method,
                            params,
                            session_id.as_deref(),
                        ))
                        .map_err(|e| err_at(e.to_string(), span))?;
                    if raw {
                        return Ok(jsonl_byte_stream(rx, span));
                    }
                    let iter = std::iter::from_fn(move || {
                        rx.blocking_recv().map(|item| match item {
                            Ok(v) => match serde_json::to_value(v) {
                                Ok(j) => value::from_json(j, span),
                                Err(e) => Value::error(err_at(e.to_string(), span).into(), span),
                            },
                            Err(e) => Value::error(err_at(e.to_string(), span).into(), span),
                        })
                    });
                    return Ok(PipelineData::list_stream(
                        ListStream::new(iter, span, Signals::empty()),
                        None,
                    ));
                }
                let streamed = pool
                    .block_on(pool.rpc_call_streaming(
                        &target,
                        &method,
                        params,
                        session_id.as_deref(),
                    ))
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(streamed).map_err(|e| err_at(e.to_string(), span))?;
                json_output(j, raw, span)
            }
            Kind::RpcNotify => {
                let target = build_rpc_target(args)?;
                let method = req_flag_str(args, "method")?;
                let session_id = args.get_flag::<String>("session-id")?;
                let params = input_to_json(input, span)?;
                pool.block_on(pool.rpc_notify_with_session(
                    &target,
                    &method,
                    params,
                    session_id.as_deref(),
                ))
                .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::Empty)
            }
            Kind::RpcEvents => {
                let target = build_rpc_target(args)?;
                let session_id = args.get_flag::<String>("session-id")?;
                let method = args.get_flag::<String>("method")?;
                let after = clamp_events_after(args.get_flag::<i64>("after")?);
                let limit = clamp_events_limit(args.get_flag::<i64>("limit")?);
                let events = pool
                    .block_on(pool.rpc_events(
                        &target,
                        after,
                        method.as_deref(),
                        session_id.as_deref(),
                        limit,
                    ))
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(events).map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(j, span), None))
            }
            Kind::RpcWaitEvent => {
                let target = build_rpc_target(args)?;
                let method = req_flag_str(args, "method")?;
                let session_id = args.get_flag::<String>("session-id")?;
                let after = clamp_wait_after(args.get_flag::<i64>("after")?);
                let timeout = clamp_wait_timeout(args.get_flag::<i64>("timeout-ms")?);
                let event = pool
                    .block_on(pool.rpc_wait_event(
                        &target,
                        &method,
                        after,
                        session_id.as_deref(),
                        timeout,
                    ))
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(event).map_err(|e| err_at(e.to_string(), span))?;
                json_output(j, raw, span)
            }
            Kind::RpcSessions => {
                let list = pool
                    .block_on(pool.rpc_sessions())
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(list).map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(j, span), None))
            }
            Kind::RpcClose => {
                let filter = args.get_flag::<String>("filter")?;
                let n = pool
                    .block_on(pool.rpc_close(filter.as_deref()))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(Value::int(n as i64, span), None))
            }
            Kind::WsSend => {
                let key = build_ws_key(args)?;
                let binary = args.has_flag("binary");
                let msg_arg = args.opt::<String>(0)?;
                if binary {
                    let bytes = match msg_arg {
                        Some(text) => text.into_bytes(),
                        None => input_to_bytes(input, span)?,
                    };
                    pool.block_on(pool.ws_send_binary(&key, bytes))
                        .map_err(|e| err_at(e.to_string(), span))?;
                } else if let Some(text) = msg_arg {
                    pool.block_on(pool.ws_send_text(&key, text))
                        .map_err(|e| err_at(e.to_string(), span))?;
                } else {
                    match input {
                        PipelineData::Value(Value::Binary { val, .. }, _) => {
                            pool.block_on(pool.ws_send_binary(&key, val.to_vec()))
                                .map_err(|e| err_at(e.to_string(), span))?;
                        }
                        PipelineData::Value(Value::String { val, .. }, _) => {
                            pool.block_on(pool.ws_send_text(&key, val))
                                .map_err(|e| err_at(e.to_string(), span))?;
                        }
                        other => {
                            let j = input_to_json(other, span)?;
                            let text = serde_json::to_string(&j)
                                .map_err(|e| err_at(e.to_string(), span))?;
                            pool.block_on(pool.ws_send_text(&key, text))
                                .map_err(|e| err_at(e.to_string(), span))?;
                        }
                    }
                }
                Ok(PipelineData::Empty)
            }
            Kind::WsRecv => {
                let key = build_ws_key(args)?;
                let count = clamp_ws_count(args.get_flag::<i64>("count")?);
                let timeout = clamp_ws_timeout(args.get_flag::<i64>("timeout-ms")?);
                let frames = pool
                    .block_on(pool.ws_recv(&key, count, timeout))
                    .map_err(|e| err_at(e.to_string(), span))?;
                let vals: Vec<Value> = frames
                    .into_iter()
                    .filter_map(|f| match f {
                        WsFrame::Text(t) => Some(Value::string(t, span)),
                        WsFrame::Binary(b) => Some(Value::binary(b, span)),
                        WsFrame::Closed => None,
                    })
                    .collect();
                Ok(PipelineData::list_stream(
                    ListStream::new(vals.into_iter(), span, Signals::empty()),
                    None,
                ))
            }
            Kind::WsSessions => {
                let list = pool
                    .block_on(pool.ws_sessions())
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(list).map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(j, span), None))
            }
            Kind::WsClose => {
                let filter = args.get_flag::<String>("filter")?;
                let n = pool
                    .block_on(pool.ws_close(filter.as_deref()))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(Value::int(n as i64, span), None))
            }
            Kind::McpCall => {
                let target = build_mcp_target(args)?;
                let tool = req_flag_str(args, "tool")?;
                let envelope = args.has_flag("envelope");
                let tool_args = input_to_json(input, span)?;
                let outcome = pool.block_on(pool.mcp_call_tool(&target, &tool, tool_args));
                let res = mcp_call_value(outcome, envelope).map_err(|e| err_at(e, span))?;
                json_output(res, raw, span)
            }
            Kind::McpSpec => {
                let target = build_mcp_target(args)?;
                let name = args.get_flag::<String>("name")?;
                let renderer = mcp_mount_renderer(name);
                let kdl = pool
                    .block_on(pool.mcp_usage_kdl(&target, renderer))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(Value::string(kdl, span), None))
            }
            Kind::McpExec => {
                let target = build_mcp_target(args)?;
                let argv = args.rest::<String>(0)?;
                let stdin_body = input_to_json(input, span)?;
                let res = mcp_exec_dispatch(&pool, &target, &argv, stdin_body)
                    .map_err(|e| err_at(e, span))?;
                json_output(res, raw, span)
            }
            Kind::McpResources => {
                let target = build_mcp_target(args)?;
                let res = pool
                    .block_on(pool.mcp_list_resources(&target))
                    .map_err(|e| err_at(e.to_string(), span))?;
                json_output(res, raw, span)
            }
            Kind::McpResourceTemplates => {
                let target = build_mcp_target(args)?;
                let res = pool
                    .block_on(pool.mcp_list_resource_templates(&target))
                    .map_err(|e| err_at(e.to_string(), span))?;
                json_output(res, raw, span)
            }
            Kind::McpReadResource => {
                let target = build_mcp_target(args)?;
                let uri = req_flag_str(args, "uri")?;
                if raw {
                    let text = pool
                        .block_on(pool.mcp_read_resource_raw(&target, &uri))
                        .map_err(|e| err_at(e.to_string(), span))?;
                    return Ok(PipelineData::value(Value::string(text, span), None));
                }
                let res = pool
                    .block_on(pool.mcp_read_resource(&target, &uri))
                    .map_err(|e| err_at(e.to_string(), span))?;
                json_output(res, false, span)
            }
            Kind::McpPrompts => {
                let target = build_mcp_target(args)?;
                let res = pool
                    .block_on(pool.mcp_list_prompts(&target))
                    .map_err(|e| err_at(e.to_string(), span))?;
                json_output(res, raw, span)
            }
            Kind::McpPrompt => {
                let target = build_mcp_target(args)?;
                let name = req_flag_str(args, "name")?;
                let prompt_args = input_to_json(input, span)?;
                let res = pool
                    .block_on(pool.mcp_get_prompt(&target, &name, prompt_args))
                    .map_err(|e| err_at(e.to_string(), span))?;
                json_output(res, raw, span)
            }
            Kind::McpComplete => {
                let target = build_mcp_target(args)?;
                let ref_kind = req_flag_str(args, "ref-kind")?;
                let ref_name = req_flag_str(args, "ref-name")?;
                let arg_name = req_flag_str(args, "arg-name")?;
                let prefix = args.get_flag::<String>("prefix")?.unwrap_or_default();
                let vals = pool
                    .block_on(pool.mcp_complete(&target, &ref_kind, &ref_name, &arg_name, &prefix))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(
                    Value::list(
                        vals.into_iter().map(|s| Value::string(s, span)).collect(),
                        span,
                    ),
                    None,
                ))
            }
            Kind::McpSessions => {
                let list = pool
                    .block_on(pool.mcp_sessions())
                    .map_err(|e| err_at(e.to_string(), span))?;
                let j = serde_json::to_value(list).map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(j, span), None))
            }
            Kind::McpClose => {
                let filter = args.get_flag::<String>("filter")?;
                let n = pool
                    .block_on(pool.mcp_close(filter.as_deref()))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(Value::int(n as i64, span), None))
            }
            Kind::ProtoEncode => {
                let cwd = PathBuf::from(cx.cwd()?);
                let desc = cwd.join(req_flag_str(args, "descriptor")?);
                let message = req_flag_str(args, "message")?;
                let json = input_to_json(input, span)?;
                let bytes = pool
                    .proto
                    .encode_json(&desc, &message, &json)
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(Value::binary(bytes, span), None))
            }
            Kind::ProtoDecode => {
                let cwd = PathBuf::from(cx.cwd()?);
                let desc = cwd.join(req_flag_str(args, "descriptor")?);
                let message = req_flag_str(args, "message")?;
                let bytes = input_to_bytes(input, span)?;
                let val = pool
                    .proto
                    .decode_bytes(&desc, &message, &bytes)
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(val, span), None))
            }
            Kind::GrpcCall => {
                let cwd = PathBuf::from(cx.cwd()?);
                let endpoint = req_flag_str(args, "endpoint")?;
                let service = req_flag_str(args, "service")?;
                let method = req_flag_str(args, "method")?;
                let headers = parse_headers_json(args)?;
                let reflect = args.has_flag("reflect");
                let envelope = args.has_flag("envelope");
                let desc_path = if reflect {
                    None
                } else {
                    args.get_flag::<String>("descriptor")?.map(|p| cwd.join(p))
                };
                let payload = input_to_json(input, span)?;
                if !envelope {
                    let stream = pool
                        .block_on(pool.grpc.call_stream(
                            &endpoint,
                            desc_path.as_deref(),
                            &service,
                            &method,
                            payload,
                            &headers,
                        ))
                        .map_err(|e| err_at(e.to_string(), span))?;
                    return match stream {
                        GrpcCallStream::Unary(v) => json_output(v, raw, span),
                        GrpcCallStream::Stream(rx) if raw => Ok(jsonl_byte_stream(rx, span)),
                        GrpcCallStream::Stream(mut rx) => {
                            let iter = std::iter::from_fn(move || {
                                rx.blocking_recv().map(|item| match item {
                                    Ok(v) => value::from_json(v, span),
                                    Err(e) => {
                                        Value::error(err_at(e.to_string(), span).into(), span)
                                    }
                                })
                            });
                            Ok(PipelineData::list_stream(
                                ListStream::new(iter, span, Signals::empty()),
                                None,
                            ))
                        }
                    };
                }
                let outcome = pool.block_on(pool.grpc.call(
                    &endpoint,
                    desc_path.as_deref(),
                    &service,
                    &method,
                    payload,
                    &headers,
                ));
                let val = grpc_call_envelope(outcome).map_err(|e| err_at(e, span))?;
                json_output(val, raw, span)
            }
            Kind::GrpcServices => {
                let cwd = PathBuf::from(cx.cwd()?);
                let endpoint = args.get_flag::<String>("endpoint")?;
                let desc_path = args.get_flag::<String>("descriptor")?.map(|p| cwd.join(p));
                let headers = parse_headers_json(args)?;
                let services = pool
                    .block_on(pool.grpc.list_services(
                        endpoint.as_deref(),
                        desc_path.as_deref(),
                        &headers,
                    ))
                    .map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(
                    Value::list(
                        services
                            .into_iter()
                            .map(|s| Value::string(s, span))
                            .collect(),
                        span,
                    ),
                    None,
                ))
            }
        }
    }
}
