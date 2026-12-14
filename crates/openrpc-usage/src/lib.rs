//! An OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) document as a canonical Usage spec, with the `.rpc.kdl` wire mapping and bundled Draft 2020-12 JSON Schemas beside it.
//!
//! Works uniformly for HTTP JSON-RPC 2.0 services, persistent stdio JSON-RPC 2.0 protocols (including ACP and Effect RPC stdio), and JSON-RPC 2.0 over WebSocket (including CDP).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod cdp;

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Map, Value, json};

/// Options controlling the generated spec and `.rpc.kdl` mapping.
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
    /// Optional domain allowlist when transforming a Chrome DevTools Protocol `/json/protocol` document (case-insensitive, e.g. `["Page", "Network", "WebMCP"]`).
    pub domains: Vec<String>,
}

/// Generated canonical `.usage.kdl`, `.rpc.kdl`, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.rpc.kdl` wire mapping.
    pub rpc: String,
    /// Optional `nusage-error` overlay KDL generated when any OpenRPC method declares `errors`.
    pub errors_overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas keyed by relative path (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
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

/// Transform an OpenRPC 1.x or Chrome DevTools Protocol (`/json/protocol`) JSON document into a canonical Usage spec + `.rpc.kdl` + JSON Schemas.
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
    let mut err_tree = CmdGroup::default();
    let mut has_errors = false;

    for raw_method in &doc.methods {
        let method = resolve_method(effective_doc, raw_method)?;
        let path_parts = method_path(&method.name, options.flat);
        let slug = path_parts.join("-");

        let (s_cmd, r_cmd, e_cmd) =
            build_method_nodes(effective_doc, &method, &path_parts, &slug, &mut schemas)?;
        tree.insert(&path_parts, s_cmd);
        rpc_nodes.push(r_cmd);
        if let Some(e_cmd) = e_cmd {
            has_errors = true;
            err_tree.insert(&path_parts, e_cmd);
        }
    }

    spec_nodes.extend(tree.into_nodes());
    let errors_overlay = has_errors.then(|| render_nodes(&err_tree.into_nodes()));

    Ok(Transformed {
        spec: render_nodes(&spec_nodes),
        rpc: render_nodes(&rpc_nodes),
        errors_overlay,
        schemas,
    })
}

fn build_method_nodes(
    root: &Value,
    method: &MethodObj,
    path_parts: &[String],
    slug: &str,
    schemas: &mut BTreeMap<String, Value>,
) -> Result<(Node, Node, Option<Node>), Error> {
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
    if let Some(effect) = &method.nusage_effect {
        s_cmd = s_cmd.prop("effect", effect);
    }
    if method.deprecated {
        s_cmd = s_cmd.prop_bool("deprecated", true);
    }

    let param_structure = match method.param_structure.as_deref() {
        Some("by-position") => "by-position",
        _ => "by-name",
    };

    let mut r_cmd = Node::new("cmd")
        .arg(path_parts.join(" "))
        .prop("method", &method.name)
        .prop("param_structure", param_structure);
    if method.notification {
        r_cmd = r_cmd.prop_bool("notification", true);
    }

    let mut used_flags = BTreeSet::new();
    let mut body_assigned = false;

    for raw_param in &method.params {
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
            r_cmd.push(bp);
            continue;
        }

        let flag_name = unique_flag_name(kebab_case(&cd.name), &mut used_flags);
        let flag_node = schema_param_flag(&cd, &bundled, &flag_name);
        s_cmd.push(flag_node);
        r_cmd.push(Node::new("param").arg(&cd.name).prop("flag", &flag_name));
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
        out.push(Node::new("schema").prop("file", &schema_path));
        s_cmd.push(out);
    } else if !method.notification {
        s_cmd.push(
            Node::new("output")
                .arg("json")
                .prop("framing", "json")
                .prop_bool("default", true),
        );
    }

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

    Ok((s_cmd, r_cmd, e_cmd))
}

fn resolve_local_def<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    let mut cur = schema;
    for _ in 0..8 {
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
    let schema = resolve_local_def(schema, root);
    match schema.get("type") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).find(|t| *t != "null"),
        _ => schema
            .get("anyOf")
            .or_else(|| schema.get("oneOf"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .filter_map(|s| schema_primary_type(s, root))
                    .find(|t| *t != "null")
            }),
    }
}

fn is_complex_schema(schema: &Value) -> bool {
    let effective = resolve_local_def(schema, schema);
    match schema_primary_type(effective, schema) {
        Some("object") => true,
        Some("array") => effective
            .get("items")
            .map(|it| resolve_local_def(it, schema))
            .and_then(|it| schema_primary_type(it, schema))
            .is_some_and(|t| t == "object" || t == "array"),
        _ => effective.get("properties").is_some() || effective.get("oneOf").is_some(),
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
    root.pointer(pointer).ok_or_else(|| Error::Reference {
        at: at.to_string(),
        reference: reference.to_string(),
    })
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

/// Inline `#/components/schemas/...` `$ref`s into local `$defs` so every emitted schema file is self-contained Draft 2020-12 JSON Schema.
fn bundle_schema(root: &Value, schema: &Value, at: &str) -> Result<Value, Error> {
    let mut defs = Map::new();
    let mut visiting = BTreeSet::new();
    let mut rewritten = rewrite_refs(root, schema, at, &mut defs, &mut visiting)?;
    if let Some(obj) = rewritten.as_object_mut() {
        obj.entry("$schema".to_string()).or_insert_with(|| {
            Value::String("https://json-schema.org/draft/2020-12/schema".into())
        });
        if !defs.is_empty() {
            obj.insert("$defs".to_string(), Value::Object(defs));
        }
    }
    Ok(rewritten)
}

fn rewrite_refs(
    root: &Value,
    node: &Value,
    at: &str,
    defs: &mut Map<String, Value>,
    visiting: &mut BTreeSet<String>,
) -> Result<Value, Error> {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref")
                && let Some(def_name) = reference.strip_prefix("#/components/schemas/")
            {
                let clean_key = def_name.replace('/', "_");
                if !defs.contains_key(&clean_key) && visiting.insert(clean_key.clone()) {
                    let target = resolve_pointer(root, reference, at)?;
                    let resolved = rewrite_refs(root, target, at, defs, visiting)?;
                    defs.insert(clean_key.clone(), resolved);
                    visiting.remove(&clean_key);
                }
                return Ok(json!({ "$ref": format!("#/$defs/{clean_key}") }));
            }
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), rewrite_refs(root, v, at, defs, visiting)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(rewrite_refs(root, item, at, defs, visiting)?);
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

fn unique_flag_name(base: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut idx = 2usize;
    loop {
        let c = format!("{base}-{idx}");
        if used.insert(c.clone()) {
            return c;
        }
        idx += 1;
    }
}

fn kebab_case(s: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for ch in s.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            prev_lower = false;
        } else if ch.is_ascii_uppercase() {
            if prev_lower && !out.ends_with('-') {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(ch);
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        }
    }
    out.trim_matches('-').to_string()
}

fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone)]
struct Node {
    name: String,
    ty: Option<String>,
    args: Vec<PropVal>,
    props: Vec<(String, PropVal)>,
    children: Vec<Node>,
}

#[derive(Clone)]
enum PropVal {
    Str(String),
    Bool(bool),
    Int(i64),
}

impl Node {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ty: None,
            args: Vec::new(),
            props: Vec::new(),
            children: Vec::new(),
        }
    }

    fn ty(mut self, ty: impl Into<String>) -> Self {
        self.ty = Some(ty.into());
        self
    }

    fn arg(mut self, v: impl Into<String>) -> Self {
        self.args.push(PropVal::Str(v.into()));
        self
    }

    fn arg_bool(mut self, v: bool) -> Self {
        self.args.push(PropVal::Bool(v));
        self
    }

    fn prop(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.props.push((k.into(), PropVal::Str(v.into())));
        self
    }

    fn prop_bool(mut self, k: impl Into<String>, v: bool) -> Self {
        self.props.push((k.into(), PropVal::Bool(v)));
        self
    }

    fn prop_int(mut self, k: impl Into<String>, v: i64) -> Self {
        self.props.push((k.into(), PropVal::Int(v)));
        self
    }

    fn push(&mut self, child: Node) {
        self.children.push(child);
    }

    fn write(&self, indent: usize, out: &mut String) {
        for _ in 0..indent {
            out.push_str("    ");
        }
        out.push_str(&self.name);
        if let Some(ty) = &self.ty {
            out.push(' ');
            out.push('(');
            out.push_str(ty);
            out.push(')');
        }
        for (i, arg) in self.args.iter().enumerate() {
            if !(i == 0 && self.ty.is_some()) {
                out.push(' ');
            }
            match arg {
                PropVal::Str(s) => out.push_str(&kdl_str(s)),
                PropVal::Bool(b) => out.push_str(if *b { "#true" } else { "#false" }),
                PropVal::Int(n) => out.push_str(&n.to_string()),
            }
        }
        for (k, v) in &self.props {
            out.push(' ');
            out.push_str(k);
            out.push('=');
            match v {
                PropVal::Str(s) => out.push_str(&kdl_str(s)),
                PropVal::Bool(b) => out.push_str(if *b { "#true" } else { "#false" }),
                PropVal::Int(n) => out.push_str(&n.to_string()),
            }
        }
        if !self.children.is_empty() {
            out.push_str(" {\n");
            for child in &self.children {
                child.write(indent + 1, out);
            }
            for _ in 0..indent {
                out.push_str("    ");
            }
            out.push('}');
        }
        out.push('\n');
    }
}

fn render_nodes(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        node.write(0, &mut out);
    }
    out
}

fn kdl_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
                        { "name": "loadEventFired", "description": "Page load finished" }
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

        // Domain filter kept Page and omitted Network commands while resolving Network.LoaderId.
        assert!(parsed.cmd.subcommands.contains_key("page"));
        assert!(!parsed.cmd.subcommands.contains_key("network"));
        let page_sub = &parsed.cmd.subcommands["page"].subcommands;
        assert!(page_sub.contains_key("navigate"));
        assert!(page_sub.contains_key("capture-screenshot"));
        assert!(!page_sub.contains_key("legacy-redirect"));

        // `$ref` enum parameter (`TransitionType`) got Usage choices automatically.
        assert!(out.spec.contains(r#"choices "link" "typed" "reload""#));
        // `$ref` object parameter (`Viewport`) became a `body_param` with bundled schema.
        assert!(out.rpc.contains(r#"body_param "clip""#));
        assert!(out.rpc.contains(r#"transport "ws""#));
        assert!(out.rpc.contains("omit_jsonrpc #true"));
        assert!(
            out.rpc
                .contains(r#"cmd "page navigate" method="Page.navigate""#)
        );
        // Cross-domain `$ref` (`Network.LoaderId`) bundled cleanly into `$defs`.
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
}
