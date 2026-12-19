use std::path::PathBuf;
use std::process::ExitCode;

use usage_rs::Cli;

/// Convert a GraphQL schema (introspection JSON, SDL, or live `--introspect` URL) into a canonical Usage spec (`<name>.usage.kdl`), `.graphql.kdl` wire mapping, overlay, and schemas.
#[derive(Cli)]
#[usage(bin = "graphql-usage", version)]
struct GraphqlUsage {
    /// Path to GraphQL introspection JSON or SDL file (omit when using `--introspect`)
    schema: Option<PathBuf>,
    /// Live GraphQL endpoint URL to introspect directly via POST
    #[usage(long)]
    introspect: Option<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.graphql.kdl`, overlay, and `schemas/` into
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// The spec's `name`
    #[usage(long)]
    name: Option<String>,
    /// The spec's `bin` (defaults to `name`)
    #[usage(long)]
    bin: Option<String>,
    /// GraphQL HTTP endpoint URL recorded in `.graphql.kdl` (defaults to `--introspect` URL)
    #[usage(long)]
    endpoint: Option<String>,
    /// Authentication scheme(s) recorded in `.graphql.kdl` (`bearer`, `basic`, `header:<Name>`)
    #[usage(long)]
    auth: Vec<String>,
    /// Bearer token used only during `--introspect`
    #[usage(long)]
    token: Option<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) sent during `--introspect`
    #[usage(long)]
    header: Vec<String>,
    /// Optional custom `.graphql` operation files to include as additional commands
    #[usage(long)]
    operation: Vec<PathBuf>,
    /// Emit only commands from `--operation` (plus raw `query`), skipping auto-generated roots
    #[usage(long)]
    only_operations: bool,
}

fn main() -> ExitCode {
    let cli = GraphqlUsage::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("graphql-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: GraphqlUsage) -> Result<(), String> {
    let mut operations = Vec::new();
    for path in &cli.operation {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        operations.push(text);
    }

    let endpoint = cli.endpoint.clone().or_else(|| cli.introspect.clone());
    let options = graphql_usage::Options {
        name: cli.name.clone(),
        bin: cli.bin.clone(),
        endpoint,
        auths: cli.auth.clone(),
        operations,
        only_operations: cli.only_operations,
    };

    let transformed = if let Some(url) = &cli.introspect {
        let client = reqwest::blocking::Client::new();
        let mut req = client
            .post(url)
            .json(&serde_json::json!({ "query": graphql_usage::INTROSPECTION_QUERY }));
        if let Some(token) = &cli.token {
            req = req.bearer_auth(token);
        }
        for raw in &cli.header {
            let (k, v) = raw
                .split_once(':')
                .ok_or_else(|| format!("invalid --header `{raw}` (expected `Key: Value`)"))?;
            req = req.header(k.trim(), v.trim());
        }
        let resp = req
            .send()
            .map_err(|err| format!("introspect {url}: {err}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("introspect {url}: HTTP {status}\n{body}"));
        }
        let json: serde_json::Value = resp
            .json()
            .map_err(|err| format!("introspect {url}: invalid JSON: {err}"))?;
        graphql_usage::transform_introspection(&json, &options).map_err(|e| e.to_string())?
    } else if let Some(path) = &cli.schema {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        graphql_usage::transform_text(&text, &options).map_err(|e| e.to_string())?
    } else {
        return Err("provide a schema file path or `--introspect <url>`".into());
    };

    let Some(out) = cli.out else {
        print!("{}", transformed.spec);
        return Ok(());
    };
    let name = cli.name.clone().unwrap_or_else(|| "graphql".to_string());
    let write = |path: PathBuf, text: String| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))
    };
    write(out.join(format!("{name}.usage.kdl")), transformed.spec)?;
    write(out.join(format!("{name}.graphql.kdl")), transformed.graphql)?;
    if let Some(overlay) = transformed.overlay {
        write(out.join(format!("{name}.overlay.kdl")), overlay)?;
    }
    for (file, schema) in transformed.schemas {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?;
        write(out.join(file), format!("{text}\n"))?;
    }
    Ok(())
}
