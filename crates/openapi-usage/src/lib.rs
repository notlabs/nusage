//! An OpenAPI document as a usage spec, with the HTTP mapping beside it.
//!
//! Each operation is a command: path parameters become positionals, query and header parameters become flags, and JSON or binary responses become typed outputs. [`transform`] and [`transform_with_base`] write the canonical spec, the [HTTP mapping](Transformed::http), optional [capability/effect overlay](Transformed::overlay), and optional [error overlay](Transformed::errors_overlay).
//!
//! OpenAPI 3.0 and 3.1 are read from a JSON value (or YAML via the `openapi-usage` CLI), supporting RFC 6901 JSON Pointer escapes, sub-pointers, `#/$defs`, chained `$ref`s, OpenAPI 3.1 `PathItem` `$ref`s, relative external file `$ref`s, and `discriminator.mapping`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nusage_spec::emit::{
    Node, OutputBundle, auth_requirements, first_paragraph_line as line, kebab_case as word,
    parse_header, render_nodes as document_text,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use usage_rs::{Args, Run};

/// CLI arguments shared by `openapi-usage` and `nus extract openapi`.
///
/// Write an OpenAPI document as a usage spec, with the HTTP mapping beside it.
/// Each operation is a command: path parameters become positionals, query/header parameters become flags, and JSON/binary responses become typed outputs.
/// The HTTP mapping goes into `<name>.http.kdl`, capability/effect metadata into `<name>.overlay.kdl`, and schemas into `schemas/` inside `--out`.
/// Accepts local JSON/YAML files or a live `--url`.
#[derive(Debug, Clone, Default, Args)]
pub struct CliArgs {
    /// Path to the OpenAPI document, as JSON or YAML (omit when using `--url`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub document: Option<PathBuf>,
    /// Fetch the OpenAPI JSON or YAML document directly from a live URL
    #[usage(long)]
    pub url: Option<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) sent when fetching `--url`
    #[usage(long)]
    pub header: Vec<String>,
    /// Fallback login for missing or unsupported security: bearer, basic, header:NAME or query:NAME (repeatable)
    #[usage(long)]
    pub auth: Vec<String>,
    /// The directory to write the spec, the mapping, overlays, and schemas into
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::DirPath)]
    pub out: Option<PathBuf>,
    /// The spec's `name`: the document's title as a word when absent
    #[usage(long)]
    pub name: Option<String>,
    /// The spec's `bin`: the name when absent
    #[usage(long)]
    pub bin: Option<String>,
    /// Extract non-2xx, 4XX/5XX, and default responses into `<name>.errors.overlay.kdl`
    #[usage(long)]
    pub typed_errors: bool,
    /// Only the operations at or below this path of the document, such as `/pets` (repeatable)
    #[usage(long)]
    pub path: Vec<String>,
    /// Only the operations with this tag (repeatable); with `--path`, those that match both
    #[usage(long)]
    pub tag: Vec<String>,
}

impl CliArgs {
    /// Load the OpenAPI source, transform it, and either write `--out` or print the spec.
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

/// Load an OpenAPI document from local file or live URL and transform it according to `args`.
pub fn extract_from_args(args: &CliArgs) -> Result<Transformed, String> {
    let (document, base_dir): (Value, Option<PathBuf>) = if let Some(url) = &args.url {
        let client = reqwest::blocking::Client::new();
        let mut shown = reqwest::Url::parse(url).map_err(|_| "invalid OpenAPI URL")?;
        let mut req = client.get(shown.clone());
        let mut hidden: Vec<String> = shown.query_pairs().map(|(_, v)| v.into_owned()).collect();
        for value in [Some(shown.username()), shown.password(), shown.fragment()]
            .into_iter()
            .flatten()
        {
            hidden.push(value.into());
            hidden.push(percent_decode(value));
        }
        if let Some(query) = shown.query() {
            hidden.extend(
                query
                    .split('&')
                    .filter_map(|pair| pair.split_once('=').map(|(_, v)| v.to_owned())),
            );
        }
        let _ = shown.set_password(None);
        let _ = shown.set_username("");
        shown.set_query(None);
        shown.set_fragment(None);
        for raw in &args.header {
            let (k, v) = parse_header(raw).map_err(|_| "invalid --header (expected Key: Value)")?;
            req = req.header(k, v);
        }
        let fetch_error =
            |err: reqwest::Error| format!("fetch OpenAPI document {shown}: {}", err.without_url());
        let req = req.build().map_err(fetch_error)?;
        // Include Basic authentication that reqwest derived from the URL.
        for (name, value) in req.headers() {
            if let Ok(value) = value.to_str() {
                if name == reqwest::header::AUTHORIZATION
                    && let Some((_, credential)) = value.split_once(' ')
                {
                    hidden.push(credential.into());
                }
                hidden.push(value.into());
            }
        }
        let resp = client.execute(req).map_err(fetch_error)?;
        let status = resp.status();
        if !status.is_success() {
            let mut message = resp.text().unwrap_or_default();
            hidden.sort_by_key(|s| std::cmp::Reverse(s.len()));
            for value in hidden.iter().filter(|s| !s.is_empty()) {
                message = message.replace(value, "***");
            }
            return Err(format!(
                "fetch OpenAPI document {shown}: HTTP {status}\n{message}"
            ));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let text = resp
            .text()
            .map_err(|err| format!("read OpenAPI document {shown}: {}", err.without_url()))?;
        let is_yaml = content_type.contains("yaml")
            || url.ends_with(".yaml")
            || url.ends_with(".yml")
            || !text.trim_start().starts_with('{');
        let val = if is_yaml {
            serde_saphyr::from_str(&text)
                .or_else(|_| serde_json::from_str(&text))
                .map_err(|err| format!("OpenAPI document: {err}"))?
        } else {
            serde_json::from_str(&text).map_err(|err| format!("OpenAPI document: {err}"))?
        };
        (val, None)
    } else if let Some(path) = &args.document {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let yaml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        let val: Value = if yaml {
            serde_saphyr::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
        } else {
            serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?
        };
        (
            val,
            Some(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."))
                    .to_path_buf(),
            ),
        )
    } else {
        return Err("provide an OpenAPI file path or `--url <http://...>`".into());
    };

    let options = Options {
        name: args.name.clone(),
        bin: args.bin.clone(),
        auths: args.auth.clone(),
        typed_errors: args.typed_errors,
        paths: args.path.clone(),
        tags: args.tag.clone(),
    };
    transform_with_base(&document, base_dir.as_deref(), &options).map_err(|err| err.to_string())
}

/// Options controlling the generated spec, HTTP mapping, and overlays.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Fallback schemes for missing or unsupported logins, as for `--auth`.
    pub auths: Vec<String>,
    /// The spec's `name`: the document's title as a word when absent.
    pub name: Option<String>,
    /// The spec's `bin`: the name when absent.
    pub bin: Option<String>,
    /// Extract non-2xx, `4XX`/`5XX`, and `default` responses into [`Transformed::errors_overlay`].
    pub typed_errors: bool,
    /// Only the operations at or below one of these paths, as the document writes them: `/pets` has `/pets/{id}` below it, and not `/petshops`.
    /// Every path when empty.
    pub paths: Vec<String>,
    /// Only the operations with one of these tags, and with [`paths`](Self::paths) only those that match both.
    /// Every operation when empty.
    pub tags: Vec<String>,
}

/// The spec, HTTP mapping, overlays, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Resolved spec `name` used as filename stem when writing to disk.
    pub name: String,
    /// The canonical usage spec, as KDL.
    pub spec: String,
    /// The HTTP mapping, as KDL: `base`, `auth`, and per-command wire bindings.
    pub http: String,
    /// Optional capability/effect overlay (`nusage-require` and `nusage-effect`).
    pub overlay: Option<String>,
    /// Optional `nusage-error` overlay KDL generated when `options.typed_errors` is enabled.
    pub errors_overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas keyed by relative path (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

impl Transformed {
    /// Write the spec, HTTP mapping, optional overlays, and JSON Schemas into `out_dir`.
    pub fn write_to(&self, out_dir: &Path) -> Result<(), String> {
        let stem = if self.name.is_empty() {
            "api"
        } else {
            self.name.as_str()
        };
        OutputBundle {
            name: stem,
            spec: &self.spec,
            sidecar_ext: "http",
            sidecar: &self.http,
            overlay: self.overlay.as_deref(),
            errors_overlay: self.errors_overlay.as_deref(),
            schemas: &self.schemas,
            extra_files: Vec::new(),
        }
        .write_to(out_dir)
    }
}

/// Why an OpenAPI document cannot be transformed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Not an OpenAPI document.
    #[error("not an OpenAPI document: {0}")]
    Document(String),
    /// A version other than 3.0 or 3.1.
    #[error("OpenAPI {0} is not read; 3.0 and 3.1 are")]
    Version(String),
    /// A `$ref` that could not be resolved or is a remote URL.
    #[error("{at}: `$ref` {reference:?} cannot be resolved")]
    Reference {
        /// The operation or component it is in.
        at: String,
        /// The reference as written.
        reference: String,
    },
    /// A path or a tag of [`Options`] that chooses no operation, or a combination that does not.
    #[error("no operation has {0}")]
    Choice(String),
    /// An operation that cannot be read.
    #[error("{at}: {what}")]
    Operation {
        /// The operation, as `<METHOD> <path>`.
        at: String,
        /// What is wrong with it.
        what: String,
    },
}

/// Transform an OpenAPI 3.0 or 3.1 document into a canonical Usage spec and HTTP mapping.
pub fn transform(document: &Value, options: &Options) -> Result<Transformed, Error> {
    transform_with_base(document, None, options)
}

/// Transform an OpenAPI document with a base directory for resolving relative file `$ref`s.
pub fn transform_with_base(
    document: &Value,
    base_dir: Option<&Path>,
    options: &Options,
) -> Result<Transformed, Error> {
    let fallback = Login::from_args(&options.auths)?;
    let mut resolver = Resolver::new(document.clone(), base_dir.map(Path::to_path_buf));
    let warnings = &mut resolver.warnings;
    let mut source = document.clone();
    warnings.normalize(
        &mut source,
        "document",
        &["security", "servers", "components"],
    );
    if let Some(info) = source.get_mut("info") {
        warnings.normalize(info, "info", &["title", "description", "version"]);
    }
    if let Some(components) = source.get_mut("components") {
        warnings.normalize(components, "components", &["securitySchemes"]);
    }
    if let Some(servers) = source.get_mut("servers").and_then(Value::as_array_mut) {
        // Only the first server supplies the base URL.
        servers.truncate(1);
        if let Some(server) = servers.first_mut() {
            warnings.normalize(server, "server", &["variables"]);
            if let Some(vars) = server.get_mut("variables").and_then(Value::as_object_mut) {
                for var in vars.values_mut() {
                    warnings.normalize(var, "server variable", &["default"]);
                }
            }
        }
    }
    let doc: Document =
        serde_json::from_value(source).map_err(|err| Error::Document(err.to_string()))?;
    let version = doc.openapi.as_str();
    if !version.starts_with("3.0") && !version.starts_with("3.1") {
        return Err(Error::Version(doc.openapi.clone()));
    }
    let is_30 = version.starts_with("3.0");
    let name = options
        .name
        .clone()
        .unwrap_or_else(|| word(&doc.info.title));
    let bin = options.bin.clone().unwrap_or_else(|| name.clone());

    let mut spec = vec![
        Node::new("name").arg(&name),
        Node::new("bin").arg(&bin),
        Node::new("about").arg(line(&doc.info.title)),
    ];
    if let Some(description) = doc
        .info
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
    {
        spec.push(Node::new("long_about").arg(description.trim()));
    }
    if let Some(version) = &doc.info.version {
        spec.push(Node::new("version").arg(version));
    }

    let mut http = Vec::new();
    if let Some(server) = doc.servers.first() {
        http.push(Node::new("base").arg(expand_server_url(server)));
    }
    let default_login = Login::read(
        &doc,
        doc.security.as_deref().unwrap_or_default(),
        &fallback,
        &mut resolver,
        "document",
    )?;
    let mut calls = Vec::new();

    let mut schemas = BTreeMap::new();
    let mut error_nodes: Vec<Node> = Vec::new();
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut choice = Choice::new(options);

    for (path, raw_item) in &doc.paths {
        if path.starts_with("x-") || raw_item.is_null() {
            continue;
        }
        let (mut resolved_item, item_file) = resolver.deref_chain(None, raw_item, path)?;
        resolver
            .warnings
            .normalize(&mut resolved_item, path, &["parameters"]);
        let item: PathItem =
            serde_json::from_value(resolved_item).map_err(|err| Error::Operation {
                at: path.clone(),
                what: err.to_string(),
            })?;
        for method in METHODS {
            let Some(operation_val) = item.operations.get(*method).filter(|v| !v.is_null()) else {
                continue;
            };
            let at = format!("{} {path}", method.to_uppercase());
            let (mut resolved_op, op_file) =
                resolver.deref_chain(item_file.as_deref(), operation_val, &at)?;
            resolver.warnings.normalize(
                &mut resolved_op,
                &at,
                &[
                    "operationId",
                    "summary",
                    "description",
                    "deprecated",
                    "tags",
                    "parameters",
                    "responses",
                    "security",
                ],
            );
            let operation: Operation =
                serde_json::from_value(resolved_op).map_err(|err| Error::Operation {
                    at: at.clone(),
                    what: err.to_string(),
                })?;
            let cmd_name = unique_command_name(
                command_name(&operation, method, path),
                method,
                &mut used_names,
            );
            // Named first, so that a command has the same name in every client of the document.
            if !choice.has(path, &operation.tags) {
                continue;
            }
            let command = Command::read(
                &mut resolver,
                item_file.as_deref(),
                op_file.as_deref(),
                &at,
                &cmd_name,
                method,
                path,
                &item,
                &operation,
                options.typed_errors,
            )?;
            spec.push(command.spec_node());
            let login = operation
                .security
                .as_ref()
                .map(|security| {
                    // `[]` and `[{}]` both say that the operation is public.
                    if security.iter().all(Map::is_empty) {
                        Ok(Login::default())
                    } else {
                        Login::read(&doc, security, &fallback, &mut resolver, &at)
                    }
                })
                .transpose()?;
            calls.push((command.http_node(), command.effect_overlay_node(), login));
            if let Some(err_cmd) = command.errors_overlay_node() {
                error_nodes.push(err_cmd);
            }
            for (file, mut schema) in command.schemas {
                if is_30 {
                    nushell_schema::dialect::from_openapi_30(&mut schema);
                }
                schemas.insert(file, schema);
            }
        }
    }

    choice.check()?;
    resolver.warnings.report();

    // A requirement at the root is inherited even by a public command.
    // Keep the compact service-wide mapping only when no operation overrides it.
    let scoped = calls.iter().any(|(_, _, login)| login.is_some());
    let mut overlay_nodes = Vec::new();
    if !scoped {
        default_login.emit(&bin, &mut http, &mut overlay_nodes);
    }
    for (mut request, mut effect, login) in calls {
        if scoped {
            login.as_ref().unwrap_or(&default_login).emit(
                &bin,
                &mut request.children,
                &mut effect.children,
            );
        }
        http.push(request);
        overlay_nodes.push(effect);
    }

    Ok(Transformed {
        name,
        spec: document_text(&spec),
        http: document_text(&http),
        overlay: (!overlay_nodes.is_empty()).then(|| document_text(&overlay_nodes)),
        errors_overlay: (!error_nodes.is_empty()).then(|| document_text(&error_nodes)),
        schemas,
    })
}

/// The operations that [`Options::paths`] and [`Options::tags`] choose, and what has been chosen so far.
struct Choice<'a> {
    options: &'a Options,
    paths: BTreeSet<&'a str>,
    /// Every tag of the document, in its order.
    tags: Vec<String>,
    any: bool,
}

impl<'a> Choice<'a> {
    fn new(options: &'a Options) -> Self {
        Choice {
            options,
            paths: BTreeSet::new(),
            tags: Vec::new(),
            any: false,
        }
    }

    fn has(&mut self, path: &str, tags: &[String]) -> bool {
        let Options {
            paths, tags: named, ..
        } = self.options;
        let above: Vec<&str> = paths
            .iter()
            .map(String::as_str)
            .filter(|above| {
                path.strip_prefix(above.trim_end_matches('/'))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .collect();
        for tag in tags {
            if !self.tags.contains(tag) {
                self.tags.push(tag.clone());
            }
        }
        let chosen = (paths.is_empty() || !above.is_empty())
            && (named.is_empty() || tags.iter().any(|tag| named.contains(tag)));
        self.paths.extend(above);
        self.any |= chosen;
        chosen
    }

    /// Whether each path and tag has an operation, as one without is most likely misspelled.
    fn check(self) -> Result<(), Error> {
        let Options { paths, tags, .. } = self.options;
        if let Some(path) = paths
            .iter()
            .find(|path| !self.paths.contains(path.as_str()))
        {
            return Err(Error::Choice(format!("a path at or below `{path}`")));
        }
        if let Some(tag) = tags.iter().find(|tag| !self.tags.contains(tag)) {
            let known: Vec<String> = self.tags.iter().map(|tag| format!("`{tag}`")).collect();
            let known = match known.as_slice() {
                [] => "the document has no tags".to_string(),
                known => format!("the document has {}", known.join(", ")),
            };
            return Err(Error::Choice(format!("the tag `{tag}`; {known}")));
        }
        if !self.any && !(paths.is_empty() && tags.is_empty()) {
            return Err(Error::Choice("both a chosen path and a chosen tag".into()));
        }
        Ok(())
    }
}

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Report each problem once, with its first location and frequency.
#[derive(Default)]
struct Warnings(BTreeMap<String, (String, usize)>);

impl Warnings {
    fn add(&mut self, at: &str, message: impl Into<String>) {
        self.0
            .entry(message.into())
            .or_insert_with(|| (at.into(), 0))
            .1 += 1;
    }

    fn report(&self) {
        for (message, (at, count)) in &self.0 {
            if *count > 1 {
                eprintln!("warning: {at}: {message} ({count} occurrences)");
            } else {
                eprintln!("warning: {at}: {message}");
            }
        }
    }

    /// Repair fields on one OpenAPI object, never inside a schema or example.
    /// A diagnostic names the field, since the value may be sensitive.
    fn normalize(&mut self, value: &mut Value, at: &str, optional: &[&str]) {
        let Some(fields) = value.as_object_mut() else {
            return;
        };
        fields.retain(|name, value| {
            if !optional.contains(&name.as_str()) {
                return true;
            }
            if value.is_null() {
                return false;
            }
            let valid = match name.as_str() {
                "title" | "default" => {
                    if matches!(value, Value::Bool(_) | Value::Number(_)) {
                        self.add(at, format!("converting `{name}` to text"));
                        *value = Value::String(value.to_string());
                    }
                    true
                }
                "summary" | "description" | "version" | "operationId" => value.is_string(),
                "required" | "deprecated" => {
                    if let Some(flag) = value.as_str().and_then(|s| s.parse::<bool>().ok()) {
                        self.add(at, format!("converting `{name}` to a boolean"));
                        *value = Value::Bool(flag);
                    }
                    value.is_boolean()
                }
                "tags" | "parameters" | "security" | "servers" => {
                    let Some(items) = value.as_array_mut() else {
                        self.add(at, format!("ignoring invalid `{name}`, expected an array"));
                        return false;
                    };
                    items.retain(|item| {
                        let keep = if name == "tags" {
                            item.is_string()
                        } else {
                            item.is_object()
                        };
                        if !keep && !item.is_null() {
                            self.add(at, format!("ignoring invalid entry in `{name}`"));
                        }
                        keep
                    });
                    true
                }
                "responses" | "content" => {
                    if let Some(map) = value.as_object_mut() {
                        map.retain(|key, entry| {
                            if entry.is_object() || key.starts_with("x-") {
                                return true;
                            }
                            if !entry.is_null() {
                                self.add(at, format!("ignoring invalid entry in `{name}`"));
                            }
                            false
                        });
                        true
                    } else {
                        false
                    }
                }
                "components" | "securitySchemes" | "variables" => value.is_object(),
                _ => true,
            };
            if !valid {
                self.add(at, format!("ignoring invalid `{name}`"));
            }
            valid
        });
    }
}

#[derive(Deserialize)]
struct Document {
    openapi: String,
    info: Info,
    #[serde(default)]
    servers: Vec<Server>,
    #[serde(default)]
    paths: Map<String, Value>,
    #[serde(default)]
    components: Components,
    #[serde(default)]
    security: Option<Vec<Map<String, Value>>>,
}

#[derive(Deserialize)]
struct Info {
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

#[derive(Deserialize)]
struct Server {
    url: String,
    #[serde(default)]
    variables: BTreeMap<String, ServerVariable>,
}

#[derive(Deserialize)]
struct ServerVariable {
    default: String,
}

#[derive(Deserialize, Default)]
struct Components {
    #[serde(default, rename = "securitySchemes")]
    security_schemes: Map<String, Value>,
}

#[derive(Deserialize)]
struct PathItem {
    #[serde(default)]
    parameters: Vec<Value>,
    #[serde(flatten)]
    operations: Map<String, Value>,
}

#[derive(Deserialize)]
struct Operation {
    #[serde(default)]
    security: Option<Vec<Map<String, Value>>>,
    #[serde(default, rename = "operationId")]
    operation_id: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    parameters: Vec<Value>,
    #[serde(default, rename = "requestBody")]
    request_body: Option<Value>,
    #[serde(default)]
    responses: Map<String, Value>,
    #[serde(default)]
    deprecated: bool,
}

#[derive(Deserialize, Clone)]
struct Parameter {
    name: String,
    #[serde(rename = "in")]
    location: String,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    schema: Option<Value>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    content: Map<String, Value>,
    #[serde(default)]
    required: bool,
}

enum ErrorMatcherKind {
    Exact(u16),
    Class(u8),
    Default,
}

struct ErrorResponse {
    matcher: ErrorMatcherKind,
    tag: String,
    help: Option<String>,
    schema: Option<String>,
}

enum CommandOutput {
    JsonSchema(String),
    Binary(String),
}

struct Command {
    name: String,
    method: String,
    path: String,
    help: Option<String>,
    deprecated: bool,
    positionals: Vec<Param>,
    flags: Vec<Param>,
    body: Option<Body>,
    output: Option<CommandOutput>,
    errors: Vec<ErrorResponse>,
    schemas: Vec<(String, Value)>,
}

struct Param {
    wire: String,
    spec: String,
    location: String,
    required: bool,
    help: Option<String>,
    ty: ParamType,
}

enum ParamType {
    Text,
    Typed(&'static str),
    Choices(Vec<String>),
    List(Box<ParamType>),
}

struct Body {
    media: String,
    required: bool,
    schema: Option<String>,
}

impl Command {
    #[allow(clippy::too_many_arguments)]
    fn read(
        resolver: &mut Resolver,
        item_file: Option<&Path>,
        op_file: Option<&Path>,
        at: &str,
        name: &str,
        method: &str,
        path: &str,
        item: &PathItem,
        operation: &Operation,
        typed_errors: bool,
    ) -> Result<Command, Error> {
        // Path item parameters apply to every operation; operation params override by name+in.
        let mut parameters: Vec<(Parameter, Option<PathBuf>)> = Vec::new();
        for (raw, file) in item
            .parameters
            .iter()
            .map(|v| (v, item_file))
            .chain(operation.parameters.iter().map(|v| (v, op_file)))
        {
            let (mut resolved, param_file) = resolver.deref_chain(file, raw, at)?;
            resolver
                .warnings
                .normalize(&mut resolved, at, &["required", "description"]);
            for key in ["name", "in"] {
                if resolved[key].as_str().is_none_or(|s| s.trim().is_empty()) {
                    return Err(Error::Operation {
                        at: at.to_string(),
                        what: format!("a parameter needs a non-empty string for `{key}`"),
                    });
                }
            }
            let parameter: Parameter =
                serde_json::from_value(resolved).map_err(|err| Error::Operation {
                    at: at.to_string(),
                    what: format!("a parameter: {err}"),
                })?;
            parameters.retain(|(seen, _)| {
                seen.name != parameter.name || seen.location != parameter.location
            });
            parameters.push((parameter, param_file));
        }

        let mut positionals = Vec::new();
        let mut flags = Vec::new();
        let mut used_flags = BTreeSet::new();
        let mut used_positionals = BTreeSet::new();

        for (parameter, param_file) in parameters {
            let base_spec = word(&parameter.name);
            let spec_name = match parameter.location.as_str() {
                "path" => unique_param_name(base_spec, "path", &mut used_positionals),
                "query" | "header" => {
                    unique_param_name(base_spec, &parameter.location, &mut used_flags)
                }
                // Cookies are not a CLI's to set.
                _ => continue,
            };
            let ty = param_type(
                resolver,
                param_file.as_deref(),
                parameter.schema.as_ref(),
                at,
                0,
            )?;
            let param = Param {
                wire: parameter.name.clone(),
                spec: spec_name,
                location: parameter.location.clone(),
                required: parameter.required || parameter.location == "path",
                help: parameter.description.as_deref().map(line),
                ty,
            };
            if parameter.location == "path" {
                positionals.push(param);
            } else {
                flags.push(param);
            }
        }
        positionals.sort_by_key(|param| path.find(&format!("{{{}}}", param.wire)));

        let mut schemas = Vec::new();
        let body = match &operation.request_body {
            Some(raw) => {
                let (mut resolved, body_file) = resolver.deref_chain(op_file, raw, at)?;
                resolver.warnings.normalize(
                    &mut resolved,
                    at,
                    &["required", "description", "content"],
                );
                let content: Content =
                    serde_json::from_value(resolved).map_err(|err| Error::Operation {
                        at: at.to_string(),
                        what: format!("the request body: {err}"),
                    })?;
                pick_request_media(&content.content)
                    .map(|(media, media_type)| -> Result<Body, Error> {
                        let schema = if is_json(media) {
                            match media_type.get("schema") {
                                Some(raw_schema) => {
                                    let file = format!("schemas/{name}.body.schema.json");
                                    let bundled =
                                        resolver.bundle(body_file.as_deref(), at, raw_schema)?;
                                    schemas.push((file.clone(), bundled));
                                    Some(file)
                                }
                                None => None,
                            }
                        } else {
                            None
                        };
                        Ok(Body {
                            media: media.clone(),
                            required: content.required,
                            schema,
                        })
                    })
                    .transpose()?
            }
            None => None,
        };

        let mut output = None;
        let has_explicit_2xx = operation.responses.keys().any(|code| code.starts_with('2'));
        if let Some(response) = success(&operation.responses) {
            let (mut resolved, resp_file) = resolver.deref_chain(op_file, response, at)?;
            resolver
                .warnings
                .normalize(&mut resolved, at, &["required", "description", "content"]);
            let content: Content =
                serde_json::from_value(resolved).map_err(|err| Error::Operation {
                    at: at.to_string(),
                    what: format!("a response: {err}"),
                })?;
            if let Some(raw_schema) = pick_json_media(&content.content)
                .and_then(|(_, media_type)| media_type.get("schema"))
            {
                let file = format!("schemas/{name}.schema.json");
                let bundled = resolver.bundle(resp_file.as_deref(), at, raw_schema)?;
                schemas.push((file.clone(), bundled));
                output = Some(CommandOutput::JsonSchema(file));
            } else if let Some((media, _)) = content
                .content
                .iter()
                .find(|(media, _)| is_binary_media(media))
            {
                output = Some(CommandOutput::Binary(media.clone()));
            }
        }

        let mut errors = Vec::new();
        if typed_errors {
            let mut exact_entries: Vec<(u16, &Value)> = Vec::new();
            let mut class_entries: Vec<(u8, &Value)> = Vec::new();
            let mut default_entry: Option<&Value> = None;

            for (k, v) in &operation.responses {
                if let Ok(status) = k.parse::<u16>() {
                    if (100..=599).contains(&status) && !(200..=299).contains(&status) {
                        exact_entries.push((status, v));
                    }
                } else if let Some(class) = parse_status_class(k) {
                    if class != 2 {
                        class_entries.push((class, v));
                    }
                } else if k.eq_ignore_ascii_case("default") && has_explicit_2xx {
                    default_entry = Some(v);
                }
            }
            exact_entries.sort_by_key(|(status, _)| *status);
            class_entries.sort_by_key(|(class, _)| *class);

            let mut used_tags = BTreeSet::new();
            let mut push_err = |matcher: ErrorMatcherKind,
                                raw_response: &Value,
                                base_tag: String,
                                suffix: String|
             -> Result<(), Error> {
                let (mut resolved, err_file) = resolver.deref_chain(op_file, raw_response, at)?;
                resolver.warnings.normalize(
                    &mut resolved,
                    at,
                    &["required", "description", "content"],
                );
                let help = resolved
                    .get("description")
                    .and_then(Value::as_str)
                    .map(line)
                    .filter(|s| !s.is_empty());
                let content: Content =
                    serde_json::from_value(resolved).map_err(|err| Error::Operation {
                        at: at.to_string(),
                        what: format!("error response {suffix}: {err}"),
                    })?;
                let schema = match pick_json_media(&content.content)
                    .and_then(|(_, media_type)| media_type.get("schema"))
                {
                    Some(raw_schema) => {
                        let file = format!("schemas/{name}.error.{suffix}.schema.json");
                        let bundled = resolver.bundle(err_file.as_deref(), at, raw_schema)?;
                        schemas.push((file.clone(), bundled));
                        Some(file)
                    }
                    None => None,
                };
                let tag = unique_tag(base_tag, &mut used_tags);
                errors.push(ErrorResponse {
                    matcher,
                    tag,
                    help,
                    schema,
                });
                Ok(())
            };

            for (status, raw_response) in exact_entries {
                push_err(
                    ErrorMatcherKind::Exact(status),
                    raw_response,
                    http_status_tag(status),
                    status.to_string(),
                )?;
            }
            for (class, raw_response) in class_entries {
                push_err(
                    ErrorMatcherKind::Class(class),
                    raw_response,
                    http_class_tag(class),
                    format!("{class}xx"),
                )?;
            }
            if let Some(raw_response) = default_entry {
                push_err(
                    ErrorMatcherKind::Default,
                    raw_response,
                    "Error".into(),
                    "default".into(),
                )?;
            }
        }

        Ok(Command {
            name: name.to_string(),
            method: method.to_string(),
            path: path.to_string(),
            help: operation
                .summary
                .as_deref()
                .or(operation.description.as_deref())
                .map(line),
            deprecated: operation.deprecated,
            positionals,
            flags,
            body,
            output,
            errors,
            schemas,
        })
    }

    fn spec_node(&self) -> Node {
        let mut cmd = Node::new("cmd").arg(&self.name);
        if let Some(help) = &self.help {
            cmd = cmd.prop("help", help);
        }
        if self.deprecated {
            cmd = cmd.flag("deprecated");
        }
        for param in &self.flags {
            let mut flag = Node::new("flag").arg(format!("--{}", param.spec));
            if let Some(help) = &param.help {
                flag = flag.prop("help", help);
            }
            if param.required {
                flag = flag.flag("required");
            }
            let (ty, choices) = match &param.ty {
                ParamType::List(inner) => {
                    flag = flag.flag("var");
                    annotation(inner)
                }
                other => annotation(other),
            };
            let value = format!("<{}>", param.spec.to_uppercase().replace('-', "_"));
            let mut arg = Node::new("arg").typed_arg(ty, value);
            if let Some(choices) = choices {
                arg = arg.child(Node::new("choices").args(choices));
            }
            cmd = cmd.child(flag.child(arg));
        }
        for param in &self.positionals {
            let (ty, choices) = annotation(&param.ty);
            let mut arg = Node::new("arg").typed_arg(ty, format!("<{}>", param.spec));
            if let Some(help) = &param.help {
                arg = arg.prop("help", help);
            }
            if let Some(choices) = choices {
                arg = arg.child(Node::new("choices").args(choices));
            }
            cmd = cmd.child(arg);
        }
        match &self.output {
            Some(CommandOutput::JsonSchema(file)) => {
                let output = Node::new("output")
                    .arg("json")
                    .prop("framing", "json")
                    .flag("default")
                    .child(Node::new("schema").prop("file", file));
                cmd = cmd.child(output);
            }
            Some(CommandOutput::Binary(media)) => {
                let output = Node::new("output")
                    .arg("binary")
                    .prop("media_type", media)
                    .flag("default");
                cmd = cmd.child(output);
            }
            None => {}
        }
        cmd
    }

    fn effect_overlay_node(&self) -> Node {
        let effect = match self.method.as_str() {
            "get" | "head" | "options" | "trace" => "observe",
            _ => "mutate",
        };
        Node::new("cmd").arg(&self.name).child(
            Node::new("nusage-effect")
                .arg(effect)
                .prop("authority", "network"),
        )
    }

    fn errors_overlay_node(&self) -> Option<Node> {
        if self.errors.is_empty() {
            return None;
        }
        let mut cmd = Node::new("cmd").arg(&self.name);
        for err in &self.errors {
            let mut node = Node::new("nusage-error").arg(&err.tag);
            node = match err.matcher {
                ErrorMatcherKind::Exact(status) => node.prop_int("status", i64::from(status)),
                ErrorMatcherKind::Class(class) => node.prop("status", format!("{class}XX")),
                ErrorMatcherKind::Default => node.prop("status", "default"),
            };
            if let Some(help) = &err.help {
                node = node.prop("help", help);
            }
            if let Some(file) = &err.schema {
                node = node
                    .prop("framing", "json")
                    .child(Node::new("schema").prop("file", file));
            }
            cmd = cmd.child(node);
        }
        Some(cmd)
    }

    fn http_node(&self) -> Node {
        let mut cmd = Node::new("cmd")
            .arg(&self.name)
            .prop("method", &self.method)
            .prop("path", &self.path);
        for param in &self.positionals {
            cmd = cmd.child(Node::new("path").arg(&param.wire).prop("arg", &param.spec));
        }
        for param in &self.flags {
            cmd = cmd.child(
                Node::new(&param.location)
                    .arg(&param.wire)
                    .prop("flag", &param.spec),
            );
        }
        if let Some(body) = &self.body {
            let mut node = Node::new("body").arg(&body.media);
            if let Some(schema) = &body.schema {
                node = node.prop("schema", schema);
            }
            if body.required {
                node = node.flag("required");
            }
            cmd = cmd.child(node);
        }
        cmd
    }
}

// ============================================================================
// RFC 6901 $ref Resolver & Schema Bundler
// ============================================================================

struct Resolver {
    warnings: Warnings,
    root: Value,
    base_dir: Option<PathBuf>,
    external: BTreeMap<PathBuf, Value>,
}

struct BundleState {
    defs: Map<String, Value>,
    key_by_target: BTreeMap<(Option<PathBuf>, String), String>,
    used_keys: BTreeSet<String>,
    pending: Vec<(String, Option<PathBuf>, Value)>,
}

impl Resolver {
    fn new(root: Value, base_dir: Option<PathBuf>) -> Self {
        Self {
            root,
            base_dir,
            external: BTreeMap::new(),
            warnings: Warnings::default(),
        }
    }

    fn load_external(&mut self, path: &Path, at: &str, reference: &str) -> Result<PathBuf, Error> {
        let base_dir = self.base_dir.as_deref().ok_or_else(|| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
        let canonical_base = std::fs::canonicalize(base_dir).map_err(|_| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
        let canonical_target = std::fs::canonicalize(path).map_err(|_| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
        if !canonical_target.starts_with(&canonical_base) {
            return Err(Error::Reference {
                at: at.to_string(),
                reference: reference.to_string(),
            });
        }
        if self.external.contains_key(&canonical_target) {
            return Ok(canonical_target);
        }
        let text = std::fs::read_to_string(&canonical_target).map_err(|_| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
        let yaml = canonical_target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));
        let parsed: Value = if yaml {
            serde_saphyr::from_str(&text)
                .map_err(|e| Error::Document(format!("{}: {e}", canonical_target.display())))?
        } else {
            serde_json::from_str(&text)
                .or_else(|_| serde_saphyr::from_str(&text))
                .map_err(|e| Error::Document(format!("{}: {e}", canonical_target.display())))?
        };
        self.external.insert(canonical_target.clone(), parsed);
        Ok(canonical_target)
    }

    fn resolve_ref(
        &mut self,
        current_file: Option<&Path>,
        local_root: Option<&Value>,
        reference: &str,
        at: &str,
    ) -> Result<(Value, Option<PathBuf>, String), Error> {
        let (file_part, pointer) = match reference.split_once('#') {
            Some((f, p)) => (f, p),
            None => (reference, ""),
        };
        if has_uri_scheme(file_part)
            || Path::new(file_part).is_absolute()
            || file_part.starts_with('/')
            || file_part.starts_with('\\')
        {
            return Err(Error::Reference {
                at: at.to_string(),
                reference: reference.to_string(),
            });
        }
        if file_part.is_empty() {
            if let Some(local) = local_root
                && pointer.starts_with("/$defs/")
                && let Some(found) = resolve_json_pointer(local, pointer)
            {
                return Ok((
                    found.clone(),
                    current_file.map(Path::to_path_buf),
                    pointer.to_string(),
                ));
            }
            let doc = match current_file {
                Some(file) => self.external.get(file).unwrap_or(&self.root),
                None => &self.root,
            };
            let found = resolve_json_pointer(doc, pointer).ok_or_else(|| Error::Reference {
                at: at.to_string(),
                reference: reference.to_string(),
            })?;
            return Ok((
                found.clone(),
                current_file.map(Path::to_path_buf),
                pointer.to_string(),
            ));
        }
        let parent = current_file
            .and_then(Path::parent)
            .or(self.base_dir.as_deref())
            .ok_or_else(|| Error::Reference {
                at: at.to_string(),
                reference: reference.to_string(),
            })?;
        let target_path = self.load_external(&parent.join(file_part), at, reference)?;
        let doc = &self.external[&target_path];
        let found = resolve_json_pointer(doc, pointer).ok_or_else(|| Error::Reference {
            at: at.to_string(),
            reference: reference.to_string(),
        })?;
        Ok((found.clone(), Some(target_path), pointer.to_string()))
    }

    fn deref_chain(
        &mut self,
        current_file: Option<&Path>,
        value: &Value,
        at: &str,
    ) -> Result<(Value, Option<PathBuf>), Error> {
        let mut cur = value.clone();
        let mut cur_file = current_file.map(Path::to_path_buf);
        let mut seen = BTreeSet::new();
        for _ in 0..32 {
            let Some(reference) = cur.get("$ref").and_then(Value::as_str).map(str::to_owned) else {
                return Ok((cur, cur_file));
            };
            let visit_key = (cur_file.clone(), reference.clone());
            if !seen.insert(visit_key) {
                return Err(Error::Reference {
                    at: at.to_string(),
                    reference,
                });
            }
            let siblings: Option<Map<String, Value>> = cur.as_object().map(|m| {
                m.iter()
                    .filter(|(k, _)| k.as_str() != "$ref")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            });
            let (mut target, next_file, _) =
                self.resolve_ref(cur_file.as_deref(), None, &reference, at)?;
            if let (Some(Value::Object(t_map)), Some(sib)) = (Some(&mut target), siblings)
                && !sib.is_empty()
            {
                for (k, v) in sib {
                    t_map.insert(k, v);
                }
            }
            cur = target;
            cur_file = next_file;
        }
        Err(Error::Reference {
            at: at.to_string(),
            reference: cur
                .get("$ref")
                .and_then(Value::as_str)
                .unwrap_or("$ref cycle")
                .to_string(),
        })
    }

    fn bundle(
        &mut self,
        current_file: Option<&Path>,
        at: &str,
        schema: &Value,
    ) -> Result<Value, Error> {
        let mut state = BundleState {
            defs: Map::new(),
            key_by_target: BTreeMap::new(),
            used_keys: BTreeSet::new(),
            pending: Vec::new(),
        };
        let local_root = schema.clone();
        let mut root = schema.clone();
        if let Some(obj) = root.as_object_mut()
            && let Some(Value::Object(local_defs)) = obj.remove("$defs")
        {
            for (k, v) in local_defs {
                let target_id = (current_file.map(Path::to_path_buf), format!("/$defs/{k}"));
                let key = unique_def_key(k, &mut state.used_keys);
                state.key_by_target.insert(target_id, key.clone());
                state
                    .pending
                    .push((key, current_file.map(Path::to_path_buf), v));
            }
        }
        self.rewrite_value(&mut state, current_file, Some(&local_root), &mut root, at)?;
        while let Some((key, def_file, mut def_schema)) = state.pending.pop() {
            if state.defs.contains_key(&key) {
                continue;
            }
            self.rewrite_value(
                &mut state,
                def_file.as_deref(),
                Some(&local_root),
                &mut def_schema,
                at,
            )?;
            state.defs.insert(key, def_schema);
        }
        let mut bundled = Map::new();
        bundled.insert(
            "$schema".into(),
            Value::String("https://json-schema.org/draft/2020-12/schema".into()),
        );
        if !state.defs.is_empty() {
            bundled.insert("$defs".into(), Value::Object(state.defs));
        }
        match root {
            Value::Object(fields) => bundled.extend(fields),
            other => return Ok(other),
        }
        Ok(Value::Object(bundled))
    }

    fn register_ref(
        &mut self,
        state: &mut BundleState,
        current_file: Option<&Path>,
        local_root: Option<&Value>,
        reference: &str,
        at: &str,
    ) -> Result<String, Error> {
        let (target_val, target_file, pointer) =
            self.resolve_ref(current_file, local_root, reference, at)?;
        let target_id = (target_file.clone(), pointer.clone());
        if let Some(existing) = state.key_by_target.get(&target_id) {
            return Ok(format!("#/$defs/{existing}"));
        }
        let base_key = def_key_for_target(target_file.as_deref(), &pointer);
        let key = unique_def_key(base_key, &mut state.used_keys);
        state.key_by_target.insert(target_id, key.clone());
        state.pending.push((key.clone(), target_file, target_val));
        Ok(format!("#/$defs/{key}"))
    }

    fn rewrite_value(
        &mut self,
        state: &mut BundleState,
        current_file: Option<&Path>,
        local_root: Option<&Value>,
        node: &mut Value,
        at: &str,
    ) -> Result<(), Error> {
        if let Value::Object(object) = node {
            if let Some(reference) = object
                .get("$ref")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                let rewritten =
                    self.register_ref(state, current_file, local_root, &reference, at)?;
                object.insert("$ref".into(), Value::String(rewritten));
            }
            if let Some(Value::Object(disc)) = object.get_mut("discriminator")
                && let Some(Value::Object(mapping)) = disc.get_mut("mapping")
            {
                let entries: Vec<(String, String)> = mapping
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect();
                for (k, raw_ref) in entries {
                    let ref_str = if raw_ref.starts_with('#')
                        || raw_ref.contains('/')
                        || raw_ref.contains('.')
                    {
                        raw_ref
                    } else {
                        format!("#/components/schemas/{raw_ref}")
                    };
                    let rewritten =
                        self.register_ref(state, current_file, local_root, &ref_str, at)?;
                    mapping.insert(k, Value::String(rewritten));
                }
            }
            for member in nusage_spec::http::subschemas(object) {
                self.rewrite_value(state, current_file, local_root, member, at)?;
            }
        }
        Ok(())
    }
}

fn decode_pointer_segment(seg: &str) -> String {
    let pct = percent_decode(seg);
    pct.replace("~1", "/").replace("~0", "~")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn resolve_json_pointer<'a>(doc: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(doc);
    }
    let rest = pointer.strip_prefix('/')?;
    let mut cur = doc;
    for raw_seg in rest.split('/') {
        let seg = decode_pointer_segment(raw_seg);
        cur = match cur {
            Value::Object(map) => map.get(&seg)?,
            Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn def_key_for_target(file: Option<&Path>, pointer: &str) -> String {
    let sanitize = |s: &str| {
        let cleaned: String = s
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if cleaned.is_empty() {
            "Schema".to_string()
        } else {
            cleaned
        }
    };
    if file.is_none()
        && let Some(rest) = pointer.strip_prefix("/components/schemas/")
    {
        if !rest.contains('/') && !rest.contains('~') && !rest.contains('%') {
            return rest.to_string();
        }
        let segs: Vec<String> = rest.split('/').map(decode_pointer_segment).collect();
        return sanitize(&segs.join("_"));
    }
    if file.is_none()
        && let Some(rest) = pointer.strip_prefix("/$defs/")
    {
        let segs: Vec<String> = rest.split('/').map(decode_pointer_segment).collect();
        return sanitize(&segs.join("_"));
    }
    let mut parts = Vec::new();
    if let Some(f) = file
        && let Some(stem) = f.file_stem().and_then(|s| s.to_str())
    {
        parts.push(stem.to_string());
    }
    if let Some(rest) = pointer.strip_prefix('/') {
        for raw_seg in rest.split('/') {
            let seg = decode_pointer_segment(raw_seg);
            if seg != "components" && seg != "schemas" && seg != "$defs" {
                parts.push(seg);
            }
        }
    }
    sanitize(&parts.join("_"))
}

fn unique_def_key(base: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}_{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

fn has_uri_scheme(s: &str) -> bool {
    if s.contains("://") {
        return true;
    }
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

// ============================================================================
// Parameter Typing, Media Selection, Server Variables, Auth & Overlays
// ============================================================================

fn annotation(ty: &ParamType) -> (Option<&'static str>, Option<&[String]>) {
    match ty {
        ParamType::Text => (None, None),
        ParamType::Typed(ty) => (Some(ty), None),
        ParamType::Choices(choices) => (None, Some(choices)),
        ParamType::List(inner) => annotation(inner),
    }
}

fn param_type(
    resolver: &mut Resolver,
    current_file: Option<&Path>,
    schema: Option<&Value>,
    at: &str,
    depth: usize,
) -> Result<ParamType, Error> {
    if depth >= 16 {
        return Ok(ParamType::Text);
    }
    let Some(schema) = schema else {
        return Ok(ParamType::Text);
    };
    let (resolved, file) = resolver.deref_chain(current_file, schema, at)?;
    if let Some(values) = resolved.get("enum").and_then(Value::as_array) {
        let choices: Vec<String> = values
            .iter()
            .filter_map(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect();
        if !choices.is_empty() {
            return Ok(ParamType::Choices(choices));
        }
    }
    let ty = match resolved.get("type") {
        Some(Value::String(ty)) if ty != "null" => Some(ty.as_str()),
        Some(Value::Array(types)) => types
            .iter()
            .filter_map(Value::as_str)
            .find(|t| *t != "null"),
        _ => None,
    };
    if let Some(ty) = ty {
        return Ok(match ty {
            "integer" => ParamType::Typed("int"),
            "number" => ParamType::Typed("float"),
            "boolean" => ParamType::Typed("bool"),
            "string" if resolved.get("format").and_then(Value::as_str) == Some("date-time") => {
                ParamType::Typed("datetime")
            }
            "array" => ParamType::List(Box::new(param_type(
                resolver,
                file.as_deref(),
                resolved.get("items"),
                at,
                depth + 1,
            )?)),
            _ => ParamType::Text,
        });
    }
    for kw in ["anyOf", "oneOf"] {
        if let Some(branches) = resolved.get(kw).and_then(Value::as_array) {
            for branch in branches {
                if is_null_schema(resolver, file.as_deref(), branch) {
                    continue;
                }
                let inner = param_type(resolver, file.as_deref(), Some(branch), at, depth + 1)?;
                if !matches!(inner, ParamType::Text) {
                    return Ok(inner);
                }
            }
        }
    }
    if let Some(branches) = resolved.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            let inner = param_type(resolver, file.as_deref(), Some(branch), at, depth + 1)?;
            if !matches!(inner, ParamType::Text) {
                return Ok(inner);
            }
        }
    }
    Ok(ParamType::Text)
}

fn is_null_schema(resolver: &mut Resolver, current_file: Option<&Path>, schema: &Value) -> bool {
    let resolved = resolver
        .deref_chain(current_file, schema, "schema")
        .map(|(v, _)| v)
        .unwrap_or_else(|_| schema.clone());
    matches!(resolved.get("type"), Some(Value::String(s)) if s == "null")
        || matches!(resolved.get("const"), Some(Value::Null))
}

fn expand_server_url(server: &Server) -> String {
    let mut url = server.url.clone();
    for (name, var) in &server.variables {
        url = url.replace(&format!("{{{name}}}"), &var.default);
    }
    url
}

fn success(responses: &Map<String, Value>) -> Option<&Value> {
    let mut codes: Vec<&String> = responses
        .keys()
        .filter(|code| code.starts_with('2'))
        .collect();
    codes.sort();
    codes
        .first()
        .map(|code| &responses[*code])
        .or_else(|| responses.get("default"))
}

fn is_exact_json(media: &str) -> bool {
    media
        .split(';')
        .next()
        .unwrap_or(media)
        .trim()
        .eq_ignore_ascii_case("application/json")
}

fn is_json(media: &str) -> bool {
    let base = media
        .split(';')
        .next()
        .unwrap_or(media)
        .trim()
        .to_ascii_lowercase();
    base == "application/json" || base.ends_with("+json")
}

fn is_binary_media(media: &str) -> bool {
    let base = media
        .split(';')
        .next()
        .unwrap_or(media)
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "application/octet-stream"
            | "application/pdf"
            | "application/zip"
            | "application/gzip"
            | "application/wasm"
    ) || base.starts_with("image/")
        || base.starts_with("audio/")
        || base.starts_with("video/")
        || base.starts_with("font/")
}

fn pick_json_media(content: &Map<String, Value>) -> Option<(&String, &Value)> {
    content
        .iter()
        .find(|(m, _)| is_exact_json(m))
        .or_else(|| content.iter().find(|(m, _)| is_json(m)))
}

fn pick_request_media(content: &Map<String, Value>) -> Option<(&String, &Value)> {
    pick_json_media(content).or_else(|| content.iter().next())
}

/// The selected schemes of one security alternative, using the same names as `--auth`.
#[derive(Default)]
struct Login {
    schemes: Vec<String>,
    optional: bool,
}

impl Login {
    fn from_args(schemes: &[String]) -> Result<Self, Error> {
        for scheme in schemes {
            if !matches!(scheme.as_str(), "bearer" | "basic")
                && !matches!(scheme.split_once(':'), Some(("header" | "query", name)) if !name.trim().is_empty())
            {
                return Err(Error::Document(
                    "expected --auth bearer, basic, header:NAME or query:NAME".into(),
                ));
            }
        }
        Ok(Self {
            schemes: schemes.to_vec(),
            optional: false,
        })
    }

    fn read(
        doc: &Document,
        security: &[Map<String, Value>],
        fallback: &Login,
        resolver: &mut Resolver,
        at: &str,
    ) -> Result<Self, Error> {
        let optional = security.iter().any(Map::is_empty);
        let mut partial = Vec::new();
        let alternatives = security.iter().filter(|entry| !entry.is_empty());
        if alternatives.clone().count() > 1 {
            resolver
                .warnings
                .add(at, "multiple security alternatives, selecting one login");
        }
        for entry in alternatives {
            let mut schemes = Vec::new();
            let mut destinations = BTreeSet::new();
            for name in entry.keys() {
                let Some(raw) = doc.components.security_schemes.get(name) else {
                    continue;
                };
                let (scheme, _) = resolver.deref_chain(None, raw, at)?;
                if let Some(auth) = scheme_auth(&scheme) {
                    let destination = match auth.split_once(':') {
                        Some(("query", _)) => auth.clone(),
                        Some(_) => auth.to_ascii_lowercase(),
                        None => "header:authorization".into(),
                    };
                    if destinations.insert(destination) {
                        schemes.push(auth);
                    }
                }
            }
            if schemes.len() == entry.len() {
                return Ok(Self { schemes, optional });
            }
            resolver
                .warnings
                .add(at, "security contains unsupported or conflicting schemes");
            if partial.is_empty() {
                partial = schemes;
            }
        }
        let schemes = if fallback.schemes.is_empty() {
            partial
        } else {
            fallback.schemes.clone()
        };
        Ok(Self { schemes, optional })
    }

    fn emit(&self, bin: &str, http: &mut Vec<Node>, overlay: &mut Vec<Node>) {
        for scheme in &self.schemes {
            let auth = Node::new("auth");
            http.push(match scheme.split_once(':') {
                Some((kind, name)) => auth.arg(kind).prop("name", name),
                None => auth.arg(scheme),
            });
        }
        if !self.optional {
            overlay.extend(auth_requirements(bin, "API", &self.schemes));
        }
    }
}

fn scheme_auth(scheme: &Value) -> Option<String> {
    match scheme["type"].as_str()? {
        "http" => match scheme["scheme"].as_str()?.to_ascii_lowercase().as_str() {
            "bearer" => Some("bearer".into()),
            "basic" => Some("basic".into()),
            _ => None,
        },
        "apiKey" => {
            let location = scheme["in"].as_str()?;
            let name = scheme["name"].as_str()?;
            (matches!(location, "header" | "query") && !name.trim().is_empty())
                .then(|| format!("{location}:{name}"))
        }
        _ => None,
    }
}

fn unique_command_name(base: String, method: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let with_method = format!("{base}-{method}");
    if used.insert(with_method.clone()) {
        return with_method;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{with_method}-{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

fn unique_param_name(base: String, location: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let with_loc = format!("{base}-{location}");
    if used.insert(with_loc.clone()) {
        return with_loc;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}-{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

fn unique_tag(base: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

fn parse_status_class(key: &str) -> Option<u8> {
    let bytes = key.as_bytes();
    if bytes.len() == 3
        && matches!(bytes[0], b'1'..=b'5')
        && bytes[1].eq_ignore_ascii_case(&b'X')
        && bytes[2].eq_ignore_ascii_case(&b'X')
    {
        Some(bytes[0] - b'0')
    } else {
        None
    }
}

fn command_name(operation: &Operation, method: &str, path: &str) -> String {
    if let Some(id) = operation
        .operation_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
    {
        return word(id);
    }
    let words: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.trim_matches(|c| c == '{' || c == '}'))
        .collect();
    word(&format!("{method} {}", words.join(" ")))
}

fn http_status_tag(status: u16) -> String {
    match status {
        400 => "BadRequest".into(),
        401 => "Unauthorized".into(),
        402 => "PaymentRequired".into(),
        403 => "Forbidden".into(),
        404 => "NotFound".into(),
        405 => "MethodNotAllowed".into(),
        408 => "RequestTimeout".into(),
        409 => "Conflict".into(),
        410 => "Gone".into(),
        412 => "PreconditionFailed".into(),
        413 => "PayloadTooLarge".into(),
        415 => "UnsupportedMediaType".into(),
        422 => "UnprocessableEntity".into(),
        429 => "TooManyRequests".into(),
        500 => "InternalServerError".into(),
        501 => "NotImplemented".into(),
        502 => "BadGateway".into(),
        503 => "ServiceUnavailable".into(),
        504 => "GatewayTimeout".into(),
        other => format!("Http{other}"),
    }
}

fn http_class_tag(class: u8) -> String {
    match class {
        1 => "Informational".into(),
        3 => "Redirect".into(),
        4 => "ClientError".into(),
        5 => "ServerError".into(),
        other => format!("Http{other}xx"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_names() {
        assert_eq!(word("listPets"), "list-pets");
        assert_eq!(word("repos/get-content"), "repos-get-content");
        assert_eq!(word("Swagger Petstore"), "swagger-petstore");
        assert_eq!(word("per_page"), "per-page");
        assert_eq!(word("X-GitHub-Api-Version"), "x-git-hub-api-version");
        assert_eq!(word("v2Beta"), "v2-beta");
        let unnamed = Operation {
            security: None,
            operation_id: None,
            summary: None,
            description: None,
            tags: Vec::new(),
            parameters: Vec::new(),
            request_body: None,
            responses: Map::new(),
            deprecated: false,
        };
        assert_eq!(
            command_name(&unnamed, "get", "/repos/{owner}/{repo}/issues"),
            "get-repos-owner-repo-issues"
        );
    }

    #[test]
    fn a_help_is_one_line() {
        assert_eq!(
            line("  List all\n  pets.\n\nThe long story."),
            "List all pets."
        );
    }

    #[test]
    fn decodes_rfc6901_and_percent_escapes() {
        assert_eq!(decode_pointer_segment("a~1b~0c"), "a/b~c");
        assert_eq!(decode_pointer_segment("~01"), "~1");
        assert_eq!(decode_pointer_segment("my%20type%2Fv1"), "my type/v1");
    }
}
