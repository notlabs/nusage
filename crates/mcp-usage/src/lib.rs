//! Convert an MCP server catalog (introspected via `rmcp` over stdio, Streamable HTTP, or WebMCP, or loaded from a snapshot JSON) into a canonical `.usage.kdl` spec, `.mcp.kdl` wire mapping, optional capability/effect overlay, and bundled Draft 2020-12 JSON Schemas.
//!
//! Models tools (with `effect=` and `nusage-effect` derived from `ToolAnnotations`, `$ref`/`$defs`/`anyOf`/`oneOf`/`allOf` input schema resolution, and `outputSchema` wired to `output json`), resources (`resources list` / `resources templates` / `resources read`), prompts (`prompts list` / `prompts <name>`), and MCP `completion/complete` as Usage `complete run=` providers.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nusage_client::ClientPool;
use nusage_client::mcp::McpTarget;
pub use nusage_spec::emit::kebab_case;
use nusage_spec::emit::{Node, OutputBundle, one_line, parse_headers, render_nodes, unique_name};
use rmcp::model::{Prompt, Resource, ResourceTemplate, Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::Value;
use usage_rs::{Args, Run};

/// CLI arguments shared by `mcp-usage` and `nus extract mcp`.
///
/// Introspect a live MCP server (stdio, Streamable HTTP, or WebMCP over CDP) or read a snapshot JSON and write a canonical Usage spec (`<name>.usage.kdl`), `.mcp.kdl` wire mapping, capability/effect overlay, and schemas.
#[derive(Debug, Clone, Default, Args)]
pub struct CliArgs {
    /// Offline MCP catalog snapshot JSON path (alternative to `--from-json`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub snapshot: Option<PathBuf>,
    /// Offline MCP catalog snapshot JSON (`{ "tools": [...], "resources": [...], ... }`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    pub from_json: Option<PathBuf>,
    /// Streamable HTTP MCP server URL to introspect
    #[usage(long)]
    pub url: Option<String>,
    /// WebMCP Chrome DevTools Protocol WebSocket URL (`ws://...`) to introspect
    #[usage(long)]
    pub webmcp: Option<String>,
    /// Optional CDP flat-session `sessionId` (used with `--webmcp`)
    #[usage(long)]
    pub session_id: Option<String>,
    /// Stdio MCP server executable to spawn and introspect
    #[usage(long)]
    pub command: Option<String>,
    /// Arguments passed to `--command` (repeatable)
    #[usage(long, allow_hyphen_values)]
    pub arg: Vec<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) used for HTTP or WebMCP introspection
    #[usage(long)]
    pub header: Vec<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.mcp.kdl`, overlay, and `schemas/` into
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::DirPath)]
    pub out: Option<PathBuf>,
    /// Spec `name`
    #[usage(long)]
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`)
    #[usage(long)]
    pub bin: Option<String>,
    /// Auth scheme(s) recorded in `.mcp.kdl` (`bearer`, `header:<Name>`, `basic`)
    #[usage(long)]
    pub auth: Vec<String>,
    /// Emit a self-contained `usage mount run=` KDL fragment (no top-level `name`/`bin` or `schemas/` files)
    #[usage(long)]
    pub mount: bool,
}

impl CliArgs {
    /// Introspect or read the MCP catalog, transform it, and write `--out` or print the spec.
    pub fn execute(&self) -> Result<(), String> {
        let transformed = extract_from_args(self)?;
        match &self.out {
            Some(out) => transformed.write_to(out),
            None => {
                print!("{}", transformed.spec);
                Ok(())
            }
        }
    }
}

impl Run for CliArgs {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        self.execute()
    }
}

/// Load or introspect an MCP server catalog and transform it according to `args`.
pub fn extract_from_args(args: &CliArgs) -> Result<Transformed, String> {
    if args.snapshot.is_some() && args.from_json.is_some() {
        return Err("provide either a positional snapshot path or `--from-json`, not both".into());
    }
    let headers = parse_headers(&args.header)?;
    let snapshot_path = args.from_json.as_deref().or(args.snapshot.as_deref());
    let catalog = if let Some(path) = snapshot_path {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        let target = if let Some(cdp_url) = &args.webmcp {
            McpTarget::WebMcp {
                cdp_url: cdp_url.clone(),
                headers: headers.clone(),
                session_id: args.session_id.clone(),
            }
        } else if let Some(url) = &args.url {
            McpTarget::Http {
                url: url.clone(),
                headers: headers.clone(),
            }
        } else if let Some(cmd) = &args.command {
            McpTarget::Stdio {
                command: cmd.clone(),
                args: args.arg.clone(),
            }
        } else {
            return Err(
                "provide `<snapshot>`, `--from-json <file>`, `--command <exe>`, `--url <http://...>`, or `--webmcp <ws://...>`"
                    .into(),
            );
        };
        let pool = ClientPool::one_shot().map_err(|e| e.to_string())?;
        let intro = pool
            .block_on(pool.mcp_catalog(&target))
            .map_err(|e| e.to_string())?;
        pool.block_on(pool.close_in_process());
        Catalog {
            tools: intro.tools,
            resources: intro.resources,
            resource_templates: intro.resource_templates,
            prompts: intro.prompts,
        }
    };

    let (transport, endpoint) = if let Some(cdp_url) = &args.webmcp {
        (Some("webmcp".into()), Some(cdp_url.clone()))
    } else if let Some(url) = &args.url {
        (Some("http".into()), Some(url.clone()))
    } else {
        (Some("stdio".into()), None)
    };
    let options = Options {
        name: args.name.clone(),
        bin: args.bin.clone(),
        transport,
        endpoint,
        command: args.command.clone(),
        args: args.arg.clone(),
        headers,
        session_id: args.session_id.clone(),
        auths: args.auth.clone(),
        mount: args.mount,
    };
    transform(&catalog, &options).map_err(|e| e.to_string())
}

/// Options controlling the generated MCP spec and `.mcp.kdl` mapping.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec `name` (defaults to `"mcp"`).
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`).
    pub bin: Option<String>,
    /// Transport: `"stdio"` (default), `"http"`, or `"webmcp"`.
    pub transport: Option<String>,
    /// Streamable HTTP or WebMCP CDP endpoint URL.
    pub endpoint: Option<String>,
    /// Executable command (for `transport = "stdio"`).
    pub command: Option<String>,
    /// Arguments passed to the stdio executable.
    pub args: Vec<String>,
    /// Extra HTTP headers recorded for completion helpers.
    pub headers: BTreeMap<String, String>,
    /// Optional CDP flat-session `sessionId` (for `transport = "webmcp"`).
    pub session_id: Option<String>,
    /// Authentication schemes (`bearer`, `header:<Name>`, `basic`).
    pub auths: Vec<String>,
    /// Emit a self-contained `usage mount run=` fragment (omits top-level `name`/`bin` and external `schemas/*.schema.json` file references so stdout parses from any cwd).
    pub mount: bool,
}

/// Snapshot representation of an MCP server's declared catalog (usable offline or from `rmcp`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Catalog {
    /// Declared MCP tools (`tools/list`).
    #[serde(default)]
    pub tools: Vec<Tool>,
    /// Declared MCP resources (`resources/list`).
    #[serde(default)]
    pub resources: Vec<Resource>,
    /// Declared MCP resource templates (`resources/templates/list`).
    #[serde(default)]
    pub resource_templates: Vec<ResourceTemplate>,
    /// Declared MCP prompts (`prompts/list`).
    #[serde(default)]
    pub prompts: Vec<Prompt>,
}

/// Generated canonical `.usage.kdl`, `.mcp.kdl` mapping, overlay, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Resolved spec `name` used as filename stem when writing to disk.
    pub name: String,
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.mcp.kdl` mapping.
    pub mcp: String,
    /// Optional capability/effect overlay (`nusage-require` and `nusage-effect`).
    pub overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

impl Transformed {
    /// Write the spec, `.mcp.kdl` mapping, optional overlay, and JSON Schemas into `out_dir`.
    pub fn write_to(&self, out_dir: &Path) -> Result<(), String> {
        let stem = if self.name.is_empty() {
            "mcp"
        } else {
            self.name.as_str()
        };
        OutputBundle {
            name: stem,
            spec: &self.spec,
            sidecar_ext: "mcp",
            sidecar: &self.mcp,
            overlay: self.overlay.as_deref(),
            errors_overlay: None,
            schemas: &self.schemas,
            extra_files: Vec::new(),
        }
        .write_to(out_dir)
    }
}

/// Errors while projecting an MCP catalog.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Snapshot JSON failed to deserialize.
    #[error("invalid MCP catalog JSON: {0}")]
    Snapshot(String),
}

/// Assign deterministic, collision-free CLI command names for a slice of MCP tools.
pub fn tool_command_names(tools: &[Tool]) -> Vec<(String, &Tool)> {
    let mut used = BTreeSet::new();
    tools
        .iter()
        .map(|tool| (unique_name(kebab_case(&tool.name), &mut used), tool))
        .collect()
}

/// Transform an MCP [`Catalog`] into `.usage.kdl` + `.mcp.kdl` + `schemas/*.schema.json`.
pub fn transform(catalog: &Catalog, options: &Options) -> Result<Transformed, Error> {
    let name = options.name.clone().unwrap_or_else(|| "mcp".to_string());
    let bin = options.bin.clone().unwrap_or_else(|| name.clone());
    let transport = options.transport.clone().unwrap_or_else(|| {
        if options.endpoint.is_some() && options.command.is_none() {
            "http".to_string()
        } else {
            "stdio".to_string()
        }
    });

    let mut spec_nodes = if options.mount {
        Vec::new()
    } else {
        vec![
            Node::new("name").arg(&name),
            Node::new("bin").arg(&bin),
            Node::new("about").arg(format!("{name} MCP server")),
        ]
    };

    let mut mcp_nodes = vec![Node::new("transport").arg(&transport)];
    if let Some(ep) = &options.endpoint {
        mcp_nodes.push(Node::new("endpoint").arg(ep));
    }
    if let Some(cmd) = &options.command {
        mcp_nodes.push(Node::new("command").arg(cmd));
    }
    for a in &options.args {
        mcp_nodes.push(Node::new("arg").arg(a));
    }
    if let Some(sid) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
        mcp_nodes.push(Node::new("session_id").arg(sid));
    }
    for auth in &options.auths {
        if let Some((kind, param)) = auth.split_once(':') {
            mcp_nodes.push(Node::new("auth").arg(kind).prop("name", param));
        } else {
            mcp_nodes.push(Node::new("auth").arg(auth));
        }
    }

    let mut overlay_nodes = build_auth_requirements(&bin, &options.auths);
    let mut schemas = BTreeMap::new();

    for (cmd_name, tool) in tool_command_names(&catalog.tools) {
        let (s_cmd, m_cmd, o_cmd) = build_tool_nodes(tool, &cmd_name, &mut schemas, options.mount);
        spec_nodes.push(s_cmd);
        mcp_nodes.push(m_cmd);
        overlay_nodes.push(o_cmd);
    }

    // Resources subgroup (when server declares any resources or resource templates)
    if !catalog.resources.is_empty() || !catalog.resource_templates.is_empty() {
        let mut res_group = Node::new("cmd")
            .arg("resources")
            .prop("help", "Inspect and read MCP server resources");
        if !catalog.resources.is_empty() {
            let mut res_list = Node::new("cmd")
                .arg("list")
                .prop("help", "List available MCP resources")
                .prop("effect", "read");
            res_list.push(
                Node::new("output")
                    .arg("json")
                    .prop("framing", "json")
                    .prop_bool("default", true),
            );
            res_group.push(res_list);
            mcp_nodes.push(
                Node::new("cmd")
                    .arg("resources list")
                    .prop("kind", "resources_list"),
            );
        }
        if !catalog.resource_templates.is_empty() {
            let mut res_templates = Node::new("cmd")
                .arg("templates")
                .prop("help", "List available MCP resource URI templates")
                .prop("effect", "read");
            res_templates.push(
                Node::new("output")
                    .arg("json")
                    .prop("framing", "json")
                    .prop_bool("default", true),
            );
            res_group.push(res_templates);
            mcp_nodes.push(
                Node::new("cmd")
                    .arg("resources templates")
                    .prop("kind", "resource_templates_list"),
            );
        }

        let mut res_read = Node::new("cmd")
            .arg("read")
            .prop("help", "Read an MCP resource by URI")
            .prop("effect", "read");
        let mut uri_arg = Node::new("arg").arg("<uri>").prop("help", "Resource URI");
        let mut choices = Node::new("choices").prop_bool("strict", false);
        let mut seen_uris = BTreeSet::new();
        for r in &catalog.resources {
            if seen_uris.insert(r.uri.clone()) {
                choices = choices.arg(&r.uri);
            }
        }
        for t in &catalog.resource_templates {
            if seen_uris.insert(t.uri_template.clone()) {
                choices = choices.arg(&t.uri_template);
            }
        }
        uri_arg.push(choices);
        res_read.push(uri_arg);
        res_read.push(
            Node::new("output")
                .arg("json")
                .prop("framing", "json")
                .prop_bool("default", true),
        );
        res_group.push(res_read);
        spec_nodes.push(res_group);

        mcp_nodes.push(
            Node::new("cmd")
                .arg("resources read")
                .prop("kind", "resource_read")
                .prop("uri_arg", "uri"),
        );

        let mut res_overlay = Node::new("cmd").arg("resources");
        res_overlay.push(
            Node::new("nusage-effect")
                .arg("observe")
                .prop("authority", "network"),
        );
        overlay_nodes.push(res_overlay);
    }

    // Prompts subgroup (when server declares any prompts)
    if !catalog.prompts.is_empty() {
        let mut prompts_group = Node::new("cmd")
            .arg("prompts")
            .prop("help", "List and render MCP server prompts");
        let mut plist = Node::new("cmd")
            .arg("list")
            .prop("help", "List available MCP prompts")
            .prop("effect", "read");
        plist.push(
            Node::new("output")
                .arg("json")
                .prop("framing", "json")
                .prop_bool("default", true),
        );
        prompts_group.push(plist);
        mcp_nodes.push(
            Node::new("cmd")
                .arg("prompts list")
                .prop("kind", "prompts_list"),
        );

        let mut completers = Vec::new();
        for prompt in &catalog.prompts {
            let sub_name = kebab_case(&prompt.name);
            let mut pcmd = Node::new("cmd").arg(&sub_name).prop("effect", "read");
            if let Some(desc) = prompt
                .description
                .as_deref()
                .map(one_line)
                .filter(|s| !s.is_empty())
            {
                pcmd = pcmd.prop("help", desc);
            }
            let mut mcmd = Node::new("cmd")
                .arg(format!("prompts {sub_name}"))
                .prop("kind", "prompt")
                .prop("target", &prompt.name);
            for arg in prompt.arguments.as_deref().unwrap_or_default() {
                let flag_name = kebab_case(&arg.name);
                let placeholder = format!(
                    "{}_{}",
                    sub_name.replace('-', "_"),
                    flag_name.replace('-', "_")
                );
                let mut f = Node::new("flag").arg(format!("--{flag_name} <{placeholder}>"));
                if arg.required == Some(true) {
                    f = f.prop_bool("required", true);
                }
                if let Some(desc) = arg
                    .description
                    .as_deref()
                    .map(one_line)
                    .filter(|s| !s.is_empty())
                {
                    f = f.prop("help", desc);
                }
                pcmd.push(f);
                mcmd.push(Node::new("arg").arg(&arg.name).prop("flag", &flag_name));

                // Wire MCP `completion/complete` into Usage `complete run=`!
                if let Some(complete_cmd) =
                    mcp_complete_command(options, &transport, "prompt", &prompt.name, &arg.name)
                {
                    completers.push(
                        Node::new("complete")
                            .arg(&placeholder)
                            .prop("run", complete_cmd),
                    );
                }
            }
            pcmd.push(
                Node::new("output")
                    .arg("json")
                    .prop("framing", "json")
                    .prop_bool("default", true),
            );
            prompts_group.push(pcmd);
            mcp_nodes.push(mcmd);
        }
        spec_nodes.push(prompts_group);
        spec_nodes.extend(completers);

        let mut prompts_overlay = Node::new("cmd").arg("prompts");
        prompts_overlay.push(
            Node::new("nusage-effect")
                .arg("observe")
                .prop("authority", "network"),
        );
        overlay_nodes.push(prompts_overlay);
    }

    Ok(Transformed {
        name,
        spec: render_nodes(&spec_nodes),
        mcp: render_nodes(&mcp_nodes),
        overlay: (!overlay_nodes.is_empty()).then(|| render_nodes(&overlay_nodes)),
        schemas,
    })
}

fn mcp_complete_command(
    options: &Options,
    transport: &str,
    ref_kind: &str,
    ref_name: &str,
    arg_name: &str,
) -> Option<String> {
    let target = match transport {
        "http" | "webmcp" => options.endpoint.as_deref()?,
        _ => options.command.as_deref()?,
    };
    let mut parts = vec![
        "nus mcp complete --quiet".to_string(),
        format!("--transport {transport}"),
        format!("--target {}", shell_double_quote(target)),
    ];
    if !options.args.is_empty() {
        let args_json = serde_json::to_string(&options.args).ok()?;
        parts.push(format!("--args-json {}", shell_double_quote(&args_json)));
    }
    let safe_headers: BTreeMap<&String, &String> = options
        .headers
        .iter()
        .filter(|(k, _)| !is_sensitive_header(k))
        .collect();
    if !safe_headers.is_empty() {
        let headers_json = serde_json::to_string(&safe_headers).ok()?;
        parts.push(format!(
            "--headers-json {}",
            shell_double_quote(&headers_json)
        ));
    }
    if let Some(sid) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("--session-id {}", shell_double_quote(sid)));
    }
    parts.push(format!("--ref-kind {ref_kind}"));
    parts.push(format!("--ref-name {}", shell_double_quote(ref_name)));
    parts.push(format!("--arg-name {}", shell_double_quote(arg_name)));
    parts.push("--prefix={{ words[CURRENT] | shell_quote }}".to_string());
    Some(parts.join(" "))
}

/// Return `true` for header names that commonly carry credentials or secret tokens and must never be serialized into static shell completion commands.
fn is_sensitive_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "x-auth-token"
            | "x-access-token"
            | "x-secret"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("password")
        || lower.contains("auth")
}

/// Quote a static command-line argument using double quotes so it parses cleanly under both POSIX `sh -c` and Windows `cmd /c` without POSIX-only single quotes.
fn shell_double_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' | '"' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What `--auth` needs from the environment, as the module's `nus protocol-auth` reads it there.
fn build_auth_requirements(bin: &str, auths: &[String]) -> Vec<Node> {
    let prefix = bin.to_ascii_uppercase().replace('-', "_");
    let has = |kinds: &[&str]| {
        auths.iter().any(|auth| {
            let kind = auth.split_once(':').map_or(auth.as_str(), |(kind, _)| kind);
            kinds.iter().any(|known| kind.eq_ignore_ascii_case(known))
        })
    };
    let require = |capability: String, variable: &str, help: &str| {
        Node::new("nusage-require")
            .arg(capability)
            .prop("env", format!("{prefix}_{variable}"))
            .prop("help", format!("{bin} MCP {help}"))
    };
    let needs_token = has(&["bearer", "header"]);
    let mut nodes = Vec::new();
    if needs_token {
        nodes.push(
            require(format!("credential:{bin}"), "TOKEN", "authentication token").flag("secret"),
        );
    }
    if has(&["basic"]) {
        let user = if needs_token {
            format!("credential:{bin}:basic")
        } else {
            format!("credential:{bin}")
        };
        nodes.push(require(user, "USER", "basic authentication username"));
        // A capability of its own, as a second requirement of the same one replaces the first.
        nodes.push(
            require(
                format!("credential:{bin}:password"),
                "PASSWORD",
                "basic authentication password",
            )
            .flag("secret"),
        );
    }
    nodes
}

fn build_tool_nodes(
    tool: &Tool,
    cmd_name: &str,
    schemas: &mut BTreeMap<String, Value>,
    mount: bool,
) -> (Node, Node, Node) {
    let mut s_cmd = Node::new("cmd").arg(cmd_name);
    if let Some(desc) = tool
        .description
        .as_deref()
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        s_cmd = s_cmd.prop("help", desc);
    }
    let effect = classify_effect(tool.annotations.as_ref());
    s_cmd = s_cmd.prop("effect", effect);

    let (overlay_kind, overlay_authority) = overlay_effect(tool.annotations.as_ref());
    let mut o_cmd = Node::new("cmd").arg(cmd_name);
    o_cmd.push(
        Node::new("nusage-effect")
            .arg(overlay_kind)
            .prop("authority", overlay_authority),
    );

    let mut m_cmd = Node::new("cmd")
        .arg(cmd_name)
        .prop("kind", "tool")
        .prop("target", tool.name.as_ref());

    let root_input = Value::Object(tool.input_schema.as_ref().clone());
    let mut required_set: BTreeSet<&str> = BTreeSet::new();
    let mut props: BTreeMap<&str, &Value> = BTreeMap::new();
    collect_object_properties(&root_input, &root_input, &mut props, &mut required_set, 0);

    let mut has_complex = false;
    let mut complex_required = false;
    let mut used_flags = BTreeSet::new();

    for (prop_name, prop_schema) in &props {
        let is_req = required_set.contains(prop_name);
        if is_complex_schema(prop_schema, &root_input, 0) {
            has_complex = true;
            if is_req {
                complex_required = true;
            }
            if mount {
                let flag_name = unique_name(kebab_case(prop_name), &mut used_flags);
                s_cmd.push(complex_schema_flag(
                    prop_schema,
                    &root_input,
                    &flag_name,
                    is_req,
                ));
                m_cmd.push(
                    Node::new("arg")
                        .arg(*prop_name)
                        .prop("flag", &flag_name)
                        .prop_bool("json", true),
                );
            }
            continue;
        }
        let flag_name = unique_name(kebab_case(prop_name), &mut used_flags);
        s_cmd.push(schema_flag(prop_schema, &root_input, &flag_name, is_req));
        m_cmd.push(Node::new("arg").arg(*prop_name).prop("flag", &flag_name));
    }

    if has_complex && !mount {
        let input_schema_path = format!("schemas/{cmd_name}.input.schema.json");
        let mut full_input = root_input;
        if let Some(obj) = full_input.as_object_mut() {
            obj.entry("$schema".to_string()).or_insert_with(|| {
                Value::String("https://json-schema.org/draft/2020-12/schema".into())
            });
        }
        schemas.insert(input_schema_path.clone(), full_input);
        let mut body = Node::new("body").prop("schema", &input_schema_path);
        if complex_required {
            body = body.prop_bool("required", true);
        }
        m_cmd.push(body);
    }

    let mut out = Node::new("output")
        .arg("json")
        .prop("framing", "json")
        .prop_bool("default", true);
    if !mount && let Some(out_schema) = &tool.output_schema {
        let out_path = format!("schemas/{cmd_name}.schema.json");
        let mut full_out = Value::Object(out_schema.as_ref().clone());
        if let Some(obj) = full_out.as_object_mut() {
            obj.entry("$schema".to_string()).or_insert_with(|| {
                Value::String("https://json-schema.org/draft/2020-12/schema".into())
            });
        }
        schemas.insert(out_path.clone(), full_out);
        out.push(Node::new("schema").prop("file", &out_path));
    }
    s_cmd.push(out);

    (s_cmd, m_cmd, o_cmd)
}

fn classify_effect(ann: Option<&ToolAnnotations>) -> &'static str {
    let Some(ann) = ann else {
        return "write";
    };
    if ann.read_only_hint == Some(true) {
        "read"
    } else if ann.destructive_hint == Some(true) {
        "destructive"
    } else {
        "write"
    }
}

fn overlay_effect(ann: Option<&ToolAnnotations>) -> (&'static str, &'static str) {
    let authority = if ann.is_some_and(|a| a.open_world_hint == Some(false)) {
        "workspace"
    } else {
        "network"
    };
    let kind = if ann.is_some_and(|a| a.read_only_hint == Some(true)) {
        if authority == "workspace" {
            "read"
        } else {
            "observe"
        }
    } else if ann.is_some_and(|a| a.destructive_hint == Some(true)) {
        if authority == "workspace" {
            "write"
        } else {
            "mutate"
        }
    } else if ann.is_some_and(|a| a.idempotent_hint == Some(true)) || authority == "workspace" {
        "write"
    } else {
        "mutate"
    };
    (kind, authority)
}

fn resolve_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() || pointer == "/" {
        return Some(root);
    }
    let pointer = pointer.strip_prefix('/')?;
    let mut cur = root;
    for raw_seg in pointer.split('/') {
        let seg = decode_pointer_segment(raw_seg);
        match cur {
            Value::Object(map) => cur = map.get(seg.as_str())?,
            Value::Array(arr) => {
                let idx: usize = seg.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn decode_pointer_segment(raw: &str) -> String {
    let mut pct = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            pct.push(byte as char);
            i += 3;
            continue;
        }
        pct.push(bytes[i] as char);
        i += 1;
    }
    pct.replace("~1", "/").replace("~0", "~")
}

fn resolve_ref<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
    if depth >= 16 {
        return schema;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_pointer(root, reference)
    {
        return resolve_ref(target, root, depth + 1);
    }
    schema
}

fn schema_is_null_branch(schema: &Value, root: &Value, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    let resolved = resolve_ref(schema, root, depth);
    resolved.get("type").and_then(Value::as_str) == Some("null")
        || resolved.get("const").is_some_and(Value::is_null)
}

/// Resolve `$ref` and `allOf` branches on an MCP tool input schema and return its deterministically ordered properties and required property names.
pub fn collect_tool_properties<'a>(
    schema: &'a Value,
    root: &'a Value,
) -> (BTreeMap<&'a str, &'a Value>, BTreeSet<&'a str>) {
    let mut props = BTreeMap::new();
    let mut required = BTreeSet::new();
    collect_object_properties(schema, root, &mut props, &mut required, 0);
    (props, required)
}

fn collect_object_properties<'a>(
    schema: &'a Value,
    root: &'a Value,
    props: &mut BTreeMap<&'a str, &'a Value>,
    required: &mut BTreeSet<&'a str>,
    depth: usize,
) {
    if depth >= 16 {
        return;
    }
    let resolved = resolve_ref(schema, root, depth);
    if let Some(arr) = resolved.get("allOf").and_then(Value::as_array) {
        for branch in arr {
            collect_object_properties(branch, root, props, required, depth + 1);
        }
    }
    if let Some(arr) = resolved.get("required").and_then(Value::as_array) {
        for req in arr.iter().filter_map(Value::as_str) {
            required.insert(req);
        }
    }
    if let Some(obj) = resolved.get("properties").and_then(Value::as_object) {
        for (k, v) in obj {
            props.insert(k.as_str(), v);
        }
    }
}

fn schema_primary_type<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> Option<&'a str> {
    if depth >= 16 {
        return None;
    }
    let resolved = resolve_ref(schema, root, depth);
    match resolved.get("type") {
        Some(Value::String(s)) if s != "null" => return Some(s.as_str()),
        Some(Value::Array(arr)) => {
            if let Some(ty) = arr.iter().filter_map(Value::as_str).find(|t| *t != "null") {
                return Some(ty);
            }
        }
        _ => {}
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1)
                    && let Some(ty) = schema_primary_type(branch, root, depth + 1)
                {
                    return Some(ty);
                }
            }
        }
    }
    if resolved.get("properties").is_some()
        || resolved
            .get("additionalProperties")
            .is_some_and(Value::is_object)
    {
        return Some("object");
    }
    if resolved.get("items").is_some() {
        return Some("array");
    }
    if let Some(arr) = resolved.get("enum").and_then(Value::as_array) {
        if arr.iter().any(Value::is_string) {
            return Some("string");
        }
        if arr.iter().any(Value::is_i64) {
            return Some("integer");
        }
        if arr.iter().any(Value::is_f64) {
            return Some("number");
        }
        if arr.iter().any(Value::is_boolean) {
            return Some("boolean");
        }
    }
    if let Some(c) = resolved.get("const") {
        return match c {
            Value::String(_) => Some("string"),
            Value::Bool(_) => Some("boolean"),
            Value::Number(n) if n.is_i64() || n.is_u64() => Some("integer"),
            Value::Number(_) => Some("number"),
            Value::Array(_) => Some("array"),
            Value::Object(_) => Some("object"),
            Value::Null => None,
        };
    }
    None
}

fn schema_format<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> Option<&'a str> {
    if depth >= 16 {
        return None;
    }
    if let Some(fmt) = schema.get("format").and_then(Value::as_str) {
        return Some(fmt);
    }
    let resolved = resolve_ref(schema, root, depth);
    if let Some(fmt) = resolved.get("format").and_then(Value::as_str) {
        return Some(fmt);
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1)
                    && let Some(fmt) = schema_format(branch, root, depth + 1)
                {
                    return Some(fmt);
                }
            }
        }
    }
    None
}

fn schema_description(schema: &Value, root: &Value, depth: usize) -> Option<String> {
    if depth >= 16 {
        return None;
    }
    if let Some(desc) = schema
        .get("description")
        .and_then(Value::as_str)
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        return Some(desc);
    }
    let resolved = resolve_ref(schema, root, depth);
    if !std::ptr::eq(resolved, schema)
        && let Some(desc) = resolved
            .get("description")
            .and_then(Value::as_str)
            .map(one_line)
            .filter(|s| !s.is_empty())
    {
        return Some(desc);
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1)
                    && let Some(desc) = schema_description(branch, root, depth + 1)
                {
                    return Some(desc);
                }
            }
        }
    }
    None
}

fn schema_items<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> Option<&'a Value> {
    if depth >= 16 {
        return None;
    }
    let resolved = resolve_ref(schema, root, depth);
    if let Some(items) = resolved.get("items") {
        return Some(items);
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if !schema_is_null_branch(branch, root, depth + 1)
                    && let Some(items) = schema_items(branch, root, depth + 1)
                {
                    return Some(items);
                }
            }
        }
    }
    None
}

fn schema_enum_values(schema: &Value, root: &Value, depth: usize) -> Vec<String> {
    if depth >= 16 {
        return Vec::new();
    }
    let resolved = resolve_ref(schema, root, depth);
    if let Some(arr) = resolved.get("enum").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect();
    }
    if let Some(c) = resolved.get("const") {
        return match c {
            Value::String(s) => vec![s.clone()],
            Value::Number(n) => vec![n.to_string()],
            _ => Vec::new(),
        };
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            let mut vals = Vec::new();
            let mut seen = BTreeSet::new();
            for branch in branches {
                if schema_is_null_branch(branch, root, depth + 1) {
                    continue;
                }
                for v in schema_enum_values(branch, root, depth + 1) {
                    if seen.insert(v.clone()) {
                        vals.push(v);
                    }
                }
            }
            if !vals.is_empty() {
                return vals;
            }
        }
    }
    Vec::new()
}

fn is_complex_schema(schema: &Value, root: &Value, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    let resolved = resolve_ref(schema, root, depth);
    if resolved.get("properties").is_some()
        || resolved
            .get("additionalProperties")
            .is_some_and(Value::is_object)
    {
        return true;
    }
    for kw in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array)
            && branches
                .iter()
                .filter(|b| !schema_is_null_branch(b, root, depth + 1))
                .any(|b| is_complex_schema(b, root, depth + 1))
        {
            return true;
        }
    }
    match schema_primary_type(resolved, root, depth) {
        Some("object") => true,
        Some("array") => schema_items(resolved, root, depth).is_some_and(|items| {
            matches!(
                schema_primary_type(items, root, depth + 1),
                Some("object" | "array")
            ) || is_complex_schema(items, root, depth + 1)
        }),
        _ => false,
    }
}

fn complex_schema_flag(schema: &Value, root: &Value, flag_name: &str, required: bool) -> Node {
    let mut f = Node::new("flag").arg(format!("--{flag_name} <json>"));
    if required {
        f = f.prop_bool("required", true);
    }
    let kind = if schema_primary_type(schema, root, 0) == Some("array") {
        "JSON array"
    } else {
        "JSON object"
    };
    let help = match schema_description(schema, root, 0) {
        Some(desc) => format!("{desc} ({kind})"),
        None => kind.to_string(),
    };
    f = f.prop("help", help);
    f
}

fn schema_flag(schema: &Value, root: &Value, flag_name: &str, required: bool) -> Node {
    let ty_str = schema_primary_type(schema, root, 0);
    let is_array = ty_str == Some("array");
    let is_bool = ty_str == Some("boolean");
    let desc = schema_description(schema, root, 0);

    if is_bool && !required {
        let mut f = Node::new("flag").arg(format!("--{flag_name}"));
        if let Some(h) = desc {
            f = f.prop("help", h);
        }
        return f;
    }

    let placeholder = flag_name.replace('-', "_");
    let item_schema = if is_array {
        schema_items(schema, root, 0).unwrap_or(schema)
    } else {
        schema
    };
    let item_ty = if is_array {
        schema_primary_type(item_schema, root, 0)
    } else {
        ty_str
    };
    let item_fmt = schema_format(item_schema, root, 0);
    let ty_annot = match (item_ty, item_fmt) {
        (Some("integer"), _) => Some("int"),
        (Some("number"), _) => Some("float"),
        (Some("boolean"), _) => Some("bool"),
        (Some("string") | None, Some("date-time")) => Some("datetime"),
        _ => None,
    };

    let mut f = Node::new("flag").arg(format!("--{flag_name} <{placeholder}>"));
    if let Some(t) = ty_annot {
        f = f.ty(t);
    }
    if required {
        f = f.prop_bool("required", true);
    }
    if is_array {
        f = f.prop_bool("var", true);
    }
    if let Some(h) = desc {
        f = f.prop("help", h);
    }
    let vals = schema_enum_values(item_schema, root, 0);
    if !vals.is_empty() {
        let mut c = Node::new("choices");
        for v in vals {
            c = c.arg(v);
        }
        f.push(c);
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn projects_mcp_tools_with_output_schema_and_annotations() {
        let input_schema = serde_json::from_value(json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "description": "Search text" },
                "limit": { "type": "integer" },
                "mode": { "type": "string", "enum": ["exact", "fuzzy"] }
            }
        }))
        .unwrap();
        let output_schema = serde_json::from_value(json!({
            "type": "object",
            "properties": { "hits": { "type": "integer" } },
            "required": ["hits"]
        }))
        .unwrap();
        let mut ann = ToolAnnotations::default();
        ann.read_only_hint = Some(true);
        let mut tool = Tool::new(
            "search_pages",
            "Search workspace pages",
            Arc::new(input_schema),
        )
        .with_annotations(ann);
        tool.output_schema = Some(Arc::new(output_schema));

        let cat = Catalog {
            tools: vec![tool],
            ..Default::default()
        };
        let out = transform(
            &cat,
            &Options {
                name: Some("knowledge".into()),
                command: Some("likec4".into()),
                args: vec!["mcp".into()],
                ..Default::default()
            },
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("mcp-usage-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("knowledge.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(parsed.cmd.subcommands.contains_key("search-pages"));
        assert!(out.mcp.contains("transport \"stdio\""));
        assert!(
            out.mcp
                .contains("cmd \"search-pages\" kind=\"tool\" target=\"search_pages\"")
        );

        let mounted = transform(
            &cat,
            &Options {
                name: Some("knowledge".into()),
                mount: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(mounted.schemas.is_empty());
        assert!(!mounted.spec.contains("schemas/"));
        let mounted_parsed: usage::Spec = mounted.spec.parse().expect("self-contained mount KDL");
        assert!(mounted_parsed.cmd.subcommands.contains_key("search-pages"));
    }

    #[test]
    fn mount_mode_emits_json_flags_for_complex_object_and_array_params() {
        let input_schema = serde_json::from_value(json!({
            "type": "object",
            "required": ["name", "filter", "items"],
            "properties": {
                "name": { "type": "string" },
                "filter": {
                    "type": "object",
                    "description": "Query filter",
                    "properties": {
                        "tag": { "type": "string" }
                    }
                },
                "items": {
                    "type": "array",
                    "description": "Batch entries",
                    "items": {
                        "type": "object",
                        "properties": { "id": { "type": "integer" } }
                    }
                },
                "extraMeta": {
                    "type": ["object", "null"],
                    "properties": { "owner": { "type": "string" } }
                }
            }
        }))
        .unwrap();
        let tool = Tool::new("batch_update", "Update batch", Arc::new(input_schema));
        let cat = Catalog {
            tools: vec![tool],
            ..Default::default()
        };

        let mounted = transform(
            &cat,
            &Options {
                name: Some("svc".into()),
                mount: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(mounted.schemas.is_empty());
        assert!(mounted.spec.contains("--filter <json>"), "{}", mounted.spec);
        assert!(mounted.spec.contains("--items <json>"), "{}", mounted.spec);
        assert!(
            mounted.spec.contains("--extra-meta <json>"),
            "{}",
            mounted.spec
        );

        let full_spec = format!("bin \"svc\"\n{}", mounted.spec);
        let parsed: usage::Spec = full_spec
            .parse()
            .expect("valid mount KDL with complex flags");
        let cmd = parsed.cmd.subcommands.get("batch-update").expect("cmd");
        let flag_names: Vec<&str> = cmd.flags.iter().map(|f| f.name.as_str()).collect();
        assert!(flag_names.contains(&"name"), "{flag_names:?}");
        assert!(flag_names.contains(&"filter"), "{flag_names:?}");
        assert!(flag_names.contains(&"items"), "{flag_names:?}");
        assert!(flag_names.contains(&"extra-meta"), "{flag_names:?}");
        let filter_flag = cmd.flags.iter().find(|f| f.name == "filter").unwrap();
        assert!(filter_flag.required);
        let extra_flag = cmd.flags.iter().find(|f| f.name == "extra-meta").unwrap();
        assert!(!extra_flag.required);

        // Non-mount mode keeps body schema behavior and does not emit complex flags.
        let standard = transform(
            &cat,
            &Options {
                name: Some("svc".into()),
                mount: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!standard.spec.contains("--filter <json>"));
        assert!(
            standard
                .mcp
                .contains("body schema=\"schemas/batch-update.input.schema.json\"")
        );
    }

    #[test]
    fn resolves_defs_anyof_oneof_resource_templates_completer_and_overlay() {
        let input_schema = serde_json::from_value(json!({
            "type": "object",
            "$defs": {
                "SortMode": {
                    "type": "string",
                    "enum": ["asc", "desc"],
                    "description": "Sort direction"
                },
                "FilterSpec": {
                    "type": "object",
                    "properties": { "tag": { "type": "string" } }
                }
            },
            "required": ["since"],
            "properties": {
                "limit": {
                    "anyOf": [{ "type": "integer" }, { "type": "null" }],
                    "description": "Max items"
                },
                "since": {
                    "oneOf": [{ "type": "string", "format": "date-time" }, { "type": "null" }]
                },
                "mode": {
                    "anyOf": [{ "$ref": "#/$defs/SortMode" }, { "type": "null" }]
                },
                "filter": {
                    "anyOf": [{ "$ref": "#/$defs/FilterSpec" }, { "type": "null" }]
                }
            }
        }))
        .unwrap();

        let mut ann_local_idemp = ToolAnnotations::default();
        ann_local_idemp.idempotent_hint = Some(true);
        ann_local_idemp.open_world_hint = Some(false);
        let tool = Tool::new("sync_index", "Sync local index", Arc::new(input_schema))
            .with_annotations(ann_local_idemp);

        let mut ann_local_read = ToolAnnotations::default();
        ann_local_read.read_only_hint = Some(true);
        ann_local_read.open_world_hint = Some(false);
        let empty_schema = serde_json::from_value(json!({ "type": "object" })).unwrap();
        let read_tool = Tool::new("read_index", "Read local index", Arc::new(empty_schema))
            .with_annotations(ann_local_read);

        let tmpl: ResourceTemplate = serde_json::from_value(json!({
            "uriTemplate": "file:///{path}",
            "name": "workspace-file",
            "description": "Workspace file by path"
        }))
        .unwrap();
        let prompt: Prompt = serde_json::from_value(json!({
            "name": "review_pr",
            "description": "Review pull request",
            "arguments": [{ "name": "branch", "required": true }]
        }))
        .unwrap();

        let cat = Catalog {
            tools: vec![tool, read_tool],
            resources: Vec::new(),
            resource_templates: vec![tmpl],
            prompts: vec![prompt],
        };
        let mut headers = BTreeMap::new();
        headers.insert("X-Tenant".into(), "acme".into());

        let out = transform(
            &cat,
            &Options {
                name: Some("browser".into()),
                transport: Some("webmcp".into()),
                endpoint: Some("ws://127.0.0.1:9222/devtools/browser".into()),
                headers,
                session_id: Some("sess-1".into()),
                auths: vec!["bearer".into()],
                mount: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Resolved `$defs` + `anyOf`/`oneOf` + `date-time` types
        assert!(
            out.spec.contains("flag (int)\"--limit <limit>\""),
            "{}",
            out.spec
        );
        assert!(
            out.spec
                .contains("flag (datetime)\"--since <since>\" required=#true"),
            "{}",
            out.spec
        );
        assert!(
            out.spec.contains("choices \"asc\" \"desc\""),
            "{}",
            out.spec
        );
        // Complex `$ref` behind `anyOf` triggers body schema in non-mount mode.
        assert!(
            out.mcp
                .contains("body schema=\"schemas/sync-index.input.schema.json\""),
            "{}",
            out.mcp
        );
        // Resource templates command + URI template choice.
        assert!(out.spec.contains("cmd \"templates\""), "{}", out.spec);
        assert!(out.spec.contains("file:///{path}"), "{}", out.spec);
        assert!(
            out.mcp
                .contains("cmd \"resources templates\" kind=\"resource_templates_list\""),
            "{}",
            out.mcp
        );
        // WebMCP transport + session_id + cross-platform completer.
        assert!(out.mcp.contains("transport \"webmcp\""), "{}", out.mcp);
        assert!(out.mcp.contains("session_id \"sess-1\""), "{}", out.mcp);
        assert!(
            out.spec
                .contains("--prefix={{ words[CURRENT] | shell_quote }}"),
            "{}",
            out.spec
        );
        assert!(out.spec.contains("--headers-json"), "{}", out.spec);
        assert!(out.spec.contains("--session-id"), "{}", out.spec);
        assert!(
            out.spec.contains("nus mcp complete --quiet"),
            "{}",
            out.spec
        );
        assert!(!out.spec.contains("2>/dev/null"), "{}", out.spec);

        // Overlay maps auth + openWorldHint/idempotentHint/readOnlyHint.
        let overlay = out.overlay.as_deref().expect("overlay");
        assert!(
            overlay.contains(
                r#"nusage-require "credential:browser" env="BROWSER_TOKEN" help="browser MCP authentication token" secret=#true"#
            ),
            "{overlay}"
        );
        assert!(
            overlay.contains("nusage-effect \"write\" authority=\"workspace\""),
            "{overlay}"
        );
        assert!(
            overlay.contains("nusage-effect \"read\" authority=\"workspace\""),
            "{overlay}"
        );

        // Spec parses cleanly with `usage::Spec`.
        let dir =
            std::env::temp_dir().join(format!("mcp-usage-upgrade-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("browser.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(parsed.cmd.subcommands.contains_key("sync-index"));
        assert!(
            parsed.cmd.subcommands["resources"]
                .subcommands
                .contains_key("templates")
        );
    }

    #[test]
    fn completion_run_command_never_embeds_sensitive_headers() {
        let prompt = Prompt::new(
            "summarize",
            Some("Summarize item"),
            Some(vec![
                rmcp::model::PromptArgument::new("topic").with_required(true),
            ]),
        );
        let catalog = Catalog {
            prompts: vec![prompt],
            ..Default::default()
        };
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer super-secret-token".into());
        headers.insert("Proxy-Authorization".into(), "Basic c2VjcmV0".into());
        headers.insert("Cookie".into(), "sid=top-secret".into());
        headers.insert("X-Api-Key".into(), "ak_live_12345".into());
        headers.insert("Api-Key".into(), "ak_alt_67890".into());
        headers.insert("X-Tenant".into(), "acme".into());

        let out = transform(
            &catalog,
            &Options {
                name: Some("docs".into()),
                transport: Some("http".into()),
                endpoint: Some("https://mcp.example.com/mcp".into()),
                headers,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            out.spec.contains("nus mcp complete --quiet"),
            "{}",
            out.spec
        );
        assert!(out.spec.contains("X-Tenant"), "{}", out.spec);
        assert!(out.spec.contains("acme"), "{}", out.spec);
        for forbidden in [
            "Authorization",
            "super-secret-token",
            "Proxy-Authorization",
            "c2VjcmV0",
            "Cookie",
            "top-secret",
            "X-Api-Key",
            "ak_live_12345",
            "Api-Key",
            "ak_alt_67890",
        ] {
            assert!(
                !out.spec.contains(forbidden),
                "sensitive value `{forbidden}` leaked into completion spec:\n{}",
                out.spec
            );
        }
    }
}
