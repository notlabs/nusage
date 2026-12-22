//! Convert Chrome DevTools Protocol (`/json/protocol`) schemas into OpenRPC 1.3.2 JSON so [`crate::transform`] emits canonical `.usage.kdl`, `.rpc.kdl`, and Draft 2020-12 JSON Schemas.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::Error;

/// Returns `true` when `doc` looks like a Chrome DevTools Protocol `/json/protocol` descriptor rather than an OpenRPC 1.x document.
pub fn is_cdp_protocol(doc: &Value) -> bool {
    doc.get("openrpc").is_none() && doc.get("domains").and_then(Value::as_array).is_some()
}

/// Convert a Chrome DevTools Protocol `/json/protocol` JSON document into an OpenRPC 1.3.2 JSON document.
///
/// When `domains` is non-empty, only commands belonging to those domain names (matched case-insensitively) are emitted as OpenRPC methods, while all domain `types` are still included in `components.schemas` so cross-domain `$ref`s always resolve.
pub fn to_openrpc(cdp: &Value, domains: &[String]) -> Result<Value, Error> {
    let raw_domains = cdp
        .get("domains")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::Document("CDP protocol document is missing `domains` array".into())
        })?;

    let version = match cdp.get("version") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => {
            let major = obj.get("major").and_then(Value::as_str).unwrap_or("1");
            let minor = obj.get("minor").and_then(Value::as_str).unwrap_or("3");
            format!("{major}.{minor}")
        }
        _ => "1.3".to_string(),
    };

    let wanted: BTreeSet<String> = domains
        .iter()
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();

    let mut schemas = Map::new();
    let mut available_domains = Vec::new();

    // Pass 1: register all types from every domain so cross-domain `$ref`s resolve cleanly even
    // when filtering commands to a subset of domains.
    for domain_val in raw_domains {
        let Some(domain_name) = domain_val.get("domain").and_then(Value::as_str) else {
            continue;
        };
        available_domains.push(domain_name.to_string());
        if let Some(types) = domain_val.get("types").and_then(Value::as_array) {
            for ty in types {
                let Some(id) = ty.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let key = format!("{domain_name}_{id}");
                schemas.insert(key, cdp_type_to_schema(domain_name, ty));
            }
        }
    }

    // Pass 2: convert commands (and record event metadata under `x-events`).
    let mut methods = Vec::new();
    let mut events = Vec::new();
    let mut matched_domains = 0usize;

    for domain_val in raw_domains {
        let Some(domain_name) = domain_val.get("domain").and_then(Value::as_str) else {
            continue;
        };
        if !wanted.is_empty() && !wanted.contains(&domain_name.to_ascii_lowercase()) {
            continue;
        }
        matched_domains += 1;

        if let Some(commands) = domain_val.get("commands").and_then(Value::as_array) {
            for cmd in commands {
                if cmd.get("redirect").and_then(Value::as_str).is_some() {
                    continue;
                }
                let Some(cmd_name) = cmd.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let mut method = Map::new();
                method.insert(
                    "name".into(),
                    Value::String(format!("{domain_name}.{cmd_name}")),
                );
                method.insert("paramStructure".into(), Value::String("by-name".into()));
                if let Some(desc) = cmd.get("description").and_then(Value::as_str) {
                    method.insert("summary".into(), Value::String(desc.to_string()));
                }
                if cmd
                    .get("deprecated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    method.insert("deprecated".into(), Value::Bool(true));
                }

                let params: Vec<Value> = cmd
                    .get("parameters")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| cdp_param_to_descriptor(domain_name, p))
                            .collect()
                    })
                    .unwrap_or_default();
                method.insert("params".into(), Value::Array(params));

                let result_schema = cdp_returns_to_schema(
                    domain_name,
                    cmd.get("returns").and_then(Value::as_array),
                );
                method.insert(
                    "result".into(),
                    json!({
                        "name": "result",
                        "schema": result_schema,
                    }),
                );

                methods.push(Value::Object(method));
            }
        }

        if let Some(raw_events) = domain_val.get("events").and_then(Value::as_array) {
            for ev in raw_events {
                if let Some(ev_name) = ev.get("name").and_then(Value::as_str) {
                    let mut entry = Map::new();
                    entry.insert(
                        "name".into(),
                        Value::String(format!("{domain_name}.{ev_name}")),
                    );
                    if let Some(desc) = ev.get("description").and_then(Value::as_str) {
                        entry.insert("description".into(), Value::String(desc.to_string()));
                    }
                    let ev_schema = cdp_returns_to_schema(
                        domain_name,
                        ev.get("parameters").and_then(Value::as_array),
                    );
                    entry.insert("schema".into(), ev_schema);
                    events.push(Value::Object(entry));
                }
            }
        }
    }

    if !wanted.is_empty() && matched_domains == 0 {
        return Err(Error::Document(format!(
            "no CDP domains matched {:?} (available: {})",
            domains,
            available_domains.join(", ")
        )));
    }

    let mut doc = json!({
        "openrpc": "1.3.2",
        "info": {
            "title": "cdp",
            "version": version,
            "description": "Chrome DevTools Protocol"
        },
        "methods": methods,
        "components": {
            "schemas": Value::Object(schemas)
        }
    });
    if !events.is_empty()
        && let Some(obj) = doc.as_object_mut()
    {
        obj.insert("x-events".into(), Value::Array(events));
    }
    Ok(doc)
}

fn cdp_param_to_descriptor(domain: &str, param: &Value) -> Option<Value> {
    let name = param.get("name").and_then(Value::as_str)?;
    let optional = param
        .get("optional")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut cd = Map::new();
    cd.insert("name".into(), Value::String(name.to_string()));
    cd.insert("required".into(), Value::Bool(!optional));
    if let Some(desc) = param.get("description").and_then(Value::as_str) {
        cd.insert("summary".into(), Value::String(desc.to_string()));
    }
    cd.insert("schema".into(), cdp_type_to_schema(domain, param));
    Some(Value::Object(cd))
}

fn cdp_returns_to_schema(domain: &str, returns: Option<&Vec<Value>>) -> Value {
    let Some(items) = returns else {
        return json!({ "type": "object", "additionalProperties": true });
    };
    if items.is_empty() {
        return json!({ "type": "object", "additionalProperties": true });
    }
    let mut props = Map::new();
    let mut required = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let optional = item
            .get("optional")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !optional {
            required.push(Value::String(name.to_string()));
        }
        props.insert(name.to_string(), cdp_type_to_schema(domain, item));
    }
    let mut obj = Map::new();
    obj.insert("type".into(), Value::String("object".into()));
    obj.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        obj.insert("required".into(), Value::Array(required));
    }
    obj.insert("additionalProperties".into(), Value::Bool(true));
    Value::Object(obj)
}

fn cdp_ref(domain: &str, raw_ref: &str) -> String {
    if let Some((other_domain, ty)) = raw_ref.split_once('.') {
        format!("#/components/schemas/{other_domain}_{ty}")
    } else {
        format!("#/components/schemas/{domain}_{raw_ref}")
    }
}

fn cdp_type_to_schema(domain: &str, node: &Value) -> Value {
    if let Some(raw_ref) = node.get("$ref").and_then(Value::as_str) {
        return json!({ "$ref": cdp_ref(domain, raw_ref) });
    }

    let mut out = Map::new();
    if let Some(desc) = node.get("description").and_then(Value::as_str) {
        out.insert("description".into(), Value::String(desc.to_string()));
    }

    match node.get("type").and_then(Value::as_str) {
        Some("string") => {
            out.insert("type".into(), Value::String("string".into()));
            if let Some(en) = node.get("enum").and_then(Value::as_array) {
                out.insert("enum".into(), Value::Array(en.clone()));
            }
        }
        Some("integer") => {
            out.insert("type".into(), Value::String("integer".into()));
        }
        Some("number") => {
            out.insert("type".into(), Value::String("number".into()));
        }
        Some("boolean") => {
            out.insert("type".into(), Value::String("boolean".into()));
        }
        Some("binary") => {
            out.insert("type".into(), Value::String("string".into()));
            out.insert("contentEncoding".into(), Value::String("base64".into()));
        }
        Some("array") => {
            out.insert("type".into(), Value::String("array".into()));
            if let Some(items) = node.get("items") {
                out.insert("items".into(), cdp_type_to_schema(domain, items));
            }
        }
        Some("object") => {
            out.insert("type".into(), Value::String("object".into()));
            if let Some(raw_props) = node.get("properties").and_then(Value::as_array) {
                let mut props = Map::new();
                let mut required = Vec::new();
                for prop in raw_props {
                    let Some(name) = prop.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let optional = prop
                        .get("optional")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !optional {
                        required.push(Value::String(name.to_string()));
                    }
                    props.insert(name.to_string(), cdp_type_to_schema(domain, prop));
                }
                out.insert("properties".into(), Value::Object(props));
                if !required.is_empty() {
                    out.insert("required".into(), Value::Array(required));
                }
            }
            out.insert("additionalProperties".into(), Value::Bool(true));
        }
        Some("any") | None => {
            // Unconstrained JSON value — valid Draft 2020-12 schema without `type`.
        }
        Some(other) => {
            out.insert("type".into(), Value::String(other.to_string()));
        }
    }

    Value::Object(out)
}
