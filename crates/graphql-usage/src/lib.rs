//! A GraphQL schema (introspection JSON or SDL) as a canonical Usage spec, with the `.graphql.kdl` wire mapping, capability/effect overlay, and bundled JSON Schemas beside it.
//!
//! Root `Query` and `Mutation` fields are auto-generated directly from the schema—no hand-written `.graphql` operation files are required.
//! Pagination/connection envelopes (`items`, `nodes`, `edges`, `pageInfo`) and polymorphic union/interface types emit inline fragments (`... on Type { ... }`) while skipping heavy or cyclic nested collections by default, exposing skipped nested fields via `--select` (plus `--fields` and raw `query`).
//! Optional custom `.graphql` operation documents can also be layered in with derived output schemas and `operationName` bindings.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use graphql_parser::query as gql_query;
use graphql_parser::schema as gql_schema;
use nusage_spec::emit::{
    Node, OutputBundle, auth_nodes, auth_requirements, json_output, kebab_case, one_line,
    render_nodes, set_dialect, unique_name as unique_flag_name,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use usage_rs::{Args, Run};

/// CLI arguments shared by `graphql-usage` and `nus extract graphql`.
///
/// Convert a GraphQL schema (introspection JSON, SDL, or live `--introspect` / `--url` endpoint) into a canonical Usage spec (`<name>.usage.kdl`), `.graphql.kdl` wire mapping, overlay, and schemas.
#[derive(Debug, Clone, Default, Args)]
pub struct CliArgs {
    /// Path to GraphQL introspection JSON or SDL file (omit when using `--introspect` / `--url`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    pub schema: Option<PathBuf>,
    /// Live GraphQL endpoint URL to introspect directly via POST
    #[usage(long, visible_alias = "url")]
    pub introspect: Option<String>,
    /// Directory to write `<name>.usage.kdl`, `<name>.graphql.kdl`, overlay, and `schemas/` into
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::DirPath)]
    pub out: Option<PathBuf>,
    /// The spec's `name`
    #[usage(long)]
    pub name: Option<String>,
    /// The spec's `bin` (defaults to `name`)
    #[usage(long)]
    pub bin: Option<String>,
    /// GraphQL HTTP endpoint URL recorded in `.graphql.kdl` (defaults to `--introspect` URL)
    #[usage(long)]
    pub endpoint: Option<String>,
    /// Authentication scheme(s) recorded in `.graphql.kdl` (`bearer`, `basic`, `header:<Name>`)
    #[usage(long)]
    pub auth: Vec<String>,
    /// Bearer token used only during `--introspect`
    #[usage(long)]
    pub token: Option<String>,
    /// Extra HTTP headers (`Key: Value`, repeatable) sent during `--introspect`
    #[usage(long)]
    pub header: Vec<String>,
    /// Optional custom `.graphql` operation files to include as additional commands
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    pub operation: Vec<PathBuf>,
    /// Emit only commands from `--operation` (plus raw `query`), skipping auto-generated roots
    #[usage(long)]
    pub only_operations: bool,
}

impl CliArgs {
    /// Load or introspect the GraphQL schema, transform it, and write `--out` or print the spec.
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

/// Load a GraphQL schema from file or live endpoint and transform it according to `args`.
pub fn extract_from_args(args: &CliArgs) -> Result<Transformed, String> {
    let mut operations = Vec::new();
    for path in &args.operation {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        operations.push(text);
    }

    let endpoint = args.endpoint.clone().or_else(|| args.introspect.clone());
    let options = Options {
        name: args.name.clone(),
        bin: args.bin.clone(),
        endpoint,
        auths: args.auth.clone(),
        operations,
        only_operations: args.only_operations,
    };

    if let Some(url) = &args.introspect {
        let build = |url| {
            let req = reqwest::blocking::Client::new()
                .post(url)
                .json(&json!({ "query": INTROSPECTION_QUERY }));
            if let Some(token) = &args.token {
                req.bearer_auth(token)
            } else {
                req
            }
        };
        let (resp, hidden) =
            nusage_spec::fetch::fetch_with_hidden("introspect", url, &args.header, build)?;
        let json_doc: Value = resp
            .json()
            .map_err(|err| format!("introspect: invalid JSON: {}", err.without_url()))?;
        transform_introspection(&json_doc, &options).map_err(|e| hidden.redact(e.to_string()))
    } else if let Some(path) = &args.schema {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        transform_text(&text, &options).map_err(|e| e.to_string())
    } else {
        Err("provide a schema file path or `--introspect <url>` / `--url <url>`".into())
    }
}

/// Options controlling the generated spec, `.graphql.kdl` mapping, and overlay.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Spec `name` (defaults to `"graphql"`).
    pub name: Option<String>,
    /// Spec `bin` (defaults to `name`).
    pub bin: Option<String>,
    /// GraphQL HTTP endpoint URL recorded in `.graphql.kdl`.
    pub endpoint: Option<String>,
    /// Optional auth directives (e.g. `"bearer"`, `"basic"`, `"header:X-Api-Key"`).
    pub auths: Vec<String>,
    /// Optional custom `.graphql` operation documents layered in as additional commands.
    pub operations: Vec<String>,
    /// When `true`, emit only commands from `operations` (plus raw `query`).
    pub only_operations: bool,
}

/// Generated spec, `.graphql.kdl` wire mapping, overlay, and bundled JSON Schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transformed {
    /// Resolved spec `name` used as filename stem when writing to disk.
    pub name: String,
    /// Canonical `.usage.kdl` spec.
    pub spec: String,
    /// Companion `.graphql.kdl` mapping.
    pub graphql: String,
    /// Optional capability/effect overlay (`nusage-require` and `nusage-effect`).
    pub overlay: Option<String>,
    /// Bundled Draft 2020-12 JSON Schemas keyed by relative path (`schemas/...`).
    pub schemas: BTreeMap<String, Value>,
}

impl Transformed {
    /// Write the spec, `.graphql.kdl` mapping, optional overlay, and JSON Schemas into `out_dir`.
    pub fn write_to(&self, out_dir: &Path) -> Result<(), String> {
        let stem = if self.name.is_empty() {
            "graphql"
        } else {
            self.name.as_str()
        };
        OutputBundle {
            name: stem,
            spec: &self.spec,
            sidecar_ext: "graphql",
            sidecar: &self.graphql,
            overlay: self.overlay.as_deref(),
            errors_overlay: None,
            schemas: &self.schemas,
            extra_files: Vec::new(),
        }
        .write_to(out_dir)
    }
}

/// Errors produced while reading a GraphQL schema or operation document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Invalid introspection JSON.
    #[error("invalid GraphQL introspection JSON: {0}")]
    Introspection(String),
    /// The server returned errors without a schema.
    #[error("GraphQL introspection failed: {0}")]
    IntrospectionFailed(String),
    /// Invalid GraphQL SDL document.
    #[error("invalid GraphQL SDL: {0}")]
    Sdl(String),
    /// Invalid GraphQL operation document.
    #[error("invalid GraphQL operation document: {0}")]
    Operation(String),
    /// Schema has no query or mutation root type.
    #[error("GraphQL schema declares neither a Query nor a Mutation root type")]
    EmptyRoot,
}

/// Standard GraphQL introspection query suitable for any GraphQL server.
pub const INTROSPECTION_QUERY: &str = r#"query IntrospectionQuery {
  __schema {
    queryType { name }
    mutationType { name }
    types {
      kind
      name
      description
      fields(includeDeprecated: true) {
        name
        description
        args {
          name
          description
          type { ...TypeRef }
          defaultValue
        }
        type { ...TypeRef }
        isDeprecated
        deprecationReason
      }
      inputFields {
        name
        description
        type { ...TypeRef }
        defaultValue
      }
      interfaces { ...TypeRef }
      enumValues(includeDeprecated: true) {
        name
        description
        isDeprecated
        deprecationReason
      }
      possibleTypes { ...TypeRef }
    }
  }
}
fragment TypeRef on __Type {
  kind
  name
  ofType {
    kind
    name
    ofType {
      kind
      name
      ofType {
        kind
        name
        ofType {
          kind
          name
          ofType {
            kind
            name
            ofType {
              kind
              name
            }
          }
        }
      }
    }
  }
}"#;

/// Transform a GraphQL introspection JSON value into a canonical Usage spec and mapping.
pub fn transform_introspection(value: &Value, options: &Options) -> Result<Transformed, Error> {
    let schema_val = value
        .get("data")
        .and_then(|d| d.get("__schema"))
        .or_else(|| value.get("__schema"))
        .filter(|schema| !schema.is_null());
    if schema_val.is_none()
        && let Some(errors) = value["errors"].as_array().filter(|e| !e.is_empty())
    {
        let messages = errors
            .iter()
            .map(|error| error["message"].as_str().unwrap_or("unknown error"))
            .collect::<Vec<_>>();
        return Err(Error::IntrospectionFailed(messages.join("\n")));
    }
    let schema_val = schema_val.unwrap_or(value);
    let raw: RawIntrospectionSchema = serde_json::from_value(schema_val.clone())
        .map_err(|e| Error::Introspection(e.to_string()))?;
    let schema = Schema::from_introspection(raw);
    transform_schema(&schema, options)
}

/// Transform a GraphQL SDL text document into a canonical Usage spec and mapping.
pub fn transform_sdl(sdl: &str, options: &Options) -> Result<Transformed, Error> {
    let doc = gql_schema::parse_schema::<String>(sdl).map_err(|e| Error::Sdl(e.to_string()))?;
    let schema = Schema::from_sdl(&doc);
    transform_schema(&schema, options)
}

/// Auto-detect introspection JSON vs SDL text and transform into a Usage spec + `.graphql.kdl`.
pub fn transform_text(text: &str, options: &Options) -> Result<Transformed, Error> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        let json: Value =
            serde_json::from_str(text).map_err(|e| Error::Introspection(e.to_string()))?;
        transform_introspection(&json, options)
    } else {
        transform_sdl(text, options)
    }
}

// ============================================================================
// Normalized GraphQL Schema IR (shared by Introspection JSON & SDL)
// ============================================================================

#[derive(Debug, Clone)]
struct Schema {
    query_type: Option<String>,
    mutation_type: Option<String>,
    types: BTreeMap<String, GqlType>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TypeKind {
    Scalar,
    Object,
    Interface,
    Union,
    Enum,
    InputObject,
}

#[derive(Debug, Clone)]
struct GqlType {
    kind: TypeKind,
    fields: Vec<GqlField>,
    input_fields: Vec<GqlInputValue>,
    enum_values: Vec<String>,
    interfaces: Vec<String>,
    possible_types: Vec<String>,
}

impl GqlType {
    fn empty(kind: TypeKind) -> Self {
        Self {
            kind,
            fields: Vec::new(),
            input_fields: Vec::new(),
            enum_values: Vec::new(),
            interfaces: Vec::new(),
            possible_types: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct GqlField {
    name: String,
    description: Option<String>,
    args: Vec<GqlInputValue>,
    ty: TypeRef,
    deprecated: bool,
}

#[derive(Debug, Clone)]
struct GqlInputValue {
    name: String,
    description: Option<String>,
    ty: TypeRef,
    default_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TypeRef {
    Named(String),
    List(Box<TypeRef>),
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    fn is_non_null(&self) -> bool {
        matches!(self, TypeRef::NonNull(_))
    }

    fn unwrap_non_null(&self) -> &TypeRef {
        match self {
            TypeRef::NonNull(inner) => inner.unwrap_non_null(),
            other => other,
        }
    }

    fn is_list(&self) -> bool {
        matches!(self.unwrap_non_null(), TypeRef::List(_))
    }

    fn named(&self) -> &str {
        match self {
            TypeRef::Named(n) => n,
            TypeRef::List(i) | TypeRef::NonNull(i) => i.named(),
        }
    }

    fn to_gql_syntax(&self) -> String {
        match self {
            TypeRef::Named(n) => n.clone(),
            TypeRef::List(i) => format!("[{}]", i.to_gql_syntax()),
            TypeRef::NonNull(i) => format!("{}!", i.to_gql_syntax()),
        }
    }
}

impl Schema {
    fn from_introspection(raw: RawIntrospectionSchema) -> Self {
        let mut types: BTreeMap<String, GqlType> = BTreeMap::new();
        for t in raw.types {
            if t.name.starts_with("__") {
                continue;
            }
            let kind = match t.kind.as_str() {
                "SCALAR" => TypeKind::Scalar,
                "OBJECT" => TypeKind::Object,
                "INTERFACE" => TypeKind::Interface,
                "UNION" => TypeKind::Union,
                "ENUM" => TypeKind::Enum,
                "INPUT_OBJECT" => TypeKind::InputObject,
                _ => continue,
            };
            let fields = t
                .fields
                .unwrap_or_default()
                .into_iter()
                .map(|f| GqlField {
                    name: f.name,
                    description: f.description,
                    args: f.args.into_iter().map(GqlInputValue::from_raw).collect(),
                    ty: f.r#type.into_ref(),
                    deprecated: f.is_deprecated,
                })
                .collect();
            let input_fields = t
                .input_fields
                .unwrap_or_default()
                .into_iter()
                .map(GqlInputValue::from_raw)
                .collect();
            let enum_values = t
                .enum_values
                .unwrap_or_default()
                .into_iter()
                .map(|e| e.name)
                .collect();
            let interfaces = t
                .interfaces
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| r.name)
                .collect();
            let possible_types = t
                .possible_types
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| r.name)
                .collect();
            types.insert(
                t.name,
                GqlType {
                    kind,
                    fields,
                    input_fields,
                    enum_values,
                    interfaces,
                    possible_types,
                },
            );
        }
        backfill_interface_possible_types(&mut types);
        Schema {
            query_type: raw.query_type.map(|r| r.name),
            mutation_type: raw.mutation_type.map(|r| r.name),
            types,
        }
    }

    fn from_sdl(doc: &gql_schema::Document<'_, String>) -> Self {
        let mut query_type = None;
        let mut mutation_type = None;
        let mut types = BTreeMap::new();
        for builtin in ["String", "Int", "Float", "Boolean", "ID"] {
            types.insert(builtin.to_string(), GqlType::empty(TypeKind::Scalar));
        }

        // Pass 1: base schema & type definitions.
        for def in &doc.definitions {
            match def {
                gql_schema::Definition::SchemaDefinition(sd) => {
                    if let Some(q) = &sd.query {
                        query_type = Some(q.clone());
                    }
                    if let Some(m) = &sd.mutation {
                        mutation_type = Some(m.clone());
                    }
                }
                gql_schema::Definition::TypeDefinition(td) => match td {
                    gql_schema::TypeDefinition::Scalar(s) => {
                        types.insert(s.name.clone(), GqlType::empty(TypeKind::Scalar));
                    }
                    gql_schema::TypeDefinition::Object(o) => {
                        types.insert(
                            o.name.clone(),
                            GqlType {
                                kind: TypeKind::Object,
                                fields: o.fields.iter().map(sdl_field).collect(),
                                input_fields: Vec::new(),
                                enum_values: Vec::new(),
                                interfaces: o.implements_interfaces.clone(),
                                possible_types: Vec::new(),
                            },
                        );
                    }
                    gql_schema::TypeDefinition::Interface(i) => {
                        types.insert(
                            i.name.clone(),
                            GqlType {
                                kind: TypeKind::Interface,
                                fields: i.fields.iter().map(sdl_field).collect(),
                                input_fields: Vec::new(),
                                enum_values: Vec::new(),
                                interfaces: i.implements_interfaces.clone(),
                                possible_types: Vec::new(),
                            },
                        );
                    }
                    gql_schema::TypeDefinition::Union(u) => {
                        types.insert(
                            u.name.clone(),
                            GqlType {
                                kind: TypeKind::Union,
                                fields: Vec::new(),
                                input_fields: Vec::new(),
                                enum_values: Vec::new(),
                                interfaces: Vec::new(),
                                possible_types: u.types.clone(),
                            },
                        );
                    }
                    gql_schema::TypeDefinition::Enum(e) => {
                        types.insert(
                            e.name.clone(),
                            GqlType {
                                kind: TypeKind::Enum,
                                fields: Vec::new(),
                                input_fields: Vec::new(),
                                enum_values: e.values.iter().map(|v| v.name.clone()).collect(),
                                interfaces: Vec::new(),
                                possible_types: Vec::new(),
                            },
                        );
                    }
                    gql_schema::TypeDefinition::InputObject(io) => {
                        types.insert(
                            io.name.clone(),
                            GqlType {
                                kind: TypeKind::InputObject,
                                fields: Vec::new(),
                                input_fields: io.fields.iter().map(sdl_input_val).collect(),
                                enum_values: Vec::new(),
                                interfaces: Vec::new(),
                                possible_types: Vec::new(),
                            },
                        );
                    }
                },
                _ => {}
            }
        }

        // Pass 2: apply SDL `extend type` / `extend interface` / `extend union` / `extend enum`
        // / `extend input` / `extend scalar` extensions (creating stub entries when only extensions
        // exist, as in Apollo Federation / modular schemas).
        for def in &doc.definitions {
            if let gql_schema::Definition::TypeExtension(ext) = def {
                match ext {
                    gql_schema::TypeExtension::Scalar(s) => {
                        types
                            .entry(s.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::Scalar));
                    }
                    gql_schema::TypeExtension::Object(o) => {
                        let entry = types
                            .entry(o.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::Object));
                        for iface in &o.implements_interfaces {
                            push_unique(&mut entry.interfaces, iface.clone());
                        }
                        for f in &o.fields {
                            let converted = sdl_field(f);
                            entry
                                .fields
                                .retain(|existing| existing.name != converted.name);
                            entry.fields.push(converted);
                        }
                    }
                    gql_schema::TypeExtension::Interface(i) => {
                        let entry = types
                            .entry(i.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::Interface));
                        for iface in &i.implements_interfaces {
                            push_unique(&mut entry.interfaces, iface.clone());
                        }
                        for f in &i.fields {
                            let converted = sdl_field(f);
                            entry
                                .fields
                                .retain(|existing| existing.name != converted.name);
                            entry.fields.push(converted);
                        }
                    }
                    gql_schema::TypeExtension::Union(u) => {
                        let entry = types
                            .entry(u.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::Union));
                        for member in &u.types {
                            push_unique(&mut entry.possible_types, member.clone());
                        }
                    }
                    gql_schema::TypeExtension::Enum(e) => {
                        let entry = types
                            .entry(e.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::Enum));
                        for v in &e.values {
                            push_unique(&mut entry.enum_values, v.name.clone());
                        }
                    }
                    gql_schema::TypeExtension::InputObject(io) => {
                        let entry = types
                            .entry(io.name.clone())
                            .or_insert_with(|| GqlType::empty(TypeKind::InputObject));
                        for f in &io.fields {
                            let converted = sdl_input_val(f);
                            entry
                                .input_fields
                                .retain(|existing| existing.name != converted.name);
                            entry.input_fields.push(converted);
                        }
                    }
                }
            }
        }

        // Pass 3: populate `possible_types` on every Interface from implementing Object types.
        backfill_interface_possible_types(&mut types);

        if query_type.is_none() && types.contains_key("Query") {
            query_type = Some("Query".to_string());
        }
        if mutation_type.is_none() && types.contains_key("Mutation") {
            mutation_type = Some("Mutation".to_string());
        }
        Schema {
            query_type,
            mutation_type,
            types,
        }
    }

    fn is_leaf_type(&self, name: &str) -> bool {
        match self.types.get(name) {
            Some(t) => matches!(t.kind, TypeKind::Scalar | TypeKind::Enum),
            None => true,
        }
    }
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn backfill_interface_possible_types(types: &mut BTreeMap<String, GqlType>) {
    let mut impls: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (type_name, gql_ty) in types.iter() {
        if gql_ty.kind != TypeKind::Object {
            continue;
        }
        let mut stack = gql_ty.interfaces.clone();
        let mut seen = BTreeSet::new();
        while let Some(iface) = stack.pop() {
            if !seen.insert(iface.clone()) {
                continue;
            }
            impls
                .entry(iface.clone())
                .or_default()
                .push(type_name.clone());
            if let Some(iface_ty) = types.get(&iface) {
                stack.extend(iface_ty.interfaces.iter().cloned());
            }
        }
    }
    for (iface, objects) in impls {
        if let Some(iface_ty) = types.get_mut(&iface)
            && iface_ty.kind == TypeKind::Interface
        {
            for obj in objects {
                push_unique(&mut iface_ty.possible_types, obj);
            }
        }
    }
}

fn sdl_type(ty: &gql_schema::Type<'_, String>) -> TypeRef {
    match ty {
        gql_schema::Type::NamedType(n) => TypeRef::Named(n.clone()),
        gql_schema::Type::ListType(inner) => TypeRef::List(Box::new(sdl_type(inner))),
        gql_schema::Type::NonNullType(inner) => TypeRef::NonNull(Box::new(sdl_type(inner))),
    }
}

fn sdl_input_val(v: &gql_schema::InputValue<'_, String>) -> GqlInputValue {
    GqlInputValue {
        name: v.name.clone(),
        description: v.description.clone(),
        ty: sdl_type(&v.value_type),
        default_value: v.default_value.as_ref().map(|d| d.to_string()),
    }
}

fn sdl_field(f: &gql_schema::Field<'_, String>) -> GqlField {
    let deprecated = f.directives.iter().any(|d| d.name == "deprecated");
    GqlField {
        name: f.name.clone(),
        description: f.description.clone(),
        args: f.arguments.iter().map(sdl_input_val).collect(),
        ty: sdl_type(&f.field_type),
        deprecated,
    }
}

// ============================================================================
// Raw Introspection Deserialization
// ============================================================================

#[derive(Deserialize)]
struct RawIntrospectionSchema {
    #[serde(rename = "queryType")]
    query_type: Option<RawNamed>,
    #[serde(rename = "mutationType")]
    mutation_type: Option<RawNamed>,
    #[serde(default)]
    types: Vec<RawType>,
}

#[derive(Deserialize)]
struct RawNamed {
    name: String,
}

#[derive(Deserialize)]
struct RawOptionalNamed {
    name: Option<String>,
}

#[derive(Deserialize)]
struct RawType {
    kind: String,
    name: String,
    fields: Option<Vec<RawField>>,
    #[serde(rename = "inputFields")]
    input_fields: Option<Vec<RawInputValue>>,
    #[serde(rename = "enumValues")]
    enum_values: Option<Vec<RawEnumValue>>,
    interfaces: Option<Vec<RawOptionalNamed>>,
    #[serde(rename = "possibleTypes")]
    possible_types: Option<Vec<RawOptionalNamed>>,
}

#[derive(Deserialize)]
struct RawField {
    name: String,
    description: Option<String>,
    #[serde(default)]
    args: Vec<RawInputValue>,
    r#type: RawTypeRef,
    #[serde(default, rename = "isDeprecated")]
    is_deprecated: bool,
}

#[derive(Deserialize)]
struct RawInputValue {
    name: String,
    description: Option<String>,
    r#type: RawTypeRef,
    #[serde(rename = "defaultValue")]
    default_value: Option<String>,
}

impl GqlInputValue {
    fn from_raw(raw: RawInputValue) -> Self {
        Self {
            name: raw.name,
            description: raw.description,
            ty: raw.r#type.into_ref(),
            default_value: raw.default_value,
        }
    }
}

#[derive(Deserialize)]
struct RawEnumValue {
    name: String,
}

#[derive(Deserialize)]
struct RawTypeRef {
    kind: String,
    name: Option<String>,
    #[serde(rename = "ofType")]
    of_type: Option<Box<RawTypeRef>>,
}

impl RawTypeRef {
    fn into_ref(self) -> TypeRef {
        match self.kind.as_str() {
            "NON_NULL" => TypeRef::NonNull(Box::new(
                self.of_type
                    .map(|b| b.into_ref())
                    .unwrap_or_else(|| TypeRef::Named("String".into())),
            )),
            "LIST" => TypeRef::List(Box::new(
                self.of_type
                    .map(|b| b.into_ref())
                    .unwrap_or_else(|| TypeRef::Named("String".into())),
            )),
            _ => TypeRef::Named(self.name.unwrap_or_else(|| "String".into())),
        }
    }
}

// ============================================================================
// Transformation: Schema (+ Optional Custom Operations) -> Usage + .graphql.kdl
// ============================================================================

fn transform_schema(schema: &Schema, options: &Options) -> Result<Transformed, Error> {
    if schema.query_type.is_none() && schema.mutation_type.is_none() {
        return Err(Error::EmptyRoot);
    }

    let name = options
        .name
        .clone()
        .unwrap_or_else(|| "graphql".to_string());
    let bin = options.bin.clone().unwrap_or_else(|| name.clone());

    let mut spec_nodes = vec![
        Node::new("name").arg(&name),
        Node::new("bin").arg(&bin),
        Node::new("about").arg(format!("{name} GraphQL API")),
    ];
    let mut gql_nodes = Vec::new();
    if let Some(ep) = &options.endpoint {
        gql_nodes.push(Node::new("endpoint").arg(ep));
    }
    gql_nodes.extend(auth_nodes(&options.auths));

    let mut overlay_nodes = auth_requirements(&bin, "GraphQL", &options.auths);
    let mut schemas = BTreeMap::new();
    let mut used_names = BTreeSet::new();

    if !options.only_operations {
        if let Some(q_name) = &schema.query_type
            && let Some(q_type) = schema.types.get(q_name)
        {
            for field in &q_type.fields {
                if field.name.starts_with("__") {
                    continue;
                }
                let cmd_name = unique_name(kebab_case(&field.name), "query", &mut used_names);
                let (s_node, g_node) =
                    build_root_field_cmd(schema, "query", field, &cmd_name, &mut schemas);
                spec_nodes.push(s_node);
                gql_nodes.push(g_node);
                overlay_nodes.push(effect_overlay_cmd(&cmd_name, "observe"));
            }
        }
        if let Some(m_name) = &schema.mutation_type
            && let Some(m_type) = schema.types.get(m_name)
        {
            for field in &m_type.fields {
                if field.name.starts_with("__") {
                    continue;
                }
                let cmd_name = unique_name(kebab_case(&field.name), "mutation", &mut used_names);
                let (s_node, g_node) =
                    build_root_field_cmd(schema, "mutation", field, &cmd_name, &mut schemas);
                spec_nodes.push(s_node);
                gql_nodes.push(g_node);
                overlay_nodes.push(effect_overlay_cmd(&cmd_name, "mutate"));
            }
        }
    }

    // Optional custom `.graphql` operation documents
    for op_doc_text in &options.operations {
        let doc = gql_query::parse_query::<String>(op_doc_text)
            .map_err(|e| Error::Operation(e.to_string()))?;
        let fragments: BTreeMap<&str, &gql_query::FragmentDefinition<'_, String>> = doc
            .definitions
            .iter()
            .filter_map(|def| match def {
                gql_query::Definition::Fragment(frag) => Some((frag.name.as_str(), frag)),
                _ => None,
            })
            .collect();
        for def in &doc.definitions {
            if let gql_query::Definition::Operation(op_def) = def {
                let (op_kind, op_name, var_defs, selection_set): (
                    &str,
                    Option<&str>,
                    &[gql_query::VariableDefinition<'_, String>],
                    &gql_query::SelectionSet<'_, String>,
                ) = match op_def {
                    gql_query::OperationDefinition::Query(q) => (
                        "query",
                        q.name.as_deref(),
                        &q.variable_definitions,
                        &q.selection_set,
                    ),
                    gql_query::OperationDefinition::Mutation(m) => (
                        "mutation",
                        m.name.as_deref(),
                        &m.variable_definitions,
                        &m.selection_set,
                    ),
                    gql_query::OperationDefinition::SelectionSet(ss) => ("query", None, &[], ss),
                    gql_query::OperationDefinition::Subscription(_) => continue,
                };
                let base_name = op_name
                    .map(kebab_case)
                    .unwrap_or_else(|| format!("op-{}", used_names.len() + 1));
                let cmd_name = unique_name(base_name, op_kind, &mut used_names);
                let (s_node, g_node) = build_custom_op_cmd(
                    schema,
                    op_kind,
                    op_name,
                    &cmd_name,
                    op_doc_text.trim(),
                    var_defs,
                    selection_set,
                    &fragments,
                    &mut schemas,
                );
                spec_nodes.push(s_node);
                gql_nodes.push(g_node);
                overlay_nodes.push(effect_overlay_cmd(
                    &cmd_name,
                    if op_kind == "mutation" {
                        "mutate"
                    } else {
                        "observe"
                    },
                ));
            }
        }
    }

    // Always expose raw `query` escape hatch (unless name collides, then `raw-query`)
    let raw_cmd_name = if used_names.contains("query") {
        "raw-query"
    } else {
        "query"
    };
    let mut raw_spec = Node::new("cmd")
        .arg(raw_cmd_name)
        .prop(
            "help",
            "Execute an ad-hoc GraphQL query or mutation document",
        )
        .prop("effect", "write");
    raw_spec.push(
        Node::new("flag")
            .arg("--variables <json>")
            .prop("help", "JSON object of GraphQL variables"),
    );
    raw_spec.push(
        Node::new("arg")
            .arg("<query>")
            .prop("help", "GraphQL query or mutation document"),
    );
    raw_spec.push(json_output());
    spec_nodes.push(raw_spec);
    overlay_nodes.push(effect_overlay_cmd(raw_cmd_name, "mutate"));

    let mut raw_gql = Node::new("cmd").arg(raw_cmd_name).prop_bool("raw", true);
    raw_gql.push(Node::new("query_arg").arg("query"));
    raw_gql.push(Node::new("variables_flag").arg("variables"));
    gql_nodes.push(raw_gql);

    Ok(Transformed {
        name,
        spec: render_nodes(&spec_nodes),
        graphql: render_nodes(&gql_nodes),
        overlay: (!overlay_nodes.is_empty()).then(|| render_nodes(&overlay_nodes)),
        schemas,
    })
}

fn effect_overlay_cmd(cmd_name: &str, effect: &str) -> Node {
    let mut cmd = Node::new("cmd").arg(cmd_name);
    cmd.push(
        Node::new("nusage-effect")
            .arg(effect)
            .prop("authority", "network"),
    );
    cmd
}

fn unique_name(base: String, suffix: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let alt = format!("{base}-{suffix}");
    if used.insert(alt.clone()) {
        return alt;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{alt}-{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

/// Planned selection set for an auto-generated GraphQL root field.
struct SelectionPlan {
    default_selection: String,
    selectable: BTreeMap<String, String>,
    output_schema: Value,
}

fn build_root_field_cmd(
    schema: &Schema,
    op_kind: &str,
    field: &GqlField,
    cmd_name: &str,
    schemas: &mut BTreeMap<String, Value>,
) -> (Node, Node) {
    let mut s_cmd = Node::new("cmd").arg(cmd_name);
    if let Some(desc) = field
        .description
        .as_deref()
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        s_cmd = s_cmd.prop("help", desc);
    }
    s_cmd = s_cmd.prop(
        "effect",
        if op_kind == "mutation" {
            "write"
        } else {
            "read"
        },
    );
    if field.deprecated {
        s_cmd = s_cmd.prop_bool("deprecated", true);
    }

    let mut g_cmd = Node::new("cmd")
        .arg(cmd_name)
        .prop("operation", op_kind)
        .prop("field", &field.name);

    let mut var_decls = Vec::new();
    let mut field_args = Vec::new();
    let mut body_assigned = false;
    let mut used_flags = nusage_spec::emit::reserved_flags();

    for arg in &field.args {
        // Without its default, a server refuses a non-null variable that the caller left out.
        let default = arg
            .default_value
            .as_ref()
            .filter(|_| arg.ty.is_non_null())
            .map(|value| format!(" = {value}"))
            .unwrap_or_default();
        var_decls.push(format!(
            "${}: {}{default}",
            arg.name,
            arg.ty.to_gql_syntax()
        ));
        field_args.push(format!("{}: ${}", arg.name, arg.name));

        let named_ty = arg.ty.named();
        let is_input_obj = schema
            .types
            .get(named_ty)
            .is_some_and(|t| t.kind == TypeKind::InputObject);

        if is_input_obj && !body_assigned {
            body_assigned = true;
            let schema_path = format!("schemas/{cmd_name}.input.schema.json");
            let input_schema = input_type_json_schema(schema, &arg.ty);
            schemas.insert(schema_path.clone(), input_schema);
            let mut bv = Node::new("body_var")
                .arg(&arg.name)
                .prop("schema", &schema_path);
            if arg.ty.is_non_null() && arg.default_value.is_none() {
                bv = bv.prop_bool("required", true);
            }
            g_cmd.push(bv);
            continue;
        }

        let flag_name = unique_flag_name(kebab_case(&arg.name), &mut used_flags);
        if is_input_obj || is_json_scalar(named_ty) {
            s_cmd.push(json_input_arg_flag(arg, &flag_name));
            g_cmd.push(
                Node::new("var")
                    .arg(&arg.name)
                    .prop("flag", &flag_name)
                    .prop_bool("json", true),
            );
        } else {
            let flag_node = input_arg_flag(schema, arg, &flag_name);
            s_cmd.push(flag_node);
            g_cmd.push(Node::new("var").arg(&arg.name).prop("flag", &flag_name));
        }
    }

    let plan = plan_selection(schema, &field.ty);
    let op_title = pascal_case(&field.name);
    let decl_part = if var_decls.is_empty() {
        String::new()
    } else {
        format!("({})", var_decls.join(", "))
    };
    let call_part = if field_args.is_empty() {
        field.name.clone()
    } else {
        format!("{}({})", field.name, field_args.join(", "))
    };

    let output_schema = match plan {
        Some(plan) => {
            let doc =
                format!("{op_kind} {op_title}{decl_part} {{ {call_part} {{ __SELECTION__ }} }}");
            g_cmd.push(Node::new("document").arg(&doc));
            g_cmd.push(Node::new("default_selection").arg(&plan.default_selection));
            for (sel_key, sel_frag) in &plan.selectable {
                g_cmd.push(Node::new("select").arg(sel_key).arg(sel_frag));
            }
            if !plan.selectable.is_empty() {
                let sf = unique_flag_name("select".to_string(), &mut used_flags);
                let mut f = Node::new("flag")
                    .arg(format!("--{sf} <field>"))
                    .prop_bool("var", true)
                    .prop("help", "Include additional nested GraphQL fields");
                let mut choices = Node::new("choices");
                for key in plan.selectable.keys() {
                    choices = choices.arg(key);
                }
                f.push(choices);
                s_cmd.push(f);
                g_cmd.push(Node::new("select_flag").arg(&sf));
            }
            let ff = unique_flag_name("fields".to_string(), &mut used_flags);
            s_cmd.push(
                Node::new("flag")
                    .arg(format!("--{ff} <selection>"))
                    .prop("help", "Custom GraphQL selection set replacing the default"),
            );
            g_cmd.push(Node::new("fields_flag").arg(&ff));
            plan.output_schema
        }
        None => {
            let doc = format!("{op_kind} {op_title}{decl_part} {{ {call_part} }}");
            g_cmd.push(Node::new("document").arg(&doc));
            let mut s = scalar_or_list_schema(schema, &field.ty);
            if let Some(m) = s.as_object_mut() {
                set_dialect(m);
            }
            s
        }
    };

    let out_schema_path = format!("schemas/{cmd_name}.schema.json");
    schemas.insert(out_schema_path.clone(), output_schema);
    let mut out_node = json_output();
    out_node.push(Node::new("schema").prop("file", &out_schema_path));
    s_cmd.push(out_node);

    (s_cmd, g_cmd)
}

#[allow(clippy::too_many_arguments)]
fn build_custom_op_cmd(
    schema: &Schema,
    op_kind: &str,
    op_name: Option<&str>,
    cmd_name: &str,
    doc_text: &str,
    var_defs: &[gql_query::VariableDefinition<'_, String>],
    selection_set: &gql_query::SelectionSet<'_, String>,
    fragments: &BTreeMap<&str, &gql_query::FragmentDefinition<'_, String>>,
    schemas: &mut BTreeMap<String, Value>,
) -> (Node, Node) {
    let mut s_cmd = Node::new("cmd")
        .arg(cmd_name)
        .prop("help", format!("Custom GraphQL {op_kind} operation"))
        .prop(
            "effect",
            if op_kind == "mutation" {
                "write"
            } else {
                "read"
            },
        );
    let mut g_cmd = Node::new("cmd").arg(cmd_name).prop("operation", op_kind);
    if let Some(name) = op_name {
        g_cmd = g_cmd.prop("operation_name", name);
    }
    g_cmd.push(Node::new("document").arg(doc_text));

    let mut used_flags = nusage_spec::emit::reserved_flags();
    let mut body_assigned = false;
    for vd in var_defs {
        let ty = query_type_to_ref(&vd.var_type);
        let iv = GqlInputValue {
            name: vd.name.clone(),
            description: None,
            ty: ty.clone(),
            default_value: vd.default_value.as_ref().map(|d| d.to_string()),
        };
        let is_input_obj = schema
            .types
            .get(ty.named())
            .is_some_and(|t| t.kind == TypeKind::InputObject);
        if is_input_obj && !body_assigned {
            body_assigned = true;
            let schema_path = format!("schemas/{cmd_name}.input.schema.json");
            schemas.insert(schema_path.clone(), input_type_json_schema(schema, &ty));
            let mut bv = Node::new("body_var")
                .arg(&vd.name)
                .prop("schema", &schema_path);
            if ty.is_non_null() && iv.default_value.is_none() {
                bv = bv.prop_bool("required", true);
            }
            g_cmd.push(bv);
            continue;
        }
        let flag_name = unique_flag_name(kebab_case(&vd.name), &mut used_flags);
        if is_input_obj || is_json_scalar(ty.named()) {
            s_cmd.push(json_input_arg_flag(&iv, &flag_name));
            g_cmd.push(
                Node::new("var")
                    .arg(&vd.name)
                    .prop("flag", &flag_name)
                    .prop_bool("json", true),
            );
        } else {
            s_cmd.push(input_arg_flag(schema, &iv, &flag_name));
            g_cmd.push(Node::new("var").arg(&vd.name).prop("flag", &flag_name));
        }
    }

    let root_type_name = if op_kind == "mutation" {
        schema.mutation_type.as_deref()
    } else {
        schema.query_type.as_deref()
    };
    let mut out_node = json_output();
    if let Some(root_name) = root_type_name
        && let Some(mut op_schema) =
            derive_selection_set_schema(schema, root_name, selection_set, fragments, 0)
    {
        if let Some(m) = op_schema.as_object_mut() {
            set_dialect(m);
        }
        let out_schema_path = format!("schemas/{cmd_name}.schema.json");
        schemas.insert(out_schema_path.clone(), op_schema);
        out_node.push(Node::new("schema").prop("file", &out_schema_path));
    }
    s_cmd.push(out_node);
    (s_cmd, g_cmd)
}

fn derive_selection_set_schema(
    schema: &Schema,
    parent_type_name: &str,
    selection_set: &gql_query::SelectionSet<'_, String>,
    fragments: &BTreeMap<&str, &gql_query::FragmentDefinition<'_, String>>,
    depth: usize,
) -> Option<Value> {
    if depth >= 16 {
        return Some(json!({ "type": "object", "additionalProperties": true }));
    }
    let mut props = Map::new();
    let mut required = BTreeSet::new();
    collect_selection_set_props(
        schema,
        parent_type_name,
        selection_set,
        fragments,
        true,
        depth,
        &mut props,
        &mut required,
    );
    let mut obj = Map::new();
    obj.insert("type".into(), Value::String("object".into()));
    obj.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        obj.insert(
            "required".into(),
            Value::Array(required.into_iter().map(Value::String).collect()),
        );
    }
    obj.insert("additionalProperties".into(), Value::Bool(true));
    Some(Value::Object(obj))
}

#[allow(clippy::too_many_arguments)]
fn collect_selection_set_props(
    schema: &Schema,
    parent_type_name: &str,
    selection_set: &gql_query::SelectionSet<'_, String>,
    fragments: &BTreeMap<&str, &gql_query::FragmentDefinition<'_, String>>,
    unconditional: bool,
    depth: usize,
    props: &mut Map<String, Value>,
    required: &mut BTreeSet<String>,
) {
    if depth >= 16 {
        return;
    }
    let parent_ty = schema.types.get(parent_type_name);
    for sel in &selection_set.items {
        match sel {
            gql_query::Selection::Field(f) => {
                let out_key = f.alias.as_deref().unwrap_or(f.name.as_str()).to_string();
                if f.name == "__typename" {
                    props.insert(out_key.clone(), json!({ "type": "string" }));
                    if unconditional {
                        required.insert(out_key);
                    }
                    continue;
                }
                let Some(field_def) =
                    parent_ty.and_then(|t| t.fields.iter().find(|cand| cand.name == f.name))
                else {
                    props.entry(out_key).or_insert_with(|| json!({}));
                    continue;
                };
                let field_schema = if !f.selection_set.items.is_empty() {
                    let sub = derive_selection_set_schema(
                        schema,
                        field_def.ty.named(),
                        &f.selection_set,
                        fragments,
                        depth + 1,
                    )
                    .unwrap_or_else(|| json!({ "type": "object", "additionalProperties": true }));
                    wrap_schema_for_ref(&field_def.ty, sub)
                } else {
                    scalar_or_list_schema(schema, &field_def.ty)
                };
                props.insert(out_key.clone(), field_schema);
                if unconditional && field_def.ty.is_non_null() {
                    required.insert(out_key);
                }
            }
            gql_query::Selection::InlineFragment(inf) => {
                let target_type = match &inf.type_condition {
                    Some(gql_query::TypeCondition::On(t)) => t.as_str(),
                    None => parent_type_name,
                };
                let same_type = target_type == parent_type_name;
                collect_selection_set_props(
                    schema,
                    target_type,
                    &inf.selection_set,
                    fragments,
                    unconditional && same_type,
                    depth + 1,
                    props,
                    required,
                );
            }
            gql_query::Selection::FragmentSpread(fs) => {
                if let Some(frag) = fragments.get(fs.fragment_name.as_str()) {
                    let gql_query::TypeCondition::On(target_type) = &frag.type_condition;
                    let same_type = target_type == parent_type_name;
                    collect_selection_set_props(
                        schema,
                        target_type,
                        &frag.selection_set,
                        fragments,
                        unconditional && same_type,
                        depth + 1,
                        props,
                        required,
                    );
                }
            }
        }
    }
}

fn query_type_to_ref(ty: &gql_query::Type<'_, String>) -> TypeRef {
    match ty {
        gql_query::Type::NamedType(n) => TypeRef::Named(n.clone()),
        gql_query::Type::ListType(i) => TypeRef::List(Box::new(query_type_to_ref(i))),
        gql_query::Type::NonNullType(i) => TypeRef::NonNull(Box::new(query_type_to_ref(i))),
    }
}

fn is_json_scalar(name: &str) -> bool {
    matches!(
        name,
        "JSON" | "JSONObject" | "JSONB" | "jsonb" | "json" | "Map" | "Any"
    )
}

fn json_input_arg_flag(arg: &GqlInputValue, flag_name: &str) -> Node {
    let required = arg.ty.is_non_null() && arg.default_value.is_none();
    let kind = if arg.ty.is_list() {
        "JSON array"
    } else if is_json_scalar(arg.ty.named()) {
        "JSON value"
    } else {
        "JSON object"
    };
    let help = match arg
        .description
        .as_deref()
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        Some(desc) => format!("{desc} ({kind})"),
        None => format!("GraphQL input `{}` ({kind})", arg.ty.named()),
    };
    let mut f = Node::new("flag")
        .arg(format!("--{flag_name} <json>"))
        .prop("help", help);
    if required {
        f = f.prop_bool("required", true);
    }
    f
}

fn input_arg_flag(schema: &Schema, arg: &GqlInputValue, flag_name: &str) -> Node {
    let required = arg.ty.is_non_null() && arg.default_value.is_none();
    let is_list = arg.ty.is_list();
    let base_name = arg.ty.named();

    let placeholder = flag_name.replace('-', "_");
    let ty_annot = match base_name {
        "Int" => Some("int"),
        "Float" => Some("float"),
        "Boolean" => Some("bool"),
        "Time" | "DateTime" | "Timestamp" => Some("datetime"),
        _ => None,
    };
    let mut f = Node::new("flag").arg(format!("--{flag_name} <{placeholder}>"));
    if let Some(t) = ty_annot {
        f = f.ty(t);
    }
    if required {
        f = f.prop_bool("required", true);
    }
    if is_list {
        f = f.prop_bool("var", true);
    }
    if let Some(desc) = arg
        .description
        .as_deref()
        .map(one_line)
        .filter(|s| !s.is_empty())
    {
        f = f.prop("help", desc);
    }
    if let Some(t) = schema.types.get(base_name)
        && t.kind == TypeKind::Enum
        && !t.enum_values.is_empty()
    {
        let mut c = Node::new("choices");
        for v in &t.enum_values {
            c = c.arg(v);
        }
        f.push(c);
    }
    f
}

// ============================================================================
// Smart Selection-Set & Output Schema Planner
// ============================================================================

/// Returns `None` if `ty` resolves to a scalar or enum (no selection set needed).
fn plan_selection(schema: &Schema, ty: &TypeRef) -> Option<SelectionPlan> {
    let named = ty.named();
    let gql_ty = schema.types.get(named)?;
    if matches!(gql_ty.kind, TypeKind::Scalar | TypeKind::Enum) {
        return None;
    }
    if gql_ty.kind == TypeKind::Union {
        let (sel, obj_schema) = polymorphic_selection(schema, gql_ty, &BTreeSet::new(), true);
        let mut root_schema = wrap_schema_for_ref(ty, obj_schema);
        if let Some(m) = root_schema.as_object_mut() {
            set_dialect(m);
        }
        return Some(SelectionPlan {
            default_selection: sel,
            selectable: BTreeMap::new(),
            output_schema: root_schema,
        });
    }

    let field_names: BTreeSet<&str> = gql_ty.fields.iter().map(|f| f.name.as_str()).collect();
    let has_pagination = [
        "hasNextPage",
        "endCursor",
        "pageInfo",
        "totalCount",
        "nextCursor",
    ]
    .iter()
    .any(|m| field_names.contains(m));

    let mut parts = Vec::new();
    let mut selectable = BTreeMap::new();
    let mut props = Map::new();
    let mut required = Vec::new();
    let mut extra_placed_inside_item = false;
    let mut shared_field_names = BTreeSet::new();

    for f in &gql_ty.fields {
        if has_required_args(f) {
            continue;
        }
        let target_name = f.ty.named();
        if schema.is_leaf_type(target_name) {
            parts.push(f.name.clone());
            shared_field_names.insert(f.name.clone());
            props.insert(f.name.clone(), scalar_or_list_schema(schema, &f.ty));
            if f.ty.is_non_null() {
                required.push(Value::String(f.name.clone()));
            }
            continue;
        }

        let Some(child_ty) = schema.types.get(target_name) else {
            continue;
        };
        let is_page_info = f.name == "pageInfo" || target_name == "PageInfo";
        let is_envelope_items = has_pagination && matches!(f.name.as_str(), "items" | "nodes");
        let is_relay_edges = has_pagination && f.name == "edges";

        if is_page_info {
            let (sub_sel, sub_obj_schema) = leaf_selection(schema, child_ty, false);
            parts.push(format!("{} {{ {sub_sel} }}", f.name));
            props.insert(f.name.clone(), wrap_schema_for_ref(&f.ty, sub_obj_schema));
            if f.ty.is_non_null() {
                required.push(Value::String(f.name.clone()));
            }
        } else if is_envelope_items {
            extra_placed_inside_item = true;
            let (mut item_sel, mut item_obj_schema) = leaf_selection(schema, child_ty, true);
            for sub in &child_ty.fields {
                if has_required_args(sub) || schema.is_leaf_type(sub.ty.named()) {
                    continue;
                }
                if let Some(sub_t) = schema.types.get(sub.ty.named()) {
                    let (frag_inner, _) = leaf_selection(schema, sub_t, false);
                    selectable.insert(sub.name.clone(), format!("{} {{ {frag_inner} }}", sub.name));
                }
            }
            if !selectable.is_empty() {
                item_sel = format!("{item_sel} __EXTRA__");
                if let Some(obj) = item_obj_schema.as_object_mut() {
                    obj.insert("additionalProperties".into(), Value::Bool(true));
                }
            }
            parts.push(format!("{} {{ {item_sel} }}", f.name));
            props.insert(f.name.clone(), wrap_schema_for_ref(&f.ty, item_obj_schema));
            if f.ty.is_non_null() {
                required.push(Value::String(f.name.clone()));
            }
        } else if is_relay_edges {
            let mut edge_parts = Vec::new();
            let mut edge_props = Map::new();
            for ef in &child_ty.fields {
                if has_required_args(ef) {
                    continue;
                }
                if schema.is_leaf_type(ef.ty.named()) {
                    edge_parts.push(ef.name.clone());
                    edge_props.insert(ef.name.clone(), scalar_or_list_schema(schema, &ef.ty));
                } else if ef.name == "node"
                    && let Some(node_ty) = schema.types.get(ef.ty.named())
                {
                    extra_placed_inside_item = true;
                    let (mut node_sel, mut node_schema) = leaf_selection(schema, node_ty, true);
                    for sub in &node_ty.fields {
                        if has_required_args(sub) || schema.is_leaf_type(sub.ty.named()) {
                            continue;
                        }
                        if let Some(sub_t) = schema.types.get(sub.ty.named()) {
                            let (frag_inner, _) = leaf_selection(schema, sub_t, false);
                            selectable.insert(
                                sub.name.clone(),
                                format!("{} {{ {frag_inner} }}", sub.name),
                            );
                        }
                    }
                    if !selectable.is_empty() {
                        node_sel = format!("{node_sel} __EXTRA__");
                        if let Some(obj) = node_schema.as_object_mut() {
                            obj.insert("additionalProperties".into(), Value::Bool(true));
                        }
                    }
                    edge_parts.push(format!("node {{ {node_sel} }}"));
                    edge_props.insert("node".into(), wrap_schema_for_ref(&ef.ty, node_schema));
                }
            }
            if !edge_parts.is_empty() {
                parts.push(format!("edges {{ {} }}", edge_parts.join(" ")));
                props.insert(
                    "edges".into(),
                    wrap_schema_for_ref(
                        &f.ty,
                        json!({
                            "type": "object",
                            "properties": edge_props,
                            "additionalProperties": true
                        }),
                    ),
                );
            }
        } else {
            let (frag_inner, _) = leaf_selection(schema, child_ty, false);
            selectable.insert(f.name.clone(), format!("{} {{ {frag_inner} }}", f.name));
        }
    }

    // For Interface types with known implementors, also include `__typename` and inline
    // fragments `... on Concrete { <extra scalar fields> }` so concrete fields are fetched.
    if gql_ty.kind == TypeKind::Interface && !gql_ty.possible_types.is_empty() {
        if !parts.iter().any(|p| p == "__typename") {
            parts.insert(0, "__typename".to_string());
        }
        props.insert(
            "__typename".into(),
            json!({ "type": "string", "enum": gql_ty.possible_types }),
        );
        if !required.iter().any(|v| v.as_str() == Some("__typename")) {
            required.push(Value::String("__typename".into()));
        }
        append_inline_fragments(schema, gql_ty, &shared_field_names, &mut parts, &mut props);
    }

    if parts.is_empty() {
        parts.push("__typename".to_string());
    }
    if !extra_placed_inside_item && !selectable.is_empty() {
        parts.push("__EXTRA__".to_string());
    }

    let mut obj = Map::new();
    obj.insert("type".into(), Value::String("object".into()));
    obj.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        obj.insert("required".into(), Value::Array(required));
    }
    obj.insert("additionalProperties".into(), Value::Bool(true));

    let mut root_schema = wrap_schema_for_ref(ty, Value::Object(obj));
    if let Some(m) = root_schema.as_object_mut() {
        set_dialect(m);
    }

    Some(SelectionPlan {
        default_selection: parts.join(" "),
        selectable,
        output_schema: root_schema,
    })
}

fn polymorphic_selection(
    schema: &Schema,
    ty: &GqlType,
    already_selected: &BTreeSet<String>,
    allow_extra: bool,
) -> (String, Value) {
    let mut parts = vec!["__typename".to_string()];
    let mut props = Map::new();
    if ty.possible_types.is_empty() {
        props.insert("__typename".into(), json!({ "type": "string" }));
    } else {
        props.insert(
            "__typename".into(),
            json!({ "type": "string", "enum": ty.possible_types }),
        );
    }
    append_inline_fragments(schema, ty, already_selected, &mut parts, &mut props);
    let mut obj = Map::new();
    obj.insert("type".into(), Value::String("object".into()));
    obj.insert("properties".into(), Value::Object(props));
    obj.insert("required".into(), json!(["__typename"]));
    if allow_extra || !ty.possible_types.is_empty() {
        obj.insert("additionalProperties".into(), Value::Bool(true));
    }
    (parts.join(" "), Value::Object(obj))
}

fn append_inline_fragments(
    schema: &Schema,
    poly_ty: &GqlType,
    already_selected: &BTreeSet<String>,
    parts: &mut Vec<String>,
    props: &mut Map<String, Value>,
) {
    for member_name in &poly_ty.possible_types {
        let Some(member_ty) = schema.types.get(member_name) else {
            continue;
        };
        let mut member_fields = Vec::new();
        for f in &member_ty.fields {
            if has_required_args(f)
                || already_selected.contains(&f.name)
                || !schema.is_leaf_type(f.ty.named())
            {
                continue;
            }
            member_fields.push(f.name.clone());
            props
                .entry(f.name.clone())
                .or_insert_with(|| make_nullable(scalar_or_list_schema(schema, &f.ty)));
        }
        if !member_fields.is_empty() {
            parts.push(format!(
                "... on {member_name} {{ {} }}",
                member_fields.join(" ")
            ));
        }
    }
}

/// Select all scalar/enum fields on `ty` (plus inline fragments for Union/Interface types).
fn leaf_selection(schema: &Schema, ty: &GqlType, allow_extra: bool) -> (String, Value) {
    if ty.kind == TypeKind::Union {
        return polymorphic_selection(schema, ty, &BTreeSet::new(), allow_extra);
    }
    let mut parts = Vec::new();
    let mut props = Map::new();
    let mut required = Vec::new();
    let mut shared = BTreeSet::new();
    for f in &ty.fields {
        if has_required_args(f) {
            continue;
        }
        if schema.is_leaf_type(f.ty.named()) {
            parts.push(f.name.clone());
            shared.insert(f.name.clone());
            props.insert(f.name.clone(), scalar_or_list_schema(schema, &f.ty));
            if f.ty.is_non_null() {
                required.push(Value::String(f.name.clone()));
            }
        }
    }
    if ty.kind == TypeKind::Interface && !ty.possible_types.is_empty() {
        parts.insert(0, "__typename".to_string());
        props.insert(
            "__typename".into(),
            json!({ "type": "string", "enum": ty.possible_types }),
        );
        required.push(Value::String("__typename".into()));
        append_inline_fragments(schema, ty, &shared, &mut parts, &mut props);
    }
    if parts.is_empty() {
        parts.push("__typename".to_string());
    }
    let mut obj = Map::new();
    obj.insert("type".into(), Value::String("object".into()));
    obj.insert("properties".into(), Value::Object(props));
    if !required.is_empty() {
        obj.insert("required".into(), Value::Array(required));
    }
    if allow_extra || ty.kind == TypeKind::Interface {
        obj.insert("additionalProperties".into(), Value::Bool(true));
    }
    (parts.join(" "), Value::Object(obj))
}

fn has_required_args(field: &GqlField) -> bool {
    field
        .args
        .iter()
        .any(|a| a.ty.is_non_null() && a.default_value.is_none())
}

fn scalar_or_list_schema(schema: &Schema, ty: &TypeRef) -> Value {
    let base = leaf_json_schema(schema, ty.named());
    wrap_schema_for_ref(ty, base)
}

fn wrap_schema_for_ref(ty: &TypeRef, inner_named_schema: Value) -> Value {
    match ty {
        TypeRef::NonNull(inner) => match inner.as_ref() {
            TypeRef::List(elem) => json!({
                "type": "array",
                "items": wrap_schema_for_ref(elem, inner_named_schema),
            }),
            TypeRef::Named(_) | TypeRef::NonNull(_) => inner_named_schema,
        },
        TypeRef::List(elem) => make_nullable(json!({
            "type": "array",
            "items": wrap_schema_for_ref(elem, inner_named_schema),
        })),
        TypeRef::Named(_) => make_nullable(inner_named_schema),
    }
}

fn make_nullable(schema: Value) -> Value {
    if let Some(obj) = schema.as_object() {
        match obj.get("type") {
            Some(Value::String(ty)) if ty != "null" => {
                let mut copy = obj.clone();
                copy.insert("type".into(), json!([ty, "null"]));
                if let Some(Value::Array(values)) = copy.get_mut("enum") {
                    values.push(Value::Null);
                }
                return Value::Object(copy);
            }
            Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => {
                return schema;
            }
            _ => {}
        }
    }
    json!({ "anyOf": [schema, { "type": "null" }] })
}

fn leaf_json_schema(schema: &Schema, name: &str) -> Value {
    if let Some(t) = schema.types.get(name)
        && t.kind == TypeKind::Enum
        && !t.enum_values.is_empty()
    {
        return json!({
            "type": "string",
            "enum": t.enum_values,
        });
    }
    match name {
        "Int" => json!({ "type": "integer" }),
        "Float" => json!({ "type": "number" }),
        "Boolean" => json!({ "type": "boolean" }),
        "Time" | "DateTime" | "Timestamp" => json!({ "type": "string", "format": "date-time" }),
        "String" | "ID" | "UUID" | "URI" | "URL" | "Date" => json!({ "type": "string" }),
        _ => json!({}),
    }
}

fn input_type_json_schema(schema: &Schema, ty: &TypeRef) -> Value {
    let mut defs = Map::new();
    let mut root = input_schema_ref(schema, ty, &mut defs);
    if let Some(obj) = root.as_object_mut() {
        set_dialect(obj);
        obj.insert("$defs".into(), Value::Object(defs));
    }
    root
}

fn input_schema_ref(schema: &Schema, ty: &TypeRef, defs: &mut Map<String, Value>) -> Value {
    let named = ty.named();
    let Some(t) = schema
        .types
        .get(named)
        .filter(|t| t.kind == TypeKind::InputObject)
    else {
        return scalar_or_list_schema(schema, ty);
    };
    if !defs.contains_key(named) {
        // Reserve the name before descending so recursive edges are references too.
        defs.insert(named.into(), Value::Null);
        let mut props = Map::new();
        let mut req = Vec::new();
        for f in &t.input_fields {
            props.insert(f.name.clone(), input_schema_ref(schema, &f.ty, defs));
            if f.ty.is_non_null() && f.default_value.is_none() {
                req.push(Value::String(f.name.clone()));
            }
        }
        let mut obj = json!({"type": "object", "properties": props});
        if !req.is_empty() {
            obj["required"] = Value::Array(req);
        }
        defs.insert(named.into(), obj);
    }
    wrap_schema_for_ref(ty, json!({"$ref": format!("#/$defs/{named}")}))
}

fn pascal_case(s: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in s.chars() {
        if ch == '_' || ch == '-' || ch == ' ' {
            cap = true;
        } else if cap {
            out.push(ch.to_ascii_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_inputs_share_definitions_and_keep_list_nullability() {
        let out = transform_sdl(
            "input A { x: B! y: B! } input B { back: [A!] } type Query { search(where: A!): Int }",
            &Options::default(),
        )
        .unwrap();
        let root = &out.schemas["schemas/search.input.schema.json"];
        assert_eq!(root["$defs"].as_object().unwrap().len(), 2);
        let a = &root["$defs"]["A"];
        assert_eq!(a["properties"]["x"]["$ref"], "#/$defs/B");
        assert_eq!(a["properties"]["x"], a["properties"]["y"]);
        let back = &root["$defs"]["B"]["properties"]["back"];
        assert_eq!(back["items"]["$ref"], "#/$defs/A");
        assert_eq!(back["type"], json!(["array", "null"]));
        assert!(a.get("$schema").is_none());
    }

    #[test]
    fn custom_scalars_accept_native_values_and_json_arguments_are_decoded() {
        let out = transform_sdl("scalar JSONObject scalar BigInt scalar jsonb input Patch { size: BigInt meta: JSONObject! } type Query { item(input: Patch!, data: jsonb, count: BigInt): JSONObject! }", &Options::default()).unwrap();
        let body =
            nushell_schema::validate::Schema::new(&out.schemas["schemas/item.input.schema.json"])
                .unwrap();
        assert!(body.is_valid(&json!({"size":5,"meta":{"a":1}})));
        assert!(out.graphql.contains(r#"var "data" flag="data" json=#true"#));
        assert!(out.spec.contains(r#"flag "--count <count>""#));
        assert!(
            out.schemas["schemas/item.schema.json"]
                .get("type")
                .is_none()
        );
    }

    #[test]
    fn only_nullable_enum_fields_accept_null() {
        let out = transform_sdl("enum State { OPEN CLOSED } type Item { id: ID! state: State required: State! } type Query { item: Item! }", &Options::default()).unwrap();
        let schema =
            nushell_schema::validate::Schema::new(&out.schemas["schemas/item.schema.json"])
                .unwrap();
        assert!(schema.is_valid(&json!({"id":"1","state":null,"required":"OPEN"})));
        assert!(!schema.is_valid(&json!({"id":"1","state":null,"required":null})));
        assert!(!schema.is_valid(&json!({"id":"1","state":"BAD","required":"OPEN"})));
    }

    #[test]
    fn reports_introspection_errors_when_there_is_no_schema() {
        let value = json!({"data":null, "errors":[{"message":"introspection disabled"},{"message":"access denied"}]});
        let err = transform_introspection(&value, &Options::default())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("introspection disabled\naccess denied"),
            "{err}"
        );
    }

    const SAMPLE_SDL: &str = r#"
        scalar Time

        enum Severity {
            INFO
            ERROR
        }

        type Span {
            spanId: ID!
            name: String!
            durationMs: Float!
        }

        type Trace {
            traceId: ID!
            serviceName: String!
            hasError: Boolean!
            spans: [Span!]!
        }

        type TraceConnection {
            items: [Trace!]!
            hasNextPage: Boolean!
            endCursor: String
        }

        type Query {
            traces(limit: Int, from: Time, severity: Severity, active: Boolean = true, archived: Boolean! = true): TraceConnection!
            trace(traceId: ID!): Trace
        }

        type Mutation {
            clearSignals: Boolean!
        }
    "#;

    #[test]
    fn auto_generates_valid_usage_spec_and_graphql_mapping_from_sdl() {
        let out = transform_sdl(
            SAMPLE_SDL,
            &Options {
                name: Some("otelop-api".into()),
                endpoint: Some("http://127.0.0.1:4319/graphql".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let dir = std::env::temp_dir().join(format!("graphql-usage-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("otelop-api.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(parsed.cmd.subcommands.contains_key("traces"));
        assert!(out.spec.contains(r#"flag (bool)"--active <active>""#));
        assert!(
            out.graphql
                .contains("$active: Boolean, $archived: Boolean! = true"),
            "{}",
            out.graphql
        );
        assert!(parsed.cmd.subcommands.contains_key("trace"));
        assert!(parsed.cmd.subcommands.contains_key("clear-signals"));
        assert!(parsed.cmd.subcommands.contains_key("query"));
        let raw = out
            .spec
            .lines()
            .find(|line| line.starts_with(r#"cmd "query""#))
            .unwrap();
        assert!(raw.contains(r#"effect="write""#));
        let overlay = out.overlay.as_deref().unwrap();
        assert!(overlay.contains("cmd \"query\" {\n    nusage-effect \"mutate\""));
        assert!(overlay.contains("cmd \"traces\" {\n    nusage-effect \"observe\""));

        assert!(out.graphql.contains(
            "default_selection \"items { traceId serviceName hasError __EXTRA__ } hasNextPage endCursor\""
        ));
        assert!(
            out.graphql
                .contains("select \"spans\" \"spans { spanId name durationMs }\"")
        );
        assert!(out.schemas.contains_key("schemas/traces.schema.json"));
    }

    #[test]
    fn handles_unions_interfaces_sdl_extensions_multi_input_objects_custom_ops_and_overlays() {
        let sdl = r#"
            interface Node {
                id: ID!
            }

            type Book implements Node {
                id: ID!
                title: String!
            }

            type Author implements Node {
                id: ID!
                name: String!
            }

            union SearchHit = Book | Author

            input FilterInput {
                text: String!
            }

            input PageInput {
                limit: Int
            }

            type Query {
                node(id: ID!): Node
            }

            extend type Query {
                search(filter: FilterInput!, page: PageInput): [SearchHit!]!
            }

            extend type Mutation {
                reindex: Boolean!
            }
        "#;

        let op_doc = r#"
            fragment BookFields on Book {
                title
            }
            query FindNode($id: ID!) {
                found: node(id: $id) {
                    id
                    ...BookFields
                    ... on Author {
                        name
                    }
                }
            }
            mutation RunReindex {
                reindex
            }
        "#;

        let out = transform_sdl(
            sdl,
            &Options {
                name: Some("library".into()),
                endpoint: Some("https://api.example.com/graphql".into()),
                auths: vec!["bearer".into()],
                operations: vec![op_doc.into()],
                only_operations: false,
                ..Default::default()
            },
        )
        .unwrap();

        // Union emits inline fragments `... on Book { ... } ... on Author { ... }`.
        assert!(
            out.graphql.contains("... on Book { id title }"),
            "{}",
            out.graphql
        );
        assert!(
            out.graphql.contains("... on Author { id name }"),
            "{}",
            out.graphql
        );
        // Interface emits shared fields + concrete-only inline fragments.
        assert!(
            out.graphql.contains("... on Book { title }"),
            "{}",
            out.graphql
        );
        assert!(
            out.graphql.contains("... on Author { name }"),
            "{}",
            out.graphql
        );
        // `extend type Query` and `extend type Mutation` both generated commands.
        assert!(out.spec.contains(r#"cmd "search""#), "{}", out.spec);
        assert!(out.spec.contains(r#"cmd "reindex""#), "{}", out.spec);
        // Second InputObject (`page: PageInput`) becomes JSON-parsed flag (`json=#true`).
        assert!(
            out.graphql
                .contains(r#"body_var "filter" schema="schemas/search.input.schema.json""#),
            "{}",
            out.graphql
        );
        assert!(
            out.graphql.contains(r#"var "page" flag="page" json=#true"#),
            "{}",
            out.graphql
        );
        assert!(out.spec.contains("--page <json>"), "{}", out.spec);
        // Multi-operation document emits `operation_name` AND output schemas.
        assert!(
            out.graphql.contains(r#"operation_name="FindNode""#),
            "{}",
            out.graphql
        );
        assert!(
            out.graphql.contains(r#"operation_name="RunReindex""#),
            "{}",
            out.graphql
        );
        let find_schema = &out.schemas["schemas/find-node.schema.json"];
        assert!(
            find_schema["properties"]["found"].is_object(),
            "{find_schema}"
        );
        assert!(
            find_schema["properties"]["found"]["properties"]["title"].is_object()
                || find_schema["properties"]["found"]["anyOf"][0]["properties"]["title"]
                    .is_object(),
            "{find_schema}"
        );
        assert!(out.schemas.contains_key("schemas/run-reindex.schema.json"));
        // Overlay emits `nusage-require` from `--auth` and `nusage-effect` per command.
        let overlay = out.overlay.as_deref().unwrap();
        assert!(
            overlay.contains(
                r#"nusage-require "credential:library" env="LIBRARY_TOKEN" secret=#true"#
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
        let dir =
            std::env::temp_dir().join(format!("graphql-usage-ext-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("schemas")).unwrap();
        let spec_path = dir.join("library.usage.kdl");
        std::fs::write(&spec_path, &out.spec).unwrap();
        for (rel, schema) in &out.schemas {
            std::fs::write(dir.join(rel), serde_json::to_string_pretty(schema).unwrap()).unwrap();
        }
        let parsed = usage::Spec::parse_file(&spec_path).expect("valid usage KDL");
        assert!(parsed.cmd.subcommands.contains_key("search"));
        assert!(parsed.cmd.subcommands.contains_key("find-node"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
