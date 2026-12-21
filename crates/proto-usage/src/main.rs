use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use nusage_client::ClientPool;
use prost::Message;
use usage_rs::Cli;

/// Convert a Protobuf `FileDescriptorSet` (`.binpb` / `.pb`) or a live gRPC Server Reflection endpoint (`--reflect <url>`) into a canonical Usage spec, `.grpc.kdl` mapping, overlay, and JSON Schemas.
#[derive(Cli)]
#[usage(bin = "proto-usage", version)]
struct ProtoUsage {
    /// Path to a compiled Protobuf `FileDescriptorSet` (`.binpb` / `.pb`)
    descriptor: Option<PathBuf>,
    /// Live gRPC endpoint URL to introspect via gRPC Server Reflection (`v1` or `v1alpha`)
    #[usage(long)]
    reflect: Option<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.grpc.kdl`, `descriptors.binpb`, and `schemas/`
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// Spec `name`
    #[usage(long)]
    name: Option<String>,
    /// Spec `bin` (defaults to `name`)
    #[usage(long)]
    bin: Option<String>,
    /// Default gRPC endpoint URL recorded in `.grpc.kdl` (defaults to `--reflect` URL)
    #[usage(long)]
    endpoint: Option<String>,
    /// Extra gRPC metadata headers (`key: value`, repeatable) for reflection
    #[usage(long)]
    header: Vec<String>,
    /// Auth scheme(s) recorded in `.grpc.kdl` (`bearer`, `header:<Name>`)
    #[usage(long)]
    auth: Vec<String>,
    /// Restrict generated commands to services matching these full-name prefixes (repeatable)
    #[usage(long)]
    service: Vec<String>,
}

fn main() -> ExitCode {
    let cli = ProtoUsage::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("proto-usage: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: ProtoUsage) -> Result<(), String> {
    let bytes = if let Some(url) = &cli.reflect {
        let mut headers = BTreeMap::new();
        for h in &cli.header {
            if let Some((k, v)) = h.split_once(':') {
                headers.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        let pool = ClientPool::new().map_err(|e| e.to_string())?;
        let fds = pool
            .block_on(pool.grpc.reflect_descriptor_set(url, &headers))
            .map_err(|e| e.to_string())?;
        fds.encode_to_vec()
    } else if let Some(path) = &cli.descriptor {
        std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        return Err("provide a `FileDescriptorSet` path or `--reflect <url>`".into());
    };

    let endpoint = cli.endpoint.clone().or_else(|| cli.reflect.clone());
    let options = proto_usage::Options {
        name: cli.name.clone(),
        bin: cli.bin.clone(),
        endpoint,
        descriptor_file: Some("descriptors.binpb".into()),
        reflection: false,
        auths: cli.auth,
        service_filter: cli.service,
    };
    let transformed = proto_usage::transform_bytes(&bytes, &options).map_err(|e| e.to_string())?;

    let Some(out) = cli.out else {
        print!("{}", transformed.spec);
        return Ok(());
    };
    let name = transformed
        .spec
        .lines()
        .find_map(|line| line.strip_prefix("name "))
        .map(|n| n.trim_matches('"').to_string())
        .unwrap_or_else(|| "grpc".to_string());

    let write = |path: PathBuf, text: String| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|err| format!("{}: {err}", path.display()))
    };
    write(out.join(format!("{name}.usage.kdl")), transformed.spec)?;
    write(out.join(format!("{name}.grpc.kdl")), transformed.grpc)?;
    if let Some(overlay) = transformed.overlay {
        write(out.join(format!("{name}.overlay.kdl")), overlay)?;
    }
    std::fs::write(out.join("descriptors.binpb"), &bytes)
        .map_err(|err| format!("descriptors.binpb: {err}"))?;
    for (file, schema) in transformed.schemas {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| e.to_string())?;
        write(out.join(file), format!("{text}\n"))?;
    }
    Ok(())
}
