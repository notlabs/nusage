use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use nusage_client::ClientPool;
use nusage_client::mcp::McpTarget;
use usage_rs::Cli;

/// Introspect a live MCP server (stdio, Streamable HTTP, or WebMCP over CDP) or read a snapshot JSON and write a canonical Usage spec (`<name>.usage.kdl`), `.mcp.kdl` wire mapping, capability/effect overlay, and schemas.
#[derive(Cli)]
#[usage(bin = "mcp-usage", version)]
struct McpUsage {
    /// Offline MCP catalog snapshot JSON (`{ "tools": [...], "resources": [...], ... }`)
    #[usage(long)]
    from_json: Option<PathBuf>,
    /// Streamable HTTP MCP server URL to introspect
    #[usage(long)]
    url: Option<String>,
    /// WebMCP Chrome DevTools Protocol WebSocket URL (`ws://...`) to introspect
    #[usage(long)]
    webmcp: Option<String>,
    /// Optional CDP flat-session `sessionId` (used with `--webmcp`)
    #[usage(long)]
    session_id: Option<String>,
    /// Stdio MCP server executable to spawn and introspect
    #[usage(long)]
    command: Option<String>,
    /// Arguments passed to `--command` (repeatable)
    #[usage(long)]
    arg: Vec<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) used for HTTP or WebMCP introspection
    #[usage(long)]
    header: Vec<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.mcp.kdl`, overlay, and `schemas/` into
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// Spec `name`
    #[usage(long)]
    name: Option<String>,
    /// Spec `bin` (defaults to `name`)
    #[usage(long)]
    bin: Option<String>,
    /// Auth scheme(s) recorded in `.mcp.kdl` (`bearer`, `header:<Name>`, `basic`)
    #[usage(long)]
    auth: Vec<String>,
    /// Emit a self-contained `usage mount run=` KDL fragment (no top-level `name`/`bin` or `schemas/` files)
    #[usage(long)]
    mount: bool,
}

fn main() -> ExitCode {
    let cli = McpUsage::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("mcp-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn parse_headers(raw: &[String]) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    for h in raw {
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    headers
}

fn run(cli: McpUsage) -> Result<(), String> {
    let headers = parse_headers(&cli.header);
    let catalog = if let Some(path) = &cli.from_json {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        let target = if let Some(cdp_url) = &cli.webmcp {
            McpTarget::WebMcp {
                cdp_url: cdp_url.clone(),
                headers: headers.clone(),
                session_id: cli.session_id.clone(),
            }
        } else if let Some(url) = &cli.url {
            McpTarget::Http {
                url: url.clone(),
                headers: headers.clone(),
            }
        } else if let Some(cmd) = &cli.command {
            McpTarget::Stdio {
                command: cmd.clone(),
                args: cli.arg.clone(),
            }
        } else {
            return Err(
                "provide `--command <exe>`, `--url <http://...>`, `--webmcp <ws://...>`, or `--from-json <file>`"
                    .into(),
            );
        };
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let intro = pool
            .block_on(pool.mcp_introspect(&target))
            .map_err(|e| e.to_string())?;
        if !pool.uses_pitchfork().unwrap_or(false) {
            let _ = pool.block_on(pool.mcp.close(None));
        }
        mcp_usage::Catalog {
            tools: intro.tools,
            resources: intro.resources,
            resource_templates: intro.resource_templates,
            prompts: intro.prompts,
        }
    };

    let (transport, endpoint) = if let Some(cdp_url) = cli.webmcp {
        (Some("webmcp".into()), Some(cdp_url))
    } else if let Some(url) = cli.url {
        (Some("http".into()), Some(url))
    } else {
        (Some("stdio".into()), None)
    };
    let options = mcp_usage::Options {
        name: cli.name.clone(),
        bin: cli.bin.clone(),
        transport,
        endpoint,
        command: cli.command,
        args: cli.arg,
        headers,
        session_id: cli.session_id,
        auths: cli.auth,
        mount: cli.mount,
    };
    let transformed = mcp_usage::transform(&catalog, &options).map_err(|e| e.to_string())?;

    let Some(out) = cli.out else {
        print!("{}", transformed.spec);
        return Ok(());
    };
    let name = cli.name.unwrap_or_else(|| "mcp".to_string());
    let write = |path: PathBuf, text: String| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))
    };
    write(out.join(format!("{name}.usage.kdl")), transformed.spec)?;
    write(out.join(format!("{name}.mcp.kdl")), transformed.mcp)?;
    if let Some(overlay) = transformed.overlay {
        write(out.join(format!("{name}.overlay.kdl")), overlay)?;
    }
    for (file, schema) in transformed.schemas {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?;
        write(out.join(file), format!("{text}\n"))?;
    }
    Ok(())
}
