use std::path::PathBuf;
use std::process::ExitCode;

use usage_rs::Cli;

/// Write an OpenAPI document as a usage spec, with the HTTP mapping beside it.
///
/// Each operation is a command: path parameters become positionals, query/header parameters become flags, and JSON/binary responses become typed outputs.
/// The HTTP mapping goes into `<name>.http.kdl`, capability/effect metadata into `<name>.overlay.kdl`, and schemas into `schemas/` inside `--out`.
/// Accepts local JSON/YAML files or a live `--url`.
#[derive(Cli)]
#[usage(bin = "openapi-usage", version)]
struct OpenapiUsage {
    /// Path to the OpenAPI document, as JSON or YAML (omit when using `--url`)
    document: Option<PathBuf>,
    /// Fetch the OpenAPI JSON or YAML document directly from a live URL
    #[usage(long)]
    url: Option<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) sent when fetching `--url`
    #[usage(long)]
    header: Vec<String>,
    /// The directory to write the spec, the mapping, overlays, and schemas into
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// The spec's `name`: the document's title as a word when absent
    #[usage(long)]
    name: Option<String>,
    /// The spec's `bin`: the name when absent
    #[usage(long)]
    bin: Option<String>,
    /// Extract non-2xx, 4XX/5XX, and default responses into `<name>.errors.overlay.kdl`
    #[usage(long)]
    typed_errors: bool,
}

fn main() -> ExitCode {
    let cli = OpenapiUsage::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("openapi-usage: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: OpenapiUsage) -> Result<(), String> {
    let (document, base_dir): (serde_json::Value, Option<PathBuf>) = if let Some(url) = &cli.url {
        let client = reqwest::blocking::Client::new();
        let mut req = client.get(url);
        for raw in &cli.header {
            let (k, v) = raw
                .split_once(':')
                .ok_or_else(|| format!("invalid --header `{raw}` (expected `Key: Value`)"))?;
            req = req.header(k.trim(), v.trim());
        }
        let resp = req.send().map_err(|err| format!("fetch {url}: {err}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("fetch {url}: HTTP {status}\n{body}"));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = resp
            .text()
            .map_err(|err| format!("read {url} body: {err}"))?;
        let is_yaml = content_type.contains("yaml")
            || url.ends_with(".yaml")
            || url.ends_with(".yml")
            || !text.trim_start().starts_with('{');
        let val = if is_yaml {
            serde_saphyr::from_str(&text)
                .or_else(|_| serde_json::from_str(&text))
                .map_err(|err| format!("{url}: {err}"))?
        } else {
            serde_json::from_str(&text).map_err(|err| format!("{url}: {err}"))?
        };
        (val, None)
    } else if let Some(path) = &cli.document {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let yaml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        let val: serde_json::Value = if yaml {
            serde_saphyr::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
        } else {
            serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
        };
        (val, path.parent().map(PathBuf::from))
    } else {
        return Err("provide an OpenAPI file path or `--url <http://...>`".into());
    };

    let options = openapi_usage::Options {
        name: cli.name,
        bin: cli.bin,
        typed_errors: cli.typed_errors,
    };
    let transformed = openapi_usage::transform_with_base(&document, base_dir.as_deref(), &options)
        .map_err(|err| err.to_string())?;
    let Some(out) = cli.out else {
        print!("{}", transformed.spec);
        return Ok(());
    };
    let name = transformed
        .spec
        .lines()
        .find_map(|line| line.strip_prefix("name "))
        .map(|name| name.trim_matches('"').to_string())
        .unwrap_or_else(|| "api".to_string());
    let write = |path: PathBuf, text: String| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))
    };
    write(out.join(format!("{name}.usage.kdl")), transformed.spec)?;
    write(out.join(format!("{name}.http.kdl")), transformed.http)?;
    if let Some(overlay) = transformed.overlay {
        write(out.join(format!("{name}.overlay.kdl")), overlay)?;
    }
    if let Some(overlay) = transformed.errors_overlay {
        write(out.join(format!("{name}.errors.overlay.kdl")), overlay)?;
    }
    for (file, schema) in transformed.schemas {
        let text = serde_json::to_string_pretty(&schema).map_err(|err| err.to_string())?;
        write(out.join(file), format!("{text}\n"))?;
    }
    Ok(())
}
