//! `nus validate`, as the CLI has it: a schema, documents, `--lines`.
//! The documents are the files named and the input, with `-` consuming the input at that position.
//! Text is one JSON document, or one per line with `--lines`; a value is the document it is, including null; a stream is one document per item.
//! No input is no document.
//! The result is every finding as a row, `{document, line, path, what}`, and no rows when every document conforms.
//! A schema that cannot be read or is not in the dialect is an error, as the CLI's exit code 2 says nothing was held to anything.

use nusage_plugin::nu_protocol::{LabeledError, PipelineData, Record, Span, Spanned, Type, Value};
use nusage_plugin::{Args, CommandTree, Context, Declared, Run, value};
use nushell_schema::validate::Schema;

#[derive(Clone)]
pub struct Validate(Declared);

impl Validate {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        let findings = nusage_plugin::nu_type(
            "table<document: string, line: oneof<int, nothing>, path: string, what: string>",
        )?;
        Ok(Validate(Declared::new(
            tree,
            &["validate"],
            vec![
                (Type::Nothing, Some(findings.clone())),
                (Type::String, Some(findings.clone())),
                (Type::Any, Some(findings)),
            ],
        )?))
    }
}

/// The documents held to the schema so far: a finding a row each.
struct Held {
    schema: Schema,
    schema_json: serde_json::Value,
    schema_label: String,
    schema_span: Span,
    shape: Result<nusage_model::Shape, nushell_schema::Error>,
    lines: bool,
    span: Span,
    findings: Vec<Value>,
}

impl Held {
    fn json(&mut self, name: &str, line: Option<usize>, document: &serde_json::Value) {
        for finding in self.schema.findings(document) {
            self.findings
                .push(row(name, line, &finding.path, &finding.what, self.span));
        }
    }

    fn nu_value(
        &mut self,
        name: &str,
        line: Option<usize>,
        val: &Value,
    ) -> Result<(), LabeledError> {
        let shape = match &self.shape {
            Ok(shape) => shape,
            Err(err) => {
                return Err(LabeledError::new(format!("{}: {err}", self.schema_label))
                    .with_label("schema cannot be read as a Nushell shape", self.schema_span));
            }
        };
        let document = match value::encode_document(val, shape, &self.schema_json) {
            Ok(doc) => doc,
            Err(why) => {
                self.findings.push(row(name, line, "", &why, self.span));
                return Ok(());
            }
        };
        self.json(name, line, &document);
        Ok(())
    }

    /// Text as one document, or one per line that is not blank with `--lines`; text that is not JSON is a finding on the document, with no path into it.
    fn text(&mut self, name: &str, text: &str) {
        if self.lines {
            for (index, line) in text.lines().enumerate() {
                if !line.trim().is_empty() {
                    self.one(name, Some(index + 1), line);
                }
            }
        } else {
            self.one(name, None, text);
        }
    }

    fn one(&mut self, name: &str, line: Option<usize>, text: &str) {
        match serde_json::from_str::<serde_json::Value>(text) {
            Ok(document) => self.json(name, line, &document),
            Err(err) => self
                .findings
                .push(row(name, line, "", &err.to_string(), self.span)),
        }
    }

    fn input(&mut self, name: &str, input: PipelineData) -> Result<(), LabeledError> {
        match input {
            PipelineData::Empty => {}
            PipelineData::Value(Value::String { val, .. }, _) => self.text(name, &val),
            PipelineData::Value(other, _) => self.nu_value(name, None, &other)?,
            PipelineData::ByteStream(stream, _) => self.text(name, &stream.into_string()?),
            PipelineData::ListStream(stream, _) => {
                for (index, item) in stream.into_iter().enumerate() {
                    self.nu_value(name, Some(index + 1), &item)?;
                }
            }
        }
        Ok(())
    }
}

/// A finding as a row.
fn row(document: &str, line: Option<usize>, path: &str, what: &str, span: Span) -> Value {
    let mut record = Record::new();
    record.push("document", Value::string(document, span));
    record.push(
        "line",
        match line {
            Some(line) => Value::int(line as i64, span),
            None => Value::nothing(span),
        },
    );
    record.push("path", Value::string(path, span));
    record.push("what", Value::string(what, span));
    Value::record(record, span)
}

impl Run for Validate {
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
        let schema_json_flag = args.get_flag::<String>("schema-json")?;
        let lines = args.has_flag("lines");
        let cwd = std::path::PathBuf::from(cx.cwd()?);
        let (schema_label, schema_span, text, spec_lines, documents) =
            if let Some(inline) = schema_json_flag {
                let docs: Vec<Spanned<String>> = args.rest(0)?;
                ("--schema-json".to_string(), span, inline, false, docs)
            } else {
                let schema: Spanned<String> = args.opt(0)?.ok_or_else(|| {
                    LabeledError::new("missing schema: supply a schema path or --schema-json")
                        .with_label("this call", span)
                })?;
                let docs: Vec<Spanned<String>> = args.rest(1)?;
                let schema_path = cwd.join(&schema.item);
                let (text, spec_lines) = crate::validate::resolve_schema(&schema_path)
                    .map_err(|err| LabeledError::new(err).with_label("the schema", schema.span))?;
                (
                    schema_path.display().to_string(),
                    schema.span,
                    text,
                    spec_lines,
                    docs,
                )
            };
        let lines = lines || spec_lines;
        let schema_json: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
            LabeledError::new(format!("{schema_label}: {err}")).with_label("not JSON", schema_span)
        })?;
        let schema = Schema::new(&schema_json).map_err(|err| {
            LabeledError::new(format!("{schema_label}: {err}"))
                .with_label("not a schema in the dialect", schema_span)
        })?;
        let shape = nushell_schema::shape_of(&schema_json);
        let mut held = Held {
            schema,
            schema_json,
            schema_label,
            schema_span,
            shape,
            lines,
            span,
            findings: Vec::new(),
        };
        let mut input = Some(input);
        for document in &documents {
            if document.item == "-" {
                match input.take() {
                    // Like an exhausted stdin, an explicitly requested empty input is an
                    // empty document. Without `-`, no input holds the schema alone.
                    None | Some(PipelineData::Empty) => held.text("-", ""),
                    Some(input) => held.input("-", input)?,
                }
                continue;
            }
            let path = cwd.join(&document.item);
            let text = std::fs::read_to_string(&path).map_err(|err| {
                LabeledError::new(format!("{}: {err}", path.display()))
                    .with_label("the document", document.span)
            })?;
            held.text(&document.item, &text);
        }
        if let Some(input) = input {
            held.input("input", input)?;
        }
        let findings = held.findings;
        Ok(PipelineData::value(Value::list(findings, span), None))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;

    struct TestCtx(PathBuf);

    impl Context for TestCtx {
        fn env(&self, _name: &str) -> Result<Option<String>, LabeledError> {
            Ok(None)
        }

        fn environment(&self) -> Result<HashMap<String, Value>, LabeledError> {
            Ok(HashMap::new())
        }

        fn cwd(&self) -> Result<String, LabeledError> {
            Ok(self.0.to_string_lossy().into_owned())
        }
    }

    #[test]
    fn shape_errors_are_propagated_for_nu_values_while_raw_json_still_validates() {
        let dir = tempfile::tempdir().unwrap();
        // Valid JSON Schema in the dialect, but an undiscriminated union with `date-time`
        // cannot be read as a Nu shape (`ConvertedInUnion`).
        let schema_path = dir.path().join("undiscriminated.schema.json");
        std::fs::write(
            &schema_path,
            r#"{
                "oneOf": [
                    {"type": "string"},
                    {
                        "type": "object",
                        "required": ["at"],
                        "properties": {"at": {"type": "string", "format": "date-time"}}
                    }
                ]
            }"#,
        )
        .unwrap();

        let tree = super::super::tree().unwrap();
        let cmd = Validate::new(&tree).unwrap();
        let cx = TestCtx(dir.path().to_path_buf());
        let args = Args::new(
            Span::test_data(),
            vec![Value::test_string("undiscriminated.schema.json")],
            Vec::new(),
        );

        // 1. Raw JSON text validates cleanly (both conforming and failing documents).
        let ok_raw = cmd
            .run(
                &cx,
                &args,
                PipelineData::value(
                    Value::test_string(r#"{"at": "2026-03-22T01:02:03Z"}"#),
                    None,
                ),
            )
            .unwrap()
            .into_value(Span::test_data())
            .unwrap();
        assert!(ok_raw.into_list().unwrap().is_empty());

        let bad_raw = cmd
            .run(
                &cx,
                &args,
                PipelineData::value(Value::test_string(r#"{"at": "not-a-date"}"#), None),
            )
            .unwrap()
            .into_value(Span::test_data())
            .unwrap();
        assert!(!bad_raw.into_list().unwrap().is_empty());

        // 2. Native Nushell value propagates the `shape_of` error instead of silently falling back to `to_json`.
        let nu_rec = Value::test_record(nusage_plugin::nu_protocol::record! {
            "at" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
        });
        let err = cmd
            .run(&cx, &args, PipelineData::value(nu_rec, None))
            .unwrap_err();
        assert!(
            err.to_string().contains("cannot be converted"),
            "expected shape_of error to propagate, got: {err}"
        );
    }
}
