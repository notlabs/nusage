//! `nusage-input`: typed standard-input / pipeline-input contracts lifted from canonical `.usage.kdl` specs, overlays, and `#USAGE` script headers before `usage` parses them.
//!
//! A command declaring `nusage-input` accepts typed data on its Nushell pipeline (`$in`) and encodes it onto standard input (optionally injecting `via` argv words such as `"-"` and enforcing mutual exclusion with a `replaces="arg:file"` parameter).
//! Commands without `nusage-input` declare no pipeline input (`nothing -> ...`), so arbitrary undeclared stdin is never silently treated as a declared input.
//!
//! ```kdl
//! cmd "validate" {
//!     arg "[file]" help="Document path (omit to read from stdin)"
//!     nusage-input "json" framing="json" media_type="application/json" required=#false via="-" replaces="arg:file" {
//!         schema file="document.schema.json"
//!     }
//! }
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use usage::kdl::{KdlDocument, KdlNode};

use crate::{CommandPath, Diagnostic};

/// The KDL node name lifted from command scopes before `usage` reads the spec.
pub const NODE: &str = "nusage-input";

/// Child node inside `nusage-input` naming a custom Nushell encoding pipeline.
pub const ENCODE: &str = "nusage-encode";

/// Child node inside `nusage-input` listing exact argv words appended when stdin is supplied.
pub const VIA: &str = "nusage-via";

/// One declared `nusage-input` contract on a command or script header.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputSpec {
    /// Logical name of the input (e.g. `"json"`, `"text"`, `"stdin"`).
    pub name: String,
    /// Optional documentation from `help="..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Optional KDL type annotation `(T)"name"` on the positional name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
    /// Optional framing (`"text"`, `"json"`, `"jsonl"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framing: Option<String>,
    /// Optional IANA media type (e.g. `"application/json"`, `"text/csv"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// Whether pipeline input is mandatory (default `false` when omitted).
    #[serde(default)]
    pub required: bool,
    /// Extra argv words passed to a binary when stdin is supplied (e.g. `["-"]`, `["--file", "-"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
    /// Parameter replaced when stdin is supplied (`"arg:<name>"` or `"flag:<name>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// Resolved JSON Schema text from child `schema "..."` or `schema file="..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Custom Nushell encoding pipeline from child `nusage-encode "..."`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode: Option<String>,
    /// When `true`, suppresses an ancestor's `nusage-input` on this subcommand.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide: bool,
    /// 1-based line number in the declaring source, when known.
    #[serde(default)]
    pub line: usize,
}

/// Declared `nusage-input` nodes keyed by command path (empty path = spec root).
pub type CommandInputs = BTreeMap<CommandPath, InputSpec>;

/// Resolve the effective `nusage-input` for `path` by walking from `path` up to the root.
/// The nearest declaration wins; `hide=#true` suppresses any inherited declaration.
pub fn effective_input(all: &CommandInputs, path: &CommandPath) -> Option<InputSpec> {
    let mut words = path.words().to_vec();
    loop {
        if let Some(spec) = all.get(&CommandPath(words.clone())) {
            return (!spec.hide).then(|| spec.clone());
        }
        if words.is_empty() {
            return None;
        }
        words.pop();
    }
}

/// Lift every `nusage-input` node out of `doc` (root and nested `cmd` blocks) before `usage` reads it, resolving `schema file="..."` against `file`'s directory (and any `extra_dirs`).
pub(crate) fn lift(
    doc: &mut KdlDocument,
    file: &Path,
    extra_dirs: &[PathBuf],
    line_of: &impl Fn(usize) -> usize,
) -> Result<CommandInputs, Diagnostic> {
    let mut found = CommandInputs::new();
    let base_dir = file.parent().unwrap_or(Path::new("."));
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        base_dir,
        extra_dirs,
        true,
        line_of,
        &mut found,
    )?;
    Ok(found)
}

/// Parse declared `#NUSAGE nusage-input` directly from a script's source text without loading external schema files from disk (used for static planning and contract checks).
pub fn parse_script_header_input(
    source: &str,
    file: &Path,
) -> Result<Option<InputSpec>, Diagnostic> {
    let lines = crate::header::extract_nusage_lines(file, source)?;
    if lines.is_empty() {
        return Ok(None);
    }
    let mut offsets = Vec::with_capacity(lines.len());
    let mut kdl = String::new();
    for (line, text) in &lines {
        offsets.push((kdl.len(), *line));
        kdl.push_str(text);
        kdl.push('\n');
    }
    let first_line = lines.first().map(|(l, _)| *l).unwrap_or(1);
    let mut doc: KdlDocument = kdl.parse().map_err(|err| {
        Diagnostic::new(file, format!("`#NUSAGE` header is not valid KDL: {err}"))
            .at_line(first_line)
    })?;
    let line_of = |offset: usize| {
        offsets
            .iter()
            .take_while(|(start, _)| *start <= offset)
            .last()
            .map(|(_, line)| *line)
            .unwrap_or(first_line)
    };
    let mut found = CommandInputs::new();
    let base_dir = file.parent().unwrap_or(Path::new("."));
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        base_dir,
        &[],
        false,
        &line_of,
        &mut found,
    )?;
    Ok(effective_input(&found, &CommandPath::root()))
}

#[allow(clippy::too_many_arguments)]
fn lift_nodes(
    nodes: &mut Vec<KdlNode>,
    path: &CommandPath,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line_of: &impl Fn(usize) -> usize,
    found: &mut CommandInputs,
) -> Result<(), Diagnostic> {
    let mut lifted: Vec<KdlNode> = Vec::new();
    let mut kept: Vec<KdlNode> = Vec::new();
    let mut place: Option<String> = None;

    for mut node in nodes.drain(..) {
        match node.name().value() {
            NODE => {
                if place.is_none() {
                    place = node.format().map(|f| f.leading.clone());
                }
                lifted.push(node);
            }
            "cmd" => {
                if let (Some(leading), Some(format)) = (place.take(), node.format_mut()) {
                    format.leading = leading;
                }
                if let Some(name) = first_arg(&node) {
                    let child_path = path.child(&name);
                    if let Some(children) = node.children_mut() {
                        lift_nodes(
                            children.nodes_mut(),
                            &child_path,
                            file,
                            base_dir,
                            extra_dirs,
                            load_schemas,
                            line_of,
                            found,
                        )?;
                        if children.nodes().is_empty() {
                            node.clear_children();
                        }
                    }
                }
                kept.push(node);
            }
            _ => {
                if let (Some(leading), Some(format)) = (place.take(), node.format_mut()) {
                    format.leading = leading;
                }
                kept.push(node);
            }
        }
    }
    *nodes = kept;

    let [node] = lifted.as_slice() else {
        return if lifted.is_empty() {
            Ok(())
        } else {
            Err(at(
                path,
                file,
                line_of(lifted[1].span().offset()),
                "declared more than once on the same command",
            ))
        };
    };

    let line = line_of(node.span().offset());
    let spec = parse_input_node(
        node,
        path,
        file,
        base_dir,
        extra_dirs,
        load_schemas,
        line,
        line_of,
    )?;
    found.insert(path.clone(), spec);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_input_node(
    node: &KdlNode,
    path: &CommandPath,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line: usize,
    line_of: &impl Fn(usize) -> usize,
) -> Result<InputSpec, Diagnostic> {
    let mut name: Option<String> = None;
    let mut ty: Option<String> = None;
    let mut help: Option<String> = None;
    let mut framing: Option<String> = None;
    let mut media_type: Option<String> = None;
    let mut required = false;
    let mut via_prop: Option<Vec<String>> = None;
    let mut replaces: Option<String> = None;
    let mut hide = false;

    for entry in node.entries() {
        match entry.name() {
            None => {
                if name.is_some() {
                    return Err(at(
                        path,
                        file,
                        line,
                        "takes a single input name positional argument",
                    ));
                }
                let Some(raw) = entry.value().as_string() else {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!("name must be a string, got `{}`", entry.value()),
                    ));
                };
                if raw.trim().is_empty() {
                    return Err(at(path, file, line, "input name must be non-empty"));
                }
                name = Some(raw.to_string());
                ty = entry.ty().map(|t| t.value().to_string());
            }
            Some(prop) => match prop.value() {
                "help" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `help` must be a string, got `{}`", entry.value()),
                        ));
                    };
                    help = Some(val.to_string());
                }
                "framing" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `framing` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    if !matches!(val, "text" | "json" | "jsonl") {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("unknown framing `{val}` (expected text, json, or jsonl)"),
                        ));
                    }
                    framing = Some(val.to_string());
                }
                "media_type" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `media_type` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    media_type = Some(val.to_string());
                }
                "required" => {
                    let Some(val) = entry.value().as_bool() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `required` must be a boolean, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    required = val;
                }
                "via" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `via` must be a string, got `{}`", entry.value()),
                        ));
                    };
                    let words: Vec<String> = val.split_whitespace().map(str::to_string).collect();
                    if words.is_empty() {
                        return Err(at(
                            path,
                            file,
                            line,
                            "property `via` must name at least one word",
                        ));
                    }
                    via_prop = Some(words);
                }
                "replaces" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `replaces` must be a string, got `{}`",
                                entry.value()
                            ),
                        ));
                    };
                    if !val.starts_with("arg:") && !val.starts_with("flag:") {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!(
                                "property `replaces` must start with `arg:` or `flag:`, got `{val}`"
                            ),
                        ));
                    }
                    replaces = Some(val.to_string());
                }
                "hide" => {
                    let Some(val) = entry.value().as_bool() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `hide` must be a boolean, got `{}`", entry.value()),
                        ));
                    };
                    hide = val;
                }
                other => {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!(
                            "unknown property `{other}` (expected framing, media_type, required, via, replaces, help, or hide)"
                        ),
                    ));
                }
            },
        }
    }

    let mut has_schema = false;
    let mut schema: Option<String> = None;
    let mut encode: Option<String> = None;
    let mut via_child: Option<Vec<String>> = None;

    if let Some(children) = node.children() {
        for child in children.nodes() {
            let child_line = line_of(child.span().offset());
            match child.name().value() {
                "schema" => {
                    if has_schema {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            "declared `schema` more than once",
                        ));
                    }
                    has_schema = true;
                    schema = read_schema_child(
                        child,
                        path,
                        file,
                        base_dir,
                        extra_dirs,
                        load_schemas,
                        child_line,
                    )?;
                }
                ENCODE => {
                    if encode.is_some() {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("declared `{ENCODE}` more than once"),
                        ));
                    }
                    let Some(pipeline) = first_arg(child) else {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("`{ENCODE}` requires a Nushell pipeline string"),
                        ));
                    };
                    encode = Some(pipeline);
                }
                VIA => {
                    if via_child.is_some() {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("declared `{VIA}` more than once"),
                        ));
                    }
                    let mut words = Vec::new();
                    for e in child.entries() {
                        if e.name().is_some() {
                            return Err(at(
                                path,
                                file,
                                child_line,
                                &format!("`{VIA}` takes positional words, not properties"),
                            ));
                        }
                        let Some(w) = e.value().as_string() else {
                            return Err(at(
                                path,
                                file,
                                child_line,
                                &format!("`{VIA}` words must be strings, got `{}`", e.value()),
                            ));
                        };
                        words.push(w.to_string());
                    }
                    if words.is_empty() {
                        return Err(at(
                            path,
                            file,
                            child_line,
                            &format!("`{VIA}` must list at least one argv word"),
                        ));
                    }
                    via_child = Some(words);
                }
                other => {
                    return Err(at(
                        path,
                        file,
                        child_line,
                        &format!(
                            "unknown child node `{other}` (expected `schema`, `{ENCODE}`, or `{VIA}`)"
                        ),
                    ));
                }
            }
        }
    }

    if via_prop.is_some() && via_child.is_some() {
        return Err(at(
            path,
            file,
            line,
            &format!("cannot declare both `via=` property and `{VIA}` child"),
        ));
    }

    if !hide && ty.is_some() && has_schema {
        return Err(at(
            path,
            file,
            line,
            "cannot declare both a KDL type annotation and a `schema` child",
        ));
    }

    let name = match name {
        Some(n) => n,
        None if hide => "stdin".to_string(),
        None => return Err(at(path, file, line, "missing input name")),
    };

    Ok(InputSpec {
        name,
        help,
        ty,
        framing,
        media_type,
        required,
        via: via_child.or(via_prop).unwrap_or_default(),
        replaces,
        schema,
        encode,
        hide,
        line,
    })
}

fn read_schema_child(
    child: &KdlNode,
    path: &CommandPath,
    file: &Path,
    base_dir: &Path,
    extra_dirs: &[PathBuf],
    load_schemas: bool,
    line: usize,
) -> Result<Option<String>, Diagnostic> {
    let mut inline: Option<String> = None;
    let mut file_prop: Option<String> = None;

    for entry in child.entries() {
        match entry.name() {
            None => {
                if inline.is_some() {
                    return Err(at(
                        path,
                        file,
                        line,
                        "`schema` takes a single inline schema string",
                    ));
                }
                let Some(s) = entry.value().as_string() else {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!("`schema` value must be a string, got `{}`", entry.value()),
                    ));
                };
                inline = Some(s.to_string());
            }
            Some(prop) if prop.value() == "file" => {
                let Some(s) = entry.value().as_string() else {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!(
                            "`schema file=` must be a string path, got `{}`",
                            entry.value()
                        ),
                    ));
                };
                file_prop = Some(s.to_string());
            }
            Some(prop) => {
                return Err(at(
                    path,
                    file,
                    line,
                    &format!("`schema`: unknown property `{}`", prop.value()),
                ));
            }
        }
    }

    match (inline, file_prop) {
        (Some(_), Some(_)) => Err(at(
            path,
            file,
            line,
            "`schema` cannot specify both inline JSON and `file=`",
        )),
        (None, None) => Err(at(
            path,
            file,
            line,
            "`schema` requires inline JSON or `file=\"...\"`",
        )),
        (Some(s), None) => Ok(Some(s)),
        (None, Some(rel)) => {
            if !load_schemas {
                return Ok(None);
            }
            let p = Path::new(&rel);
            let candidates: Vec<PathBuf> = if p.is_absolute() {
                vec![p.to_path_buf()]
            } else {
                let mut dirs = vec![base_dir.join(p)];
                for dir in extra_dirs {
                    dirs.push(dir.join(p));
                }
                dirs
            };
            for candidate in &candidates {
                if let Ok(text) = fs::read_to_string(candidate) {
                    return Ok(Some(text));
                }
            }
            Err(at(
                path,
                file,
                line,
                &format!("cannot read schema file `{rel}`"),
            ))
        }
    }
}

fn at(path: &CommandPath, file: &Path, line: usize, what: &str) -> Diagnostic {
    let command = if path.is_root() {
        String::new()
    } else {
        format!("`{path}`: ")
    };
    let diag = Diagnostic::new(file, format!("{command}`{NODE}`: {what}"));
    if line > 0 { diag.at_line(line) } else { diag }
}

fn first_arg(node: &KdlNode) -> Option<String> {
    node.entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.value().as_string().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifts_input_nodes_and_preserves_canonical_kdl() {
        let src = r#"name "demo"
bin "demo"
cmd "validate" {
    arg "[file]"
    nusage-input ("record<id: int>")"json" framing="json" media_type="application/json" required=#false via="-" replaces="arg:file" help="Document on stdin"
}
cmd "pipe" {
    nusage-input "csv" media_type="text/csv" required=#true {
        nusage-encode "to csv --noheaders"
        nusage-via "--stdin" "-"
    }
}
"#;
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        let mut doc: KdlDocument = src.parse().unwrap();
        let found = lift(&mut doc, Path::new("demo.usage.kdl"), &[], &line_of(src)).unwrap();
        let rest = doc.to_string();
        assert!(!rest.contains(NODE), "{rest}");
        assert!(!rest.contains(ENCODE), "{rest}");
        assert!(!rest.contains(VIA), "{rest}");

        let val = &found[&CommandPath::root().child("validate")];
        assert_eq!(val.name, "json");
        assert_eq!(val.ty.as_deref(), Some("record<id: int>"));
        assert_eq!(val.framing.as_deref(), Some("json"));
        assert_eq!(val.media_type.as_deref(), Some("application/json"));
        assert!(!val.required);
        assert_eq!(val.via, vec!["-"]);
        assert_eq!(val.replaces.as_deref(), Some("arg:file"));
        assert_eq!(val.line, 5);

        let pipe = &found[&CommandPath::root().child("pipe")];
        assert!(pipe.required);
        assert_eq!(pipe.encode.as_deref(), Some("to csv --noheaders"));
        assert_eq!(pipe.via, vec!["--stdin", "-"]);
        assert_eq!(pipe.line, 8);

        // When load_schemas == false (parse_script_header_input), external `schema file=` yields `None` (not `Some("")`) and tracks real script line numbers.
        let script = "#!/usr/bin/env nus\n# comment\n#NUSAGE nusage-input \"doc\" framing=\"json\" {\n#NUSAGE     schema file=\"missing.schema.json\"\n#NUSAGE }\n";
        let parsed = parse_script_header_input(script, Path::new("s.nu"))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.schema, None);
        assert_eq!(parsed.line, 3);
    }

    #[test]
    fn effective_input_inherits_and_hides() {
        let mut all = CommandInputs::new();
        all.insert(
            CommandPath::root(),
            InputSpec {
                name: "json".into(),
                help: None,
                ty: None,
                framing: Some("json".into()),
                media_type: None,
                required: false,
                via: vec!["-".into()],
                replaces: None,
                schema: None,
                encode: None,
                hide: false,
                line: 0,
            },
        );
        all.insert(
            CommandPath::root().child("status"),
            InputSpec {
                name: "stdin".into(),
                help: None,
                ty: None,
                framing: None,
                media_type: None,
                required: false,
                via: vec![],
                replaces: None,
                schema: None,
                encode: None,
                hide: true,
                line: 0,
            },
        );
        assert_eq!(
            effective_input(&all, &CommandPath::root().child("apply"))
                .unwrap()
                .name,
            "json"
        );
        assert!(effective_input(&all, &CommandPath::root().child("status")).is_none());
    }

    #[test]
    fn rejects_invalid_input_nodes() {
        for (src, expected) in [
            (r#"nusage-input"#, "missing input name"),
            (r#"nusage-input "x" framing="xml""#, "unknown framing"),
            (
                r#"nusage-input "x" replaces="file""#,
                "must start with `arg:`",
            ),
            (
                r#"nusage-input (string)"x" { schema "{\"type\":\"string\"}" }"#,
                "both a KDL type annotation and a `schema`",
            ),
            (
                r#"nusage-input "x" via="-" { nusage-via "-" }"#,
                "both `via=` property and `nusage-via` child",
            ),
            (r#"nusage-input "a"; nusage-input "b""#, "more than once"),
        ] {
            let line_of = |offset: usize| src[..offset.min(src.len())].matches('\n').count() + 1;
            let mut doc: KdlDocument = src.parse().unwrap();
            let err = lift(&mut doc, Path::new("spec.kdl"), &[], &line_of).unwrap_err();
            assert!(err.to_string().contains(expected), "{src}: {err}");
            assert_eq!(err.line, Some(1), "{src}: {err:?}");
        }
    }
}
