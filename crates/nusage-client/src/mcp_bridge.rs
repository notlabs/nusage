//! MCP requests to a `nus bridge`, each one HTTP request.
//!
//! The bridge holds the initialized session with the server, serves Streamable HTTP without sessions, and answers in JSON, so its clients have no handshake to make and nothing to keep between calls.

use reqwest::Method;
use rmcp::model::{ErrorData, ProtocolVersion, ServerCapabilities};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::Error;
use crate::exchange::{BridgePeer, Failure, Fate, exchange};
use crate::mcp::{Introspected, map_mcp_service_error};

#[derive(Serialize)]
struct Message<'a, P> {
    jsonrpc: &'a str,
    id: u32,
    method: &'a str,
    params: &'a P,
}

#[derive(Deserialize)]
struct Answer<T> {
    result: Option<T>,
    error: Option<ErrorData>,
}

/// Send one request and read its result as `T`.
/// Errors call it `label`, such as ``tools/call `search` ``.
///
/// No time limit applies, since a tool may take as long as it needs.
pub(crate) async fn request<T: DeserializeOwned>(
    peer: &BridgePeer<'_>,
    method: &str,
    label: &str,
    params: &impl Serialize,
) -> Result<T, Failure> {
    let failed = |reason: String| Error::Mcp(format!("{label} failed: {reason}"));
    let request = peer
        .request(Method::POST, "/mcp")
        .header("accept", "application/json, text/event-stream")
        // The version a handshake would settle on, which decides the shape of results.
        .header(
            "mcp-protocol-version",
            ProtocolVersion::LATEST_WITH_INITIALIZE.as_str(),
        )
        .json(&Message {
            jsonrpc: "2.0",
            // Each request has an HTTP exchange to itself, so the id tells nothing apart.
            id: 1,
            method,
            params,
        });
    let reply = exchange(request, peer.kind, failed).await?;
    let answer: Result<Answer<T>, _> = serde_json::from_slice(&reply.body);
    match answer {
        Ok(Answer {
            error: Some(error), ..
        }) => Err(reply.failure(map_mcp_service_error(
            label,
            rmcp::ServiceError::McpError(error),
        ))),
        _ if !reply.status.is_success() => {
            Err(reply.failure(failed(format!("HTTP {}: {}", reply.status, reply.text()))))
        }
        Ok(Answer {
            result: Some(result),
            ..
        }) => Ok(result),
        Ok(_) => Err(Failure::received(failed("the answer has no result".into()))),
        Err(error) => Err(Failure::received(failed(error.to_string()))),
    }
}

/// Collect the `field` items of every page of a list method.
pub(crate) async fn list_all(
    peer: &BridgePeer<'_>,
    method: &str,
    field: &str,
) -> Result<Value, Failure> {
    let mut items = Vec::new();
    let mut params = json!({});
    loop {
        let mut page: Map<String, Value> = request(peer, method, method, &params).await?;
        let Some(Value::Array(found)) = page.remove(field) else {
            return Err(Failure::received(Error::Mcp(format!(
                "{method} failed: the answer has no `{field}`"
            ))));
        };
        items.extend(found);
        match page.remove("nextCursor") {
            Some(Value::String(cursor)) => params = json!({ "cursor": cursor }),
            _ => return Ok(Value::Array(items)),
        }
    }
}

async fn list_typed<T: DeserializeOwned>(
    peer: &BridgePeer<'_>,
    method: &str,
    field: &str,
) -> Result<Vec<T>, Failure> {
    let items = list_all(peer, method, field).await?;
    serde_json::from_value(items)
        .map_err(|error| Failure::received(Error::Mcp(format!("{method} failed: {error}"))))
}

/// Put the catalog together from the lists of the server, for a bridge that does not have it ready.
pub(crate) async fn introspect(peer: &BridgePeer<'_>) -> Result<Introspected, Failure> {
    #[derive(Deserialize)]
    struct Server {
        capabilities: ServerCapabilities,
    }
    let client = json!({
        "protocolVersion": ProtocolVersion::LATEST_WITH_INITIALIZE.as_str(),
        "capabilities": {},
        "clientInfo": { "name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION") },
    });
    let has = request::<Server>(peer, "initialize", "initialize", &client)
        .await?
        .capabilities;
    let mut catalog = Introspected::default();
    if has.tools.is_some() {
        catalog.tools = list_typed(peer, "tools/list", "tools").await?;
    }
    if has.resources.is_some() {
        catalog.resources = list_typed(peer, "resources/list", "resources").await?;
        let templates = list_typed(peer, "resources/templates/list", "resourceTemplates").await;
        catalog.resource_templates = match templates {
            // Servers with resources need not have templates.
            Err(failure) if failure.fate == Fate::Received => Vec::new(),
            templates => templates?,
        };
    }
    if has.prompts.is_some() {
        catalog.prompts = list_typed(peer, "prompts/list", "prompts").await?;
    }
    Ok(catalog)
}

/// Read a resource, as a [`Value`] or as the JSON text the bridge sent.
pub(crate) async fn read_resource<T: DeserializeOwned>(
    peer: &BridgePeer<'_>,
    uri: &str,
) -> Result<T, Failure> {
    let label = format!("resources/read `{uri}`");
    request(peer, "resources/read", &label, &json!({ "uri": uri })).await
}
