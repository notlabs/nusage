use std::process::ExitCode;

use usage_rs::{Cli, Run};

/// Convert a Protobuf `FileDescriptorSet` (`.binpb` / `.pb`) or a live gRPC Server Reflection endpoint (`--reflect <url>`) into a canonical Usage spec, `.grpc.kdl` mapping, overlay, and JSON Schemas.
#[derive(Cli)]
#[usage(bin = "proto-usage", version)]
struct ProtoUsage {
    #[usage(flatten)]
    args: proto_usage::CliArgs,
}

fn main() -> ExitCode {
    match ProtoUsage::parse().args.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("proto-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}
