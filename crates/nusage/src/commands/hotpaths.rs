//! Hot-path runtime commands served in-process by `nu_plugin_nus`:
//!
//! - `nus schema-value`: validates native [`Value`]s or JSON text against a JSON Schema in-process with zero NUON round-trips or subprocess forks.
//! - `nus mise-output`: negotiates and decodes Mise task outputs using the caller's `cwd` and environment.
//! - `nus mise-context`: projects `$mise` from the caller's `NUS_MISE` / `NUS_MISE_VARS` environment directly into a native Nu record.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nusage_plugin::nu_plugin::{Plugin, PluginCommand};
use nusage_plugin::nu_protocol::{LabeledError, PipelineData, Span, Type, Value};
use nusage_plugin::{Adapter, Args, CommandTree, Context, Declared, Run, value};

use crate::validate::{SchemaEmit, resolve_schema, validate_json_text, validate_nu_value};

fn err_at(msg: impl Into<String>, span: Span) -> LabeledError {
    LabeledError::new(msg.into()).with_label("this call", span)
}

/// Convert the plugin caller's Nushell environment into stringified process env pairs, preserving `PATH` list joining.
pub(super) fn env_map(cx: &dyn Context) -> Result<BTreeMap<String, String>, LabeledError> {
    let mut out = BTreeMap::new();
    for (k, v) in cx.environment()? {
        match v {
            Value::Nothing { .. } => {}
            Value::String { val, .. } => {
                out.insert(k, val);
            }
            Value::List { vals, .. } if k.eq_ignore_ascii_case("PATH") => {
                let parts: Vec<PathBuf> = vals
                    .into_iter()
                    .filter_map(|item| item.coerce_into_string().ok().map(PathBuf::from))
                    .collect();
                if let Ok(joined) = std::env::join_paths(&parts)
                    && let Some(text) = joined.to_str()
                {
                    out.insert(k, text.to_owned());
                }
            }
            other => {
                if let Ok(text) = other.coerce_into_string() {
                    out.insert(k, text);
                }
            }
        }
    }
    if !out.keys().any(|k| k.eq_ignore_ascii_case("PATH"))
        && let Ok(path) = std::env::var("PATH")
    {
        out.insert("PATH".to_owned(), path);
    }
    Ok(out)
}

/// All hot-path runtime plugin commands (`schema-value`, `mise-output`, `mise-context`).
#[derive(Clone)]
pub struct HotPathCommands {
    pub schema_value: SchemaValue,
    pub mise_output: MiseOutput,
    pub mise_context: MiseContext,
}

impl HotPathCommands {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self {
            schema_value: SchemaValue::new(tree)?,
            mise_output: MiseOutput::new(tree)?,
            mise_context: MiseContext::new(tree)?,
        })
    }

    pub fn adapters<P: Plugin + 'static>(&self) -> Vec<Box<dyn PluginCommand<Plugin = P>>> {
        vec![
            Box::new(Adapter::new(self.schema_value.clone())),
            Box::new(Adapter::new(self.mise_output.clone())),
            Box::new(Adapter::new(self.mise_context.clone())),
        ]
    }
}

/// In-process `nus schema-value` operating directly on `nu_protocol::Value` without NUON round-trips.
#[derive(Clone)]
pub struct SchemaValue(Declared);

impl SchemaValue {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::new(
            tree,
            &["schema-value"],
            vec![
                (Type::Any, Some(Type::Any)),
                (Type::Nothing, Some(Type::Any)),
            ],
        )?))
    }
}

impl Run for SchemaValue {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let schema_path = args.get_flag::<String>("schema")?;
        let schema_json = args.get_flag::<String>("schema-json")?;
        if schema_path.is_some() && schema_json.is_some() {
            return Err(err_at(
                "pass either --schema or --schema-json, not both",
                span,
            ));
        }
        let lines = args.has_flag("lines");
        let from_json = args.has_flag("from-json");
        let emit = match args
            .get_flag::<String>("emit")?
            .as_deref()
            .unwrap_or("none")
        {
            "none" => SchemaEmit::None,
            "json" => SchemaEmit::Json,
            "nuon" => SchemaEmit::Nuon,
            other => {
                return Err(err_at(
                    format!("unknown --emit mode `{other}` (expected none, json, or nuon)"),
                    span,
                ));
            }
        };
        let label = args
            .get_flag::<String>("label")?
            .unwrap_or_else(|| "output".to_string());
        let violation = |detail: String| {
            err_at(
                format!("{label} does not match declared schema: {detail}"),
                span,
            )
        };
        let cwd = PathBuf::from(cx.cwd()?);

        let raw_value = match input {
            PipelineData::Empty => Value::nothing(span),
            PipelineData::Value(v, _) => v,
            PipelineData::ByteStream(stream, _) => {
                if from_json {
                    Value::string(stream.into_string()?, span)
                } else {
                    stream.into_value()?
                }
            }
            PipelineData::ListStream(stream, _) => Value::list(stream.into_iter().collect(), span),
        };

        if from_json {
            let (schema_text, raw_text, effective_lines) = match (schema_path, schema_json) {
                (Some(path), None) => {
                    let (s, spec_lines) =
                        resolve_schema(&cwd.join(path)).map_err(|e| err_at(e, span))?;
                    let text = raw_value.coerce_into_string().map_err(LabeledError::from)?;
                    (s, text, lines || spec_lines)
                }
                (None, Some(raw)) => {
                    let text = raw_value.coerce_into_string().map_err(LabeledError::from)?;
                    (raw, text, lines)
                }
                (None, None) => {
                    let env_val = match raw_value {
                        Value::String { val, .. } => nuon::from_nuon(val.trim(), None)
                            .map_err(|e| err_at(format!("invalid NUON envelope: {e}"), span))?,
                        other => other,
                    };
                    let rec = env_val.as_record().map_err(|_| {
                        err_at("expected record `{schema, text}` on pipeline input", span)
                    })?;
                    let s = rec
                        .get("schema")
                        .and_then(|v| v.as_str().ok())
                        .ok_or_else(|| err_at("envelope missing string `schema`", span))?;
                    let t = rec
                        .get("text")
                        .and_then(|v| v.as_str().ok())
                        .ok_or_else(|| err_at("envelope missing string `text`", span))?;
                    (s.to_string(), t.to_string(), lines)
                }
                (Some(_), Some(_)) => unreachable!(),
            };
            return match validate_json_text(&raw_text, &schema_text, effective_lines) {
                Ok(decoded) => match emit {
                    SchemaEmit::None => Ok(PipelineData::Empty),
                    SchemaEmit::Nuon => Ok(PipelineData::value(decoded, None)),
                    SchemaEmit::Json => {
                        Ok(PipelineData::value(Value::string(raw_text, span), None))
                    }
                },
                Err(Ok(why)) => Err(violation(why)),
                Err(Err(err)) => Err(err_at(err, span)),
            };
        }

        let (schema_text, nu_val, effective_lines) = match (schema_path, schema_json) {
            (Some(path), None) => {
                let (s, spec_lines) =
                    resolve_schema(&cwd.join(path)).map_err(|e| err_at(e, span))?;
                (s, raw_value, lines || spec_lines)
            }
            (None, Some(raw)) => (raw, raw_value, lines),
            (None, None) => {
                let env_val = match raw_value {
                    Value::String { val, .. } => nuon::from_nuon(val.trim(), None)
                        .map_err(|e| err_at(format!("invalid NUON envelope: {e}"), span))?,
                    other => other,
                };
                let rec = env_val.as_record().map_err(|_| {
                    err_at("expected record `{schema, value}` on pipeline input", span)
                })?;
                let s = rec
                    .get("schema")
                    .and_then(|v| v.as_str().ok())
                    .ok_or_else(|| err_at("envelope missing string `schema`", span))?;
                let v = rec
                    .get("value")
                    .ok_or_else(|| err_at("envelope missing `value`", span))?;
                (s.to_string(), v.clone(), lines)
            }
            (Some(_), Some(_)) => unreachable!(),
        };

        match validate_nu_value(&nu_val, &schema_text, effective_lines) {
            Ok((docs, decoded)) => match emit {
                SchemaEmit::None => Ok(PipelineData::Empty),
                SchemaEmit::Nuon => Ok(PipelineData::value(decoded, None)),
                SchemaEmit::Json => {
                    let out = if effective_lines {
                        docs.iter()
                            .map(|d| serde_json::to_string(d).expect("JSON Value serializes"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        serde_json::to_string(&docs[0]).expect("JSON Value serializes")
                    };
                    Ok(PipelineData::value(Value::string(out, span), None))
                }
            },
            Err(Ok(why)) => Err(violation(why)),
            Err(Err(err)) => Err(err_at(err, span)),
        }
    }
}

/// In-process `nus mise-output` using the caller's `cwd` and environment.
#[derive(Clone)]
pub struct MiseOutput(Declared);

impl MiseOutput {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::new(
            tree,
            &["mise-output"],
            vec![(Type::Nothing, None), (Type::Any, None)],
        )?))
    }
}

impl Run for MiseOutput {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        if args.has_flag("module") {
            let text = crate::mise_output::module(Path::new("nus"));
            return Ok(PipelineData::value(Value::string(text, span), None));
        }
        if args.has_flag("decode") {
            let json_input = match input {
                PipelineData::Empty => {
                    return Err(err_at("expected decode payload on pipeline input", span));
                }
                PipelineData::Value(Value::String { val, .. }, _) => serde_json::from_str(&val)
                    .map_err(|e| err_at(format!("invalid JSON decode payload: {e}"), span))?,
                PipelineData::Value(other, _) => value::to_json(&other)?,
                PipelineData::ByteStream(stream, _) => {
                    let text = stream.into_string()?;
                    serde_json::from_str(&text)
                        .map_err(|e| err_at(format!("invalid JSON decode payload: {e}"), span))?
                }
                PipelineData::ListStream(stream, _) => {
                    let list = Value::list(stream.into_iter().collect(), span);
                    value::to_json(&list)?
                }
            };
            let decoded =
                crate::mise_output::decode_value(json_input).map_err(|e| err_at(e, span))?;
            return Ok(PipelineData::value(decoded, None));
        }
        let words = args.rest_strings(0)?;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = env_map(cx)?;
        let plan =
            crate::mise_output::select_in(words, &cwd, Some(&env)).map_err(|e| err_at(e, span))?;
        match plan {
            Some(plan) => {
                let json = serde_json::to_value(&plan).map_err(|e| err_at(e.to_string(), span))?;
                Ok(PipelineData::value(value::from_json(json, span), None))
            }
            None => Ok(PipelineData::value(Value::nothing(span), None)),
        }
    }
}

/// In-process `nus mise-context` reading `NUS_MISE` / `NUS_MISE_VARS` from the caller's environment.
#[derive(Clone)]
pub struct MiseContext(Declared);

impl MiseContext {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["mise-context"])?))
    }
}

impl Run for MiseContext {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let env = env_map(cx)?;
        let binding =
            crate::mise_host::task_binding_from(|name| env.get(name).map(std::ffi::OsString::from))
                .map_err(|e| err_at(e, span))?
                .ok_or_else(|| {
                    err_at(
                        "the script needs $mise, but this invocation has no Mise task context (no MISE_TASK_* marker or NUS_MISE_VARS)",
                        span,
                    )
                })?;
        Ok(PipelineData::value(
            value::from_json(serde_json::Value::Object(binding), span),
            None,
        ))
    }
}
