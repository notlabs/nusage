//! Convert a Protobuf `FileDescriptorSet` (from `protoc --descriptor_set_out`, `buf build`, or live gRPC Server Reflection) into a canonical `.usage.kdl` spec, `.grpc.kdl` wire mapping, optional capability/effect overlay, and Draft 2020-12 JSON Schemas for request and response messages.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nusage_client::ClientPool;
use nusage_spec::emit::{
    Node, OutputBundle, kebab_case, one_line, parse_headers, render_nodes, unique_name,
};
use prost::Message;
use prost_reflect::{DescriptorPool, FieldDescriptor, FileDescriptor, Kind, MessageDescriptor};
use serde_json::{Map, Value, json};
use usage_rs::{Args, Run};

/// CLI arguments shared by `proto-usage` and `nus extract proto`.
///
/// Convert a Protobuf `FileDescriptorSet` (`.binpb` / `.pb`) or a live gRPC Server Reflection endpoint (`--reflect` / `--url`) into a canonical Usage spec, `.grpc.kdl` mapping, overlay, and JSON Schemas.
#[derive(Debug, Clone, Default, Args)]
pub struct CliArgs {
    /// Path to a compiled Protobuf `FileDescriptorSet` (`.binpb` / `.pb`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub descriptor: Option<PathBuf>,
    /// Live gRPC endpoint URL to introspect via gRPC Server Reflection (`v1` or `v1alpha`)
    #[usage(long, visible_alias = "url")]
    pub reflect: Option<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.grpc.kdl`, `descriptors.binpb`, and `schemas/`
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::DirPath)]
    pub out: Option<PathBuf>,
    /// Spec `name`
    #[usage(long)]
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`)
    #[usage(long)]
    pub bin: Option<String>,
    /// Default gRPC endpoint URL recorded in `.grpc.kdl` (defaults to `--reflect` URL)
    #[usage(long)]
    pub endpoint: Option<String>,
    /// Extra gRPC metadata headers (`key: value`, repeatable) for reflection
    #[usage(long)]
    pub header: Vec<String>,
    /// Auth scheme(s) recorded in `.grpc.kdl` (`bearer`, `header:<Name>`)
    #[usage(long)]
    pub auth: Vec<String>,
    /// Restrict generated commands to services matching these full-name prefixes (repeatable)
    #[usage(long)]
    pub service: Vec<String>,
}

impl CliArgs {
    /// Load or reflect the descriptor set, transform it, and write `--out` or print the spec.
    pub fn execute(&self) -> Result<(), String> {
        let (transformed, bytes) = extract_from_args(self)?;
        match &self.out {
            Some(out) => transformed.write_to(out, Some(&bytes)),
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

/// Load a Protobuf `FileDescriptorSet` from disk or live gRPC reflection and transform it.
pub fn extract_from_args(args: &CliArgs) -> Result<(Transformed, Vec<u8>), String> {
    let bytes = if let Some(url) = &args.reflect {
        let headers = parse_headers(&args.header)?;
        let pool = ClientPool::one_shot().map_err(|e| e.to_string())?;
        let fds = pool
            .block_on(pool.grpc.reflect_descriptor_set(url, &headers))
            .map_err(|e| e.to_string())?;
        fds.encode_to_vec()
    } else if let Some(path) = &args.descriptor {
        std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?
    } else {
        return Err(
            "provide a `FileDescriptorSet` path or `--reflect <url>` / `--url <url>`".into(),
        );
    };

    let endpoint = args.endpoint.clone().or_else(|| args.reflect.clone());
    let options = Options {
        name: args.name.clone(),
        bin: args.bin.clone(),
        endpoint,
        descriptor_file: Some("descriptors.binpb".into()),
        reflection: false,
        auths: args.auth.clone(),
        service_filter: args.service.clone(),
    };
    let transformed = transform_bytes(&bytes, &options).map_err(|e| e.to_string())?;
    Ok((transformed, bytes))
}

/// Options controlling the generated gRPC / Protobuf Usage spec and `.grpc.kdl` mapping.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec `name` (defaults to `"grpc"` or first service package).
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`).
    pub bin: Option<String>,
    /// Default gRPC endpoint URL recorded in `.grpc.kdl`.
    pub endpoint: Option<String>,
    /// Relative descriptor filename recorded in `.grpc.kdl` (e.g. `"descriptors.binpb"`).
    pub descriptor_file: Option<String>,
    /// Use live gRPC Server Reflection at runtime when no descriptor file is stored.
    pub reflection: bool,
    /// Optional auth schemes (`bearer`, `header:<Name>`, `basic`).
    pub auths: Vec<String>,
    /// Optional filter restricting generation to services whose full name starts with a prefix.
    pub service_filter: Vec<String>,
}

/// Generated canonical `.usage.kdl`, `.grpc.kdl` wire mapping, overlay, and JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Resolved spec `name` used as filename stem when writing to disk.
    pub name: String,
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.grpc.kdl` mapping.
    pub grpc: String,
    /// Optional capability/effect overlay (`nusage-require` and `nusage-effect`).
    pub overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

impl Transformed {
    /// Write the spec, `.grpc.kdl` mapping, optional overlay, descriptor bytes, and schemas into `out_dir`.
    pub fn write_to(&self, out_dir: &Path, descriptor_bytes: Option<&[u8]>) -> Result<(), String> {
        let stem = if self.name.is_empty() {
            "grpc"
        } else {
            self.name.as_str()
        };
        let extra_files = descriptor_bytes
            .map(|bytes| vec![("descriptors.binpb", bytes)])
            .unwrap_or_default();
        OutputBundle {
            name: stem,
            spec: &self.spec,
            sidecar_ext: "grpc",
            sidecar: &self.grpc,
            overlay: self.overlay.as_deref(),
            errors_overlay: None,
            schemas: &self.schemas,
            extra_files,
        }
        .write_to(out_dir)
    }
}

/// Errors produced while transforming a Protobuf descriptor set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Invalid binary `FileDescriptorSet`.
    #[error("invalid Protobuf FileDescriptorSet: {0}")]
    Descriptor(String),
    /// No gRPC services found in the descriptor set.
    #[error("Protobuf descriptor set declares no gRPC services")]
    NoServices,
}

/// Decode raw `FileDescriptorSet` bytes and transform all declared gRPC services into `.usage.kdl`, `.grpc.kdl`, optional overlay, and `schemas/*.schema.json`.
pub fn transform_bytes(bytes: &[u8], options: &Options) -> Result<Transformed, Error> {
    let pool = DescriptorPool::decode(bytes).map_err(|e| Error::Descriptor(e.to_string()))?;
    transform_pool(&pool, options)
}

/// Transform a loaded `prost_reflect::DescriptorPool` into `.usage.kdl`, `.grpc.kdl`, overlay, and schemas.
pub fn transform_pool(pool: &DescriptorPool, options: &Options) -> Result<Transformed, Error> {
    let mut services: Vec<_> = pool
        .services()
        .filter(|s| !s.full_name().starts_with("grpc.reflection."))
        .filter(|s| {
            options.service_filter.is_empty()
                || options
                    .service_filter
                    .iter()
                    .any(|p| s.full_name().starts_with(p))
        })
        .collect();
    services.sort_by(|a, b| a.full_name().cmp(b.full_name()));
    if services.is_empty() {
        return Err(Error::NoServices);
    }

    let name = options
        .name
        .clone()
        .unwrap_or_else(|| kebab_case(services[0].name()));
    let bin = options.bin.clone().unwrap_or_else(|| name.clone());

    let mut spec_nodes = vec![
        Node::new("name").arg(&name),
        Node::new("bin").arg(&bin),
        Node::new("about").arg(format!("{name} gRPC API")),
    ];

    let mut grpc_nodes = Vec::new();
    if let Some(ep) = &options.endpoint {
        grpc_nodes.push(Node::new("endpoint").arg(ep));
    }
    if let Some(desc) = &options.descriptor_file {
        grpc_nodes.push(Node::new("descriptor").arg(desc));
    }
    if options.reflection {
        grpc_nodes.push(Node::new("reflection").arg_bool(true));
    }
    for auth in &options.auths {
        if let Some((kind, param)) = auth.split_once(':') {
            grpc_nodes.push(Node::new("auth").arg(kind).prop("name", param));
        } else {
            grpc_nodes.push(Node::new("auth").arg(auth));
        }
    }

    let mut overlay_nodes = build_auth_requirements(&bin, &options.auths);
    let mut schemas = BTreeMap::new();
    let mut used_service_cmds = BTreeSet::new();

    for svc in services {
        let svc_cmd_name = unique_name(kebab_case(svc.name()), &mut used_service_cmds);
        let svc_help = source_comment_line(&svc.parent_file(), svc.path())
            .unwrap_or_else(|| format!("gRPC service {}", svc.full_name()));
        let mut s_group = Node::new("cmd").arg(&svc_cmd_name).prop("help", svc_help);
        let mut o_group = Node::new("cmd").arg(&svc_cmd_name);

        let mut methods: Vec<_> = svc.methods().collect();
        methods.sort_by(|a, b| a.name().cmp(b.name()));
        let mut used_methods = BTreeSet::new();

        for method in methods {
            let method_cmd = unique_name(kebab_case(method.name()), &mut used_methods);
            let slug = format!("{svc_cmd_name}-{method_cmd}");
            let streaming = match (method.is_client_streaming(), method.is_server_streaming()) {
                (false, false) => "unary",
                (false, true) => "server",
                (true, false) => "client",
                (true, true) => "bidi",
            };

            let method_help = source_comment_line(&method.parent_file(), method.path())
                .unwrap_or_else(|| format!("{} ({streaming})", method.full_name()));
            let (usage_effect, overlay_kind) = method_effect(&method);

            let mut s_cmd = Node::new("cmd")
                .arg(&method_cmd)
                .prop("help", method_help)
                .prop("effect", usage_effect);

            let mut o_cmd = Node::new("cmd").arg(&method_cmd);
            o_cmd.push(
                Node::new("nusage-effect")
                    .arg(overlay_kind)
                    .prop("authority", "network"),
            );
            o_group.push(o_cmd);

            let mut g_cmd = Node::new("cmd")
                .arg(format!("{svc_cmd_name} {method_cmd}"))
                .prop("service", svc.full_name())
                .prop("method", method.name())
                .prop("request", method.input().full_name())
                .prop("response", method.output().full_name())
                .prop("streaming", streaming);

            let input_desc = method.input();
            let mut used_flags = BTreeSet::new();
            let mut field_flags: BTreeMap<String, String> = BTreeMap::new();
            let mut has_complex = method.is_client_streaming();

            if !method.is_client_streaming() {
                for field in input_desc.fields() {
                    if is_scalar_or_enum_field(&field) {
                        let flag_name = unique_name(kebab_case(field.name()), &mut used_flags);
                        s_cmd.push(proto_field_flag(&field, &flag_name));
                        g_cmd.push(
                            Node::new("field")
                                .arg(field.json_name())
                                .prop("flag", &flag_name),
                        );
                        field_flags.insert(field.name().to_string(), flag_name);
                    } else {
                        has_complex = true;
                    }
                }

                // Protobuf `oneof` -> Usage mutually-exclusive flag groups.
                let mut used_groups = BTreeSet::new();
                for oneof in input_desc.oneofs() {
                    if oneof.is_synthetic() {
                        continue;
                    }
                    let members: Vec<String> = oneof
                        .fields()
                        .filter_map(|f| field_flags.get(f.name()).map(|fl| format!("--{fl}")))
                        .collect();
                    if members.len() >= 2 {
                        let group_name = unique_name(kebab_case(oneof.name()), &mut used_groups);
                        let mut grp = Node::new("group").arg(group_name);
                        for m in members {
                            grp = grp.arg(m);
                        }
                        s_cmd.push(grp);
                    }
                }
            }

            if has_complex {
                let req_path = format!("schemas/{slug}.request.schema.json");
                let mut req_schema = build_root_message_schema(&input_desc);
                if method.is_client_streaming() {
                    let defs = req_schema
                        .as_object_mut()
                        .and_then(|obj| obj.remove("$defs"));
                    let mut arr = Map::new();
                    arr.insert(
                        "$schema".into(),
                        Value::String("https://json-schema.org/draft/2020-12/schema".into()),
                    );
                    arr.insert("type".into(), Value::String("array".into()));
                    arr.insert("items".into(), req_schema);
                    if let Some(defs) = defs {
                        arr.insert("$defs".into(), defs);
                    }
                    req_schema = Value::Object(arr);
                } else if let Some(obj) = req_schema.as_object_mut() {
                    obj.insert(
                        "$schema".into(),
                        Value::String("https://json-schema.org/draft/2020-12/schema".into()),
                    );
                }
                schemas.insert(req_path.clone(), req_schema);
                g_cmd.push(
                    Node::new("body")
                        .prop("schema", &req_path)
                        .prop_bool("required", false),
                );
            }

            let resp_path = format!("schemas/{slug}.schema.json");
            let mut resp_schema = build_root_message_schema(&method.output());
            if let Some(obj) = resp_schema.as_object_mut() {
                obj.insert(
                    "$schema".into(),
                    Value::String("https://json-schema.org/draft/2020-12/schema".into()),
                );
            }
            schemas.insert(resp_path.clone(), resp_schema);

            let framing = if method.is_server_streaming() {
                "jsonl"
            } else {
                "json"
            };
            let mut out = Node::new("output")
                .arg("json")
                .prop("framing", framing)
                .prop_bool("default", true);
            out.push(Node::new("schema").prop("file", &resp_path));
            s_cmd.push(out);

            s_group.push(s_cmd);
            grpc_nodes.push(g_cmd);
        }

        spec_nodes.push(s_group);
        if !o_group.children.is_empty() {
            overlay_nodes.push(o_group);
        }
    }

    Ok(Transformed {
        name,
        spec: render_nodes(&spec_nodes),
        grpc: render_nodes(&grpc_nodes),
        overlay: (!overlay_nodes.is_empty()).then(|| render_nodes(&overlay_nodes)),
        schemas,
    })
}

fn method_effect(method: &prost_reflect::MethodDescriptor) -> (&'static str, &'static str) {
    // MethodOptions.IdempotencyLevel: 0=IDEMPOTENCY_UNKNOWN, 1=NO_SIDE_EFFECTS, 2=IDEMPOTENT
    match method
        .method_descriptor_proto()
        .options
        .as_ref()
        .and_then(|o| o.idempotency_level)
    {
        Some(1) => ("read", "observe"),
        Some(2) => ("write", "write"),
        _ => ("write", "mutate"),
    }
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
            .prop("help", format!("{bin} gRPC {help}"))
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

fn source_comment(file: &FileDescriptor, path: &[i32]) -> Option<String> {
    let sci = file.file_descriptor_proto().source_code_info.as_ref()?;
    for loc in &sci.location {
        if loc.path == path {
            let text = loc
                .leading_comments
                .as_deref()
                .or(loc.trailing_comments.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(t) = text {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn source_comment_line(file: &FileDescriptor, path: &[i32]) -> Option<String> {
    source_comment(file, path).map(|s| one_line(&s))
}

fn is_scalar_or_enum_field(field: &FieldDescriptor) -> bool {
    if field.is_map() {
        return false;
    }
    !matches!(field.kind(), Kind::Message(_))
}

fn proto_field_flag(field: &FieldDescriptor, flag_name: &str) -> Node {
    let help = source_comment_line(&field.parent_file(), field.path())
        .unwrap_or_else(|| format!("Protobuf field {}", field.name()));
    let is_list = field.is_list();
    if !is_list && matches!(field.kind(), Kind::Bool) {
        return Node::new("flag")
            .arg(format!("--{flag_name}"))
            .prop("help", help);
    }
    let placeholder = flag_name.replace('-', "_");
    let ty_annot = match field.kind() {
        Kind::Int32
        | Kind::Int64
        | Kind::Sint32
        | Kind::Sint64
        | Kind::Sfixed32
        | Kind::Sfixed64
        | Kind::Uint32
        | Kind::Uint64
        | Kind::Fixed32
        | Kind::Fixed64 => Some("int"),
        Kind::Float | Kind::Double => Some("float"),
        Kind::Bool => Some("bool"),
        _ => None,
    };
    let mut f = Node::new("flag")
        .arg(format!("--{flag_name} <{placeholder}>"))
        .prop("help", help);
    if let Some(t) = ty_annot {
        f = f.ty(t);
    }
    if is_list {
        f = f.prop_bool("var", true);
    }
    if let Kind::Enum(ed) = field.kind() {
        let mut c = Node::new("choices");
        for v in ed.values() {
            c = c.arg(v.name());
        }
        f.push(c);
    }
    f
}

/// Convert a Protobuf [`MessageDescriptor`] into a Draft 2020-12 JSON Schema (Proto3 JSON mapping), emitting `#/$defs` entries for recursive messages, Well-Known Type JSON encodings, `contentEncoding: "base64"` for `bytes`, `SourceCodeInfo` descriptions, and `oneOf` constraints for Protobuf `oneof` groups.
pub fn message_to_json_schema(msg: &MessageDescriptor, visiting: &mut BTreeSet<String>) -> Value {
    let mut builder = SchemaBuilder {
        active: visiting.clone(),
        recursive: BTreeSet::new(),
        defs: BTreeMap::new(),
    };
    let mut root = builder.build_message(msg, true);
    if !builder.defs.is_empty()
        && let Some(obj) = root.as_object_mut()
    {
        let defs_obj: Map<String, Value> = builder.defs.into_iter().collect();
        obj.insert("$defs".into(), Value::Object(defs_obj));
    }
    root
}

fn build_root_message_schema(msg: &MessageDescriptor) -> Value {
    message_to_json_schema(msg, &mut BTreeSet::new())
}

struct SchemaBuilder {
    active: BTreeSet<String>,
    recursive: BTreeSet<String>,
    defs: BTreeMap<String, Value>,
}

impl SchemaBuilder {
    fn build_message(&mut self, msg: &MessageDescriptor, is_root: bool) -> Value {
        let full = msg.full_name().to_string();
        if let Some(wkt) = well_known_type_schema(&full) {
            return wkt;
        }

        if !self.active.insert(full.clone()) {
            self.recursive.insert(full.clone());
            return json!({ "$ref": format!("#/$defs/{full}") });
        }

        let mut props = Map::new();
        for field in msg.fields() {
            let mut field_schema = self.build_field(&field);
            if let Some(desc) = source_comment(&field.parent_file(), field.path())
                && let Some(obj) = field_schema.as_object_mut()
                && !obj.contains_key("$ref")
            {
                obj.entry("description".to_string())
                    .or_insert(Value::String(desc));
            }
            props.insert(field.json_name().to_string(), field_schema);
        }
        self.active.remove(&full);

        let mut obj = Map::new();
        if let Some(desc) = source_comment(&msg.parent_file(), msg.path()) {
            obj.insert("description".into(), Value::String(desc));
        }
        obj.insert("type".into(), Value::String("object".into()));
        obj.insert("properties".into(), Value::Object(props));
        obj.insert("additionalProperties".into(), Value::Bool(true));

        let oneof_clauses = build_oneof_clauses(msg);
        if oneof_clauses.len() == 1 {
            obj.insert(
                "oneOf".into(),
                Value::Array(oneof_clauses.into_iter().next().unwrap()),
            );
        } else if oneof_clauses.len() > 1 {
            let all_of: Vec<Value> = oneof_clauses
                .into_iter()
                .map(|branches| json!({ "oneOf": branches }))
                .collect();
            obj.insert("allOf".into(), Value::Array(all_of));
        }

        let schema = Value::Object(obj);
        if self.recursive.contains(&full) {
            self.defs.insert(full.clone(), schema.clone());
            if is_root {
                schema
            } else {
                json!({ "$ref": format!("#/$defs/{full}") })
            }
        } else {
            schema
        }
    }

    fn build_field(&mut self, field: &FieldDescriptor) -> Value {
        if field.is_map()
            && let Kind::Message(entry) = field.kind()
            && let Some(val_field) = entry.get_field_by_name("value")
        {
            return json!({
                "type": "object",
                "additionalProperties": self.build_kind(&val_field.kind())
            });
        }
        let elem = self.build_kind(&field.kind());
        if field.is_list() {
            json!({ "type": "array", "items": elem })
        } else {
            elem
        }
    }

    fn build_kind(&mut self, kind: &Kind) -> Value {
        match kind {
            Kind::Bool => json!({ "type": "boolean" }),
            Kind::Int32
            | Kind::Int64
            | Kind::Sint32
            | Kind::Sint64
            | Kind::Sfixed32
            | Kind::Sfixed64
            | Kind::Uint32
            | Kind::Uint64
            | Kind::Fixed32
            | Kind::Fixed64 => json!({ "type": "integer" }),
            Kind::Float | Kind::Double => json!({ "type": "number" }),
            Kind::String => json!({ "type": "string" }),
            Kind::Bytes => json!({ "type": "string", "contentEncoding": "base64" }),
            Kind::Enum(ed) => {
                let vals: Vec<Value> = ed
                    .values()
                    .map(|v| Value::String(v.name().into()))
                    .collect();
                json!({ "type": "string", "enum": vals })
            }
            Kind::Message(m) => self.build_message(m, false),
        }
    }
}

fn well_known_type_schema(full_name: &str) -> Option<Value> {
    match full_name {
        "google.protobuf.Timestamp" => Some(json!({ "type": "string", "format": "date-time" })),
        "google.protobuf.Duration" | "google.protobuf.FieldMask" => {
            Some(json!({ "type": "string" }))
        }
        "google.protobuf.Struct" => Some(json!({ "type": "object", "additionalProperties": true })),
        "google.protobuf.Value" => Some(json!({})),
        "google.protobuf.ListValue" => Some(json!({ "type": "array" })),
        "google.protobuf.Empty" => Some(json!({ "type": "object" })),
        "google.protobuf.Any" => Some(json!({
            "type": "object",
            "required": ["@type"],
            "properties": {
                "@type": { "type": "string" }
            },
            "additionalProperties": true
        })),
        "google.protobuf.DoubleValue" | "google.protobuf.FloatValue" => {
            Some(json!({ "type": ["number", "null"] }))
        }
        "google.protobuf.Int32Value"
        | "google.protobuf.UInt32Value"
        | "google.protobuf.Int64Value"
        | "google.protobuf.UInt64Value" => Some(json!({ "type": ["integer", "null"] })),
        "google.protobuf.BoolValue" => Some(json!({ "type": ["boolean", "null"] })),
        "google.protobuf.StringValue" => Some(json!({ "type": ["string", "null"] })),
        "google.protobuf.BytesValue" => Some(json!({
            "type": ["string", "null"],
            "contentEncoding": "base64"
        })),
        _ => None,
    }
}

fn build_oneof_clauses(msg: &MessageDescriptor) -> Vec<Vec<Value>> {
    let mut clauses = Vec::new();
    for oneof in msg.oneofs() {
        if oneof.is_synthetic() {
            continue;
        }
        let names: Vec<String> = oneof.fields().map(|f| f.json_name().to_string()).collect();
        if names.len() < 2 {
            continue;
        }
        let mut branches = Vec::with_capacity(names.len() + 1);
        for chosen in &names {
            let others: Vec<Value> = names
                .iter()
                .filter(|n| *n != chosen)
                .map(|n| json!({ "required": [n] }))
                .collect();
            let not_others = if others.len() == 1 {
                others.into_iter().next().unwrap()
            } else {
                json!({ "anyOf": others })
            };
            branches.push(json!({
                "required": [chosen],
                "not": not_others
            }));
        }
        let any_set: Vec<Value> = names.iter().map(|n| json!({ "required": [n] })).collect();
        branches.push(json!({ "not": { "anyOf": any_set } }));
        clauses.push(branches);
    }
    clauses
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        MethodDescriptorProto, ServiceDescriptorProto,
        field_descriptor_proto::{Label, Type},
    };

    #[test]
    fn converts_protobuf_service_descriptor_into_valid_usage_and_grpc_kdl() {
        let req = DescriptorProto {
            name: Some("EchoRequest".into()),
            field: vec![FieldDescriptorProto {
                name: Some("message".into()),
                number: Some(1),
                label: Some(Label::Optional as i32),
                r#type: Some(Type::String as i32),
                json_name: Some("message".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let resp = DescriptorProto {
            name: Some("EchoReply".into()),
            field: vec![FieldDescriptorProto {
                name: Some("reply".into()),
                number: Some(1),
                label: Some(Label::Optional as i32),
                r#type: Some(Type::String as i32),
                json_name: Some("reply".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let svc = ServiceDescriptorProto {
            name: Some("EchoService".into()),
            method: vec![MethodDescriptorProto {
                name: Some("Say".into()),
                input_type: Some(".demo.EchoRequest".into()),
                output_type: Some(".demo.EchoReply".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fds = FileDescriptorSet {
            file: vec![FileDescriptorProto {
                name: Some("echo.proto".into()),
                package: Some("demo".into()),
                syntax: Some("proto3".into()),
                message_type: vec![req, resp],
                service: vec![svc],
                ..Default::default()
            }],
        };
        let bytes = fds.encode_to_vec();
        let out = transform_bytes(
            &bytes,
            &Options {
                name: Some("echo".into()),
                endpoint: Some("http://127.0.0.1:50051".into()),
                descriptor_file: Some("descriptors.binpb".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("proto-usage-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("echo.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            parsed.cmd.subcommands["echo-service"]
                .subcommands
                .contains_key("say")
        );
        assert!(
            out.grpc
                .contains("service=\"demo.EchoService\" method=\"Say\"")
        );
    }

    #[test]
    fn handles_oneof_wkts_bytes_recursive_defs_comments_and_idempotency() {
        use prost_types::{
            MethodOptions, OneofDescriptorProto, SourceCodeInfo, source_code_info::Location,
        };

        let wkt_file = FileDescriptorProto {
            name: Some("google/protobuf/wrappers.proto".into()),
            package: Some("google.protobuf".into()),
            syntax: Some("proto3".into()),
            message_type: [
                "Any",
                "FieldMask",
                "DoubleValue",
                "FloatValue",
                "Int64Value",
                "UInt64Value",
                "Int32Value",
                "UInt32Value",
                "BoolValue",
                "StringValue",
                "BytesValue",
            ]
            .into_iter()
            .map(|name| DescriptorProto {
                name: Some(name.into()),
                ..Default::default()
            })
            .collect(),
            ..Default::default()
        };

        let req = DescriptorProto {
            name: Some("LookupRequest".into()),
            oneof_decl: vec![
                OneofDescriptorProto {
                    name: Some("target".into()),
                    ..Default::default()
                },
                OneofDescriptorProto {
                    name: Some("_optional_note".into()),
                    ..Default::default()
                },
            ],
            field: vec![
                FieldDescriptorProto {
                    name: Some("by_id".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    oneof_index: Some(0),
                    json_name: Some("byId".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("by_slug".into()),
                    number: Some(2),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    oneof_index: Some(0),
                    json_name: Some("bySlug".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("optional_note".into()),
                    number: Some(3),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    oneof_index: Some(1),
                    proto3_optional: Some(true),
                    json_name: Some("optionalNote".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("raw_payload".into()),
                    number: Some(4),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Bytes as i32),
                    json_name: Some("rawPayload".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("mask".into()),
                    number: Some(5),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.FieldMask".into()),
                    json_name: Some("mask".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let tree_node = DescriptorProto {
            name: Some("TreeNode".into()),
            field: vec![
                FieldDescriptorProto {
                    name: Some("label".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("label".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("children".into()),
                    number: Some(2),
                    label: Some(Label::Repeated as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".demo.TreeNode".into()),
                    json_name: Some("children".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("payload".into()),
                    number: Some(3),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.Any".into()),
                    json_name: Some("payload".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("count".into()),
                    number: Some(4),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.Int32Value".into()),
                    json_name: Some("count".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("blob".into()),
                    number: Some(5),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.BytesValue".into()),
                    json_name: Some("blob".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("flag".into()),
                    number: Some(6),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.BoolValue".into()),
                    json_name: Some("flag".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("score".into()),
                    number: Some(7),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.DoubleValue".into()),
                    json_name: Some("score".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("note".into()),
                    number: Some(8),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.StringValue".into()),
                    json_name: Some("note".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let svc = ServiceDescriptorProto {
            name: Some("CatalogService".into()),
            method: vec![
                MethodDescriptorProto {
                    name: Some("GetNode".into()),
                    input_type: Some(".demo.LookupRequest".into()),
                    output_type: Some(".demo.TreeNode".into()),
                    options: Some(MethodOptions {
                        idempotency_level: Some(1), // NO_SIDE_EFFECTS
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                MethodDescriptorProto {
                    name: Some("PutNode".into()),
                    input_type: Some(".demo.LookupRequest".into()),
                    output_type: Some(".demo.TreeNode".into()),
                    options: Some(MethodOptions {
                        idempotency_level: Some(2), // IDEMPOTENT
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Protobuf SourceCodeInfo paths:
        // service[0] = [6, 0], method[0] = [6, 0, 2, 0]
        // message[0] = [4, 0], field[0] = [4, 0, 2, 0]
        let sci = SourceCodeInfo {
            location: vec![
                Location {
                    path: vec![6, 0],
                    leading_comments: Some(" Catalog tree operations.\n".into()),
                    ..Default::default()
                },
                Location {
                    path: vec![6, 0, 2, 0],
                    leading_comments: Some(" Fetch a tree node without side effects.\n".into()),
                    ..Default::default()
                },
                Location {
                    path: vec![4, 0, 2, 0],
                    leading_comments: Some(" Lookup node by ID.\n".into()),
                    ..Default::default()
                },
            ],
        };

        let fds = FileDescriptorSet {
            file: vec![
                wkt_file,
                FileDescriptorProto {
                    name: Some("catalog.proto".into()),
                    package: Some("demo".into()),
                    syntax: Some("proto3".into()),
                    dependency: vec!["google/protobuf/wrappers.proto".into()],
                    message_type: vec![req, tree_node],
                    service: vec![svc],
                    source_code_info: Some(sci),
                    ..Default::default()
                },
            ],
        };

        let out = transform_bytes(
            &fds.encode_to_vec(),
            &Options {
                name: Some("catalog".into()),
                auths: vec!["bearer".into()],
                ..Default::default()
            },
        )
        .unwrap();

        // SourceCodeInfo comments on service, method, and field flags.
        assert!(
            out.spec.contains("help=\"Catalog tree operations.\""),
            "{}",
            out.spec
        );
        assert!(
            out.spec
                .contains("help=\"Fetch a tree node without side effects.\""),
            "{}",
            out.spec
        );
        assert!(
            out.spec.contains("help=\"Lookup node by ID.\""),
            "{}",
            out.spec
        );

        // Oneof emits Usage mutually-exclusive flag group, skipping synthetic proto3 optional.
        assert!(
            out.spec
                .contains("group \"target\" \"--by-id\" \"--by-slug\""),
            "{}",
            out.spec
        );
        assert!(
            !out.spec.contains("group \"optional-note\""),
            "{}",
            out.spec
        );

        // MethodOptions.idempotency_level -> Usage effect + overlay nusage-effect + nusage-require.
        assert!(out.spec.contains("effect=\"read\""), "{}", out.spec);
        let overlay = out.overlay.as_deref().expect("overlay");
        assert!(
            overlay.contains(
                r#"nusage-require "credential:catalog" env="CATALOG_TOKEN" help="catalog gRPC authentication token" secret=#true"#
            ),
            "{overlay}"
        );
        assert!(
            overlay.contains("nusage-effect \"observe\" authority=\"network\""),
            "{overlay}"
        );
        assert!(
            overlay.contains("nusage-effect \"write\" authority=\"network\""),
            "{overlay}"
        );

        // Request schema: oneOf, bytes contentEncoding, FieldMask string, field description.
        let req_schema = &out.schemas["schemas/catalog-service-get-node.request.schema.json"];
        assert!(req_schema.get("oneOf").is_some(), "{req_schema}");
        assert_eq!(
            req_schema["properties"]["rawPayload"]["contentEncoding"],
            json!("base64")
        );
        assert_eq!(req_schema["properties"]["mask"]["type"], json!("string"));
        assert_eq!(
            req_schema["properties"]["byId"]["description"],
            json!("Lookup node by ID.")
        );

        // Response schema: recursive `#/$defs`, Any, and Wrapper types.
        let resp_schema = &out.schemas["schemas/catalog-service-get-node.schema.json"];
        assert_eq!(
            resp_schema["properties"]["children"]["items"]["$ref"],
            json!("#/$defs/demo.TreeNode")
        );
        assert!(
            resp_schema["$defs"]["demo.TreeNode"].is_object(),
            "{resp_schema}"
        );
        assert_eq!(
            resp_schema["properties"]["payload"]["required"],
            json!(["@type"])
        );
        assert_eq!(
            resp_schema["properties"]["count"]["type"],
            json!(["integer", "null"])
        );
        assert_eq!(
            resp_schema["properties"]["blob"]["contentEncoding"],
            json!("base64")
        );
        assert_eq!(
            resp_schema["properties"]["flag"]["type"],
            json!(["boolean", "null"])
        );
        assert_eq!(
            resp_schema["properties"]["score"]["type"],
            json!(["number", "null"])
        );
        assert_eq!(
            resp_schema["properties"]["note"]["type"],
            json!(["string", "null"])
        );

        // Spec parses cleanly with `usage::Spec`.
        let dir =
            std::env::temp_dir().join(format!("proto-usage-upgrade-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("catalog.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        let get_node = &parsed.cmd.subcommands["catalog-service"].subcommands["get-node"];
        assert_eq!(get_node.groups.len(), 1);
        assert_eq!(get_node.groups[0].name, "target");
    }
}
