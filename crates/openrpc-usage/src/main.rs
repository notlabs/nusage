use std::process::ExitCode;

use usage_rs::{Cli, Run};

/// Convert an OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) JSON document into a canonical Usage spec, `.rpc.kdl` mapping, overlays, and JSON Schemas.
#[derive(Cli)]
#[usage(bin = "openrpc-usage", version)]
struct OpenrpcUsage {
    #[usage(flatten)]
    args: openrpc_usage::CliArgs,
}

fn main() -> ExitCode {
    match OpenrpcUsage::parse().args.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("openrpc-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}
