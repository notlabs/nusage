//! Convert a Protobuf `FileDescriptorSet` (from `protoc --descriptor_set_out`, `buf build`, or live gRPC Server Reflection) into a canonical `.usage.kdl` spec, `.grpc.kdl` wire mapping, and Draft 2020-12 JSON Schemas for request and response messages.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};

use prost_reflect::{DescriptorPool, FieldDescriptor, Kind, MessageDescriptor};
use serde_json::{Map, Value, json};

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
    /// Optional auth schemes (`bearer`, `header:<Name>`).
    pub auths: Vec<String>,
    /// Optional filter restricting generation to services whose full name starts with any prefix.
    pub service_filter: Vec<String>,
}

/// Generated canonical `.usage.kdl`, `.grpc.kdl` wire mapping, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.grpc.kdl` mapping.
    pub grpc: String,
    /// Bundled Draft 2020-12 JSON Schemas (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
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

/// Decode raw `FileDescriptorSet` bytes and transform all declared gRPC services into `.usage.kdl` + `.grpc.kdl` + `schemas/*.schema.json`.
pub fn transform_bytes(bytes: &[u8], options: &Options) -> Result<Transformed, Error> {
    let pool = DescriptorPool::decode(bytes).map_err(|e| Error::Descriptor(e.to_string()))?;
    transform_pool(&pool, options)
}

/// Transform a loaded `prost_reflect::DescriptorPool` into `.usage.kdl` + `.grpc.kdl` + schemas.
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

    let mut schemas = BTreeMap::new();
    let mut used_service_cmds = BTreeSet::new();

    for svc in services {
        let svc_cmd_name = unique_name(kebab_case(svc.name()), &mut used_service_cmds);
        let mut s_group = Node::new("cmd")
            .arg(&svc_cmd_name)
            .prop("help", format!("gRPC service {}", svc.full_name()));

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

            let mut s_cmd = Node::new("cmd")
                .arg(&method_cmd)
                .prop("help", format!("{} ({streaming})", method.full_name()));

            let mut g_cmd = Node::new("cmd")
                .arg(format!("{svc_cmd_name} {method_cmd}"))
                .prop("service", svc.full_name())
                .prop("method", method.name())
                .prop("request", method.input().full_name())
                .prop("response", method.output().full_name())
                .prop("streaming", streaming);

            let input_desc = method.input();
            let mut used_flags = BTreeSet::new();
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
                    } else {
                        has_complex = true;
                    }
                }
            }

            if has_complex {
                let req_path = format!("schemas/{slug}.request.schema.json");
                let mut req_schema = message_to_json_schema(&input_desc, &mut BTreeSet::new());
                if method.is_client_streaming() {
                    req_schema = json!({
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "array",
                        "items": req_schema
                    });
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
            let mut resp_schema = message_to_json_schema(&method.output(), &mut BTreeSet::new());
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
    }

    Ok(Transformed {
        spec: render_nodes(&spec_nodes),
        grpc: render_nodes(&grpc_nodes),
        schemas,
    })
}

fn is_scalar_or_enum_field(field: &FieldDescriptor) -> bool {
    if field.is_map() {
        return false;
    }
    !matches!(field.kind(), Kind::Message(_))
}

fn proto_field_flag(field: &FieldDescriptor, flag_name: &str) -> Node {
    let is_list = field.is_list();
    if !is_list && matches!(field.kind(), Kind::Bool) {
        return Node::new("flag")
            .arg(format!("--{flag_name}"))
            .prop("help", format!("Protobuf field {}", field.name()));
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
        .prop("help", format!("Protobuf field {}", field.name()));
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

/// Convert a Protobuf [`MessageDescriptor`] into a Draft 2020-12 JSON Schema (Proto3 JSON mapping).
pub fn message_to_json_schema(msg: &MessageDescriptor, visiting: &mut BTreeSet<String>) -> Value {
    let full = msg.full_name().to_string();
    // Well-known Protobuf types with special Proto3 JSON encodings
    match full.as_str() {
        "google.protobuf.Timestamp" => {
            return json!({ "type": "string", "format": "date-time" });
        }
        "google.protobuf.Duration" => return json!({ "type": "string" }),
        "google.protobuf.Struct" => {
            return json!({ "type": "object", "additionalProperties": true });
        }
        "google.protobuf.Value" => return json!({}),
        "google.protobuf.ListValue" => return json!({ "type": "array" }),
        "google.protobuf.Empty" => return json!({ "type": "object" }),
        _ => {}
    }

    if !visiting.insert(full.clone()) {
        return json!({ "type": "object", "additionalProperties": true });
    }

    let mut props = Map::new();
    for field in msg.fields() {
        let field_schema = field_to_json_schema(&field, visiting);
        props.insert(field.json_name().to_string(), field_schema);
    }
    visiting.remove(&full);

    json!({
        "type": "object",
        "properties": props,
        "additionalProperties": true
    })
}

fn field_to_json_schema(field: &FieldDescriptor, visiting: &mut BTreeSet<String>) -> Value {
    if field.is_map()
        && let Kind::Message(entry) = field.kind()
        && let Some(val_field) = entry.get_field_by_name("value")
    {
        return json!({
            "type": "object",
            "additionalProperties": kind_to_json_schema(&val_field.kind(), visiting)
        });
    }
    let elem = kind_to_json_schema(&field.kind(), visiting);
    if field.is_list() {
        json!({ "type": "array", "items": elem })
    } else {
        elem
    }
}

fn kind_to_json_schema(kind: &Kind, visiting: &mut BTreeSet<String>) -> Value {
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
        Kind::String | Kind::Bytes => json!({ "type": "string" }),
        Kind::Enum(ed) => {
            let vals: Vec<Value> = ed
                .values()
                .map(|v| Value::String(v.name().into()))
                .collect();
            json!({ "type": "string", "enum": vals })
        }
        Kind::Message(m) => message_to_json_schema(m, visiting),
    }
}

fn unique_name(base: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut i = 2usize;
    loop {
        let c = format!("{base}-{i}");
        if used.insert(c.clone()) {
            return c;
        }
        i += 1;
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

#[derive(Clone)]
struct Node {
    name: String,
    ty: Option<String>,
    args: Vec<ArgVal>,
    props: Vec<(String, PropVal)>,
    children: Vec<Node>,
}

#[derive(Clone)]
enum ArgVal {
    Str(String),
    Bool(bool),
}

#[derive(Clone)]
enum PropVal {
    Str(String),
    Bool(bool),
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
        self.args.push(ArgVal::Str(v.into()));
        self
    }

    fn arg_bool(mut self, v: bool) -> Self {
        self.args.push(ArgVal::Bool(v));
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
                ArgVal::Str(s) => out.push_str(&kdl_str(s)),
                ArgVal::Bool(b) => out.push_str(if *b { "#true" } else { "#false" }),
            }
        }
        for (k, v) in &self.props {
            out.push(' ');
            out.push_str(k);
            out.push('=');
            match v {
                PropVal::Str(s) => out.push_str(&kdl_str(s)),
                PropVal::Bool(b) => out.push_str(if *b { "#true" } else { "#false" }),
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
}
