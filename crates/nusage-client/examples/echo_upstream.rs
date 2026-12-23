//! Upstream servers with no work of their own, so `mise run bench:warm-latency` times only what `nus` and its bridges add.
//!
//! `echo_upstream mcp` serves MCP on stdio, `rpc` answers newline-delimited JSON-RPC on stdio, `ws` prints the `ws://` URL it echoes on, and `descriptor` prints a compiled `FileDescriptorSet`.

use std::io::Write as _;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    field_descriptor_proto,
};
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, ResourceContents, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer, ServiceExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// Rows of the JSON document each resource holds: about 1.4 KB, and about 850 KB.
const SMALL_ROWS: usize = 12;
const LARGE_ROWS: usize = 7_500;

/// JSON text, as servers put it inside `contents[0].text`: every quote in it is escaped again on the wire.
fn document(rows: usize) -> String {
    let rows: Vec<Value> = (0..rows)
        .map(|n| {
            json!({
                "name": format!("task-{n}"),
                "description": "Check what the task \"declares\"\nand run it",
                "depends": ["build", "lint"],
            })
        })
        .collect();
    Value::Array(rows).to_string()
}

#[derive(Clone)]
struct EchoMcp {
    small: String,
    large: String,
}

impl ServerHandler for EchoMcp {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::default();
        capabilities.tools = Some(Default::default());
        capabilities.resources = Some(Default::default());
        let mut info = ServerConfig::default();
        info.capabilities = capabilities;
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = Arc::new(serde_json::Map::from_iter([(
            "type".to_owned(),
            json!("object"),
        )]));
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "echo",
            "Return the arguments",
            schema,
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        Ok(CallToolResponse::from(CallToolResult::success(vec![
            ContentBlock::text(arguments.to_string()),
        ])))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let text = match request.uri.as_str() {
            "echo://small" => &self.small,
            "echo://large" => &self.large,
            other => {
                return Err(ErrorData::resource_not_found(
                    format!("no resource `{other}`"),
                    None,
                ));
            }
        };
        Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
            ResourceContents::text(text.clone(), request.uri),
        ])))
    }
}

async fn serve_rpc() -> Result<(), Box<dyn std::error::Error>> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        let request: Value = serde_json::from_str(&line)?;
        if let Some(id) = request.get("id") {
            let answer = json!({ "jsonrpc": "2.0", "id": id, "result": request.get("params") });
            stdout.write_all(format!("{answer}\n").as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

async fn serve_ws() -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    println!("ws://{}", listener.local_addr()?);
    std::io::stdout().flush()?;
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(message)) = socket.next().await {
                if (message.is_text() || message.is_binary()) && socket.send(message).await.is_err()
                {
                    return;
                }
            }
        });
    }
}

fn descriptor() -> Vec<u8> {
    let field = |name: &str, number, kind: field_descriptor_proto::Type| FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        r#type: Some(kind as i32),
        label: Some(field_descriptor_proto::Label::Optional as i32),
        ..Default::default()
    };
    FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("echo.proto".into()),
            package: Some("echo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Ping".into()),
                field: vec![
                    field("text", 1, field_descriptor_proto::Type::String),
                    field("count", 2, field_descriptor_proto::Type::Int32),
                ],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("mcp") => {
            let server = EchoMcp {
                small: document(SMALL_ROWS),
                large: document(LARGE_ROWS),
            };
            server
                .serve((tokio::io::stdin(), tokio::io::stdout()))
                .await?
                .waiting()
                .await?;
            Ok(())
        }
        Some("rpc") => serve_rpc().await,
        Some("ws") => serve_ws().await,
        Some("descriptor") => Ok(std::io::stdout().write_all(&descriptor())?),
        other => Err(format!("expected mcp, rpc, ws or descriptor, got {other:?}").into()),
    }
}
