//! JSON Schema flag types shared by client extractors and mounted argv conversion.

use crate::emit::Node;
use serde_json::Value;
use std::collections::BTreeSet;

/// Decode a UTF-8 URI component, keeping malformed input intact.
pub fn percent_decode(input: &str) -> String {
    percent_encoding::percent_decode_str(input)
        .decode_utf8()
        .map_or_else(|_| input.to_owned(), |value| value.into_owned())
}

/// Resolve a URI fragment as a JSON Pointer in the same document.
pub fn resolve_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = percent_encoding::percent_decode_str(reference.strip_prefix('#')?)
        .decode_utf8()
        .ok()?;
    root.pointer(&pointer)
}

/// Follow local references up to the recursion limit.
pub fn resolve_ref<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> &'a Value {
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

/// Whether a combinator arm represents only null.
pub fn schema_is_null_branch(schema: &Value, root: &Value, depth: usize) -> bool {
    if depth >= 16 {
        return false;
    }
    let resolved = resolve_ref(schema, root, depth);
    resolved.get("type").and_then(Value::as_str) == Some("null")
        || resolved.get("const").is_some_and(Value::is_null)
}

/// The first non-null JSON type, including types inferred from values.
pub fn schema_primary_type<'a>(
    schema: &'a Value,
    root: &'a Value,
    depth: usize,
) -> Option<&'a str> {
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

/// Find the item schema of an array, including nullable arrays.
pub fn schema_items<'a>(schema: &'a Value, root: &'a Value, depth: usize) -> Option<&'a Value> {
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
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect();
    }
    if let Some(c) = resolved.get("const") {
        return match c {
            Value::String(s) => vec![s.clone()],
            Value::Number(n) => vec![n.to_string()],
            Value::Bool(b) => vec![b.to_string()],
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

/// Scalar alternatives and completions for one flag value.
#[derive(Default)]
pub struct FlagType {
    /// Whether the flag accepts multiple values.
    pub repeated: bool,
    /// Non-null scalar alternatives in schema order.
    pub types: Vec<&'static str>,
    choices: Vec<String>,
    open: bool,
}

impl FlagType {
    /// Read a parameter or its array elements from a locally bundled schema.
    pub fn from_schema(schema: &Value, root: &Value) -> Self {
        let repeated = schema_primary_type(schema, root, 0) == Some("array");
        let item = if repeated {
            schema_items(schema, root, 0).unwrap_or(schema)
        } else {
            schema
        };
        let mut flag = Self {
            repeated,
            choices: schema_enum_values(item, root, 0),
            ..Self::default()
        };
        flag.collect(item, root, 0);
        flag
    }

    fn collect(&mut self, schema: &Value, root: &Value, depth: usize) {
        if depth >= 16 || schema_is_null_branch(schema, root, depth) {
            return;
        }
        let resolved = resolve_ref(schema, root, depth);
        if let Some(branches) = resolved
            .get("anyOf")
            .or_else(|| resolved.get("oneOf"))
            .and_then(Value::as_array)
        {
            for branch in branches {
                self.collect(branch, root, depth + 1);
            }
            return;
        }
        let fmt = schema_format(schema, root, depth);
        let mut scalar = false;
        let mut add = |ty: &str| {
            let name = match ty {
                "integer" => "int",
                "number" => "float",
                "boolean" => "bool",
                "string" if fmt == Some("date-time") => "datetime",
                "string" => "string",
                _ => return,
            };
            scalar = true;
            if !self.types.contains(&name) {
                self.types.push(name);
            }
        };
        if let Some(types) = resolved.get("type").and_then(Value::as_array) {
            for ty in types.iter().filter_map(Value::as_str) {
                add(ty);
            }
        } else {
            add(schema_primary_type(resolved, root, depth).unwrap_or("string"));
        }
        // A list or an object doesn't fit in this flag, so its choices stay complete.
        if scalar
            && resolved.get("enum").is_none()
            && resolved.get("const").is_none()
            && resolved.get("allOf").is_none()
        {
            self.open = true;
        }
    }

    /// Whether the flag takes any text, so that its type says nothing about the value.
    pub fn is_text(&self) -> bool {
        !self.repeated
            && self.choices.is_empty()
            && matches!(self.types.as_slice(), [] | ["string"])
    }

    /// Annotate a Usage argument or flag and attach its choices.
    pub fn annotate(&self, mut node: Node) -> Node {
        match self.types.as_slice() {
            [] | ["string"] => (),
            [single] => node = node.ty(*single),
            types => node = node.ty(format!("oneof<{}>", types.join(", "))),
        }
        if !self.choices.is_empty() {
            let mut choices = Node::new("choices").args(&self.choices);
            if self.open {
                choices = choices.prop_bool("strict", false);
            }
            node.push(choices);
        }
        node
    }
}

/// Emit a flag for a scalar or a repeated scalar in a protocol client.
pub fn schema_flag(
    schema: &Value,
    root: &Value,
    flag_name: &str,
    required: bool,
    mount: bool,
    desc: Option<String>,
) -> Node {
    let ty = FlagType::from_schema(schema, root);
    // Mounted argv preserves absence, while a Nu switch defaults to false.
    if mount && !ty.repeated && ty.types == ["bool"] && !required {
        let mut f = Node::new("flag").arg(format!("--{flag_name}"));
        if let Some(h) = desc {
            f = f.prop("help", h);
        }
        return f;
    }

    let placeholder = flag_name.replace('-', "_");
    let mut f = ty.annotate(Node::new("flag").arg(format!("--{flag_name} <{placeholder}>")));
    if required {
        f = f.prop_bool("required", true);
    }
    if ty.repeated {
        f = f.prop_bool("var", true);
    }
    if let Some(h) = desc {
        f = f.prop("help", h);
    }
    f
}
