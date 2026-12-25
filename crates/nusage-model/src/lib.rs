//! The Nushell-facing view of an assembled usage spec.
//!
//! Every lossy decision between usage's vocabulary and a Nushell signature is made here, once, in [`model`].
//! The result is plain data a target turns into a module; it names no Nushell syntax and performs no I/O.
//! It serializes, so a tool can show what a target is handed: `nus model` prints it.

mod binding;
mod build;
mod dispatch;
mod json;
pub use dispatch::{Declaration, HandlerView, usage_type};

pub use build::{
    Identifier, disambiguate_var, flag_variable, identifier, invocation_output, model,
    model_with_context, model_with_handlers, nu_conversion, nu_shape, nu_type, task_model,
    value_from_text,
};
pub use json::{MODEL_REPORT_SCHEMA_VERSION, json_schema};
pub use nu_protocol::Value;
pub use nusage_spec::http::{Auth, Location};
pub use nusage_spec::protocol::{
    GrpcStreaming, McpOpKind, McpTransport, ParamStructure, RpcFraming, RpcTransport,
};
pub use nusage_spec::{
    CommandPath, Diagnostic, EffectKind, EffectSpec, ErrorChannel, ErrorMatcher, RequirementSpec,
};
pub use nushell_schema::{Conversion, Fill, NuType, Shape, Step};

use nu_protocol::Type;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Every command of a script, tree or spec, in the order a module should define them: each command before its subcommands, and among siblings the completion providers first, so a parameter's completer is defined before the parameter that names it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CommandTree {
    /// Facts still needed to complete this view of the declarations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<nusage_spec::Dependency>,
    pub bin: String,
    pub commands: Vec<Command>,
    /// The service the commands call, when the spec has an HTTP mapping: then every command's execution is a [`Execution::Request`], or [`Execution::Service`] for the root.
    pub service: Option<Service>,
    /// A non-HTTP protocol service (GraphQL, OpenRPC/JSON-RPC/ACP, MCP, gRPC/Protobuf).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolService>,
}

/// Service-level connection metadata for non-HTTP protocol mappings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProtocolService {
    Graphql {
        endpoint: Option<String>,
        auths: Vec<Auth>,
    },
    Rpc {
        transport: RpcTransport,
        endpoint: Option<String>,
        command: Option<String>,
        args: Vec<String>,
        framing: RpcFraming,
        omit_jsonrpc: bool,
        auths: Vec<Auth>,
    },
    Mcp {
        transport: McpTransport,
        endpoint: Option<String>,
        command: Option<String>,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        auths: Vec<Auth>,
    },
    Grpc {
        endpoint: Option<String>,
        descriptor: Option<String>,
        reflection: bool,
        auths: Vec<Auth>,
    },
}

/// A resolved parameter binding: wire name + Nushell variable name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedParam {
    pub wire: String,
    pub var: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub json: bool,
}

/// A resolved `$in` pipeline body binding.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ResolvedBody {
    pub wire: Option<String>,
    pub ty: Option<NuType>,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

/// Resolved GraphQL command execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GraphqlCall {
    pub operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_name: Option<String>,
    pub field: Option<String>,
    pub document: Option<String>,
    pub default_selection: Option<String>,
    pub selections: BTreeMap<String, String>,
    pub select_var: Option<String>,
    pub fields_var: Option<String>,
    pub raw: bool,
    pub query_var: Option<String>,
    pub variables_var: Option<String>,
    pub vars: Vec<ResolvedParam>,
    pub body_var: Option<ResolvedBody>,
}

/// Resolved JSON-RPC 2.0 / OpenRPC / ACP command execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RpcCall {
    pub method: String,
    pub param_structure: ParamStructure,
    pub notification: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub event: bool,
    pub params: Vec<ResolvedParam>,
    pub body: Option<ResolvedBody>,
}

/// Resolved MCP command execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct McpCall {
    pub kind: McpOpKind,
    pub target: Option<String>,
    pub uri_var: Option<String>,
    pub args: Vec<ResolvedParam>,
    pub body: Option<ResolvedBody>,
}

/// Resolved gRPC / Protobuf command execution.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GrpcCall {
    pub service: String,
    pub method: String,
    pub request: String,
    pub response: String,
    pub streaming: GrpcStreaming,
    pub fields: Vec<ResolvedParam>,
    pub body: Option<ResolvedBody>,
}

/// An HTTP service: where it is, and how it authenticates a call.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Service {
    /// The base URL the requests' paths follow, when the mapping names one; the wrapper lets the environment say otherwise either way.
    pub base: Option<String>,
    /// What every call carries, in the mapping's order.
    pub auths: Vec<Auth>,
}

/// What a command's call sends, with the spec's parameters resolved to the wrapper's: a request of the tree's [`Service`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Request {
    /// The method, lower case.
    pub method: String,
    /// The path after the base, each path parameter as `{name}`.
    pub path: String,
    /// The login for this command, or the service's when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub auths: Vec<Auth>,
    /// The parameters on the wire, in the mapping's order.
    pub params: Vec<Wire>,
    pub body: Option<Body>,
}

impl Request {
    /// The schemes sent together on this request.
    pub fn auths<'a>(&'a self, service: &'a Service) -> &'a [Auth] {
        if self.auths.is_empty() {
            &service.auths
        } else {
            &self.auths
        }
    }
}

/// A parameter on the wire and the variable that carries it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Wire {
    pub location: Location,
    /// The name on the wire.
    pub name: String,
    /// The wrapper's variable, as [`Param::var`] names it.
    pub var: String,
}

/// The request body, which the wrapper takes as its input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Body {
    /// The media type it is sent as.
    pub media: String,
    /// The input type its schema declares, the record of the properties the schema requires (a caller passes what it has, and Nushell holds a record to the fields its type names), or `None` without a schema.
    pub ty: Option<NuType>,
    /// The JSON Schema itself, as text, which says more than the type: the optional properties and the allowed values.
    /// The reports have the type alone.
    #[serde(skip)]
    pub schema: Option<String>,
    /// Whether the call must send one; otherwise the input may be nothing.
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Command {
    pub path: CommandPath,
    /// Usage's command-wide rules, including relationships across parameters.
    pub usage: CommandUsage,
    /// usage `about`: the description.
    pub about: Option<String>,
    /// usage `long_about`: the extra description.
    pub about_long: Option<String>,
    /// Positional parameters, in declaration order.
    pub positionals: Vec<Param>,
    /// Flags: inherited globals outermost first, then the command's own, in declaration order.
    pub flags: Vec<Param>,
    /// The output type: for a script, the type derived from its default `output` schema or annotation; for a binary, what its structured output decodes to, `string` for a text command.
    pub output: Option<NuType>,
    /// A command's structured output contract (schema, framing, selector, decoder, derived type); present for binaries/services with a structured output and for scripts declaring a schema-backed `output`.
    pub structured: Option<Structured>,
    /// usage `clause`: the name of the command's repeatable group of flags and positionals, whose members are the parameters marked [`Param::clause`].
    pub clause: Option<String>,
    /// Header nodes carried verbatim, in header order.
    pub attributes: Vec<String>,
    pub execution: Execution,
    /// Static effect & authority metadata declared via `nusage-effect` or derived from `.http.kdl`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectSpec>,
    /// Declared capability requirements (`nusage-require`), distinct from `effect`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<RequirementSpec>,
    /// Declared typed stdin / pipeline-input contract (`nusage-input`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<StructuredInput>,
    /// Declared expected failure variants (`nusage-error`).
    /// Empty when the command returns bare `output`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ErrorVariant>,
    /// Whether another command names this one as a completion provider.
    pub is_provider: bool,
}

impl Command {
    /// Hidden commands still participate in Usage dispatch and checking.
    pub fn exported(&self) -> bool {
        !self.usage.hidden && !matches!(self.execution, Execution::Group)
    }

    /// Whether this command declares any expected error variants (`Result` return contract).
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Whether this command's success output or any declared error variant carries a JSON Schema.
    pub fn has_schema(&self) -> bool {
        self.structured.as_ref().is_some_and(|s| s.schema.is_some())
            || self
                .errors
                .iter()
                .any(|e| e.structured.as_ref().is_some_and(|s| s.schema.is_some()))
    }

    /// Whether this command's declared `nusage-input` carries a JSON Schema.
    pub fn has_input_schema(&self) -> bool {
        self.input.as_ref().is_some_and(|i| i.schema.is_some())
    }

    /// Effective Nushell pipeline input type of this command:
    ///
    /// - When `self.input` is `None`: `nothing` (no declared pipeline input).
    /// - When `required == true`: `input.ty`.
    /// - When `required == false`: `oneof<input.ty, nothing>` (unless already nullable/`any`).
    pub fn input_type(&self) -> NuType {
        let Some(input) = &self.input else {
            return NuType("nothing".into());
        };
        if input.required
            || matches!(input.ty.as_str(), "any" | "nothing")
            || (input.ty.as_str().starts_with("oneof<") && input.ty.as_str().contains("nothing"))
        {
            input.ty.clone()
        } else {
            NuType(format!("oneof<{}, nothing>", input.ty.as_str()))
        }
    }

    /// Effective Nushell return type of this command:
    ///
    /// - When `self.errors.is_empty()`: unchanged `self.output`.
    /// - When `!self.errors.is_empty()`: `oneof<record<_tag: string, value: <Ok>>, record<_tag: string, error: <ErrUnion>>>` where `<ErrUnion>` is a single `record<_tag: string, data: <P>>` when all variants share one payload shape, or `oneof<record<_tag: string, data: <P1>>, ...>` when distinct shapes exist.
    pub fn result_type(&self) -> Option<NuType> {
        if self.errors.is_empty() {
            return self.output.clone();
        }
        let ok_ty = match &self.output {
            Some(ty) => ty.as_str(),
            None if self.execution.script().is_some() || self.structured.is_some() => "any",
            None => "string",
        };
        let mut err_members: Vec<String> = Vec::new();
        for variant in &self.errors {
            let member = format!(
                "record<_tag: string, data: {}>",
                variant.payload_type.as_str()
            );
            if !err_members.contains(&member) {
                err_members.push(member);
            }
        }
        let err_union = if err_members.len() == 1 {
            err_members.remove(0)
        } else {
            format!("oneof<{}>", err_members.join(", "))
        };
        Some(NuType(format!(
            "oneof<record<_tag: string, value: {ok_ty}>, record<_tag: string, error: {err_union}>>"
        )))
    }
}

/// How a binary wrapper encodes a typed pipeline value onto standard input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoder {
    /// `to <format>` (with compact JSON / JSONL when `lines` is true).
    To { format: String, lines: bool },
    /// Custom Nushell pipeline from `nusage-encode "..."`.
    Pipeline(String),
    /// Plain string / raw text (`into string`).
    Raw,
}

/// Target parameter replaced by stdin when pipeline input is supplied (`replaces="arg:file"`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct InputReplacement {
    /// Original spec reference (`"arg:file"` or `"flag:--input"`).
    pub spec_ref: String,
    /// Nushell variable name of the replaced positional or flag.
    pub var: String,
}

/// Lowered typed pipeline-input contract (`nusage-input`) attached to a [`Command`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StructuredInput {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Resolved JSON Schema text, when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Conversions for one validated JSON document, before JSONL framing.
    #[serde(skip)]
    pub shape: Option<Shape>,
    pub framing: Framing,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub encoder: Encoder,
    /// Nushell type of a present pipeline input value.
    pub ty: NuType,
    /// Whether pipeline input must be supplied (false allows absent / `nothing`).
    pub required: bool,
    /// Extra argv words passed to a binary when stdin is supplied (e.g. `["-"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
    /// Optional parameter replaced by stdin when piped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<InputReplacement>,
}

impl StructuredInput {
    /// Canonical single-line `@usage` attribute spelling for generated Nu definitions.
    pub fn attr_text(&self) -> String {
        let mut out = format!("{} {:?}", nusage_spec::INPUT_NODE, self.name);
        let framing = match self.framing {
            Framing::Text => "text",
            Framing::Json => "json",
            Framing::Jsonl => "jsonl",
        };
        out.push_str(&format!(" framing={framing:?}"));
        if let Some(mt) = &self.media_type {
            out.push_str(&format!(" media_type={mt:?}"));
        }
        if self.required {
            out.push_str(" required=#true");
        }
        if !self.via.is_empty() {
            out.push_str(&format!(" via={:?}", self.via.join(" ")));
        }
        if let Some(rep) = &self.replaces {
            out.push_str(&format!(" replaces={:?}", rep.spec_ref));
        }
        out
    }
}

/// A declared expected failure variant (`nusage-error`) lowered onto a command.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ErrorVariant {
    /// Discriminator tag in `{ _tag: "Err", error: { _tag: "<tag>", data: <payload> } }`.
    pub tag: String,
    /// Optional documentation from `help="..."`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Wire matcher mapping a process/transport failure to this variant (`None` for scripts and Mise tasks, which name the error in what they print).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<ErrorMatcher>,
    /// Structured decoding contract when the payload is decoded (JSON/media-type/pipeline).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<StructuredError>,
    /// Nushell type of the `data` field in `{ _tag: "<tag>", data: ... }`.
    pub payload_type: NuType,
}

impl ErrorVariant {
    /// Canonical single-line `@usage` attribute spelling for generated Nu definitions.
    pub fn attr_text(&self) -> String {
        let mut out = format!("{} {:?}", nusage_spec::ERROR_NODE, self.tag);
        match &self.matcher {
            Some(ErrorMatcher::ExitCode { code, channel }) => {
                out.push_str(&format!(" code={code} channel=\"{}\"", channel.as_str()));
            }
            Some(ErrorMatcher::HttpStatus { status }) => {
                out.push_str(&format!(" status={status}"));
            }
            Some(ErrorMatcher::HttpStatusClass { class }) => {
                out.push_str(&format!(" status=\"{class}XX\""));
            }
            Some(ErrorMatcher::HttpDefault) => {
                out.push_str(" status=\"default\"");
            }
            Some(ErrorMatcher::RpcCode { code }) => {
                out.push_str(&format!(" rpc_code={code}"));
            }
            Some(ErrorMatcher::GrpcStatus { status }) => {
                out.push_str(&format!(" grpc_status={status:?}"));
            }
            Some(ErrorMatcher::GraphqlCode { code }) => {
                out.push_str(&format!(" graphql_code={code:?}"));
            }
            Some(ErrorMatcher::McpToolError) => {
                out.push_str(" mcp_error=#true");
            }
            None => {}
        }
        if let Some(s) = &self.structured {
            let framing = match s.framing {
                Framing::Text => "text",
                Framing::Json => "json",
                Framing::Jsonl => "jsonl",
            };
            out.push_str(&format!(" framing={framing:?}"));
        }
        out
    }
}

/// Structured decoding & validation contract for an [`ErrorVariant`] payload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StructuredError {
    /// Draft 2020-12 JSON Schema text, when declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub framing: Framing,
    pub decoder: Decoder,
    /// Optional properties filled with `null` so record reads never fail on missing optional keys.
    pub fills: Vec<Fill>,
    /// Post-decode conversions (datetimes, durations, filesizes, binary).
    pub conversions: Vec<Conversion>,
}

/// What runs when the command is called.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    /// `run` this script with `$usage` and `$in`.
    Script(PathBuf),
    /// Call a specific exported Nu definition with the bound record and pipeline input.
    Handler { script: PathBuf, name: String },
    /// A namespace whose usage requires selecting a subcommand.
    Group,
    /// The binary named by the spec, from `PATH`.
    External,
    /// A request of the tree's [`Service`], whose response is the command's output.
    Request(Request),
    /// A GraphQL operation of the tree's protocol service.
    Graphql(GraphqlCall),
    /// A JSON-RPC 2.0 / OpenRPC / ACP call of the tree's protocol service.
    Rpc(RpcCall),
    /// An MCP call of the tree's protocol service.
    Mcp(McpCall),
    /// A gRPC / Protobuf call of the tree's protocol service.
    Grpc(GrpcCall),
    /// The service itself, as the root (or namespace group) of a spec with a protocol mapping: nothing is called, and the wrapper says where the service is.
    Service,
}

impl Execution {
    pub fn script(&self) -> Option<&std::path::Path> {
        match self {
            Self::Script(path) | Self::Handler { script: path, .. } => Some(path),
            _ => None,
        }
    }

    pub fn handler(&self) -> Option<&str> {
        match self {
            Self::Handler { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// The one output a binary command's wrapper asks for and decodes, as a Nushell command returns data and the binary itself, `^tool`, returns text: among the outputs that have a decoder, the default one, else the first `json` one a selector can ask for, else the first that can be asked for.
/// The selector flags are the wrapper's, not the caller's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Structured {
    pub name: String,
    /// The JSON Schema the output declares, as text, when it declares one rather than an annotation: what the raw output is held to when the module's decoding fails.
    pub schema: Option<String>,
    /// The words that ask for it, right after the command's: `--json`, or `--format json`; none when it is the default.
    pub args: Vec<String>,
    pub framing: Framing,
    /// What turns the output's text into a value, before the conversions.
    pub decoder: Decoder,
    /// The type, from the output's JSON Schema or its annotation, when it has one.
    pub ty: Option<NuType>,
    /// Properties the schema does not require: a record JSON leaves one out of gets it as `null`, so the field is there to read, typed `oneof<T, nothing>`.
    pub fills: Vec<Fill>,
    /// What JSON cannot carry and the schema or annotation declares: each is converted after decoding, in this order.
    pub conversions: Vec<Conversion>,
}

/// One flag condition from `nusage-args` matching a bound `$usage.flags.<flag_key>` value.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectorCondition {
    /// Key in `$usage.flags` (matching [`Param::key`]).
    pub flag_key: String,
    /// Expected bound Nushell value of `$usage.flags.<flag_key>`.
    pub expected: Value,
    /// Whether `expected` differs from the flag's own declared default value.
    pub non_default: bool,
}

/// Resolved contract for one declared `output` alternative on a command.
/// Shared by static checking, in-process calls, generated modules, and process-boundary serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputContract {
    pub name: String,
    pub ty: Option<NuType>,
    pub schema: Option<String>,
    pub framing: Framing,
    pub decoder: Option<Decoder>,
    pub default: bool,
    pub select: Option<String>,
    /// Flag conditions lowered from `nusage-args`, matching `Command::selected_output`.
    pub selector: Vec<SelectorCondition>,
    pub fills: Vec<Fill>,
    pub conversions: Vec<Conversion>,
}

impl OutputContract {
    /// Machine-readable wire format `(format, objects)` when this output has a standard `from`/`to` codec.
    /// Custom `nusage-decode` pipelines and display/untyped outputs return `None`.
    pub fn wire_format(&self) -> Option<(&str, bool)> {
        match &self.decoder {
            Some(Decoder::From { format, objects }) => Some((format.as_str(), *objects)),
            _ => None,
        }
    }

    /// Whether `null` (`nothing`) satisfies this output's declared type.
    pub fn is_nullable(&self) -> bool {
        let Some(ty) = &self.ty else {
            return true;
        };
        match nu_type(ty) {
            Ok(Type::Any | Type::Nothing) => true,
            Ok(Type::OneOf(members)) => members
                .iter()
                .any(|m| matches!(m, Type::Any | Type::Nothing)),
            _ => false,
        }
    }

    /// Whether a bare Nushell `string` value is itself a valid value of this output's declared type.
    /// When false and [`Self::wire_format`] is `Some`, a returned `string` is validated as pre-encoded wire text.
    pub fn accepts_string(&self) -> bool {
        let Some(ty) = &self.ty else {
            return true;
        };
        match nu_type(ty) {
            Ok(Type::Any | Type::String | Type::Glob) => true,
            Ok(Type::OneOf(members)) => members
                .iter()
                .any(|m| matches!(m, Type::Any | Type::String | Type::Glob)),
            _ => false,
        }
    }
}

/// usage's `framing`: the stream contract of an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Framing {
    /// One document, read to its end; usage's default.
    Text,
    /// One JSON document.
    Json,
    /// One JSON document per line.
    Jsonl,
}

/// How a wrapper decodes an output.
/// An output has a decoder when its `media_type` names a format Nushell reads, when its framing is `json` or `jsonl`, or when its declaration carries a `nusage-decode` node; an output with none is text, which the wrapper returns as it is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decoder {
    /// `from <format>`: Nushell's reader for the media type, `json` for the JSON framings when no media type says otherwise, with `--objects` for one document per line.
    From { format: String, objects: bool },
    /// The pipeline the output's `nusage-decode` node states, as written: what no reader covers, such as `lines | parse "{name} {size}"` or an external converter followed by `from json`.
    Pipeline(String),
}

impl Decoder {
    /// Whether this is `from json`, the one reader a JSON Schema describes the input of.
    pub fn is_json(&self) -> bool {
        matches!(self, Decoder::From { format, .. } if format == "json")
    }
}

/// Nushell's `from` reader for an IANA media type, when it has one: `text/csv` reads with `from csv`.
/// Parameters after `;` and case are ignored; JSON Lines types read as `json`, which the framing then takes line by line.
/// Not `application/json-seq`: RFC 7464 puts a record separator before each document, which `from json --objects` does not read.
pub fn reader_for(media_type: &str) -> Option<&'static str> {
    let essence = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    Some(match essence.as_str() {
        "application/json"
        | "application/jsonl"
        | "application/x-ndjson"
        | "application/jsonlines"
        | "application/x-jsonlines" => "json",
        "text/csv" => "csv",
        "text/tab-separated-values" | "text/tsv" => "tsv",
        "application/yaml" | "application/x-yaml" | "text/yaml" | "text/x-yaml" => "yaml",
        "application/toml" | "text/toml" => "toml",
        "application/xml" | "text/xml" => "xml",
        "application/nuon" | "text/nuon" => "nuon",
        _ => return None,
    })
}

/// Whether Nushell's reader for `format` keeps every value as text unless it is asked to `--infer` types.
/// A decoder asks: the types an output declares include numbers and booleans, which the text cannot mark.
pub fn reader_infers(format: &str) -> bool {
    matches!(format, "csv" | "tsv")
}

/// Whether an IANA media type denotes line-delimited JSON objects.
pub fn is_jsonl_media_type(media_type: &str) -> bool {
    let essence = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "application/jsonl"
            | "application/x-ndjson"
            | "application/jsonlines"
            | "application/x-jsonlines"
    )
}

/// Nushell's `from` reader for a well-known bare output format name when no `media_type` is given.
/// Returns `(format, objects)` where `objects` is `true` for line-delimited JSON (`jsonl`/`ndjson`).
/// Display and generic names (`text`, `human`, `nu`, `result`, `table`, `plain`, etc.) return `None`.
pub fn reader_for_name(name: &str) -> Option<(&'static str, bool)> {
    match name.trim().to_ascii_lowercase().as_str() {
        "nuon" => Some(("nuon", false)),
        "json" => Some(("json", false)),
        "jsonl" | "ndjson" => Some(("json", true)),
        "yaml" | "yml" => Some(("yaml", false)),
        "toml" => Some(("toml", false)),
        "csv" => Some(("csv", false)),
        "tsv" => Some(("tsv", false)),
        "xml" => Some(("xml", false)),
        _ => None,
    }
}

/// A task-backed semantic type named in a KDL type annotation, such as `(env:bin)` or `(forge:issue)`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TaskType {
    /// The mise task name, e.g. `env:bin`, `fs:file`, `forge:issue`.
    pub task: String,
    /// Provider selected by the host. A lookup is distinct from optional search.
    pub module: PathBuf,
    /// Exact resolver, either the trusted lookup export or a legacy parse converter.
    pub lookup: &'static str,
    pub output: String,
    /// Optional result type of the provider's search export.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,

    /// First argument to a shared provider's exact resolver and search exports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind_arg: Option<String>,
}

/// Parameters accepted before a subcommand can still satisfy its constraints.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AncestorUsage {
    pub path: CommandPath,
    pub flags: Vec<usage::SpecFlag>,
    pub args: Vec<usage::SpecArg>,
}

/// Output details from the declaration that are absent from Usage's wire spec.
#[derive(Debug, Clone, Default)]
pub struct OutputHints {
    pub ty: Option<NuType>,
    pub decoder: Option<Decoder>,
    pub args: Option<Vec<String>>,
    /// Effective flags in `nusage-args`, bound once by Usage without fallbacks.
    pub(crate) selector: Vec<(std::sync::Arc<usage::SpecFlag>, usage::parse::ParseValue)>,
}

/// Rules that apply to the whole command, including groups from its ancestors.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CommandUsage {
    /// The other words that select this command after its parent, visible and hidden, in declaration order.
    /// A word that selects another command, by its name or an earlier alias, is not one of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Effective output choices, including the selector used for a public call.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<usage::SpecOutput>,
    /// Retain the declaring header's annotations for every output alternative.
    #[serde(skip)]
    pub output_hints: BTreeMap<String, OutputHints>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub select: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    pub groups: Vec<usage::SpecGroup>,
    /// Hidden declarations remain valid relationship targets outside the Nu signature.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden_flags: Vec<usage::SpecFlag>,
    /// Parent-only flags and positionals in command order, with their original scope.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<AncestorUsage>,
    pub clause: Option<usage::SpecClause>,
    pub available_if: Vec<String>,
    pub unknown_flags: Option<usage::UnknownFlags>,
    pub subcommand_required: bool,
    pub arg_required_else_help: bool,
    pub args_override_self: bool,
    pub subcommand_negates_reqs: bool,
    pub args_conflicts_with_subcommands: bool,
    pub subcommand_precedence_over_arg: bool,
    pub allow_missing_positional: bool,
    pub dont_delimit_trailing_values: bool,
    pub external_subcommand: bool,
    pub restart_token: Option<String>,
}

/// The effective Usage declaration, before lowering to a Nu signature.
/// A flag's own cardinality and its value's cardinality are independent.
#[derive(Debug, Clone)]
pub enum ParamUsage {
    Arg(Box<usage::SpecArg>),
    Flag(std::sync::Arc<usage::SpecFlag>),
}

impl serde::Serialize for ParamUsage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        // Usage omits false flag requiredness and true choice strictness.
        // Make both explicit so consumers need no knowledge of those defaults.
        let (mut value, arg) = match self {
            Self::Arg(arg) => (
                serde_json::to_value(arg).map_err(S::Error::custom)?,
                Some(&**arg),
            ),
            Self::Flag(flag) => {
                let mut value = serde_json::to_value(&**flag).map_err(S::Error::custom)?;
                value["required"] = flag.required.into();
                (value, flag.arg.as_ref())
            }
        };
        if let Some(choices) = arg.and_then(|arg| arg.choices.as_ref()) {
            let arg = match self {
                Self::Arg(_) => &mut value,
                Self::Flag(_) => &mut value["arg"],
            };
            arg["choices"]["strict"] = choices.strict.into();
        }
        value.serialize(serializer)
    }
}

// Usage compares arguments and flags by name and does not implement equality
// for groups. Model equality includes all the rules a consumer sees.
impl PartialEq for ParamUsage {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_value(self).ok() == serde_json::to_value(other).ok()
    }
}

impl PartialEq for CommandUsage {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_value(self).ok() == serde_json::to_value(other).ok()
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Param {
    /// Absent for the synthetic forwarding tail of a dynamic mount.
    pub usage: Option<ParamUsage>,
    /// The name usage gave it: `target`, `dry-run`.
    pub usage_name: String,
    /// The key in `$usage`: the usage name in `snake_case`, `dry_run`.
    pub key: String,
    /// The Nushell variable: the key, with a trailing `_` when Nushell reserves the name for itself (`env_` for `--env`), since no parameter can be called `env`.
    pub var: String,
    pub kind: ParamKind,
    /// Where this positional starts forwarding words to another command.
    pub double_dash: usage::SpecDoubleDashChoices,
    /// The binary accepts this flag's value only in the same word, after '='.
    pub require_equals: bool,
    /// The value's type. For `Rest` and `Repeated`, the element type.
    pub ty: NuType,
    /// Task-backed semantic type(s) resolved from a colon-scoped KDL type annotation (`(env:bin)`, `(fs:file)`, `oneof<forge:issue, forge:pr>`).
    /// Empty for plain Nushell types.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub task_types: Vec<TaskType>,
    /// The flag's long name as the binary spells it, without dashes: `dry-run`.
    /// `None` for positionals. The Nushell spelling is [`Param::nushell_long`].
    pub long: Option<String>,
    pub short: Option<char>,
    pub completer: Option<Completer>,
    /// The declared default as a Nushell value of type `ty`.
    /// `Count` is `0`, and `Repeated` is `[]` unless usage declares otherwise; a switch has one only when usage declares it.
    /// A binary applies its own defaults, so its wrapper never writes them. Serialized as NUON.
    #[serde(serialize_with = "as_nuon")]
    pub default: Option<Value>,
    /// usage `negate`: the long name, without dashes, of the switch that turns this one off.
    pub negate: Option<String>,
    /// usage `help`.
    pub doc: Option<String>,
    /// Whether the flag is inherited from an ancestor's `global=#true`.
    pub inherited: bool,
    /// Whether it belongs to the command's `clause`, usage's repeatable group of flags and positionals (`mise use --postinstall X node@24 --postinstall Y python@3`).
    /// The parameter's type and cardinality describe its value within one row.
    pub clause: bool,
}

/// A default as its NUON text, which says the value as a signature writes it.
fn as_nuon<S: serde::Serializer>(value: &Option<Value>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_some(&nusage_nu::nuon(value)),
        None => serializer.serialize_none(),
    }
}

impl Param {
    /// The flag's long name as Nushell spells it: the binary's, with a trailing `_` when the variable needed one (`--env_` for `--env`); the short form is untouched either way.
    pub fn nushell_long(&self) -> Option<String> {
        let long = self.long.as_ref()?;
        let ident = long.replace('-', "_");
        Some(if self.var != ident {
            format!("{long}_")
        } else {
            long.clone()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    /// `arg "<x>"`
    Required,
    /// `arg "[x]"`
    Optional,
    /// `arg "<x>..."`: a `...rest` parameter, a list in `$usage`.
    Rest,
    /// `flag "--x"`: a switch, `bool` in `$usage`.
    Switch,
    /// `flag "--x <v>"`
    Valued,
    /// `flag "-v" count=#true`: an `int` in `$usage`, since a `def`'s flags cannot repeat.
    Count,
    /// `flag "--x <v>" var=#true`: a `list` in `$usage`, since a `def`'s flags cannot repeat.
    Repeated,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Completer {
    /// Static `choices`.
    Inline(Vec<String>),
    /// `choices run="./x.nu"` resolved to the command that is that script.
    Command(CommandPath),
    /// usage's own completer, run against the spec with the words typed so far: what a `complete` node, a `choices run=` or a `type=` asks for, its commands run and its templates rendered by usage.
    /// For a binary; a script's choices are a sibling provider.
    Spec,
}

#[cfg(test)]
mod tests {
    use super::{is_jsonl_media_type, reader_for, reader_for_name};

    #[test]
    fn readers_follow_the_media_type() {
        assert_eq!(reader_for("text/csv"), Some("csv"));
        assert_eq!(reader_for("Application/JSON; charset=utf-8"), Some("json"));
        assert_eq!(reader_for("application/x-ndjson"), Some("json"));
        assert_eq!(reader_for("application/yaml"), Some("yaml"));
        assert_eq!(reader_for("text/plain"), None);
        assert_eq!(reader_for("application/json-seq"), None);
        assert_eq!(reader_for("image/png"), None);
        assert!(is_jsonl_media_type("application/x-ndjson"));
        assert!(!is_jsonl_media_type("application/json"));
    }

    #[test]
    fn bare_format_names_distinguish_machine_formats_from_display_defaults() {
        assert_eq!(reader_for_name("nuon"), Some(("nuon", false)));
        assert_eq!(reader_for_name("JSON"), Some(("json", false)));
        assert_eq!(reader_for_name("jsonl"), Some(("json", true)));
        assert_eq!(reader_for_name("ndjson"), Some(("json", true)));
        assert_eq!(reader_for_name("yaml"), Some(("yaml", false)));
        assert_eq!(reader_for_name("yml"), Some(("yaml", false)));
        assert_eq!(reader_for_name("toml"), Some(("toml", false)));
        assert_eq!(reader_for_name("csv"), Some(("csv", false)));
        assert_eq!(reader_for_name("tsv"), Some(("tsv", false)));
        assert_eq!(reader_for_name("xml"), Some(("xml", false)));
        for display in ["text", "human", "nu", "result", "table", "plain", "lines"] {
            assert_eq!(reader_for_name(display), None, "{display}");
        }
    }
}
