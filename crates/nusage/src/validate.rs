//! JSON documents held to a JSON Schema: the schema to the dialect first, then each document to the schema.
//! A binary's output is a contract the module's types rely on, and this is how a conformance suite checks the raw output before Nushell decodes it.
//! The dialect and the checking are `nushell-schema`'s; this reads the files.

use std::io::Read;
use std::path::Path;

use nusage_model::Framing;
use nushell_schema::validate::Schema;
use serde_json::Value;

/// Load the JSON Schema text (and whether its framing is JSON lines) from either a `.schema.json` file or a `.nu` nusage script / `.usage.kdl` spec declaring an output `schema`.
pub(crate) fn resolve_schema(path: &Path) -> Result<(String, bool), String> {
    let is_nu = path.extension().is_some_and(|e| e == "nu") || crate::calls::is_nusage_script(path);
    let is_kdl = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".usage.kdl") || n.ends_with(".kdl"));
    if is_nu || is_kdl {
        let (root, cmd_path) = if is_nu {
            crate::calls::place_in_tree(path).map_err(|err| format!("{}: {err}", path.display()))?
        } else {
            (path.to_path_buf(), nusage_spec::CommandPath::root())
        };
        let (_, tree) = if is_nu {
            crate::mise_host::assemble_for_command(
                &root,
                &cmd_path,
                &nusage_spec::Texts::new(),
                None,
            )
            .map_err(|err| format!("{}: {err}", path.display()))?
        } else {
            let assembled =
                nusage_spec::assemble(&root).map_err(|err| format!("{}: {err}", path.display()))?;
            let tree = nusage_model::model(&assembled)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            (assembled, tree)
        };
        let command = tree
            .commands
            .iter()
            .find(|cmd| cmd.path == cmd_path)
            .ok_or_else(|| format!("{}: command `{cmd_path}` not found", path.display()))?;
        let structured = command
            .structured
            .as_ref()
            .filter(|s| s.schema.is_some())
            .ok_or_else(|| format!("{}: declares no output JSON Schema", path.display()))?;
        let schema = structured.schema.clone().unwrap();
        let is_jsonl = structured.framing == Framing::Jsonl;
        return Ok((schema, is_jsonl));
    }
    let text = std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
    Ok((text, false))
}

/// The findings for `documents` against the schema at `schema`, as `<document>:<path>: <what>` lines; empty when every document conforms.
/// `schema` may be a JSON Schema file, a `.nu` nusage script, or a `.usage.kdl` spec declaring an output `schema`.
/// A document named `-` is standard input; no documents holds the schema alone.
/// With `lines` (or when a script/spec output declares `framing="jsonl"`), each document is JSON lines, every line that is not blank a document of its own, and a finding names the line: `<document>:<line>:<path>: <what>`.
/// The error is a check that did not run: a schema or document that cannot be read, or a schema the dialect refuses, since a faulty schema judges nothing.
pub fn validate(
    schema: &Path,
    documents: &[impl AsRef<Path>],
    lines: bool,
) -> Result<Vec<String>, String> {
    let (text, spec_lines) = resolve_schema(schema)?;
    let lines = lines || spec_lines;
    validate_against(&schema.display().to_string(), &text, documents, lines)
}

/// [`validate`] against an inline JSON Schema document instead of a file path.
pub fn validate_inline(
    schema_text: &str,
    documents: &[impl AsRef<Path>],
    lines: bool,
) -> Result<Vec<String>, String> {
    validate_against("--schema-json", schema_text, documents, lines)
}

fn validate_against(
    schema_name: &str,
    schema_text: &str,
    documents: &[impl AsRef<Path>],
    lines: bool,
) -> Result<Vec<String>, String> {
    let schema_json: Value =
        serde_json::from_str(schema_text).map_err(|err| format!("{schema_name}: {err}"))?;
    let schema = Schema::new(&schema_json).map_err(|err| format!("{schema_name}: {err}"))?;
    let mut findings = Vec::new();
    let mut check = |name: &str, text: &str| {
        let document: Value = match serde_json::from_str(text) {
            Ok(document) => document,
            Err(err) => {
                findings.push(format!("{name}: {err}"));
                return;
            }
        };
        for finding in schema.findings(&document) {
            findings.push(format!("{name}:{}: {}", finding.path, finding.what));
        }
    };
    for document in documents {
        let document = document.as_ref();
        let mut text = String::new();
        if document == Path::new("-") {
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|err| format!("standard input: {err}"))?;
        } else {
            text = std::fs::read_to_string(document)
                .map_err(|err| format!("{}: {err}", document.display()))?;
        }
        let name = document.display().to_string();
        if lines {
            for (index, line) in text.lines().enumerate() {
                if !line.trim().is_empty() {
                    check(&format!("{name}:{}", index + 1), line);
                }
            }
        } else {
            check(&name, &text);
        }
    }
    Ok(findings)
}

/// Output mode for [`check_schema_value`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaEmit {
    None,
    Json,
    Nuon,
}

/// Outcome of [`check_schema_value`]: valid output, schema violation (exit 1), or setup/parse error (exit 2).
pub(crate) enum SchemaValueOutcome {
    Ok(Option<String>),
    Violation(String),
    Error(String),
}

/// Validate one native Nushell value against a JSON Schema (and optional JSONL `lines` framing), returning the encoded JSON document(s) and optionally decoded native value(s) on success.
pub(crate) fn validate_nu_value(
    nu_val: &nu_protocol::Value,
    schema_text: &str,
    lines: bool,
) -> Result<(Vec<Value>, nu_protocol::Value), Result<String, String>> {
    let schema_json: Value =
        serde_json::from_str(schema_text).map_err(|e| Err(format!("invalid schema JSON: {e}")))?;
    let validator = Schema::new(&schema_json).map_err(|e| Err(format!("invalid schema: {e}")))?;
    let shape = nushell_schema::shape_of(&schema_json)
        .map_err(|e| Err(format!("invalid schema shape: {e}")))?;

    let check_one = |val: &nu_protocol::Value,
                     prefix: Option<usize>|
     -> Result<(Value, nu_protocol::Value), Result<String, String>> {
        let loc = |path: &str, what: &str| match prefix {
            Some(line) if !path.is_empty() => format!("line {line}:{path}: {what}"),
            Some(line) => format!("line {line}: {what}"),
            None if !path.is_empty() => format!("{path}: {what}"),
            None => what.to_string(),
        };
        let encoded = nusage_plugin::value::encode_document(val, &shape, &schema_json)
            .map_err(|why| Ok(loc("", &why)))?;
        let findings = validator.findings(&encoded);
        if !findings.is_empty() {
            let msg = findings
                .iter()
                .map(|f| loc(&f.path, &f.what))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(Ok(msg));
        }
        let decoded = nusage_plugin::value::decode_document(encoded.clone(), &shape)
            .map_err(|why| Ok(loc("", &why)))?;
        Ok((encoded, decoded))
    };

    if lines {
        let items = match nu_val {
            nu_protocol::Value::List { vals, .. } => vals,
            other => {
                return Err(Ok(format!(
                    "expected list for jsonl framing, got {}",
                    other.get_type()
                )));
            }
        };
        let mut docs = Vec::with_capacity(items.len());
        let mut decoded_rows = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let (doc, dec) = check_one(item, Some(idx + 1))?;
            docs.push(doc);
            decoded_rows.push(dec);
        }
        Ok((
            docs,
            nu_protocol::Value::list(decoded_rows, nu_protocol::Span::unknown()),
        ))
    } else {
        let (doc, dec) = check_one(nu_val, None)?;
        Ok((vec![doc], dec))
    }
}

/// Validate raw JSON or JSONL text against a JSON Schema, returning decoded native Nu value(s).
pub(crate) fn validate_json_text(
    text: &str,
    schema_text: &str,
    lines: bool,
) -> Result<nu_protocol::Value, Result<String, String>> {
    let schema_json: Value =
        serde_json::from_str(schema_text).map_err(|e| Err(format!("invalid schema JSON: {e}")))?;
    let validator = Schema::new(&schema_json).map_err(|e| Err(format!("invalid schema: {e}")))?;
    let shape = nushell_schema::shape_of(&schema_json)
        .map_err(|e| Err(format!("invalid schema shape: {e}")))?;

    let check_one =
        |raw: &str, prefix: Option<usize>| -> Result<nu_protocol::Value, Result<String, String>> {
            let loc = |path: &str, what: &str| match prefix {
                Some(line) if !path.is_empty() => format!("line {line}:{path}: {what}"),
                Some(line) => format!("line {line}: {what}"),
                None if !path.is_empty() => format!("{path}: {what}"),
                None => what.to_string(),
            };
            let document: Value =
                serde_json::from_str(raw).map_err(|err| Ok(loc("", &err.to_string())))?;
            let findings = validator.findings(&document);
            if !findings.is_empty() {
                let msg = findings
                    .iter()
                    .map(|f| loc(&f.path, &f.what))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(Ok(msg));
            }
            nusage_plugin::value::decode_document(document, &shape).map_err(|why| Ok(loc("", &why)))
        };

    if lines {
        let mut rows = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            if !line.trim().is_empty() {
                rows.push(check_one(line, Some(idx + 1))?);
            }
        }
        Ok(nu_protocol::Value::list(rows, nu_protocol::Span::unknown()))
    } else {
        check_one(text, None)
    }
}

/// Execute `nus schema-value` on standard input.
pub(crate) fn check_schema_value(
    schema_path: Option<&Path>,
    schema_json: Option<&str>,
    lines: bool,
    from_json: bool,
    emit: SchemaEmit,
    label: &str,
) -> SchemaValueOutcome {
    if schema_path.is_some() && schema_json.is_some() {
        return SchemaValueOutcome::Error("pass either --schema or --schema-json, not both".into());
    }
    let mut stdin_text = String::new();
    if let Err(err) = std::io::stdin().read_to_string(&mut stdin_text) {
        return SchemaValueOutcome::Error(format!("standard input: {err}"));
    }
    let violation = |detail: String| {
        SchemaValueOutcome::Violation(format!("{label} does not match declared schema: {detail}"))
    };

    if from_json {
        let (schema_text, raw_text, effective_lines) = match (schema_path, schema_json) {
            (Some(path), None) => match resolve_schema(path) {
                Ok((s, spec_lines)) => (s, stdin_text, lines || spec_lines),
                Err(err) => return SchemaValueOutcome::Error(err),
            },
            (None, Some(raw)) => (raw.to_string(), stdin_text, lines),
            (None, None) => {
                let env_val = match nuon::from_nuon(stdin_text.trim(), None) {
                    Ok(v) => v,
                    Err(err) => {
                        return SchemaValueOutcome::Error(format!("invalid NUON envelope: {err}"));
                    }
                };
                let Ok(rec) = env_val.as_record() else {
                    return SchemaValueOutcome::Error(
                        "expected NUON record `{schema, text}` on stdin".into(),
                    );
                };
                let Some(s) = rec.get("schema").and_then(|v| v.as_str().ok()) else {
                    return SchemaValueOutcome::Error("envelope missing string `schema`".into());
                };
                let Some(t) = rec.get("text").and_then(|v| v.as_str().ok()) else {
                    return SchemaValueOutcome::Error("envelope missing string `text`".into());
                };
                (s.to_string(), t.to_string(), lines)
            }
            (Some(_), Some(_)) => unreachable!(),
        };
        return match validate_json_text(&raw_text, &schema_text, effective_lines) {
            Ok(decoded) => match emit {
                SchemaEmit::None => SchemaValueOutcome::Ok(None),
                SchemaEmit::Nuon => SchemaValueOutcome::Ok(Some(nusage_nu::nuon(&decoded))),
                SchemaEmit::Json => SchemaValueOutcome::Ok(Some(raw_text)),
            },
            Err(Ok(why)) => violation(why),
            Err(Err(err)) => SchemaValueOutcome::Error(err),
        };
    }

    let (schema_text, nu_val, effective_lines) = match (schema_path, schema_json) {
        (Some(path), None) => {
            let (s, spec_lines) = match resolve_schema(path) {
                Ok(pair) => pair,
                Err(err) => return SchemaValueOutcome::Error(err),
            };
            let nu_val = match nuon::from_nuon(stdin_text.trim(), None) {
                Ok(v) => v,
                Err(err) => return violation(format!("value cannot be read as NUON: {err}")),
            };
            (s, nu_val, lines || spec_lines)
        }
        (None, Some(raw)) => {
            let nu_val = match nuon::from_nuon(stdin_text.trim(), None) {
                Ok(v) => v,
                Err(err) => return violation(format!("value cannot be read as NUON: {err}")),
            };
            (raw.to_string(), nu_val, lines)
        }
        (None, None) => {
            let env_val = match nuon::from_nuon(stdin_text.trim(), None) {
                Ok(v) => v,
                Err(err) => {
                    return SchemaValueOutcome::Error(format!("invalid NUON envelope: {err}"));
                }
            };
            let Ok(rec) = env_val.as_record() else {
                return SchemaValueOutcome::Error(
                    "expected NUON record `{schema, value}` on stdin".into(),
                );
            };
            let Some(s) = rec.get("schema").and_then(|v| v.as_str().ok()) else {
                return SchemaValueOutcome::Error("envelope missing string `schema`".into());
            };
            let Some(v) = rec.get("value") else {
                return SchemaValueOutcome::Error("envelope missing `value`".into());
            };
            (s.to_string(), v.clone(), lines)
        }
        (Some(_), Some(_)) => unreachable!(),
    };

    match validate_nu_value(&nu_val, &schema_text, effective_lines) {
        Ok((docs, decoded)) => match emit {
            SchemaEmit::None => SchemaValueOutcome::Ok(None),
            SchemaEmit::Nuon => SchemaValueOutcome::Ok(Some(nusage_nu::nuon(&decoded))),
            SchemaEmit::Json => {
                if effective_lines {
                    let out = docs
                        .iter()
                        .map(|d| serde_json::to_string(d).expect("JSON Value serializes"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if out.is_empty() {
                        SchemaValueOutcome::Ok(None)
                    } else {
                        SchemaValueOutcome::Ok(Some(out))
                    }
                } else {
                    let out = serde_json::to_string(&docs[0]).expect("JSON Value serializes");
                    SchemaValueOutcome::Ok(Some(out))
                }
            }
        },
        Err(Ok(why)) => violation(why),
        Err(Err(err)) => SchemaValueOutcome::Error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::validate;

    fn file(dir: &std::path::Path, name: &str, text: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn documents_are_held_to_the_schema_and_the_schema_to_the_dialect() {
        let dir = std::env::temp_dir().join(format!("nusage-validate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let schema = file(
            &dir,
            "status.schema.json",
            r#"{"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
                "properties": {"ok": {"type": "boolean"}}, "required": ["ok"],
                "additionalProperties": false}"#,
        );
        let good = file(&dir, "good.json", r#"{"ok": true}"#);
        let bad = file(&dir, "bad.json", r#"{"ok": "yes", "extra": 1}"#);
        let broken = file(&dir, "broken.json", "{");
        assert_eq!(
            validate(&schema, &[&good], false).unwrap(),
            Vec::<String>::new()
        );
        let findings = validate(&schema, &[&good, &bad, &broken], false).unwrap();
        assert_eq!(findings.len(), 3, "{findings:?}");
        assert!(
            findings[0].starts_with(&format!("{}:/ok: ", bad.display())),
            "{findings:?}"
        );
        assert!(
            findings[1].starts_with(&format!("{}:: ", bad.display())),
            "{findings:?}"
        );
        assert!(
            findings[2].starts_with(&format!("{}: ", broken.display())),
            "{findings:?}"
        );

        // A faulty schema is no finding on the document: the check did not run. The dialect
        // judges `x-nu` too.
        for (name, text) in [
            ("faulty.schema.json", r#"{"type": "whatever"}"#),
            (
                "counted.schema.json",
                r#"{"type": "integer", "x-nu": {"type": "duration", "unit": "parsecs"}}"#,
            ),
        ] {
            let faulty = file(&dir, name, text);
            let why = validate(&faulty, &[&good], false).unwrap_err();
            assert!(
                why.starts_with(&format!("{}: ", faulty.display())),
                "{why:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_lines_are_held_line_by_line() {
        // What a jsonl output prints: every line a document, a blank line nothing.
        let dir =
            std::env::temp_dir().join(format!("nusage-validate-lines-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let schema = file(
            &dir,
            "event.schema.json",
            r#"{"type": "object", "required": ["at"], "properties": {"at": {"type": "integer"}}}"#,
        );
        let events = file(
            &dir,
            "events.jsonl",
            "{\"at\": 1}\n\n{\"at\": \"soon\"}\n{\n",
        );
        let findings = validate(&schema, &[&events], true).unwrap();
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(
            findings[0].starts_with(&format!("{}:3:/at: ", events.display())),
            "{findings:?}"
        );
        assert!(
            findings[1].starts_with(&format!("{}:4: ", events.display())),
            "{findings:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn script_path_resolves_its_declared_output_schema() {
        let dir =
            std::env::temp_dir().join(format!("nusage-validate-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        file(
            &dir,
            "item.schema.json",
            r#"{"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
                "required": ["id"], "properties": {"id": {"type": "integer"}},
                "additionalProperties": false}"#,
        );
        let script = file(
            &dir,
            "emit.nu",
            "#!/usr/bin/env nus\n#USAGE output \"jsonl\" framing=\"jsonl\" default=#true {\n#USAGE   schema file=\"item.schema.json\"\n#USAGE }\n[]\n",
        );
        let docs = file(&dir, "items.jsonl", "{\"id\": 1}\n{\"id\": \"bad\"}\n");
        // `lines = false` here proves framing="jsonl" enables line-by-line validation automatically.
        let findings = validate(&script, &[&docs], false).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].starts_with(&format!("{}:2:/id: ", docs.display())),
            "{findings:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn inline_schema_validates_documents_without_temp_files() {
        let dir =
            std::env::temp_dir().join(format!("nusage-validate-inline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let schema =
            r#"{"type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}}}"#;
        let good = file(&dir, "good.json", r#"{"id": 1}"#);
        let bad = file(&dir, "bad.json", r#"{"id": "nope"}"#);
        assert!(
            super::validate_inline(schema, &[&good], false)
                .unwrap()
                .is_empty()
        );
        let findings = super::validate_inline(schema, &[&bad], false).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].contains("/id"), "{findings:?}");
        assert!(super::validate_inline(r#"{"type":"bogus"}"#, &[&good], false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
