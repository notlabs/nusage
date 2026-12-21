use std::process::ExitCode;

use usage_rs::{Cli, Run};

/// Write an OpenAPI document as a usage spec, with the HTTP mapping beside it.
#[derive(Cli)]
#[usage(bin = "openapi-usage", version)]
struct OpenapiUsage {
    #[usage(flatten)]
    args: openapi_usage::CliArgs,
}

fn main() -> ExitCode {
    match OpenapiUsage::parse().args.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("openapi-usage: {message}");
            ExitCode::FAILURE
        }
    }
}
