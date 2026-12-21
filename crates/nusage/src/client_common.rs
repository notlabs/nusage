//! Shared target parsing, header loading, envelope shaping, JSON formatting, and dynamic MCP dispatch helpers shared between the CLI (`cli_clients.rs`) and `nu_plugin_nus` (`commands/clients.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nusage_client::ClientPool;
use nusage_client::bridge::KdlRenderer;
use nusage_client::grpc::GrpcOutput;
use nusage_client::jsonrpc::{Framing, Target as RpcTarget, is_cdp_ws_url};
use nusage_client::mcp::{Introspected, McpTarget};
use nusage_client::ws::WsKey;
use serde_json::{Map, Value};
use usage::parse::{ParseOutput, ParseValue, Parser};

pub(crate) fn parse_args_json(raw: Option<&str>) -> Result<Vec<String>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid --args-json: {e}")),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn parse_headers_json(raw: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => serde_json::from_str(s).map_err(|e| format!("invalid --headers-json: {e}")),
        None => Ok(BTreeMap::new()),
    }
}

/// Load bridge upstream headers from `--headers-file` (verified private and unlinked immediately after reading so credentials do not linger on disk) and optional `--headers-json` (merged on top).
pub(crate) fn load_bridge_headers(
    headers_file: Option<&Path>,
    headers_json: Option<&str>,
) -> Result<BTreeMap<String, String>, String> {
    let mut headers = BTreeMap::new();
    if let Some(path) = headers_file {
        let raw = nusage_client::bridge::read_and_unlink_headers_file(path)
            .map_err(|e| format!("read --headers-file `{}`: {e}", path.display()))?;
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let file_headers: BTreeMap<String, String> = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid --headers-file `{}`: {e}", path.display()))?;
            headers.extend(file_headers);
        }
    }
    if let Some(json_str) = headers_json {
        headers.extend(parse_headers_json(Some(json_str))?);
    }
    Ok(headers)
}

pub(crate) fn build_rpc_target_with_headers(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    framing: Option<&str>,
    headers: BTreeMap<String, String>,
    no_jsonrpc: bool,
) -> Result<RpcTarget, String> {
    let args = parse_args_json(args_json)?;
    match transport {
        "http" => Ok(RpcTarget::Http {
            url: target.to_string(),
            headers,
        }),
        "stdio" => Ok(RpcTarget::Stdio {
            command: target.to_string(),
            args,
            framing: Framing::parse(framing.unwrap_or("ndjson")).map_err(|e| e.to_string())?,
        }),
        "ws" | "websocket" => Ok(RpcTarget::Ws {
            omit_jsonrpc: no_jsonrpc || is_cdp_ws_url(target),
            url: target.to_string(),
            headers,
        }),
        other => Err(format!(
            "unsupported RPC transport `{other}` (expected http, stdio, or ws)"
        )),
    }
}

pub(crate) fn build_rpc_target(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    framing: Option<&str>,
    headers_json: Option<&str>,
    no_jsonrpc: bool,
) -> Result<RpcTarget, String> {
    let headers = parse_headers_json(headers_json)?;
    build_rpc_target_with_headers(transport, target, args_json, framing, headers, no_jsonrpc)
}

pub(crate) fn build_mcp_target_with_headers(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    headers: BTreeMap<String, String>,
    session_id: Option<&str>,
) -> Result<McpTarget, String> {
    let args = parse_args_json(args_json)?;
    match transport {
        "stdio" => Ok(McpTarget::Stdio {
            command: target.to_string(),
            args,
        }),
        "http" | "streamable-http" => Ok(McpTarget::Http {
            url: target.to_string(),
            headers,
        }),
        "webmcp" | "cdp" => Ok(McpTarget::WebMcp {
            cdp_url: target.to_string(),
            headers,
            session_id: session_id.map(ToOwned::to_owned),
        }),
        other => Err(format!(
            "unsupported MCP transport `{other}` (expected stdio, http, or webmcp)"
        )),
    }
}

pub(crate) fn build_mcp_target(
    transport: &str,
    target: &str,
    args_json: Option<&str>,
    headers_json: Option<&str>,
    session_id: Option<&str>,
) -> Result<McpTarget, String> {
    let headers = parse_headers_json(headers_json)?;
    build_mcp_target_with_headers(transport, target, args_json, headers, session_id)
}

pub(crate) fn build_ws_key(url: String, headers_json: Option<&str>) -> Result<WsKey, String> {
    let headers = parse_headers_json(headers_json)?;
    Ok(WsKey { url, headers })
}

pub(crate) fn clamp_events_after(after: Option<i64>) -> u64 {
    after.unwrap_or(0).max(0) as u64
}

pub(crate) fn clamp_events_limit(limit: Option<i64>) -> usize {
    limit.unwrap_or(200).clamp(1, 2048) as usize
}

pub(crate) fn clamp_wait_after(after: Option<i64>) -> Option<u64> {
    after.map(|n| n.max(0) as u64)
}

pub(crate) fn clamp_wait_timeout(timeout_ms: Option<i64>) -> Duration {
    Duration::from_millis(timeout_ms.unwrap_or(30_000).max(1) as u64)
}

pub(crate) fn clamp_ws_count(count: Option<i64>) -> usize {
    count.unwrap_or(1).max(1) as usize
}

pub(crate) fn clamp_ws_timeout(timeout_ms: Option<i64>) -> Option<u64> {
    timeout_ms.map(|ms| ms.max(0) as u64)
}

/// Convert a JSON-RPC call outcome into either the raw result value or a structured `{ok, result|error}` envelope.
pub(crate) fn rpc_call_value(
    outcome: Result<Value, nusage_client::Error>,
    envelope: bool,
) -> Result<Value, String> {
    match outcome {
        Ok(result) if envelope => Ok(serde_json::json!({ "ok": true, "result": result })),
        Ok(result) => Ok(result),
        Err(nusage_client::Error::Rpc {
            code,
            message,
            data,
        }) if envelope => Ok(serde_json::json!({
            "ok": false,
            "error": { "code": code, "message": message, "data": data },
        })),
        Err(err) => Err(err.to_string()),
    }
}

/// Convert an MCP tool call outcome into either the raw result value or a structured `{ok, result|error}` envelope.
pub(crate) fn mcp_call_value(
    outcome: Result<Value, nusage_client::Error>,
    envelope: bool,
) -> Result<Value, String> {
    match outcome {
        Ok(result) if envelope => Ok(serde_json::json!({ "ok": true, "result": result })),
        Ok(result) => Ok(result),
        Err(nusage_client::Error::McpTool {
            message,
            content,
            structured_content,
        }) if envelope => {
            let mut err_obj = serde_json::json!({
                "kind": "tool",
                "message": message,
                "content": *content,
            });
            if let Some(sc) = structured_content {
                err_obj["structuredContent"] = *sc;
            }
            Ok(serde_json::json!({
                "ok": false,
                "error": err_obj,
            }))
        }
        Err(nusage_client::Error::Rpc {
            code,
            message,
            data,
        }) if envelope => Ok(serde_json::json!({
            "ok": false,
            "error": { "kind": "rpc", "code": code, "message": message, "data": data },
        })),
        Err(err) => Err(err.to_string()),
    }
}

/// Convert a gRPC call outcome into a structured `{ok, result|error}` envelope.
pub(crate) fn grpc_call_envelope(
    outcome: Result<GrpcOutput, nusage_client::Error>,
) -> Result<Value, String> {
    match outcome {
        Ok(GrpcOutput::Unary(v)) => Ok(serde_json::json!({ "ok": true, "result": v })),
        Ok(GrpcOutput::Stream(items)) => Ok(serde_json::json!({ "ok": true, "result": items })),
        Err(nusage_client::Error::GrpcStatus {
            status,
            message,
            details,
        }) => {
            let mut err_obj = serde_json::json!({
                "status": status,
                "message": message,
            });
            if !details.is_empty() {
                err_obj["details"] = Value::Array(details);
            }
            Ok(serde_json::json!({
                "ok": false,
                "error": err_obj,
            }))
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Format JSON for CLI stdout: compact single-line JSON when `--raw` is set, pretty-printed otherwise.
pub(crate) fn format_cli_json<T: serde::Serialize>(val: &T, raw: bool) -> Result<String, String> {
    if raw {
        serde_json::to_string(val).map_err(|e| e.to_string())
    } else {
        serde_json::to_string_pretty(val).map_err(|e| e.to_string())
    }
}

/// Format a non-envelope gRPC output for CLI stdout (`--raw` emits compact JSON or JSONL lines; default emits pretty-printed JSON).
pub(crate) fn format_cli_grpc_output(out: &GrpcOutput, raw: bool) -> Result<String, String> {
    match out {
        GrpcOutput::Unary(v) => format_cli_json(v, raw),
        GrpcOutput::Stream(items) => {
            if raw {
                items
                    .iter()
                    .map(|item| serde_json::to_string(item).map_err(|e| e.to_string()))
                    .collect::<Result<Vec<_>, _>>()
                    .map(|lines| lines.join("\n"))
            } else {
                serde_json::to_string_pretty(items).map_err(|e| e.to_string())
            }
        }
    }
}

/// Build the callback that projects an introspected MCP catalog into self-contained `mount` KDL.
pub(crate) fn mcp_mount_renderer(name: Option<String>) -> KdlRenderer {
    Arc::new(move |intro: &Introspected| {
        let catalog = mcp_usage::Catalog {
            tools: intro.tools.clone(),
            resources: intro.resources.clone(),
            resource_templates: intro.resource_templates.clone(),
            prompts: intro.prompts.clone(),
        };
        let options = mcp_usage::Options {
            name: name.clone(),
            mount: true,
            ..Default::default()
        };
        mcp_usage::transform(&catalog, &options)
            .map(|t| t.spec)
            .unwrap_or_default()
    })
}

/// Dynamically dispatch an MCP tool/resource/prompt invocation parsed against the server's live mounted Usage spec, using the bridge's cached `/catalog` when available and supporting both JSON-parsed `--<param> <json>` flags and piped stdin JSON object bodies.
pub(crate) fn mcp_exec_dispatch(
    pool: &ClientPool,
    target: &McpTarget,
    argv: &[String],
    stdin_body: Value,
) -> Result<Value, String> {
    let Some(first) = argv.first() else {
        return Err("missing MCP tool or subcommand name (e.g. `-- <tool> [flags...]`)".into());
    };
    if first == "resources" {
        return match argv.get(1).map(String::as_str) {
            Some("list") | None => pool
                .block_on(pool.mcp_list_resources(target))
                .map_err(|e| e.to_string()),
            Some("templates") => pool
                .block_on(pool.mcp_list_resource_templates(target))
                .map_err(|e| e.to_string()),
            Some("read") => {
                let uri = argv
                    .get(2)
                    .ok_or_else(|| "missing resource URI for `resources read <uri>`".to_string())?;
                pool.block_on(pool.mcp_read_resource(target, uri))
                    .map_err(|e| e.to_string())
            }
            Some(other) => Err(format!(
                "unknown resources subcommand `{other}` (expected `list`, `templates`, or `read`)"
            )),
        };
    }

    if first == "prompts" && matches!(argv.get(1).map(String::as_str), Some("list") | None) {
        return pool
            .block_on(pool.mcp_list_prompts(target))
            .map_err(|e| e.to_string());
    }

    let base_body = match stdin_body {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => return Err("stdin body for `nus mcp exec` must be a JSON object".into()),
    };

    let intro = pool
        .block_on(pool.mcp_catalog(target))
        .map_err(|e| e.to_string())?;

    if first == "prompts" {
        let prompt_cli = argv
            .get(1)
            .map(String::as_str)
            .expect("checked prompts subcommand above");
        let prompt = intro
            .prompts
            .iter()
            .find(|p| p.name == prompt_cli || mcp_usage::kebab_case(&p.name) == prompt_cli)
            .ok_or_else(|| format!("unknown MCP prompt `{prompt_cli}`"))?;
        let mut prompt_for_parse = prompt.clone();
        if !base_body.is_empty()
            && let Some(ref mut args) = prompt_for_parse.arguments
        {
            for arg in args.iter_mut() {
                if base_body.contains_key(&arg.name) {
                    arg.required = Some(false);
                }
            }
        }
        let catalog = mcp_usage::Catalog {
            prompts: vec![prompt_for_parse],
            ..Default::default()
        };
        let kdl = mcp_usage::transform(
            &catalog,
            &mcp_usage::Options {
                mount: true,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?
        .spec;
        let mut normalized_argv = argv.to_vec();
        normalized_argv[1] = mcp_usage::kebab_case(&prompt.name);
        let parsed = parse_mounted_argv(&kdl, &normalized_argv)?;
        let mut args_obj = base_body;
        for arg in prompt.arguments.as_deref().unwrap_or_default() {
            let flag_name = mcp_usage::kebab_case(&arg.name);
            if let Some(val) = find_parsed_flag(&parsed, &flag_name) {
                args_obj.insert(arg.name.clone(), parse_value_to_string_json(val));
            }
        }
        return pool
            .block_on(pool.mcp_get_prompt(target, &prompt.name, Value::Object(args_obj)))
            .map_err(|e| e.to_string());
    }

    let tool = resolve_mounted_tool(&intro.tools, first)?;

    let args_obj = bind_mounted_tool_args(tool, argv, base_body)?;

    pool.block_on(pool.mcp_call_tool(target, tool.name.as_ref(), Value::Object(args_obj)))
        .map_err(|e| e.to_string())
}

fn resolve_mounted_tool<'a>(
    tools: &'a [nusage_client::mcp::Tool],
    name: &str,
) -> Result<&'a nusage_client::mcp::Tool, String> {
    let named = mcp_usage::tool_command_names(tools);
    named
        .iter()
        .find(|(cmd_name, _)| cmd_name == name)
        .or_else(|| named.iter().find(|(_, tool)| tool.name.as_ref() == name))
        .map(|(_, tool)| *tool)
        .ok_or_else(|| {
            let names: Vec<&str> = named
                .iter()
                .map(|(cmd_name, _)| cmd_name.as_str())
                .collect();
            format!(
                "unknown MCP tool `{name}` (available: {})",
                names.join(", ")
            )
        })
}

fn relax_supplied_required(schema: &mut Value, supplied: &Map<String, Value>, depth: usize) {
    if depth >= 16 {
        return;
    }
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(req)) = obj.get_mut("required") {
        req.retain(|item| {
            item.as_str()
                .is_none_or(|name| !supplied.contains_key(name))
        });
    }
    if let Some(Value::Array(all_of)) = obj.get_mut("allOf") {
        for branch in all_of {
            relax_supplied_required(branch, supplied, depth + 1);
        }
    }
    for defs_key in ["$defs", "definitions"] {
        if let Some(Value::Object(defs)) = obj.get_mut(defs_key) {
            for def in defs.values_mut() {
                relax_supplied_required(def, supplied, depth + 1);
            }
        }
    }
}

fn bind_mounted_tool_args(
    tool: &nusage_client::mcp::Tool,
    argv: &[String],
    base_body: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    // If a piped JSON object already supplies required fields, relax those keys in the
    // temporary mount spec used to parse CLI flags so callers can supply complex parameters
    // either via `--<param> <json>` flags or via stdin JSON body (or a combination).
    let mut tool_for_parse = tool.clone();
    if !base_body.is_empty() {
        let mut schema_val = Value::Object(tool.input_schema.as_ref().clone());
        relax_supplied_required(&mut schema_val, &base_body, 0);
        if let Value::Object(schema_map) = schema_val {
            tool_for_parse.input_schema = Arc::new(schema_map);
        }
    }

    let catalog = mcp_usage::Catalog {
        tools: vec![tool_for_parse],
        ..Default::default()
    };
    let kdl = mcp_usage::transform(
        &catalog,
        &mcp_usage::Options {
            mount: true,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?
    .spec;

    let mut normalized_argv = argv.to_vec();
    normalized_argv[0] = mcp_usage::kebab_case(tool.name.as_ref());
    let parsed = parse_mounted_argv(&kdl, &normalized_argv)?;

    let mut args_obj = base_body;
    let root_schema = Value::Object(tool.input_schema.as_ref().clone());
    let (ordered, _) = mcp_usage::collect_tool_properties(&root_schema, &root_schema);
    let mut used_flags = BTreeSet::new();
    for (prop_name, prop_schema) in ordered {
        let flag_name =
            nusage_spec::emit::unique_name(mcp_usage::kebab_case(prop_name), &mut used_flags);
        if let Some(val) = find_parsed_flag(&parsed, &flag_name) {
            args_obj.insert(
                prop_name.to_string(),
                coerce_parse_value_with_root(val, prop_schema, &root_schema)?,
            );
        }
    }
    Ok(args_obj)
}

fn parse_mounted_argv(mount_kdl: &str, argv: &[String]) -> Result<ParseOutput, String> {
    let spec_text = format!("bin \"mcp\"\n{mount_kdl}");
    let spec: usage::Spec = spec_text
        .parse()
        .map_err(|e| format!("invalid mounted MCP spec: {e}"))?;
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push("mcp".to_string());
    full.extend(argv.iter().cloned());
    Parser::new(&spec)
        .without_running_commands()
        .parse(&full)
        .map_err(|e| e.to_string())
}

fn find_parsed_flag<'a>(parsed: &'a ParseOutput, flag_name: &str) -> Option<&'a ParseValue> {
    parsed
        .flags
        .iter()
        .find(|(f, _)| f.name == flag_name || f.long.iter().any(|l| l == flag_name))
        .map(|(_, v)| v)
}

fn parse_value_to_string_json(val: &ParseValue) -> Value {
    match val {
        ParseValue::String(s) => Value::String(s.clone()),
        ParseValue::MultiString(v) => Value::String(v.join(",")),
        ParseValue::Bool(b) => Value::String(b.to_string()),
        ParseValue::MultiBool(v) => Value::String(v.len().to_string()),
    }
}

fn resolve_json_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    let rest = pointer.strip_prefix('#')?;
    if rest.is_empty() {
        return Some(root);
    }
    let rest = rest.strip_prefix('/')?;
    let mut cur = root;
    for raw_seg in rest.split('/') {
        let seg = raw_seg.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(map) => map.get(&seg)?,
            Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn resolve_schema_ref<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
    if depth >= 16 {
        return schema;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_json_pointer(root, reference)
    {
        return resolve_schema_ref(target, root, depth + 1);
    }
    schema
}

fn schema_is_null_branch(schema: &Value, root: &Value, depth: usize) -> bool {
    let resolved = resolve_schema_ref(schema, root, depth);
    matches!(resolved.get("type"), Some(Value::String(s)) if s == "null")
        || matches!(resolved.get("const"), Some(Value::Null))
}

fn schema_primary_type_with_root<'a>(
    schema: &'a Value,
    root: &'a Value,
    depth: usize,
) -> Option<&'a str> {
    if depth >= 16 {
        return None;
    }
    let resolved = resolve_schema_ref(schema, root, depth);
    match resolved.get("type") {
        Some(Value::String(s)) => return Some(s.as_str()),
        Some(Value::Array(arr)) => {
            if let Some(t) = arr.iter().filter_map(Value::as_str).find(|t| *t != "null") {
                return Some(t);
            }
        }
        _ => {}
    }
    if resolved.get("properties").is_some() {
        return Some("object");
    }
    if resolved.get("items").is_some() {
        return Some("array");
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1)
                    && let Some(t) = schema_primary_type_with_root(branch, root, depth + 1)
                {
                    return Some(t);
                }
            }
        }
    }
    None
}

fn schema_allows_null_with_root(schema: &Value, root: &Value, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    let resolved = resolve_schema_ref(schema, root, depth);
    match resolved.get("type") {
        Some(Value::String(s)) if s == "null" => return true,
        Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
        _ => {}
    }
    for kw in ["anyOf", "oneOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array)
            && branches
                .iter()
                .any(|b| schema_allows_null_with_root(b, root, depth + 1))
        {
            return true;
        }
    }
    false
}

fn schema_items_with_root<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
    if depth >= 16 {
        return &Value::Null;
    }
    let resolved = resolve_schema_ref(schema, root, depth);
    if let Some(items) = resolved.get("items") {
        return resolve_schema_ref(items, root, depth + 1);
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1) {
                    let found = schema_items_with_root(branch, root, depth + 1);
                    if !found.is_null() {
                        return found;
                    }
                }
            }
        }
    }
    &Value::Null
}

#[cfg(test)]
pub(crate) fn coerce_parse_value(val: &ParseValue, schema: &Value) -> Result<Value, String> {
    coerce_parse_value_with_root(val, schema, schema)
}

pub(crate) fn coerce_parse_value_with_root(
    val: &ParseValue,
    schema: &Value,
    root: &Value,
) -> Result<Value, String> {
    let ty = schema_primary_type_with_root(schema, root, 0);
    match val {
        ParseValue::Bool(b) => Ok(Value::Bool(*b)),
        ParseValue::MultiBool(v) => Ok(Value::from(v.len() as i64)),
        ParseValue::MultiString(items) => {
            let item_schema = schema_items_with_root(schema, root, 0);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(coerce_item(item, item_schema, root)?);
            }
            Ok(Value::Array(out))
        }
        ParseValue::String(text) => {
            if text.trim() == "null" && schema_allows_null_with_root(schema, root, 0) {
                return Ok(Value::Null);
            }
            match ty {
                Some("array") => {
                    let item_schema = schema_items_with_root(schema, root, 0);
                    let complex_items = matches!(
                        schema_primary_type_with_root(item_schema, root, 0),
                        Some("object" | "array")
                    );
                    if complex_items {
                        match serde_json::from_str::<Value>(text) {
                            Ok(Value::Array(arr)) => Ok(Value::Array(arr)),
                            Ok(other) => Err(format!("expected JSON array, got `{other}`")),
                            Err(e) => Err(format!("expected JSON array, got `{text}`: {e}")),
                        }
                    } else if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text) {
                        Ok(Value::Array(arr))
                    } else {
                        Ok(Value::Array(vec![coerce_scalar(text, item_schema, root)?]))
                    }
                }
                Some("object") => match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(map)) => Ok(Value::Object(map)),
                    Ok(other) => Err(format!("expected JSON object, got `{other}`")),
                    Err(e) => Err(format!("expected JSON object, got `{text}`: {e}")),
                },
                _ => coerce_scalar(text, schema, root),
            }
        }
    }
}

fn coerce_item(text: &str, schema: &Value, root: &Value) -> Result<Value, String> {
    match schema_primary_type_with_root(schema, root, 0) {
        Some("object") => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => Ok(Value::Object(map)),
            Ok(other) => Err(format!("expected JSON object, got `{other}`")),
            Err(e) => Err(format!("expected JSON object, got `{text}`: {e}")),
        },
        Some("array") => match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(arr)) => Ok(Value::Array(arr)),
            Ok(other) => Err(format!("expected JSON array, got `{other}`")),
            Err(e) => Err(format!("expected JSON array, got `{text}`: {e}")),
        },
        _ => coerce_scalar(text, schema, root),
    }
}

fn coerce_scalar(text: &str, schema: &Value, root: &Value) -> Result<Value, String> {
    match schema_primary_type_with_root(schema, root, 0) {
        Some("integer") => text
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("expected integer, got `{text}`")),
        Some("number") => text
            .parse::<f64>()
            .map(Value::from)
            .map_err(|_| format!("expected number, got `{text}`")),
        Some("boolean") => text
            .parse::<bool>()
            .map(Value::Bool)
            .map_err(|_| format!("expected boolean, got `{text}`")),
        _ => Ok(Value::String(text.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn load_bridge_headers_reads_and_unlinks_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = std::env::temp_dir().join(format!("nusage-hdr-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("headers.json");
        std::fs::write(&file, r#"{"Authorization":"Bearer secret","X-A":"1"}"#).unwrap();

        // Non-private mode (0644) must fail closed.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_bridge_headers(Some(&file), None).unwrap_err();
        assert!(err.contains("non-private mode"), "{err}");
        assert!(file.exists(), "rejected 0644 file must not be unlinked");

        // Tighten to 0600, then verify symlinked headers file is rejected without deleting target.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("headers-link.json");
        let _ = std::fs::remove_file(&link);
        symlink(&file, &link).unwrap();
        let sym_err = load_bridge_headers(Some(&link), None).unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");
        assert!(file.exists(), "symlink target must not be deleted");
        let _ = std::fs::remove_file(&link);

        // A 0600 FIFO without a writer must fail immediately without blocking.
        let fifo = dir.join("headers.fifo");
        let _ = std::fs::remove_file(&fifo);
        let mkfifo_status = std::process::Command::new("mkfifo")
            .args(["-m", "0600"])
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(mkfifo_status.success(), "mkfifo failed");
        std::fs::set_permissions(&fifo, std::fs::Permissions::from_mode(0o600)).unwrap();
        let started = std::time::Instant::now();
        let fifo_err = load_bridge_headers(Some(&fifo), None).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO rejection must not block, took {:?}",
            started.elapsed()
        );
        assert!(fifo_err.contains("non-regular file"), "{fifo_err}");
        assert!(fifo.exists(), "rejected FIFO must not be unlinked");
        let _ = std::fs::remove_file(&fifo);

        let headers = load_bridge_headers(Some(&file), Some(r#"{"X-B":"2"}"#)).unwrap();
        assert!(!file.exists(), "headers file must be unlinked after read");
        assert_eq!(
            headers.get("Authorization").map(String::as_str),
            Some("Bearer secret")
        );
        assert_eq!(headers.get("X-A").map(String::as_str), Some("1"));
        assert_eq!(headers.get("X-B").map(String::as_str), Some("2"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(unix))]
    #[test]
    fn load_bridge_headers_fails_closed_with_unsupported_on_non_unix() {
        let dir = std::env::temp_dir().join(format!("nusage-hdr-nonunix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("headers.json");
        std::fs::write(&file, r#"{"Authorization":"Bearer secret"}"#).unwrap();

        let raw_err = nusage_client::bridge::read_and_unlink_headers_file(&file).unwrap_err();
        assert!(
            matches!(
                raw_err,
                nusage_client::Error::Io(ref io) if io.kind() == std::io::ErrorKind::Unsupported
            ),
            "expected Unsupported error, got: {raw_err:?}"
        );
        let err = load_bridge_headers(Some(&file), None).unwrap_err();
        assert!(
            err.contains("without OS-enforced private owner/ACL verification"),
            "{err}"
        );
        assert!(file.exists(), "rejected non-Unix file must not be unlinked");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coerce_parse_value_handles_complex_objects_arrays_and_nullables() {
        let obj_schema =
            json!({ "type": ["object", "null"], "properties": { "a": { "type": "integer" } } });
        assert_eq!(
            coerce_parse_value(&ParseValue::String(r#"{"a":1}"#.into()), &obj_schema).unwrap(),
            json!({ "a": 1 })
        );
        assert_eq!(
            coerce_parse_value(&ParseValue::String("null".into()), &obj_schema).unwrap(),
            Value::Null
        );
        assert!(coerce_parse_value(&ParseValue::String("[1,2]".into()), &obj_schema).is_err());

        let arr_obj_schema = json!({
            "type": "array",
            "items": { "type": "object", "properties": { "id": { "type": "integer" } } }
        });
        assert_eq!(
            coerce_parse_value(
                &ParseValue::String(r#"[{"id":1},{"id":2}]"#.into()),
                &arr_obj_schema
            )
            .unwrap(),
            json!([{ "id": 1 }, { "id": 2 }])
        );
        assert!(
            coerce_parse_value(&ParseValue::String("not-json".into()), &arr_obj_schema).is_err()
        );
    }

    #[test]
    fn bind_mounted_tool_args_resolves_ref_and_allof_properties() {
        let catalog: mcp_usage::Catalog = serde_json::from_value(json!({
            "tools": [{
                "name": "search_docs",
                "description": "Search with $ref and allOf",
                "inputSchema": {
                    "$defs": {
                        "BaseQuery": {
                            "type": "object",
                            "required": ["query"],
                            "properties": {
                                "query": { "type": "string" }
                            }
                        },
                        "PageOpts": {
                            "type": "object",
                            "properties": {
                                "maxResults": { "type": "integer" }
                            }
                        }
                    },
                    "allOf": [
                        { "$ref": "#/$defs/BaseQuery" },
                        { "$ref": "#/$defs/PageOpts" }
                    ]
                }
            }],
            "resources": [],
            "prompts": []
        }))
        .unwrap();
        let tool = &catalog.tools[0];
        let argv = vec![
            "search-docs".to_string(),
            "--query".to_string(),
            "rust".to_string(),
            "--max-results".to_string(),
            "25".to_string(),
        ];
        let bound = bind_mounted_tool_args(tool, &argv, Map::new()).unwrap();
        assert_eq!(bound.get("query"), Some(&json!("rust")));
        assert_eq!(bound.get("maxResults"), Some(&json!(25)));
    }

    #[test]
    fn resolve_mounted_tool_matches_suffixed_collision_names() {
        let catalog: mcp_usage::Catalog = serde_json::from_value(json!({
            "tools": [
                {
                    "name": "foo_bar",
                    "inputSchema": { "type": "object", "properties": {} }
                },
                {
                    "name": "foo-bar",
                    "inputSchema": { "type": "object", "properties": {} }
                }
            ],
            "resources": [],
            "prompts": []
        }))
        .unwrap();

        assert_eq!(
            resolve_mounted_tool(&catalog.tools, "foo-bar")
                .unwrap()
                .name
                .as_ref(),
            "foo_bar"
        );
        assert_eq!(
            resolve_mounted_tool(&catalog.tools, "foo-bar-2")
                .unwrap()
                .name
                .as_ref(),
            "foo-bar"
        );
        assert_eq!(
            resolve_mounted_tool(&catalog.tools, "foo_bar")
                .unwrap()
                .name
                .as_ref(),
            "foo_bar"
        );
        let err = resolve_mounted_tool(&catalog.tools, "missing").unwrap_err();
        assert!(err.contains("foo-bar, foo-bar-2"), "{err}");
    }
}
