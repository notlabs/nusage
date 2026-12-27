//! Unified `nus extract` subcommands delegating to the five workspace spec extractors.
//!
//! Each subcommand reuses the owning extractor crate's [`usage_rs::Args`] definition and execution entrypoint directly so `nus extract <kind>` and the standalone `<kind>-usage` binary never drift.

use usage_rs::{Args, Run, Subcommands};

/// Turn an API definition or a live endpoint into a usage spec, mapping and schemas
#[derive(Args)]
pub struct Extract {
    #[usage(subcommand)]
    pub command: ExtractCommands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum ExtractCommands {
    Openapi(openapi_usage::CliArgs),
    Graphql(graphql_usage::CliArgs),
    Openrpc(openrpc_usage::CliArgs),
    Mcp(mcp_usage::CliArgs),
    Proto(proto_usage::CliArgs),
}

impl Run for Extract {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        self.command.run()
    }
}
