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
    let schema_json: Value =
        serde_json::from_str(&text).map_err(|err| format!("{}: {err}", schema.display()))?;
    let schema = Schema::new(&schema_json).map_err(|err| format!("{}: {err}", schema.display()))?;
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
}
