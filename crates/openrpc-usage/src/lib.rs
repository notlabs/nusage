//! An OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) document as a canonical Usage spec, with the `.rpc.kdl` wire mapping, capability/effect overlay, error overlay, and bundled Draft 2020-12 JSON Schemas beside it.
//!
//! Works uniformly for HTTP JSON-RPC 2.0 services, persistent stdio JSON-RPC 2.0 protocols (including ACP and Effect RPC stdio), and JSON-RPC 2.0 over WebSocket (including CDP).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cdp;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nusage_spec::emit::{
    Node, OutputBundle, kebab_case, one_line, parse_header, render_nodes,
    unique_name as unique_flag_name,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use usage_rs::{Args, Run};

/// CLI arguments shared by `openrpc-usage` and `nus extract openrpc`.
///
/// Convert an OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) JSON document into a canonical Usage spec (`<name>.usage.kdl`), `.rpc.kdl` mapping, overlays, and JSON Schemas.
#[derive(Debug, Clone, Default, Args)]
pub struct CliArgs {
    /// Path to the OpenRPC or CDP `/json/protocol` JSON document (omit when using `--url`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub document: Option<PathBuf>,
    /// Fetch the OpenRPC or CDP `/json/protocol` JSON document directly from a live URL
    #[usage(long)]
    pub url: Option<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) sent when fetching `--url`
    #[usage(long)]
    pub header: Vec<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.rpc.kdl`, overlays, and `schemas/` into
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::DirPath)]
    pub out: Option<PathBuf>,
    /// The spec's `name` (defaults to kebab-cased `info.title`, or `cdp` for CDP schemas)
    #[usage(long)]
    pub name: Option<String>,
    /// The spec's `bin` (defaults to `name`)
    #[usage(long)]
    pub bin: Option<String>,
    /// Transport: `http`, `stdio`, or `ws`
    #[usage(long)]
    pub transport: Option<String>,
    /// Endpoint URL for `http` or `ws` transport
    #[usage(long)]
    pub endpoint: Option<String>,
    /// Executable command for `stdio` transport (e.g. `agy`)
    #[usage(long)]
    pub command: Option<String>,
    /// Arguments passed to the `stdio` executable (repeatable)
    #[usage(long, allow_hyphen_values)]
    pub arg: Vec<String>,
    /// Stdio framing: `ndjson` or `content-length`
    #[usage(long)]
    pub framing: Option<String>,
    /// Authentication scheme(s) (`bearer`, `basic`, `header:<Name>`, `query:<Name>`)
    #[usage(long)]
    pub auth: Vec<String>,
    /// Keep all methods flat at the top level instead of nesting on `/`, `:`, or `.`
    #[usage(long)]
    pub flat: bool,
    /// Restrict Chrome DevTools Protocol output to specific domain(s) (repeatable, e.g. `Page`)
    #[usage(long)]
    pub domain: Vec<String>,
}

impl CliArgs {
    /// Load the OpenRPC or CDP document, transform it, and write `--out` or print the spec.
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

/// Load an OpenRPC or CDP JSON document from file or live URL and transform it according to `args`.
pub fn extract_from_args(args: &CliArgs) -> Result<Transformed, String> {
    let document: Value = if let Some(url) = &args.url {
        let client = reqwest::blocking::Client::new();
        let mut req = client.get(url);
        for raw in &args.header {
            let (k, v) = parse_header(raw)?;
            req = req.header(k, v);
        }
        let resp = req.send().map_err(|err| format!("fetch {url}: {err}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("fetch {url}: HTTP {status}\n{body}"));
        }
        resp.json()
            .map_err(|err| format!("fetch {url}: invalid JSON: {err}"))?
    } else if let Some(path) = &args.document {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        return Err("provide an OpenRPC/CDP JSON file path or `--url <http://...>`".into());
    };

    let options = Options {
        name: args.name.clone(),
        bin: args.bin.clone(),
        transport: args.transport.clone(),
        endpoint: args.endpoint.clone(),
        command: args.command.clone(),
        args: args.arg.clone(),
        framing: args.framing.clone(),
        auths: args.auth.clone(),
        flat: args.flat,
        domains: args.domain.clone(),
    };
    transform(&document, &options).map_err(|e| e.to_string())
}

/// Options controlling the generated spec, `.rpc.kdl` mapping, and overlays.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec `name` (defaults to kebab-cased `info.title`).
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`).
    pub bin: Option<String>,
    /// Wire transport: `"http"` (default), `"stdio"`, or `"ws"`.
    pub transport: Option<String>,
    /// Endpoint URL for `"http"` or `"ws"` (overrides `servers[0].url`).
    pub endpoint: Option<String>,
    /// Executable command for `"stdio"` transport (e.g. `"agy"`).
    pub command: Option<String>,
    /// Arguments passed to the `"stdio"` executable (e.g. `["acp", "--stdio"]`).
    pub args: Vec<String>,
    /// Stdio framing: `"ndjson"` (default) or `"content-length"`.
    pub framing: Option<String>,
    /// Auth directives (`bearer`, `basic`, `header:<Name>`, `query:<Name>`).
    pub auths: Vec<String>,
    /// Keep all methods flat at top level instead of nesting on `/`, `:`, or `.`.
    pub flat: bool,
    /// Optional domain allowlist for CDP `/json/protocol` documents (case-insensitive).
    pub domains: Vec<String>,
}

/// Generated canonical `.usage.kdl`, `.rpc.kdl`, overlays, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Resolved spec `name` used as filename stem when writing to disk.
    pub name: String,
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.rpc.kdl` wire mapping.
    pub rpc: String,
    /// Optional capability/effect overlay (`nusage-require` and `nusage-effect`).
    pub overlay: Option<String>,
    /// Optional `nusage-error` overlay KDL generated when any method declares `errors`.
    pub errors_overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas keyed by relative path (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

impl Transformed {
    /// Write the spec, `.rpc.kdl` mapping, optional overlays, and JSON Schemas into `out_dir`.
    pub fn write_to(&self, out_dir: &Path) -> Result<(), String> {
        let stem = if self.name.is_empty() {
            "rpc"
        } else {
            self.name.as_str()
        };
        OutputBundle {
            name: stem,
            spec: &self.spec,
            sidecar_ext: "rpc",
            sidecar: &self.rpc,
            overlay: self.overlay.as_deref(),
            errors_overlay: self.errors_overlay.as_deref(),
            schemas: &self.schemas,
            extra_files: Vec::new(),
        }
        .write_to(out_dir)
    }
}

/// Errors returned while reading or transforming an OpenRPC document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Document failed OpenRPC JSON deserialization.
    #[error("not a valid OpenRPC document: {0}")]
    Document(String),
    /// Unsupported OpenRPC specification version.
    #[error("OpenRPC version `{0}` is not supported; 1.x is")]
    Version(String),
    /// Invalid or unresolvable `$ref`.
    #[error("{at}: cannot resolve `$ref` {reference:?}")]
    Reference {
        /// Method or component where the reference occurred.
        at: String,
        /// Raw `$ref` string.
        reference: String,
    },
}

/// Transform an OpenRPC 1.x or Chrome DevTools Protocol JSON document into a Usage spec.
pub fn transform(document: &Value, options: &Options) -> Result<Transformed, Error> {
    let is_cdp = cdp::is_cdp_protocol(document);
    let converted;
    let effective_doc = if is_cdp {
        converted = cdp::to_openrpc(document, &options.domains)?;
        &converted
    } else {
        document
    };

    let doc: OpenRpcDoc = serde_json::from_value(effective_doc.clone())
        .map_err(|e| Error::Document(e.to_string()))?;
    if !doc.openrpc.starts_with("1.") {
        return Err(Error::Version(doc.openrpc));
    }

    let name = options
        .name
        .clone()
        .unwrap_or_else(|| word(&doc.info.title));
    let bin = options.bin.clone().unwrap_or_else(|| name.clone());

    let mut spec_nodes = vec![
        Node::new("name").arg(&name),
        Node::new("bin").arg(&bin),
        Node::new("about").arg(one_line(&doc.info.title)),
    ];
    if let Some(desc) = doc
        .info
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        spec_nodes.push(Node::new("long_about").arg(desc));
    }
    if !doc.info.version.is_empty() {
        spec_nodes.push(Node::new("version").arg(&doc.info.version));
    }

    let endpoint = options
        .endpoint
        .clone()
        .or_else(|| doc.servers.first().map(|s| s.url.clone()));
    let transport = options.transport.clone().unwrap_or_else(|| {
        if options.command.is_some() {
            "stdio".to_string()
        } else if is_cdp
            || endpoint
                .as_deref()
                .is_some_and(|u| u.starts_with("ws://") || u.starts_with("wss://"))
        {
            "ws".to_string()
        } else {
            "http".to_string()
        }
    });

    let mut rpc_nodes = vec![Node::new("transport").arg(&transport)];
    if is_cdp {
        rpc_nodes.push(Node::new("omit_jsonrpc").arg_bool(true));
    }
    if let Some(ep) = &endpoint {
        rpc_nodes.push(Node::new("endpoint").arg(ep));
    }
    if let Some(cmd) = &options.command {
        rpc_nodes.push(Node::new("command").arg(cmd));
    }
    for a in &options.args {
        rpc_nodes.push(Node::new("arg").arg(a));
    }
    if let Some(framing) = &options.framing {
        rpc_nodes.push(Node::new("framing").arg(framing));
    }
    for auth in &options.auths {
        if let Some((kind, param)) = auth.split_once(':') {
            rpc_nodes.push(Node::new("auth").arg(kind).prop("name", param));
        } else {
            rpc_nodes.push(Node::new("auth").arg(auth));
        }
    }

    let mut schemas = BTreeMap::new();
    let mut tree = CmdGroup::default();
    let mut overlay_tree = CmdGroup::default();
    let mut err_tree = CmdGroup::default();
    let mut has_errors = false;
    let mut has_overlay_cmds = false;

    for raw_method in &doc.methods {
        let method = resolve_method(effective_doc, raw_method)?;
        let path_parts = method_path(&method.name, options.flat);
        let slug = path_parts.join("-");

        let (s_cmd, r_cmd, o_cmd, e_cmd) =
            build_method_nodes(effective_doc, &method, &path_parts, &slug, &mut schemas)?;
        tree.insert(&path_parts, s_cmd);
        rpc_nodes.push(r_cmd);
        if let Some(o_cmd) = o_cmd {
            has_overlay_cmds = true;
            overlay_tree.insert(&path_parts, o_cmd);
        }
        if let Some(e_cmd) = e_cmd {
            has_errors = true;
            err_tree.insert(&path_parts, e_cmd);
        }
    }

    // Wire `x-events` (including CDP events) into typed `events ...` commands + schemas.
    for ev in &doc.events {
        let mut ev_path = vec!["events".to_string()];
        ev_path.extend(method_path(&ev.name, options.flat));
        let slug = ev_path.join("-");
        let leaf = ev_path
            .last()
            .cloned()
            .unwrap_or_else(|| kebab_case(&ev.name));

        let mut s_ev = Node::new("cmd").arg(&leaf).prop("effect", "read");
        if let Some(desc) = ev
            .description
            .as_deref()
            .map(one_line)
            .filter(|s| !s.is_empty())
        {
            s_ev = s_ev.prop("help", desc);
        } else {
            s_ev = s_ev.prop("help", format!("Wait for `{}` event", ev.name));
        }
        s_ev.push(
            Node::new("flag")
                .ty("int")
                .arg("--timeout-ms <timeout_ms>")
                .prop("help", "Timeout in milliseconds"),
        );
        s_ev.push(
            Node::new("flag")
                .ty("int")
                .arg("--after <after>")
                .prop("help", "Only match events after this sequence number"),
        );

        let raw_schema = ev
            .schema
            .clone()
            .unwrap_or_else(|| json!({ "type": "object", "additionalProperties": true }));
        let bundled = bundle_schema(effective_doc, &raw_schema, &ev.name)?;
        let schema_path = format!("schemas/{slug}.schema.json");
        schemas.insert(schema_path.clone(), bundled);
        let mut out = Node::new("output")
            .arg("json")
            .prop("framing", "json")
            .prop_bool("default", true);
        out.push(Node::new("schema").prop("file", &schema_path));
        s_ev.push(out);

        let mut r_ev = Node::new("cmd")
            .arg(ev_path.join(" "))
            .prop("method", &ev.name)
            .prop("param_structure", "by-name")
            .prop_bool("event", true);
        r_ev.push(
            Node::new("param")
                .arg("timeout_ms")
                .prop("flag", "timeout-ms"),
        );
        r_ev.push(Node::new("param").arg("after").prop("flag", "after"));

        let mut o_ev = Node::new("cmd").arg(&leaf);
        o_ev.push(
            Node::new("nusage-effect")
                .arg("observe")
                .prop("authority", "network"),
        );

        tree.insert(&ev_path, s_ev);
        rpc_nodes.push(r_ev);
        overlay_tree.insert(&ev_path, o_ev);
        has_overlay_cmds = true;
    }

    spec_nodes.extend(tree.into_nodes());

    let mut overlay_nodes = build_auth_requirements(&bin, &options.auths);
    if has_overlay_cmds {
        overlay_nodes.extend(overlay_tree.into_nodes());
    }
    let overlay = (!overlay_nodes.is_empty()).then(|| render_nodes(&overlay_nodes));
    let errors_overlay = has_errors.then(|| render_nodes(&err_tree.into_nodes()));

    Ok(Transformed {
        name,
        spec: render_nodes(&spec_nodes),
        rpc: render_nodes(&rpc_nodes),
        overlay,
        errors_overlay,
        schemas,
    })
}

fn build_auth_requirements(bin: &str, auths: &[String]) -> Vec<Node> {
    let prefix = bin.to_ascii_uppercase().replace('-', "_");
    let mut needs_token = false;
    let mut needs_basic = false;
    for auth in auths {
        let kind = auth
            .split_once(':')
            .map(|(k, _)| k)
            .unwrap_or(auth.as_str());
        match kind {
            "bearer" | "header" | "query" => needs_token = true,
            "basic" => needs_basic = true,
            _ => {}
        }
    }
    let mut nodes = Vec::new();
    if needs_token {
        nodes.push(
            Node::new("nusage-require")
                .arg(format!("credential:{bin}"))
                .prop("env", format!("{prefix}_TOKEN"))
                .flag("secret")
                .prop("help", format!("{bin} RPC authentication token")),
        );
    }
    if needs_basic {
        let cap = if needs_token {
            format!("credential:{bin}:basic")
        } else {
            format!("credential:{bin}")
        };
        nodes.push(
            Node::new("nusage-require")
                .arg(cap)
                .prop("env", format!("{prefix}_USER"))
                .prop("help", format!("{bin} RPC basic authentication username")),
        );
        // A capability of its own, as a second requirement of the same one replaces the first.
        nodes.push(
            Node::new("nusage-require")
                .arg(format!("credential:{bin}:password"))
                .prop("env", format!("{prefix}_PASSWORD"))
                .flag("secret")
                .prop("help", format!("{bin} RPC basic authentication password")),
        );
    }
    nodes
}

/// Normalize `x-nusage-effect` into canonical Usage `effect=` and `(nusage-effect, authority)`.
fn classify_method_effect(
    raw: Option<&str>,
) -> (Option<&'static str>, (&'static str, &'static str)) {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, ("mutate", "network"));
    };
    match raw.to_ascii_lowercase().as_str() {
        "pure" => (Some("read"), ("pure", "workspace")),
        "read" | "observe" => (Some("read"), ("observe", "network")),
        "write" | "mutate" => (Some("write"), ("mutate", "network")),
        "destructive" => (Some("destructive"), ("mutate", "network")),
        _ => (Some("write"), ("mutate", "network")),
    }
}

fn build_method_nodes(
    root: &Value,
    method: &MethodObj,
    path_parts: &[String],
    slug: &str,
    schemas: &mut BTreeMap<String, Value>,
) -> Result<(Node, Node, Option<Node>, Option<Node>), Error> {
    let leaf_name = path_parts
        .last()
        .cloned()
        .unwrap_or_else(|| slug.to_string());
    let mut s_cmd = Node::new("cmd").arg(&leaf_name);
    let help = method
        .summary
        .as_deref()
        .or(method.description.as_deref())
        .map(one_line)
        .filter(|s| !s.is_empty());
    if let Some(h) = help {
        s_cmd = s_cmd.prop("help", h);
    }
    let (usage_effect, (nusage_eff, authority)) =
        classify_method_effect(method.nusage_effect.as_deref());
    if let Some(effect) = usage_effect {
        s_cmd = s_cmd.prop("effect", effect);
    }
    if method.deprecated {
        s_cmd = s_cmd.prop_bool("deprecated", true);
    }

    let param_structure = match method.param_structure.as_deref() {
        Some("by-position") => "by-position",
        Some("either") => "either",
        _ => "by-name",
    };

    let mut r_cmd = Node::new("cmd")
        .arg(path_parts.join(" "))
        .prop("method", &method.name)
        .prop("param_structure", param_structure);
    if method.notification {
        r_cmd = r_cmd.prop_bool("notification", true);
    }
    if method.streaming {
        r_cmd = r_cmd.prop_bool("streaming", true);
    }

    let mut used_flags = BTreeSet::new();
    let mut body_assigned = false;

    for (param_idx, raw_param) in method.params.iter().enumerate() {
        let cd = resolve_content_descriptor(root, raw_param, &method.name)?;
        let bundled = bundle_schema(root, &cd.schema, &method.name)?;
        let is_complex = is_complex_schema(&bundled);

        if is_complex && !body_assigned {
            body_assigned = true;
            let schema_path = format!("schemas/{slug}.input.schema.json");
            schemas.insert(schema_path.clone(), bundled);
            let mut bp = Node::new("body_param")
                .arg(&cd.name)
                .prop("schema", &schema_path);
            if cd.required {
                bp = bp.prop_bool("required", true);
            }
            if param_structure == "by-position" {
                bp = bp.prop_int("index", param_idx as i64);
            }
            r_cmd.push(bp);
            continue;
        }

        let flag_name = unique_flag_name(kebab_case(&cd.name), &mut used_flags);
        if is_complex {
            s_cmd.push(complex_param_flag(&cd, &bundled, &flag_name));
            r_cmd.push(
                Node::new("param")
                    .arg(&cd.name)
                    .prop("flag", &flag_name)
                    .prop_bool("json", true),
            );
        } else {
            let flag_node = schema_param_flag(&cd, &bundled, &flag_name);
            s_cmd.push(flag_node);
            r_cmd.push(Node::new("param").arg(&cd.name).prop("flag", &flag_name));
        }
    }

    if let Some(raw_result) = &method.result {
        let cd = resolve_content_descriptor(root, raw_result, &method.name)?;
        let bundled = bundle_schema(root, &cd.schema, &method.name)?;
        let schema_path = format!("schemas/{slug}.schema.json");
        schemas.insert(schema_path.clone(), bundled);
        let mut out = Node::new("output")
            .arg("json")
            .prop("framing", "json")
            .prop_bool("default", true);
        if !method.streaming {
            out.push(Node::new("schema").prop("file", &schema_path));
        }
        s_cmd.push(out);
    } else if !method.notification {
        s_cmd.push(
            Node::new("output")
                .arg("json")
                .prop("framing", "json")
                .prop_bool("default", true),
        );
    }

    let mut o_cmd = Node::new("cmd").arg(&leaf_name);
    o_cmd.push(
        Node::new("nusage-effect")
            .arg(nusage_eff)
            .prop("authority", authority),
    );

    let mut e_cmd = None;
    if !method.errors.is_empty() {
        let mut cmd_node = Node::new("cmd").arg(&leaf_name);
        let mut used_tags = BTreeSet::new();
        let mut seen_codes = BTreeSet::new();
        for raw_err in &method.errors {
            let err_obj = resolve_error(root, raw_err, &method.name)?;
            if !seen_codes.insert(err_obj.code) {
                continue;
            }
            let base_tag = rpc_error_tag(err_obj.code, &err_obj.message);
            let mut tag = base_tag.clone();
            let mut idx = 2usize;
            while !used_tags.insert(tag.clone()) {
                tag = format!("{base_tag}{idx}");
                idx += 1;
            }
            let mut en = Node::new("nusage-error")
                .arg(&tag)
                .prop_int("rpc_code", err_obj.code);
            let msg = one_line(&err_obj.message);
            if !msg.is_empty() {
                en = en.prop("help", msg);
            }
            if let Some(data_schema) = &err_obj.data_schema {
                let bundled = bundle_schema(root, data_schema, &method.name)?;
                let schema_path = format!("schemas/{slug}.error.{}.schema.json", err_obj.code);
                schemas.insert(schema_path.clone(), bundled);
                en = en.prop("framing", "json");
                en.push(Node::new("schema").prop("file", &schema_path));
            }
            cmd_node.push(en);
        }
        if !cmd_node.children.is_empty() {
            e_cmd = Some(cmd_node);
        }
    }

    Ok((s_cmd, r_cmd, Some(o_cmd), e_cmd))
}

fn resolve_local_def<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    let mut cur = schema;
    for _ in 0..16 {
        let Some(reference) = cur.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(def_key) = reference.strip_prefix("#/$defs/") else {
            break;
        };
        let Some(next) = root.get("$defs").and_then(|d| d.get(def_key)) else {
            break;
        };
        cur = next;
    }
    cur
}

fn complex_param_flag(cd: &ContentDescriptor, schema: &Value, flag_name: &str) -> Node {
    let effective = resolve_local_def(schema, schema);
    let kind = if schema_primary_type(effective, schema) == Some("array") {
        "JSON array"
    } else {
        "JSON object"
    };
    let help = match cd
        .summary
        .as_deref()
        .or(cd.description.as_deref())
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        Some(h) => format!("{h} ({kind})"),
        None => kind.to_string(),
    };
    let mut f = Node::new("flag")
        .arg(format!("--{flag_name} <json>"))
        .prop("help", help);
    if cd.required {
        f = f.prop_bool("required", true);
    }
    f
}

fn schema_param_flag(cd: &ContentDescriptor, schema: &Value, flag_name: &str) -> Node {
    let effective = resolve_local_def(schema, schema);
    let ty_str = schema_primary_type(effective, schema);
    let is_array = ty_str == Some("array");
    let is_bool = ty_str == Some("boolean");

    if is_bool && !cd.required {
        let mut f = Node::new("flag").arg(format!("--{flag_name}"));
        if let Some(h) = cd
            .summary
            .as_deref()
            .or(cd.description.as_deref())
            .map(one_line)
            .filter(|s| !s.is_empty())
        {
            f = f.prop("help", h);
        }
        return f;
    }

    let placeholder = flag_name.replace('-', "_");
    let item_ty = if is_array {
        effective
            .get("items")
            .map(|it| resolve_local_def(it, schema))
            .and_then(|it| schema_primary_type(it, schema))
    } else {
        ty_str
    };
    let ty_annot = match item_ty {
        Some("integer") => Some("int"),
        Some("number") => Some("float"),
        Some("boolean") => Some("bool"),
        Some("string")
            if !is_array
                && effective.get("format").and_then(Value::as_str) == Some("date-time") =>
        {
            Some("datetime")
        }
        _ => None,
    };

    let mut f = Node::new("flag").arg(format!("--{flag_name} <{placeholder}>"));
    if let Some(t) = ty_annot {
        f = f.ty(t);
    }
    if cd.required {
        f = f.prop_bool("required", true);
    }
    if is_array {
        f = f.prop_bool("var", true);
    }
    if let Some(h) = cd
        .summary
        .as_deref()
        .or(cd.description.as_deref())
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        f = f.prop("help", h);
    }
    let enum_holder = if is_array {
        effective
            .get("items")
            .map(|it| resolve_local_def(it, schema))
            .unwrap_or(effective)
    } else {
        effective
    };
    if let Some(arr) = enum_holder.get("enum").and_then(Value::as_array) {
        let vals: Vec<String> = arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect();
        if !vals.is_empty() {
            let mut c = Node::new("choices");
            for v in vals {
                c = c.arg(v);
            }
            f.push(c);
        }
    }
    f
}

fn schema_primary_type<'a>(schema: &'a Value, root: &'a Value) -> Option<&'a str> {
    schema_primary_type_depth(schema, root, 0)
}

fn schema_primary_type_depth<'a>(
    schema: &'a Value,
    root: &'a Value,
    depth: usize,
) -> Option<&'a str> {
    if depth >= 16 {
        return None;
    }
    let schema = resolve_local_def(schema, root);
    match schema.get("type") {
        Some(Value::String(s)) if s != "null" => Some(s.as_str()),
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).find(|t| *t != "null"),
        _ => schema
            .get("anyOf")
            .or_else(|| schema.get("oneOf"))
            .or_else(|| schema.get("allOf"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .filter_map(|s| schema_primary_type_depth(s, root, depth + 1))
                    .find(|t| *t != "null")
            }),
    }
}

fn is_complex_schema(schema: &Value) -> bool {
    is_complex_schema_depth(schema, schema, 0)
}

fn is_complex_schema_depth(schema: &Value, root: &Value, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    let effective = resolve_local_def(schema, root);
    if effective.get("properties").is_some() {
        return true;
    }
    if let Some(branches) = effective.get("allOf").and_then(Value::as_array)
        && branches
            .iter()
            .any(|b| is_complex_schema_depth(b, root, depth + 1))
    {
        return true;
    }
    for kw in ["oneOf", "anyOf"] {
        if let Some(branches) = effective.get(kw).and_then(Value::as_array) {
            let non_null: Vec<&Value> = branches
                .iter()
                .filter(|b| {
                    let b = resolve_local_def(b, root);
                    !matches!(b.get("type"), Some(Value::String(s)) if s == "null")
                })
                .collect();
            if non_null
                .iter()
                .any(|b| is_complex_schema_depth(b, root, depth + 1))
            {
                return true;
            }
            if kw == "oneOf" && non_null.len() > 1 {
                return true;
            }
        }
    }
    match schema_primary_type(effective, root) {
        Some("object") => true,
        Some("array") => effective
            .get("items")
            .map(|it| resolve_local_def(it, root))
            .is_some_and(|it| {
                matches!(schema_primary_type(it, root), Some("object" | "array"))
                    || is_complex_schema_depth(it, root, depth + 1)
            }),
        _ => false,
    }
}

// ============================================================================
// OpenRPC Deserialization & $ref Bundling
// ============================================================================

#[derive(Deserialize)]
struct OpenRpcDoc {
    openrpc: String,
    info: InfoObj,
    #[serde(default)]
    servers: Vec<ServerObj>,
    #[serde(default)]
    methods: Vec<Value>,
    #[serde(default, rename = "x-events")]
    events: Vec<EventObj>,
}

#[derive(Deserialize)]
struct InfoObj {
    title: String,
    #[serde(default)]
    version: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct ServerObj {
    url: String,
}

#[derive(Deserialize)]
struct EventObj {
    name: String,
    description: Option<String>,
    schema: Option<Value>,
}

#[derive(Deserialize)]
struct MethodObj {
    name: String,
    summary: Option<String>,
    description: Option<String>,
    #[serde(default)]
    params: Vec<Value>,
    result: Option<Value>,
    #[serde(default)]
    errors: Vec<Value>,
    #[serde(rename = "paramStructure")]
    param_structure: Option<String>,
    #[serde(default)]
    deprecated: bool,
    #[serde(default, rename = "x-nusage-effect")]
    nusage_effect: Option<String>,
    #[serde(default, rename = "x-notification")]
    notification: bool,
    #[serde(default, rename = "x-streaming")]
    streaming: bool,
}

#[derive(Deserialize)]
struct ContentDescriptor {
    name: String,
    summary: Option<String>,
    description: Option<String>,
    #[serde(default)]
    required: bool,
    #[serde(default = "default_schema")]
    schema: Value,
}

fn default_schema() -> Value {
    json!({})
}

fn resolve_pointer<'a>(root: &'a Value, reference: &str, at: &str) -> Result<&'a Value, Error> {
    let Some(pointer) = reference.strip_prefix('#') else {
        return Err(Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        });
    };
    if pointer.is_empty() {
        return Ok(root);
    }
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err(Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        });
    };
    let mut cur = root;
    for raw_seg in rest.split('/') {
        let seg = raw_seg.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Value::Object(map) => map.get(&seg),
            Value::Array(arr) => seg.parse::<usize>().ok().and_then(|i| arr.get(i)),
            _ => None,
        }
        .ok_or_else(|| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
    }
    Ok(cur)
}

fn resolve_method(root: &Value, raw: &Value) -> Result<MethodObj, Error> {
    let val = if let Some(r) = raw.get("$ref").and_then(Value::as_str) {
        resolve_pointer(root, r, "methods")?
    } else {
        raw
    };
    serde_json::from_value(val.clone()).map_err(|e| Error::Document(e.to_string()))
}

#[derive(Deserialize)]
struct ErrorObj {
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default, rename = "x-data-schema")]
    data_schema: Option<Value>,
}

fn resolve_error(root: &Value, raw: &Value, at: &str) -> Result<ErrorObj, Error> {
    let val = if let Some(r) = raw.get("$ref").and_then(Value::as_str) {
        resolve_pointer(root, r, at)?
    } else {
        raw
    };
    serde_json::from_value(val.clone()).map_err(|e| Error::Document(format!("{at}: {e}")))
}

fn rpc_error_tag(code: i64, message: &str) -> String {
    let mut out = String::new();
    for part in message
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.extend(chars.map(|c| c.to_ascii_lowercase()));
        }
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        let abs = code.unsigned_abs();
        format!("RpcError{abs}")
    } else {
        out
    }
}

fn resolve_content_descriptor(
    root: &Value,
    raw: &Value,
    at: &str,
) -> Result<ContentDescriptor, Error> {
    let val = if let Some(r) = raw.get("$ref").and_then(Value::as_str) {
        resolve_pointer(root, r, at)?
    } else {
        raw
    };
    serde_json::from_value(val.clone()).map_err(|e| Error::Document(format!("{at}: {e}")))
}

/// Inline `#/components/schemas/...` and `#/$defs/...` `$ref`s into local `$defs`.
fn bundle_schema(root: &Value, schema: &Value, at: &str) -> Result<Value, Error> {
    let mut defs = Map::new();
    let mut visiting = BTreeSet::new();
    let mut rewritten = rewrite_refs(root, schema, schema, at, &mut defs, &mut visiting)?;
    if let Some(obj) = rewritten.as_object_mut() {
        obj.entry("$schema".to_string()).or_insert_with(|| {
            Value::String("https://json-schema.org/draft/2020-12/schema".into())
        });
        if !defs.is_empty() {
            if let Some(Value::Object(existing)) = obj.remove("$defs") {
                for (k, v) in existing {
                    defs.entry(k).or_insert(v);
                }
            }
            obj.insert("$defs".to_string(), Value::Object(defs));
        }
    }
    Ok(rewritten)
}

fn rewrite_refs(
    root: &Value,
    local_root: &Value,
    node: &Value,
    at: &str,
    defs: &mut Map<String, Value>,
    visiting: &mut BTreeSet<String>,
) -> Result<Value, Error> {
    match node {
        Value::Object(map) => {
            let mut out = Map::new();
            if let Some(Value::String(reference)) = map.get("$ref") {
                if let Some(def_name) = reference.strip_prefix("#/components/schemas/") {
                    let clean_key = def_name
                        .replace("~1", "_")
                        .replace("~0", "_")
                        .replace('/', "_");
                    if !defs.contains_key(&clean_key) && visiting.insert(clean_key.clone()) {
                        let target = resolve_pointer(root, reference, at)?;
                        let resolved = rewrite_refs(root, local_root, target, at, defs, visiting)?;
                        defs.insert(clean_key.clone(), resolved);
                        visiting.remove(&clean_key);
                    }
                    out.insert("$ref".into(), Value::String(format!("#/$defs/{clean_key}")));
                } else if let Some(def_name) = reference.strip_prefix("#/$defs/") {
                    let clean_key = def_name
                        .replace("~1", "_")
                        .replace("~0", "_")
                        .replace('/', "_");
                    if !defs.contains_key(&clean_key) && visiting.insert(clean_key.clone()) {
                        let target = resolve_pointer(local_root, reference, at)
                            .or_else(|_| resolve_pointer(root, reference, at))?;
                        let resolved = rewrite_refs(root, local_root, target, at, defs, visiting)?;
                        defs.insert(clean_key.clone(), resolved);
                        visiting.remove(&clean_key);
                    }
                    out.insert("$ref".into(), Value::String(format!("#/$defs/{clean_key}")));
                } else {
                    out.insert("$ref".into(), Value::String(reference.clone()));
                }
            }
            // Always preserve and recursively rewrite sibling keywords alongside `$ref`.
            for (k, v) in map {
                if k == "$ref" {
                    continue;
                }
                out.insert(
                    k.clone(),
                    rewrite_refs(root, local_root, v, at, defs, visiting)?,
                );
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(rewrite_refs(root, local_root, item, at, defs, visiting)?);
            }
            Ok(Value::Array(out))
        }
        other => Ok(other.clone()),
    }
}

// ============================================================================
// Command Grouping & Formatting
// ============================================================================

#[derive(Default)]
struct CmdGroup {
    leaf: Option<Node>,
    children: BTreeMap<String, CmdGroup>,
}

impl CmdGroup {
    fn insert(&mut self, path: &[String], node: Node) {
        match path {
            [] => {}
            [only] => {
                self.children.entry(only.clone()).or_default().leaf = Some(node);
            }
            [head, rest @ ..] => {
                self.children
                    .entry(head.clone())
                    .or_default()
                    .insert(rest, node);
            }
        }
    }

    fn into_nodes(self) -> Vec<Node> {
        let mut out = Vec::new();
        for (name, CmdGroup { leaf, children }) in self.children {
            let mut node = leaf.unwrap_or_else(|| Node::new("cmd").arg(&name));
            for child in (CmdGroup {
                leaf: None,
                children,
            })
            .into_nodes()
            {
                node.push(child);
            }
            out.push(node);
        }
        out
    }
}

fn method_path(method: &str, flat: bool) -> Vec<String> {
    if flat {
        return vec![kebab_case(method)];
    }
    let parts: Vec<String> = method
        .split(['/', ':', '.'])
        .map(kebab_case)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        vec![kebab_case(method)]
    } else {
        parts
    }
}

fn word(s: &str) -> String {
    let w = kebab_case(s);
    if w.is_empty() { "rpc".to_string() } else { w }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transforms_openrpc_13_into_valid_usage_and_rpc_kdl() {
        let doc = json!({
            "openrpc": "1.3.2",
            "info": { "title": "Agent Client Protocol", "version": "0.1.0" },
            "methods": [
                {
                    "name": "session/prompt",
                    "summary": "Send a prompt turn to an active ACP session",
                    "paramStructure": "by-name",
                    "params": [
                        {
                            "name": "sessionId",
                            "required": true,
                            "schema": { "type": "string" }
                        },
                        {
                            "name": "prompt",
                            "required": true,
                            "schema": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "type": { "type": "string" },
                                        "text": { "type": "string" }
                                    },
                                    "required": ["type"]
                                }
                            }
                        }
                    ],
                    "result": {
                        "name": "result",
                        "schema": {
                            "type": "object",
                            "properties": {
                                "stopReason": { "type": "string" }
                            },
                            "required": ["stopReason"]
                        }
                    }
                }
            ]
        });
        let out = transform(
            &doc,
            &Options {
                name: Some("acp".into()),
                transport: Some("stdio".into()),
                command: Some("agy".into()),
                args: vec!["acp".into(), "--stdio".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("openrpc-usage-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("acp.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            parsed.cmd.subcommands["session"]
                .subcommands
                .contains_key("prompt")
        );
        assert!(out.rpc.contains("transport \"stdio\""));
        assert!(
            out.rpc
                .contains("cmd \"session prompt\" method=\"session/prompt\"")
        );
        assert!(
            out.schemas
                .contains_key("schemas/session-prompt.schema.json")
        );
        assert!(
            out.schemas
                .contains_key("schemas/session-prompt.input.schema.json")
        );
    }

    #[test]
    fn transforms_cdp_protocol_with_domain_filter_and_cross_domain_refs() {
        let cdp_doc = json!({
            "version": { "major": "1", "minor": "3" },
            "domains": [
                {
                    "domain": "Network",
                    "types": [
                        { "id": "LoaderId", "type": "string" }
                    ],
                    "commands": [
                        { "name": "enable", "description": "Enable network tracking." }
                    ]
                },
                {
                    "domain": "Page",
                    "types": [
                        { "id": "FrameId", "type": "string" },
                        {
                            "id": "TransitionType",
                            "type": "string",
                            "enum": ["link", "typed", "reload"]
                        },
                        {
                            "id": "Viewport",
                            "type": "object",
                            "properties": [
                                { "name": "x", "type": "number" },
                                { "name": "y", "type": "number" }
                            ]
                        }
                    ],
                    "commands": [
                        {
                            "name": "navigate",
                            "description": "Navigate current page to URL.",
                            "parameters": [
                                { "name": "url", "type": "string" },
                                { "name": "transitionType", "$ref": "TransitionType", "optional": true },
                                { "name": "frameId", "$ref": "FrameId", "optional": true }
                            ],
                            "returns": [
                                { "name": "frameId", "$ref": "FrameId" },
                                { "name": "loaderId", "$ref": "Network.LoaderId", "optional": true }
                            ]
                        },
                        {
                            "name": "captureScreenshot",
                            "parameters": [
                                { "name": "clip", "$ref": "Viewport", "optional": true }
                            ],
                            "returns": [
                                { "name": "data", "type": "binary" }
                            ]
                        },
                        {
                            "name": "legacyRedirect",
                            "redirect": "Network"
                        }
                    ],
                    "events": [
                        {
                            "name": "loadEventFired",
                            "description": "Page load finished",
                            "parameters": [
                                { "name": "timestamp", "type": "number" }
                            ]
                        }
                    ]
                }
            ]
        });

        let out = transform(
            &cdp_doc,
            &Options {
                domains: vec!["Page".into()],
                endpoint: Some("ws://127.0.0.1:9222/devtools/browser/demo".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("openrpc-cdp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("cdp.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid CDP usage KDL");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(parsed.cmd.subcommands.contains_key("page"));
        assert!(!parsed.cmd.subcommands.contains_key("network"));
        let page_sub = &parsed.cmd.subcommands["page"].subcommands;
        assert!(page_sub.contains_key("navigate"));
        assert!(page_sub.contains_key("capture-screenshot"));
        assert!(!page_sub.contains_key("legacy-redirect"));

        // CDP events wired into `events page load-event-fired` + schema + `event=#true`.
        assert!(
            parsed.cmd.subcommands["events"].subcommands["page"]
                .subcommands
                .contains_key("load-event-fired")
        );
        assert!(
            out.rpc
                .contains(r#"cmd "events page load-event-fired" method="Page.loadEventFired" param_structure="by-name" event=#true"#),
            "{}",
            out.rpc
        );
        let ev_schema = &out.schemas["schemas/events-page-load-event-fired.schema.json"];
        assert_eq!(
            ev_schema["properties"]["timestamp"]["type"],
            json!("number")
        );

        assert!(out.spec.contains(r#"choices "link" "typed" "reload""#));
        assert!(out.rpc.contains(r#"body_param "clip""#));
        assert!(out.rpc.contains(r#"transport "ws""#));
        assert!(out.rpc.contains("omit_jsonrpc #true"));
        assert!(
            out.rpc
                .contains(r#"cmd "page navigate" method="Page.navigate""#)
        );
        let nav_schema = &out.schemas["schemas/page-navigate.schema.json"];
        assert!(nav_schema["$defs"].get("Network_LoaderId").is_some());
        assert!(nav_schema["$defs"].get("Page_FrameId").is_some());
    }

    #[test]
    fn extracts_openrpc_method_errors_into_overlay_while_keeping_spec_canonical() {
        let doc = json!({
            "openrpc": "1.3.2",
            "info": { "title": "Tasks RPC", "version": "1.0.0" },
            "components": {
                "errors": {
                    "NotFound": {
                        "code": -32004,
                        "message": "Task not found",
                        "x-data-schema": {
                            "type": "object",
                            "required": ["id"],
                            "properties": { "id": { "type": "string" } }
                        }
                    }
                }
            },
            "methods": [
                {
                    "name": "tasks/get",
                    "params": [
                        { "name": "id", "required": true, "schema": { "type": "string" } }
                    ],
                    "result": {
                        "name": "task",
                        "schema": { "type": "object", "required": ["id"], "properties": { "id": { "type": "string" } } }
                    },
                    "errors": [
                        { "$ref": "#/components/errors/NotFound" },
                        { "code": -32602, "message": "Invalid params" }
                    ]
                }
            ]
        });
        let out = transform(&doc, &Options::default()).unwrap();
        assert!(!out.spec.contains("nusage-error"), "{}", out.spec);
        let overlay = out.errors_overlay.as_deref().expect("errors overlay");
        assert!(
            overlay.contains(r#"nusage-error "TaskNotFound" rpc_code=-32004"#),
            "{overlay}"
        );
        assert!(
            overlay.contains(r#"nusage-error "InvalidParams" rpc_code=-32602"#),
            "{overlay}"
        );
        assert!(
            out.schemas
                .contains_key("schemas/tasks-get.error.-32004.schema.json")
        );
    }

    #[test]
    fn handles_by_position_index_either_multi_complex_allof_ref_siblings_and_safe_effects() {
        let doc = json!({
            "openrpc": "1.3.2",
            "info": { "title": "Orders RPC", "version": "1.0.0" },
            "components": {
                "schemas": {
                    "BaseItem": {
                        "type": "object",
                        "properties": { "sku": { "type": "string" } }
                    },
                    "ItemPatch": {
                        "allOf": [
                            { "$ref": "#/components/schemas/BaseItem", "description": "Base item fields" },
                            { "type": "object", "properties": { "qty": { "type": "integer" } } }
                        ]
                    },
                    "Options": {
                        "type": "object",
                        "properties": { "dryRun": { "type": "boolean" } }
                    }
                }
            },
            "methods": [
                {
                    "name": "orders/update",
                    "paramStructure": "by-position",
                    "x-nusage-effect": "observe",
                    "params": [
                        { "name": "orderId", "required": true, "schema": { "type": "string" } },
                        { "name": "patch", "required": true, "schema": { "$ref": "#/components/schemas/ItemPatch" } },
                        { "name": "opts", "required": false, "schema": { "$ref": "#/components/schemas/Options" } }
                    ]
                },
                {
                    "name": "orders/watch",
                    "paramStructure": "either",
                    "x-streaming": true,
                    "x-nusage-effect": "mutate",
                    "params": [
                        { "name": "orderId", "required": true, "schema": { "type": "string" } }
                    ]
                }
            ]
        });

        let out = transform(
            &doc,
            &Options {
                auths: vec!["bearer".into()],
                ..Default::default()
            },
        )
        .unwrap();

        // `x-nusage-effect: "observe"` mapped to canonical Usage `effect="read"` (NOT invalid `effect="observe"`).
        assert!(out.spec.contains(r#"effect="read""#), "{}", out.spec);
        assert!(!out.spec.contains(r#"effect="observe""#), "{}", out.spec);
        assert!(!out.spec.contains(r#"effect="mutate""#), "{}", out.spec);

        // `by-position` emits true `index=1` on `body_param`, and 2nd complex param (`opts`) gets `--opts <json>` + `json=#true`.
        assert!(
            out.rpc.contains(r#"body_param "patch" schema="schemas/orders-update.input.schema.json" required=#true index=1"#),
            "{}",
            out.rpc
        );
        assert!(
            out.rpc.contains(r#"param "opts" flag="opts" json=#true"#),
            "{}",
            out.rpc
        );
        assert!(out.spec.contains("--opts <json>"), "{}", out.spec);

        // `paramStructure: "either"` and `x-streaming: true` preserved in `.rpc.kdl`.
        assert!(
            out.rpc
                .contains(r#"param_structure="either" streaming=#true"#),
            "{}",
            out.rpc
        );

        // `$ref` sibling `description` preserved in bundled schema.
        let patch_schema = &out.schemas["schemas/orders-update.input.schema.json"];
        assert_eq!(
            patch_schema["$defs"]["ItemPatch"]["allOf"][0]["description"],
            json!("Base item fields")
        );

        // Overlay has `nusage-require` and `nusage-effect`.
        let overlay = out.overlay.as_deref().unwrap();
        assert!(
            overlay.contains(
                r#"nusage-require "credential:orders-rpc" env="ORDERS_RPC_TOKEN" secret=#true"#
            ),
            "{overlay}"
        );
        assert!(
            overlay.contains(r#"nusage-effect "observe" authority="network""#),
            "{overlay}"
        );
        assert!(
            overlay.contains(r#"nusage-effect "mutate" authority="network""#),
            "{overlay}"
        );

        // Spec parses cleanly as canonical Usage KDL.
        let dir = std::env::temp_dir().join(format!("openrpc-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("orders.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid canonical usage KDL");
        assert!(
            parsed.cmd.subcommands["orders"]
                .subcommands
                .contains_key("update")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guards_recursive_combinator_schemas_without_stack_overflow() {
        let recursive = json!({
            "$defs": {
                "Node": {
                    "anyOf": [{ "$ref": "#/$defs/Node" }]
                }
            },
            "$ref": "#/$defs/Node"
        });
        assert_eq!(schema_primary_type(&recursive, &recursive), None);

        let doc = json!({
            "openrpc": "1.3.2",
            "info": { "title": "Recursive RPC", "version": "1.0.0" },
            "components": {
                "schemas": {
                    "Expr": {
                        "oneOf": [
                            { "$ref": "#/components/schemas/Expr" },
                            { "allOf": [{ "$ref": "#/components/schemas/Expr" }] }
                        ]
                    }
                }
            },
            "methods": [{
                "name": "eval/expr",
                "params": [{
                    "name": "expr",
                    "required": true,
                    "schema": { "$ref": "#/components/schemas/Expr" }
                }]
            }]
        });
        let out = transform(&doc, &Options::default()).unwrap();
        assert!(out.spec.contains(r#"cmd "expr""#), "{}", out.spec);
    }
}
