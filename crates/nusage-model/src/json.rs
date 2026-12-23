//! A command as a program outside Nushell exchanges JSON with it.
//!
//! The model states types in Nushell's words, `record<id: string, took: duration>`, which only Nushell's own parser reads.
//! Here each becomes JSON Schema in the dialect `nushell-schema` reads, so one mapping serves every client: a value is described as `to json` writes it, a duration as the `integer` of nanoseconds `x-nu` says it counts.

use nu_protocol::{Span, SyntaxShape, Value};
use nusage_spec::Diagnostic;
use serde_json::{Map, Value as Json, json};

use crate::{
    Command, CommandTree, ErrorVariant, Execution, Framing, NuType, OutputContract, Param,
    ParamKind, ParamUsage, StructuredInput, identifier, nu_shape,
};

/// The version of the document `nus model` prints, `schema_version` in `model.schema.json`: raised whenever a reader of the last one could misread the next.
pub const MODEL_REPORT_SCHEMA_VERSION: u32 = 1;

/// The JSON Schema of a value of the type, as `to json` writes the value.
pub fn json_schema(ty: &NuType) -> Result<Json, String> {
    // The shape keeps every member of a union of records, where the type merges them.
    nu_shape(ty).map(|shape| of_shape(&shape))
}

fn of_shape(shape: &SyntaxShape) -> Json {
    let record = |columns: &nu_protocol::CollectionColumns<SyntaxShape>| {
        if columns.is_empty() {
            return json!({"type": "object"});
        }
        let required: Vec<&String> = columns.iter().map(|(name, _)| name).collect();
        let properties: Map<String, Json> = columns
            .iter()
            .map(|(name, column)| (name.clone(), of_shape(column)))
            .collect();
        json!({"type": "object", "required": required, "properties": properties})
    };
    match shape {
        SyntaxShape::Nothing => json!({"type": "null"}),
        SyntaxShape::Boolean => json!({"type": "boolean"}),
        SyntaxShape::Int => json!({"type": "integer"}),
        SyntaxShape::Float | SyntaxShape::Number => json!({"type": "number"}),
        SyntaxShape::String
        | SyntaxShape::Filepath
        | SyntaxShape::Directory
        | SyntaxShape::GlobPattern
        | SyntaxShape::CellPath
        | SyntaxShape::Range => json!({"type": "string"}),
        SyntaxShape::DateTime => json!({"type": "string", "format": "date-time"}),
        SyntaxShape::Duration => {
            json!({"type": "integer", "x-nu": {"type": "duration", "unit": "ns"}})
        }
        SyntaxShape::Filesize => {
            json!({"type": "integer", "x-nu": {"type": "filesize", "unit": "b"}})
        }
        SyntaxShape::Binary => {
            json!({"type": "array", "items": {"type": "integer", "minimum": 0, "maximum": 255}})
        }
        SyntaxShape::List(item) => json!({"type": "array", "items": of_shape(item)}),
        SyntaxShape::Table(columns) => json!({"type": "array", "items": record(columns)}),
        SyntaxShape::Record(columns) => record(columns),
        SyntaxShape::OneOf(members) => {
            json!({"anyOf": members.iter().map(of_shape).collect::<Vec<_>>()})
        }
        // `any`, and what no annotation constrains.
        _ => json!({}),
    }
}

/// Whether JSON has a value of the type: `from json` never yields a duration, a file size, a datetime or binary.
fn json_carries(shape: &SyntaxShape) -> bool {
    match shape {
        SyntaxShape::DateTime
        | SyntaxShape::Duration
        | SyntaxShape::Filesize
        | SyntaxShape::Binary
        | SyntaxShape::CellPath
        | SyntaxShape::Range => false,
        SyntaxShape::List(item) => json_carries(item),
        SyntaxShape::Record(columns) | SyntaxShape::Table(columns) => {
            columns.iter().all(|(_, column)| json_carries(column))
        }
        SyntaxShape::OneOf(members) => members.iter().any(json_carries),
        _ => true,
    }
}

/// A scalar as `to json` writes it; `None` for what a declared choice cannot be.
fn scalar(value: &Value) -> Option<Json> {
    Some(match value {
        Value::Bool { val, .. } => json!(val),
        Value::Int { val, .. } => json!(val),
        Value::Float { val, .. } => json!(val),
        Value::String { val, .. } | Value::Glob { val, .. } => json!(val),
        Value::Duration { val, .. } => json!(val),
        Value::Filesize { val, .. } => json!(val.get()),
        Value::Date { val, .. } => json!(val.to_rfc3339()),
        _ => return None,
    })
}

/// A declared schema as JSON, or the one the type means.
fn declared_or(schema: Option<&str>, ty: &NuType) -> Result<Json, String> {
    match schema {
        Some(text) => serde_json::from_str(text).map_err(|err| format!("its schema: {err}")),
        None => json_schema(ty),
    }
}

/// The schema of one line, for a type that describes all of them.
fn line_of(mut schema: Json) -> Json {
    schema
        .get_mut("items")
        .map_or_else(|| json!({}), Json::take)
}

impl Param {
    /// The JSON Schema of what a caller supplies: a switch's boolean, a count's integer, a list for a parameter that repeats, and otherwise the value, held to the choices Usage enforces.
    /// `null` stands for a flag given without the value it may leave out.
    pub fn json_schema(&self) -> Result<Json, String> {
        match self.kind {
            ParamKind::Switch => return Ok(json!({"type": "boolean"})),
            ParamKind::Count => return Ok(json!({"type": "integer", "minimum": 0})),
            _ => {}
        }
        let input = self.script_input();
        let mut item = json_schema(&input.ty)?;
        if let Some((_, values)) = self.choices() {
            item["enum"] = Json::Array(values);
        }
        if matches!(&self.usage, Some(ParamUsage::Flag(flag)) if flag.value_optional || flag.default_missing.is_some())
        {
            item = json!({"anyOf": [item, {"type": "null"}]});
        }
        if !self.is_list() {
            return Ok(item);
        }
        let mut list = json!({"type": "array", "items": item});
        if self.minimum_items() > 0 {
            list["minItems"] = json!(self.minimum_items());
        }
        if let (_, Some(most)) = self.list_bounds() {
            list["maxItems"] = json!(most);
        }
        Ok(list)
    }

    /// The words its declared default stands for, one an occurrence, as a caller would write them.
    fn default_words(&self) -> &[String] {
        match &self.usage {
            Some(ParamUsage::Arg(arg)) => &arg.default,
            Some(ParamUsage::Flag(flag)) if flag.default.is_empty() => {
                flag.arg.as_ref().map_or(&[], |arg| &arg.default)
            }
            Some(ParamUsage::Flag(flag)) => &flag.default,
            None => &[],
        }
    }

    /// The values of its choices, once each, and the word that spells each: Usage compares choices as text.
    fn choices(&self) -> Option<(Vec<String>, Vec<Json>)> {
        let choices = self.static_choices()?;
        let input = self.script_input();
        let (mut words, mut values) = (Vec::new(), Vec::new());
        for (word, value) in input.spelled_choices(choices, false) {
            if let Some(value) = scalar(&value)
                && !values.contains(&value)
            {
                words.push(word.to_owned());
                values.push(value);
            }
        }
        Some((words, values))
    }

    /// Whether every call has to supply it: Usage requires it, and no default or environment variable stands in.
    pub fn must_supply(&self) -> bool {
        self.required() && !self.has_declared_default() && self.env_names().is_empty()
    }
}

impl ErrorVariant {
    /// The JSON Schema of `data` in the `Err` record a script prints on stderr.
    fn json_schema(&self) -> Result<Json, String> {
        let structured = self.structured.as_ref();
        let schema = declared_or(
            structured.and_then(|s| s.schema.as_deref()),
            &self.payload_type,
        )?;
        // The lines of a payload are printed as one list.
        Ok(match structured {
            Some(s) if s.schema.is_some() && s.framing == Framing::Jsonl => {
                json!({"type": "array", "items": schema})
            }
            _ => schema,
        })
    }
}

impl StructuredInput {
    /// The JSON Schema of the document a script reads from stdin, or of each line of JSON lines.
    /// `None` when the input is not JSON, or its annotation declares a value JSON does not carry.
    fn json_schema(&self) -> Result<Option<Json>, String> {
        if self.framing == Framing::Text {
            return Ok(None);
        }
        if self.schema.is_none() && !json_carries(&nu_shape(&self.ty)?) {
            return Ok(None);
        }
        let schema = declared_or(self.schema.as_deref(), &self.ty)?;
        Ok(Some(
            if self.schema.is_none() && self.framing == Framing::Jsonl {
                line_of(schema)
            } else {
                schema
            },
        ))
    }
}

/// A flag to supply, spelled as a draft's field: what selects an output.
fn selecting(flag: &str, value: &Value) -> Vec<Json> {
    let field = |value: Json| json!({"path": ["flags", flag], "value": value});
    match value {
        Value::List { vals, .. } => vals.iter().flat_map(|v| selecting(flag, v)).collect(),
        Value::Int { val, .. } => vec![field(json!(val.to_string()))],
        other => vec![field(json!(
            other.to_expanded_string("", &Default::default())
        ))],
    }
}

impl Command {
    /// The flags, as a draft's fields, that ask a script for the output; `None` when nothing does.
    fn selects(&self, output: &OutputContract, only: bool) -> Option<Vec<Json>> {
        if output.default {
            return Some(Vec::new());
        }
        if !output.selector.is_empty() {
            return Some(
                output
                    .selector
                    .iter()
                    .flat_map(|condition| {
                        let counted = self
                            .flags
                            .iter()
                            .any(|f| f.key == condition.flag_key && f.kind == ParamKind::Count);
                        match &condition.expected {
                            // A count is supplied once for each.
                            Value::Int { val, .. } if counted => {
                                let one = Value::string("1", Span::unknown());
                                (0..*val)
                                    .flat_map(|_| selecting(&condition.flag_key, &one))
                                    .collect()
                            }
                            expected => selecting(&condition.flag_key, expected),
                        }
                    })
                    .collect(),
            );
        }
        if let Some((key, _)) = output
            .select
            .as_deref()
            .and_then(|switch| self.selector_flag_info(switch))
        {
            return Some(selecting(&key, &Value::bool(true, Span::unknown())));
        }
        if let Some((key, _)) = self
            .usage
            .select
            .as_deref()
            .and_then(|flag| self.selector_flag_info(flag))
        {
            return Some(selecting(
                &key,
                &Value::string(&output.name, Span::unknown()),
            ));
        }
        // An output declared alone is what the script prints.
        only.then(Vec::new)
    }

    /// The JSON a script prints: the default output when it is JSON, or else the first JSON output a flag selects.
    /// A document comes before JSON lines.
    fn json_output(&self) -> Result<Option<Json>, String> {
        let contracts = self.all_output_contracts()?;
        let only = contracts.len() == 1;
        let mut candidates: Vec<(&OutputContract, Vec<Json>)> = contracts
            .iter()
            .filter(|c| c.wire_format().is_some_and(|(format, _)| format == "json"))
            .filter_map(|c| self.selects(c, only).map(|fields| (c, fields)))
            .collect();
        candidates.sort_by_key(|(c, _)| (!c.default, c.framing == Framing::Jsonl));
        let Some((output, fields)) = candidates.into_iter().next() else {
            return Ok(None);
        };
        let any = NuType("any".into());
        let ty = output.ty.as_ref().unwrap_or(&any);
        let schema = declared_or(output.schema.as_deref(), ty)
            .map_err(|why| format!("output `{}`: {why}", output.name))?;
        let lines = output.framing == Framing::Jsonl;
        let mut excludes: Vec<Json> = Vec::new();
        for other in contracts.iter().filter(|other| other.name != output.name) {
            for field in self.selects(other, only).into_iter().flatten() {
                let path = &field["path"];
                if !excludes.contains(path) && fields.iter().all(|own| own["path"] != *path) {
                    excludes.push(path.clone());
                }
            }
        }
        Ok(Some(json!({
            "name": output.name,
            "framing": output.framing,
            "fields": fields,
            "excludes": excludes,
            "json_schema": if lines && output.schema.is_none() { line_of(schema) } else { schema },
        })))
    }

    fn document(&self, document: &mut Json, task_script: bool) -> Result<(), String> {
        for (section, params) in [("positionals", &self.positionals), ("flags", &self.flags)] {
            for (index, param) in params.iter().enumerate() {
                let schema = param
                    .json_schema()
                    .map_err(|why| format!("`{}`: {why}", param.usage_name))?;
                document[section][index]["json_schema"] = schema;
                document[section][index]["must_supply"] = json!(param.must_supply());
                document[section][index]["default_words"] = json!(param.default_words());
                if let Some((words, _)) = param.choices() {
                    document[section][index]["choice_words"] = json!(words);
                }
            }
        }
        if let Some(clause) = &self.clause {
            document["clause_key"] = json!(identifier(clause).key);
        }
        let external = matches!(self.execution, Execution::External);
        if self.execution.script().is_none() && !(task_script && external) {
            return Ok(());
        }
        if let Some(output) = self.json_output()? {
            document["json_output"] = output;
        }
        for (index, variant) in self.errors.iter().enumerate() {
            let schema = variant
                .json_schema()
                .map_err(|why| format!("error `{}`: {why}", variant.tag))?;
            document["errors"][index]["json_schema"] = schema;
        }
        if let Some(input) = &self.input
            && let Some(schema) = input
                .json_schema()
                .map_err(|why| format!("input `{}`: {why}", input.name))?
        {
            document["input"]["json_schema"] = schema;
        }
        Ok(())
    }
}

impl CommandTree {
    /// The document `nus model` prints, as `model.schema.json` describes it: the tree, its version, and the JSON Schema of what each command takes, prints and fails with.
    ///
    /// `task_script` says that the tree is of a Mise task which is itself a script, and so prints and fails as one, though Mise is what runs it.
    pub fn document(
        &self,
        source: &std::path::Path,
        task_script: bool,
    ) -> Result<Json, Diagnostic> {
        let failed = |why: String| Diagnostic::new(source, format!("the model as JSON: {why}"));
        let mut tree = serde_json::to_value(self).map_err(|err| failed(err.to_string()))?;
        for (index, command) in self.commands.iter().enumerate() {
            command
                .document(&mut tree["commands"][index], task_script)
                .map_err(|why| {
                    failed(if command.path.is_root() {
                        why
                    } else {
                        format!("`{}`: {why}", command.path)
                    })
                })?;
        }
        let mut document = json!({"schema_version": MODEL_REPORT_SCHEMA_VERSION});
        if let (Json::Object(document), Json::Object(tree)) = (&mut document, tree) {
            document.extend(tree);
        }
        Ok(document)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(ty: &str) -> Json {
        json_schema(&NuType(ty.into())).unwrap()
    }

    #[test]
    fn a_type_is_described_as_to_json_writes_it() {
        assert_eq!(
            schema("record<id: string, took: duration, size: filesize, at: datetime>"),
            json!({
                "type": "object",
                "required": ["id", "took", "size", "at"],
                "properties": {
                    "id": {"type": "string"},
                    "took": {"type": "integer", "x-nu": {"type": "duration", "unit": "ns"}},
                    "size": {"type": "integer", "x-nu": {"type": "filesize", "unit": "b"}},
                    "at": {"type": "string", "format": "date-time"},
                }
            })
        );
        assert_eq!(schema("any"), json!({}));
        assert_eq!(schema("record"), json!({"type": "object"}));
        assert_eq!(
            schema("oneof<int, nothing>"),
            json!({"anyOf": [{"type": "integer"}, {"type": "null"}]})
        );
        assert_eq!(
            schema("table<a: int>"),
            json!({"type": "array", "items": schema("record<a: int>")})
        );
        assert!(json_schema(&NuType("recrod<".into())).is_err());
    }

    #[test]
    fn a_union_of_records_keeps_every_member() {
        assert_eq!(
            schema("list<oneof<record<a: int>, record<b: string>>>")["items"]["anyOf"],
            json!([schema("record<a: int>"), schema("record<b: string>")])
        );
    }

    /// The mapping and the dialect's reader agree on every type both have.
    #[test]
    fn the_dialect_reads_the_schema_back_as_the_type() {
        for ty in [
            "bool",
            "int",
            "number",
            "string",
            "nothing",
            "datetime",
            "duration",
            "filesize",
            "list<string>",
            "table<a: int, b: duration>",
            "record<id: string, tags: list<int>, inner: record<at: datetime>>",
        ] {
            let shape = nushell_schema::shape_of(&schema(ty)).unwrap();
            assert_eq!(shape.ty.as_str(), ty);
        }
    }

    #[test]
    fn json_carries_only_what_from_json_yields() {
        let carries = |ty: &str| json_carries(&nu_shape(&NuType(ty.into())).unwrap());
        assert!(carries("record<a: int, b: list<string>>"));
        assert!(!carries("record<a: int, b: list<duration>>"));
        assert!(carries("oneof<datetime, string>"));
    }
}
