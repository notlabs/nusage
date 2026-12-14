use std::path::PathBuf;
use std::process::ExitCode;

use usage_rs::Cli;

/// Convert an OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) JSON document into a canonical Usage spec (`<name>.usage.kdl`), JSON-RPC 2.0 wire mapping (`<name>.rpc.kdl`), and bundled JSON Schemas.
#[derive(Cli)]
#[usage(bin = "openrpc-usage", version)]
struct OpenrpcUsage {
    /// Path to the OpenRPC or CDP `/json/protocol` JSON document
    document: PathBuf,
    /// Directory to write `<name>.usage.kdl`, `<name>.rpc.kdl`, and `schemas/` into
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// The spec's `name` (defaults to kebab-cased `info.title`, or `cdp` for CDP schemas)
    #[usage(long)]
    name: Option<String>,
    /// The spec's `bin` (defaults to `name`)
    #[usage(long)]
    bin: Option<String>,
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    transport: Option<String>,
    /// Endpoint URL for `http` or `ws` transport
    #[usage(long)]
    endpoint: Option<String>,
    /// Executable command for `stdio` transport (e.g. `agy`)
    #[usage(long)]
    command: Option<String>,
    /// Arguments passed to the `stdio` executable (repeatable)
    #[usage(long)]
    arg: Vec<String>,
    /// Stdio framing: `ndjson` or `content-length`
    #[usage(long)]
    framing: Option<String>,
    /// Authentication scheme(s) (`bearer`, `basic`, `header:<Name>`, `query:<Name>`)
    #[usage(long)]
    auth: Vec<String>,
    /// Keep all methods flat at the top level instead of nesting on `/`, `:`, or `.`
    #[usage(long)]
    flat: bool,
    /// Restrict Chrome DevTools Protocol output to specific domain(s) (repeatable, e.g. `Page`)
    #[usage(long)]
    domain: Vec<String>,
}

fn main() -> ExitCode {
    let cli = OpenrpcUsage::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("openrpc-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: OpenrpcUsage) -> Result<(), String> {
    let text = std::fs::read_to_string(&cli.document)
        .map_err(|err| format!("{}: {err}", cli.document.display()))?;
    let document: serde_json::Value =
        serde_json::from_str(&text).map_err(|err| format!("{}: {err}", cli.document.display()))?;
    let options = openrpc_usage::Options {
        name: cli.name.clone(),
        bin: cli.bin.clone(),
        transport: cli.transport,
        endpoint: cli.endpoint,
        command: cli.command,
        args: cli.arg,
        framing: cli.framing,
        auths: cli.auth,
        flat: cli.flat,
        domains: cli.domain,
    };
    let transformed = openrpc_usage::transform(&document, &options).map_err(|e| e.to_string())?;
    let Some(out) = cli.out else {
        print!("{}", transformed.spec);
        return Ok(());
    };
    let name = transformed
        .spec
        .lines()
        .find_map(|line| line.strip_prefix("name "))
        .map(|n| n.trim_matches('"').to_string())
        .unwrap_or_else(|| "rpc".to_string());
    let write = |path: PathBuf, text: String| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))
    };
    write(out.join(format!("{name}.usage.kdl")), transformed.spec)?;
    write(out.join(format!("{name}.rpc.kdl")), transformed.rpc)?;
    if let Some(overlay) = transformed.errors_overlay {
        write(out.join(format!("{name}.errors.overlay.kdl")), overlay)?;
    }
    for (file, schema) in transformed.schemas {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?;
        write(out.join(file), format!("{text}\n"))?;
    }
    Ok(())
}
