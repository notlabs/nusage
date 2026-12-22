use std::process::ExitCode;

use usage_rs::{Cli, Run};

/// Convert a GraphQL schema (introspection JSON, SDL, or live `--introspect` URL) into a canonical Usage spec, `.graphql.kdl` wire mapping, overlay, and schemas.
#[derive(Cli)]
#[usage(bin = "graphql-usage", version)]
struct GraphqlUsage {
    #[usage(flatten)]
    args: graphql_usage::CliArgs,
}

fn main() -> ExitCode {
    match GraphqlUsage::parse().args.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("graphql-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}
