//! The HTTP mapping beside a spec: `<name>.http.kdl`, as `nus extract openapi` writes it, saying what the call of each command sends.
//! The spec is a usage spec like any binary's, and usage reads it alone; the mapping is nusage's, read here, and holds what usage's grammar has no place for: the method, the path with its `{params}`, where each parameter goes on the wire, the request body, and the service's base URL and authentication.
//!
//! ```kdl
//! base "https://petstore.example.com/v1"
//! auth "bearer"
//! cmd "list-pets" method="get" path="/pets" {
//!     query "limit" flag="limit"
//!     header "X-Request-Id" flag="x-request-id"
//! }
//! cmd "show-pet-by-id" method="get" path="/pets/{petId}" {
//!     path "petId" arg="pet-id"
//! }
//! cmd "create-pets" method="post" path="/pets" {
//!     body "application/json" schema="schemas/create-pets.body.schema.json" required=#true
//! }
//! ```
//!
//! A `path`, `query` or `header` node names the parameter as the wire has it, and the positional (`arg=`) or flag (`flag=`) of the spec that carries it, by usage's name.
//! A `body` names the media type, the schema file beside the mapping when the body has one, and whether the call must send one.
//! An `auth` is `bearer`, `basic`, or `header` or `query` with the `name=` the key goes under.
//! A command's own `auth` nodes replace those of the service for that request.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};
use usage::kdl::{KdlDocument, KdlNode};

use crate::{CommandPath, CommandRequirements, Diagnostic};

/// OpenAPI writes the required variables beside the mapping.
/// Read only requirements here, so discovering a bundle cannot load commands or run a mount.
pub fn sibling_requirements(source: &Path) -> Result<CommandRequirements, Diagnostic> {
    let Some(stem) = source
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".usage.kdl"))
    else {
        return Ok(CommandRequirements::new());
    };
    let overlay = source.with_file_name(format!("{stem}.overlay.kdl"));
    match fs::read_to_string(&overlay) {
        Ok(text) => crate::require::parse_catalog_kdl(&text, &overlay),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(CommandRequirements::new()),
        Err(err) => Err(Diagnostic::new(&overlay, format!("cannot read: {err}"))),
    }
}

/// The mapping: the service, and a request per command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Http {
    /// The base URL the paths follow, when the mapping names one.
    pub base: Option<String>,
    /// What the service asks every call to carry, in the mapping's order.
    pub auths: Vec<Auth>,
    /// Each command's request, by the command's path in the spec.
    pub commands: BTreeMap<CommandPath, Request>,
}

/// What a command's call sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The method, lower case: `get`, `post`.
    pub method: String,
    /// The path after the base, with each path parameter as `{name}`.
    pub path: String,
    /// The login for this command, or the service's when empty.
    pub auths: Vec<Auth>,
    /// Where each parameter goes, in the mapping's order.
    pub params: Vec<Wire>,
    pub body: Option<Body>,
}

/// A parameter on the wire, and the spec's parameter that carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    pub location: Location,
    /// The name on the wire: `petId`, `X-Request-Id`.
    pub name: String,
    /// The usage name of the spec's positional or flag.
    pub param: String,
}

/// Where a parameter goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Location {
    /// Into the path, in place of its `{name}`.
    Path,
    /// Into the query string.
    Query,
    /// As a header.
    Header,
    /// As a cookie.
    Cookie,
}

/// The request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Body {
    /// The media type: `application/json`.
    pub media: String,
    /// The body's JSON Schema, as text, read from the file the mapping names.
    /// It requires no `readOnly` field, because OpenAPI asks for those in answers only.
    pub schema: Option<String>,
    /// Whether the call must send one.
    pub required: bool,
}

/// How the service authenticates a call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    /// `Authorization: Bearer <token>`.
    Bearer,
    /// `Authorization: Basic <user:password>`.
    Basic,
    /// A key in the header of this name.
    Header(String),
    /// A key in the query, under this name.
    Query(String),
    /// A scheme the wrapper does not carry, named as the mapping names it.
    Other(String),
}

/// Read the mapping at `file`. The schema files it names are read relative to it.
pub fn read_http(file: &Path) -> Result<Http, Diagnostic> {
    let text = fs::read_to_string(file)
        .map_err(|err| Diagnostic::new(file, format!("cannot read: {err}")))?;
    let doc: KdlDocument = text
        .parse()
        .map_err(|err| Diagnostic::new(file, format!("not valid KDL: {err}")))?;
    let line_of = |node: &KdlNode| text[..node.span().offset()].matches('\n').count() + 1;
    let mut http = Http {
        base: None,
        auths: Vec::new(),
        commands: BTreeMap::new(),
    };
    for node in doc.nodes() {
        let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
        match node.name().value() {
            "base" => {
                http.base =
                    Some(first_arg(node).ok_or_else(|| at("`base` names no URL".to_string()))?);
            }
            "auth" => {
                http.auths.push(parse_auth(node, file, &line_of)?);
            }
            "cmd" => read_cmd(
                node,
                &CommandPath::root(),
                file,
                &line_of,
                &mut http.commands,
            )?,
            other => return Err(at(format!("`{other}` is not a node of an HTTP mapping"))),
        }
    }
    Ok(http)
}

fn read_cmd(
    node: &KdlNode,
    parent: &CommandPath,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
    out: &mut BTreeMap<CommandPath, Request>,
) -> Result<(), Diagnostic> {
    let at = |node: &KdlNode, what: String| Diagnostic::new(file, what).at_line(line_of(node));
    let name = first_arg(node).ok_or_else(|| at(node, "`cmd` names no command".into()))?;
    let path = parent.child(&name);
    let method = prop(node, "method").map(|m| m.to_lowercase());
    let template = prop(node, "path");
    let mut auths = Vec::new();
    let mut params = Vec::new();
    let mut body = None;
    let mut has_children_cmds = false;
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        let kind = child.name().value();
        match kind {
            "auth" => auths.push(parse_auth(child, file, line_of)?),
            "path" | "query" | "header" | "cookie" => {
                let wire = first_arg(child)
                    .ok_or_else(|| at(child, format!("`{path}`: `{kind}` names no parameter")))?;
                let (location, key) = match kind {
                    "path" => (Location::Path, "arg"),
                    "query" => (Location::Query, "flag"),
                    "header" => (Location::Header, "flag"),
                    _ => (Location::Cookie, "flag"),
                };
                let param = prop(child, key).ok_or_else(|| {
                    at(
                        child,
                        format!("`{path}`: `{kind} \"{wire}\"` names no `{key}=`"),
                    )
                })?;
                params.push(Wire {
                    location,
                    name: wire,
                    param,
                });
            }
            "body" => {
                let media = first_arg(child)
                    .ok_or_else(|| at(child, format!("`{path}`: `body` names no media type")))?;
                let schema = match prop(child, "schema") {
                    Some(relative) => {
                        let schema_file = file
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .join(&relative);
                        let schema = fs::read_to_string(&schema_file).map_err(|err| {
                            at(
                                child,
                                format!(
                                    "`{path}`: the body's schema {}: {err}",
                                    schema_file.display()
                                ),
                            )
                        })?;
                        Some(without_read_only(schema))
                    }
                    None => None,
                };
                let required = child.entries().iter().any(|entry| {
                    entry.name().map(|n| n.value()) == Some("required")
                        && entry.value().as_bool() == Some(true)
                });
                body = Some(Body {
                    media,
                    schema,
                    required,
                });
            }
            "cmd" => {
                has_children_cmds = true;
                read_cmd(child, &path, file, line_of, out)?;
            }
            other => {
                return Err(at(
                    child,
                    format!("`{path}`: `{other}` is not a node of a request"),
                ));
            }
        }
    }
    if method.is_none()
        && template.is_none()
        && auths.is_empty()
        && params.is_empty()
        && body.is_none()
        && has_children_cmds
    {
        return Ok(());
    }
    let method = method.ok_or_else(|| at(node, format!("`{path}` has no `method=`")))?;
    let template = template.ok_or_else(|| at(node, format!("`{path}` has no `path=`")))?;
    let request = Request {
        method,
        path: template,
        auths,
        params,
        body,
    };
    if out.insert(path.clone(), request).is_some() {
        return Err(at(node, format!("`{path}` is mapped twice")));
    }
    Ok(())
}

pub(crate) fn parse_auth(
    node: &KdlNode,
    file: &Path,
    line_of: &dyn Fn(&KdlNode) -> usize,
) -> Result<Auth, Diagnostic> {
    let at = |what: String| Diagnostic::new(file, what).at_line(line_of(node));
    let kind = first_arg(node).ok_or_else(|| at("`auth` names no kind".into()))?;
    let name =
        || prop(node, "name").ok_or_else(|| at(format!("`auth \"{kind}\"` names no `name=`")));
    Ok(match kind.as_str() {
        "bearer" => Auth::Bearer,
        "basic" => Auth::Basic,
        "header" => Auth::Header(name()?),
        "query" => Auth::Query(name()?),
        other => Auth::Other(other.to_string()),
    })
}

pub(crate) fn first_arg(node: &KdlNode) -> Option<String> {
    node.entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.value().as_string().map(str::to_string))
}

pub(crate) fn prop(node: &KdlNode, name: &str) -> Option<String> {
    node.get(name)
        .and_then(|value| value.as_string())
        .map(str::to_string)
}

pub(crate) fn bool_prop(node: &KdlNode, name: &str) -> bool {
    node.entries().iter().any(|entry| {
        entry.name().map(|n| n.value()) == Some(name) && entry.value().as_bool() == Some(true)
    })
}

pub(crate) fn read_schema_file(
    node: &KdlNode,
    file: &Path,
    path: &CommandPath,
    line_of: &dyn Fn(&KdlNode) -> usize,
) -> Result<Option<String>, Diagnostic> {
    let Some(relative) = prop(node, "schema") else {
        return Ok(None);
    };
    let schema_file = file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&relative);
    fs::read_to_string(&schema_file).map(Some).map_err(|err| {
        Diagnostic::new(
            file,
            format!("`{path}`: schema {}: {err}", schema_file.display()),
        )
        .at_line(line_of(node))
    })
}

/// A schema whose `required` lists have none of the fields that are `readOnly` anywhere in it.
/// It goes by their names, because which schemas hold for one record is often spread over several.
/// So a field of the same name elsewhere isn't required either, and the service decides on that.
fn without_read_only(text: String) -> String {
    // What is wrong with a schema that can't be read is for its reader to say.
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    let mut names = BTreeSet::new();
    let mut schema = root.clone();
    every_schema(&mut schema, &mut |schema| {
        let fields = schema.get("properties").and_then(Value::as_object);
        for (name, field) in fields.into_iter().flatten() {
            if is_read_only(field, &root) {
                names.insert(name.clone());
            }
        }
    });
    if names.is_empty() {
        return text;
    }
    every_schema(&mut schema, &mut |schema| {
        if let Some(Value::Array(required)) = schema.get_mut("required") {
            required.retain(|name| !name.as_str().is_some_and(|name| names.contains(name)));
        }
    });
    schema.to_string()
}

/// Whether a schema, or any that it refers to or combines, is `readOnly`.
fn is_read_only(schema: &Value, root: &Value) -> bool {
    let mut parts = vec![schema];
    let mut seen = BTreeSet::new();
    while let Some(part) = parts.pop() {
        if part["readOnly"] == true {
            return true;
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            parts.extend(part[keyword].as_array().into_iter().flatten());
        }
        if let Some(pointer) = part["$ref"].as_str().and_then(|it| it.strip_prefix('#'))
            && seen.insert(pointer)
        {
            parts.extend(root.pointer(pointer));
        }
    }
    false
}

/// Call `each` with a schema and with all the schemas in it.
fn every_schema(schema: &mut Value, each: &mut dyn FnMut(&mut Map<String, Value>)) {
    let Value::Object(object) = schema else {
        return;
    };
    each(object);
    for member in subschemas(object) {
        every_schema(member, each);
    }
}

/// The immediate subschemas of a JSON Schema object, in document order.
/// A name under `properties` or `$defs` is never itself a keyword.
pub fn subschemas(object: &mut Map<String, Value>) -> Vec<&mut Value> {
    let mut schemas = Vec::new();
    for (keyword, member) in object {
        match (keyword.as_str(), member) {
            (
                "$defs" | "definitions" | "dependentSchemas" | "patternProperties" | "properties"
                | "dependencies",
                Value::Object(named),
            ) => schemas.extend(named.values_mut()),
            ("allOf" | "anyOf" | "oneOf" | "prefixItems" | "items", Value::Array(several)) => {
                schemas.extend(several)
            }
            (
                "items"
                | "additionalItems"
                | "contains"
                | "additionalProperties"
                | "propertyNames"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema",
                schema,
            ) => schemas.push(schema),
            _ => {}
        }
    }
    schemas
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn written(name: &str, text: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nusage-http-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        std::fs::write(
            dir.join("schemas/body.schema.json"),
            r#"{"type": "object"}"#,
        )
        .unwrap();
        let file = dir.join("api.http.kdl");
        std::fs::write(&file, text).unwrap();
        file
    }

    #[test]
    fn the_mapping_is_read() {
        let file = written(
            "read",
            r#"base "https://example.com/v1"
auth "bearer"
auth "header" name="X-Api-Key"
cmd "list" method="GET" path="/pets" {
    query "limit" flag="limit"
    header "X-Request-Id" flag="x-request-id"
}
cmd "create" method="post" path="/pets" {
    body "application/json" schema="schemas/body.schema.json" required=#true
}
cmd "pets" method="get" path="/pets" {
    cmd "show" method="get" path="/pets/{petId}" {
        path "petId" arg="pet-id"
    }
}
"#,
        );
        let http = read_http(&file).unwrap();
        assert_eq!(http.base.as_deref(), Some("https://example.com/v1"));
        assert_eq!(http.auths, [Auth::Bearer, Auth::Header("X-Api-Key".into())]);
        let list = &http.commands[&CommandPath(vec!["list".into()])];
        assert_eq!(list.method, "get");
        assert_eq!(list.params.len(), 2);
        assert_eq!(list.params[1].location, Location::Header);
        assert_eq!(list.params[1].param, "x-request-id");
        let create = &http.commands[&CommandPath(vec!["create".into()])];
        let body = create.body.as_ref().unwrap();
        assert_eq!(body.media, "application/json");
        assert!(body.required);
        assert_eq!(body.schema.as_deref(), Some(r#"{"type": "object"}"#));
        let show = &http.commands[&CommandPath(vec!["pets".into(), "show".into()])];
        assert_eq!(show.path, "/pets/{petId}");
        assert_eq!(show.params[0].location, Location::Path);
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn what_the_mapping_gets_wrong_names_its_line() {
        for (name, text, what) in [
            ("method", "cmd \"x\" path=\"/x\"\n", "no `method=`"),
            (
                "arg",
                "cmd \"x\" method=\"get\" path=\"/x\" {\n    path \"id\"\n}\n",
                "names no `arg=`",
            ),
            (
                "node",
                "cmd \"x\" method=\"get\" path=\"/x\" {\n    bogus \"c\"\n}\n",
                "not a node",
            ),
            (
                "cookie_missing_flag",
                "cmd \"x\" method=\"get\" path=\"/x\" {\n    cookie \"c\"\n}\n",
                "names no `flag=`",
            ),
            (
                "schema",
                "cmd \"x\" method=\"post\" path=\"/x\" {\n    body \"text/plain\" schema=\"nope.json\"\n}\n",
                "nope.json",
            ),
        ] {
            let file = written(name, text);
            let err = read_http(&file).unwrap_err().to_string();
            assert!(err.contains(what), "{name}: {err}");
            std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn allows_pure_namespace_groups_and_cookie_params() {
        let file = written(
            "namespace-cookie",
            r#"base "https://example.com/v1"
cmd "admin" {
    cmd "users" {
        cmd "list" method="get" path="/admin/users" {
            cookie "session" flag="session"
        }
    }
}
"#,
        );
        let http = read_http(&file).unwrap();
        assert!(
            !http
                .commands
                .contains_key(&CommandPath(vec!["admin".into()]))
        );
        assert!(
            !http
                .commands
                .contains_key(&CommandPath(vec!["admin".into(), "users".into()]))
        );
        let list =
            &http.commands[&CommandPath(vec!["admin".into(), "users".into(), "list".into()])];
        assert_eq!(list.method, "get");
        assert_eq!(list.params.len(), 1);
        assert_eq!(list.params[0].location, Location::Cookie);
        assert_eq!(list.params[0].name, "session");
        assert_eq!(list.params[0].param, "session");
        std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_body_requires_no_read_only_field() {
        let requires = |schema: Value| {
            let schema = without_read_only(schema.to_string());
            serde_json::from_str::<Value>(&schema).unwrap()
        };
        // Named like keywords, and a value that looks like a schema.
        let schema = json!({
            "properties": {
                "id": { "readOnly": true },
                "const": { "required": ["id", "name"] },
                "required": { "enum": [{ "required": ["id"] }] }
            },
            "required": ["id", "const"]
        });
        assert_eq!(
            requires(schema),
            json!({
                "properties": {
                    "id": { "readOnly": true },
                    "const": { "required": ["name"] },
                    "required": { "enum": [{ "required": ["id"] }] }
                },
                "required": ["const"]
            })
        );
        // The text of any other schema stays as it is.
        let other = r#"{ "required": ["id"] }"#;
        assert_eq!(without_read_only(other.into()), other);
    }
}
