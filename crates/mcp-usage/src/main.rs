use std::process::ExitCode;

use usage_rs::{Cli, Run};

/// Introspect a live MCP server (stdio, Streamable HTTP, or WebMCP over CDP) or read a snapshot JSON and write a canonical Usage spec, `.mcp.kdl` wire mapping, capability/effect overlay, and schemas.
#[derive(Cli)]
#[usage(bin = "mcp-usage", version)]
struct McpUsage {
    #[usage(flatten)]
    args: mcp_usage::CliArgs,
}

fn main() -> ExitCode {
    match McpUsage::parse().args.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("mcp-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}
