//! Convert an MCP server catalog (introspected via `rmcp` over stdio or Streamable HTTP, or loaded from a snapshot JSON) into a canonical `.usage.kdl` spec, `.mcp.kdl` wire mapping, and bundled Draft 2020-12 JSON Schemas.
//!
//! Models tools (with `nusage-effect` derived from `ToolAnnotations` and `outputSchema` wired to `output json`), resources (`resources list` / `resources read`), prompts (`prompts list` / `prompt <name>`), and MCP `completion/complete` as Usage `complete run=` providers.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};

use rmcp::model::{Prompt, Resource, Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::Value;

/// Options controlling the generated MCP spec and `.mcp.kdl` mapping.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec `name` (defaults to `"mcp"`).
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`).
    pub bin: Option<String>,
    /// Transport: `"stdio"` (default) or `"http"`.
    pub transport: Option<String>,
    /// Streamable HTTP endpoint URL (for `transport = "http"`).
    pub endpoint: Option<String>,
    /// Executable command (for `transport = "stdio"`).
    pub command: Option<String>,
    /// Arguments passed to the stdio executable.
    pub args: Vec<String>,
    /// Authentication schemes (`bearer`, `header:<Name>`).
    pub auths: Vec<String>,
    /// Emit a self-contained `usage mount run=` fragment (omits top-level `name`/`bin` and external `schemas/*.schema.json` file references so stdout or `/usage.kdl` parses from any cwd).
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
    /// Declared MCP prompts (`prompts/list`).
    #[serde(default)]
    pub prompts: Vec<Prompt>,
}

/// Generated canonical `.usage.kdl`, `.mcp.kdl` mapping, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.mcp.kdl` mapping.
    pub mcp: String,
    /// Bundled Draft 2020-12 JSON Schemas (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

/// Errors while projecting an MCP catalog.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Snapshot JSON failed to deserialize.
    #[error("invalid MCP catalog JSON: {0}")]
    Snapshot(String),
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
    for auth in &options.auths {
        if let Some((kind, param)) = auth.split_once(':') {
            mcp_nodes.push(Node::new("auth").arg(kind).prop("name", param));
        } else {
            mcp_nodes.push(Node::new("auth").arg(auth));
        }
    }

    let mut schemas = BTreeMap::new();
    let mut used_cmds = BTreeSet::new();

    for tool in &catalog.tools {
        let cmd_name = unique_name(kebab_case(&tool.name), &mut used_cmds);
        let (s_cmd, m_cmd) = build_tool_nodes(tool, &cmd_name, &mut schemas, options.mount);
        spec_nodes.push(s_cmd);
        mcp_nodes.push(m_cmd);
    }

    // Resources subgroup (when server declares any resources)
    if !catalog.resources.is_empty() {
        let mut res_group = Node::new("cmd")
            .arg("resources")
            .prop("help", "Inspect and read MCP server resources");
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

        let mut res_read = Node::new("cmd")
            .arg("read")
            .prop("help", "Read an MCP resource by URI")
            .prop("effect", "read");
        let mut uri_arg = Node::new("arg").arg("<uri>").prop("help", "Resource URI");
        let mut choices = Node::new("choices").prop_bool("strict", false);
        for r in &catalog.resources {
            choices = choices.arg(&r.uri);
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
                .arg("resources list")
                .prop("kind", "resources_list"),
        );
        mcp_nodes.push(
            Node::new("cmd")
                .arg("resources read")
                .prop("kind", "resource_read")
                .prop("uri_arg", "uri"),
        );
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
    }

    Ok(Transformed {
        spec: render_nodes(&spec_nodes),
        mcp: render_nodes(&mcp_nodes),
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
    let target = if transport == "http" {
        options.endpoint.as_deref()?
    } else {
        options.command.as_deref()?
    };
    let args_json = serde_json::to_string(&options.args).ok()?;
    Some(format!(
        "nus mcp complete --transport {transport} --target '{}' --args-json '{}' --ref-kind {ref_kind} --ref-name '{}' --arg-name '{}' --prefix \"\" 2>/dev/null || true",
        target.replace('\'', "'\\''"),
        args_json.replace('\'', "'\\''"),
        ref_name.replace('\'', "'\\''"),
        arg_name.replace('\'', "'\\''"),
    ))
}

fn build_tool_nodes(
    tool: &Tool,
    cmd_name: &str,
    schemas: &mut BTreeMap<String, Value>,
    mount: bool,
) -> (Node, Node) {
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

    let mut m_cmd = Node::new("cmd")
        .arg(cmd_name)
        .prop("kind", "tool")
        .prop("target", tool.name.as_ref());

    let required_set: BTreeSet<&str> = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let props: BTreeMap<&str, &Value> = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.as_str(), v)).collect())
        .unwrap_or_default();

    let mut has_complex = false;
    let mut complex_required = false;
    let mut used_flags = BTreeSet::new();

    for (prop_name, prop_schema) in &props {
        let is_req = required_set.contains(prop_name);
        if is_complex_schema(prop_schema) {
            has_complex = true;
            if is_req {
                complex_required = true;
            }
            if mount {
                let flag_name = unique_name(kebab_case(prop_name), &mut used_flags);
                s_cmd.push(complex_schema_flag(prop_schema, &flag_name, is_req));
                m_cmd.push(Node::new("arg").arg(*prop_name).prop("flag", &flag_name));
            }
            continue;
        }
        let flag_name = unique_name(kebab_case(prop_name), &mut used_flags);
        s_cmd.push(schema_flag(prop_schema, &flag_name, is_req));
        m_cmd.push(Node::new("arg").arg(*prop_name).prop("flag", &flag_name));
    }

    if has_complex && !mount {
        let input_schema_path = format!("schemas/{cmd_name}.input.schema.json");
        let mut full_input = Value::Object(tool.input_schema.as_ref().clone());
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

    (s_cmd, m_cmd)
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

fn schema_primary_type(schema: &Value) -> Option<&str> {
    match schema.get("type") {
        Some(Value::String(s)) => Some(s.as_str()),
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).find(|t| *t != "null"),
        _ => None,
    }
}

fn is_complex_schema(schema: &Value) -> bool {
    match schema_primary_type(schema) {
        Some("object") => true,
        Some("array") => schema.get("items").is_some_and(|items| {
            matches!(schema_primary_type(items), Some("object" | "array"))
                || items.get("properties").is_some()
        }),
        _ => schema.get("properties").is_some(),
    }
}

fn complex_schema_flag(schema: &Value, flag_name: &str, required: bool) -> Node {
    let mut f = Node::new("flag").arg(format!("--{flag_name} <json>"));
    if required {
        f = f.prop_bool("required", true);
    }
    let kind = if schema_primary_type(schema) == Some("array") {
        "JSON array"
    } else {
        "JSON object"
    };
    let help = match schema
        .get("description")
        .and_then(Value::as_str)
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        Some(desc) => format!("{desc} ({kind})"),
        None => kind.to_string(),
    };
    f = f.prop("help", help);
    f
}

fn schema_flag(schema: &Value, flag_name: &str, required: bool) -> Node {
    let ty_str = schema_primary_type(schema);
    let is_array = ty_str == Some("array");
    let is_bool = ty_str == Some("boolean");
    let desc = schema
        .get("description")
        .and_then(Value::as_str)
        .map(one_line)
        .filter(|s| !s.is_empty());

    if is_bool && !required {
        let mut f = Node::new("flag").arg(format!("--{flag_name}"));
        if let Some(h) = desc {
            f = f.prop("help", h);
        }
        return f;
    }

    let placeholder = flag_name.replace('-', "_");
    let item_ty = if is_array {
        schema.get("items").and_then(schema_primary_type)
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
    if required {
        f = f.prop_bool("required", true);
    }
    if is_array {
        f = f.prop_bool("var", true);
    }
    if let Some(h) = desc {
        f = f.prop("help", h);
    }
    let enum_holder = if is_array {
        schema.get("items").unwrap_or(schema)
    } else {
        schema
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

/// Convert an MCP tool or property identifier into canonical kebab-case CLI naming.
pub fn kebab_case(s: &str) -> String {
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
    args: Vec<String>,
    props: Vec<(String, PropVal)>,
    children: Vec<Node>,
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
        self.args.push(v.into());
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
            out.push_str(&kdl_str(arg));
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
}
