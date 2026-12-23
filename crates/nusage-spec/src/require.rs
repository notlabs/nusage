//! `nusage-require`: capability requirements lifted from canonical `.usage.kdl` specs, overlays, and `#USAGE` script headers before `usage` parses them.
//!
//! Requirements are strictly separate from [`crate::effect::EffectSpec`]:
//!
//! - `nusage-require` describes what the host context must supply (`credential:github`, `env:MISE_TASK_NAME`, `task-context`, `network`, etc.).
//! - `nusage-effect` describes what execution may perform (`observe network`, `write workspace`, etc.).
//!
//! Supplying a capability satisfies a requirement (moving an `OpenAnalysis` toward `ClosedAnalysis`) without erasing external effects.
//!
//! ```kdl
//! cmd "pr" {
//!     nusage-require "env:GH_TOKEN" secret=#true help="GitHub API token"
//!     cmd "list" {
//!         nusage-effect "observe" authority="network"
//!     }
//! }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use usage::kdl::{KdlDocument, KdlNode, KdlValue};

use crate::{CommandPath, Diagnostic};

/// The KDL node name lifted from command scopes before `usage` reads the spec.
pub const NODE: &str = "nusage-require";

/// One declared `nusage-require` capability on a command or script header.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct RequirementSpec {
    /// Capability identifier (e.g. `"credential:github"`, `"task-context"`, `"env:GH_TOKEN"`).
    pub capability: String,
    /// Optional environment variable name that satisfies this capability when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// When `true`, the variable holds a secret, so no parameter takes its value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// When `true`, suppresses an ancestor's requirement of the same capability name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide: bool,
    /// 1-based line number in the declaring source, when known.
    #[serde(default)]
    pub line: usize,
}

impl RequirementSpec {
    /// Canonical single-line `@usage` attribute spelling carried on generated Nu definitions.
    pub fn attr_text(&self) -> String {
        let mut out = format!("{NODE} {:?}", self.capability);
        if let Some(env) = &self.env {
            out.push_str(&format!(" env={env:?}"));
        }
        if self.secret {
            out.push_str(" secret=#true");
        }
        out
    }

    /// The environment variable that supplies this capability, from `env=` or a capability written `env:NAME`.
    pub fn variable(&self) -> Option<&str> {
        self.env
            .as_deref()
            .or_else(|| self.capability.strip_prefix("env:"))
    }

    /// What a script that cannot start reports.
    /// `None` when no variable shows whether the host supplies the capability.
    pub fn unmet(&self) -> Option<String> {
        let variable = self.variable()?;
        let help = self
            .help
            .as_deref()
            .map(|help| format!(" ({help})"))
            .unwrap_or_default();
        Some(format!(
            "missing requirement `{}`: set `{variable}`{help}",
            self.capability
        ))
    }
}

/// Declared `nusage-require` nodes keyed by command path (empty path = spec root).
pub type CommandRequirements = BTreeMap<CommandPath, Vec<RequirementSpec>>;

/// Resolve effective `nusage-require` capabilities for `path` by walking ancestors root -> `path`.
/// Child declarations with the same `capability` override ancestors; `hide=#true` suppresses one.
pub fn effective_requirements(
    all: &CommandRequirements,
    path: &CommandPath,
) -> Vec<RequirementSpec> {
    let mut resolved: Vec<RequirementSpec> = Vec::new();
    let words = path.words();
    for depth in 0..=words.len() {
        let ancestor = CommandPath(words[..depth].to_vec());
        let Some(entries) = all.get(&ancestor) else {
            continue;
        };
        for spec in entries {
            if spec.hide {
                resolved.retain(|existing| existing.capability != spec.capability);
            } else if let Some(existing) = resolved
                .iter_mut()
                .find(|existing| existing.capability == spec.capability)
            {
                *existing = spec.clone();
            } else {
                resolved.push(spec.clone());
            }
        }
    }
    resolved
}

/// Lift every `nusage-require` node out of `doc` (root and nested `cmd` blocks) before `usage` reads it.
pub(crate) fn lift(
    doc: &mut KdlDocument,
    file: &Path,
    line_of: &impl Fn(usize) -> usize,
) -> Result<CommandRequirements, Diagnostic> {
    let mut found = CommandRequirements::new();
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        line_of,
        &mut found,
    )?;
    Ok(found)
}

/// Parse `nusage-require` declarations from a standalone KDL catalog or `.usage.kdl` file.
pub fn parse_catalog_kdl(kdl: &str, file: &Path) -> Result<CommandRequirements, Diagnostic> {
    let mut doc: KdlDocument = kdl
        .parse()
        .map_err(|err| Diagnostic::new(file, format!("not valid KDL: {err}")))?;
    let bin = doc.nodes().iter().find_map(|node| {
        (node.name().value() == "bin")
            .then(|| first_arg(node))
            .flatten()
    });
    let line_of = |offset: usize| kdl[..offset.min(kdl.len())].matches('\n').count() + 1;
    let raw = lift(&mut doc, file, &line_of)?;
    if let Some(bin_name) = bin {
        let mut prefixed = CommandRequirements::new();
        for (path, specs) in raw {
            let mut words = Vec::with_capacity(path.words().len() + 1);
            words.push(bin_name.clone());
            words.extend(path.words().iter().cloned());
            prefixed.insert(CommandPath(words), specs);
        }
        Ok(prefixed)
    } else {
        Ok(raw)
    }
}

/// Parse declared `#NUSAGE nusage-require` capabilities directly from a script's source text.
pub fn parse_script_header_requirements(
    source: &str,
    file: &Path,
) -> Result<Vec<RequirementSpec>, Diagnostic> {
    let lines = crate::header::extract_nusage_lines(file, source)?;
    if lines.is_empty() {
        return Ok(Vec::new());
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
    let found = lift(&mut doc, file, &line_of)?;
    Ok(effective_requirements(&found, &CommandPath::root()))
}

fn lift_nodes(
    nodes: &mut Vec<KdlNode>,
    path: &CommandPath,
    file: &Path,
    line_of: &impl Fn(usize) -> usize,
    found: &mut CommandRequirements,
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
                        lift_nodes(children.nodes_mut(), &child_path, file, line_of, found)?;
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

    if lifted.is_empty() {
        return Ok(());
    }

    let mut specs = Vec::with_capacity(lifted.len());
    let mut seen = BTreeSet::new();
    for node in &lifted {
        let line = line_of(node.span().offset());
        let spec = parse_require_node(node, path, file, line)?;
        if !seen.insert(spec.capability.clone()) {
            return Err(at(
                path,
                file,
                line,
                &format!(
                    "capability `{}` declared more than once on the same command",
                    spec.capability
                ),
            ));
        }
        specs.push(spec);
    }
    found.entry(path.clone()).or_default().extend(specs);
    Ok(())
}

fn parse_require_node(
    node: &KdlNode,
    path: &CommandPath,
    file: &Path,
    line: usize,
) -> Result<RequirementSpec, Diagnostic> {
    if node.children().is_some() {
        return Err(at(
            path,
            file,
            line,
            "takes a capability string and properties, not children",
        ));
    }
    let mut capability: Option<String> = None;
    let mut env: Option<String> = None;
    let mut secret = false;
    let mut help: Option<String> = None;
    let mut hide = false;
    let boolean = |name: &str, value: &KdlValue| {
        value.as_bool().ok_or_else(|| {
            at(
                path,
                file,
                line,
                &format!("property `{name}` must be a boolean, got `{value}`"),
            )
        })
    };

    for entry in node.entries() {
        match entry.name() {
            None => {
                if capability.is_some() {
                    return Err(at(
                        path,
                        file,
                        line,
                        "takes a single capability positional argument",
                    ));
                }
                let Some(raw) = entry.value().as_string() else {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!("capability must be a string, got `{}`", entry.value()),
                    ));
                };
                if raw.trim().is_empty() || raw.contains(char::is_whitespace) {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!(
                            "capability `{raw}` must be a non-empty identifier without whitespace"
                        ),
                    ));
                }
                capability = Some(raw.to_string());
            }
            Some(prop) => match prop.value() {
                "env" => {
                    let Some(val) = entry.value().as_string() else {
                        return Err(at(
                            path,
                            file,
                            line,
                            &format!("property `env` must be a string, got `{}`", entry.value()),
                        ));
                    };
                    if val.trim().is_empty() {
                        return Err(at(path, file, line, "property `env` must be non-empty"));
                    }
                    env = Some(val.to_string());
                }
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
                "secret" => secret = boolean("secret", entry.value())?,
                "hide" => hide = boolean("hide", entry.value())?,
                other => {
                    return Err(at(
                        path,
                        file,
                        line,
                        &format!(
                            "unknown property `{other}` (expected env, secret, help, or hide)"
                        ),
                    ));
                }
            },
        }
    }

    let Some(capability) = capability else {
        return Err(at(path, file, line, "missing capability name"));
    };

    let spec = RequirementSpec {
        capability,
        env,
        secret,
        help,
        hide,
        line,
    };
    if spec.secret && spec.variable().is_none() {
        return Err(at(
            path,
            file,
            line,
            "`secret` is about a variable, so name it with `env` or as `env:NAME`",
        ));
    }
    Ok(spec)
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
    fn lifts_requirements_and_resolves_inheritance() {
        let src = r#"name "gh"
bin "gh"
nusage-require "credential:github" env="GH_TOKEN" help="GitHub auth"
cmd "pr" {
    nusage-require "network"
    cmd "list" {
        nusage-effect "observe" authority="network"
    }
    cmd "help-local" {
        nusage-require "network" hide=#true
        nusage-require "credential:github" hide=#true
    }
}
"#;
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        let mut doc: KdlDocument = src.parse().unwrap();
        let found = lift(&mut doc, Path::new("gh.usage.kdl"), &line_of(src)).unwrap();
        let rest = doc.to_string();
        assert!(!rest.contains(NODE), "{rest}");

        let list_reqs =
            effective_requirements(&found, &CommandPath::root().child("pr").child("list"));
        let caps: Vec<&str> = list_reqs.iter().map(|r| r.capability.as_str()).collect();
        assert_eq!(caps, ["credential:github", "network"]);
        assert_eq!(list_reqs[0].env.as_deref(), Some("GH_TOKEN"));
        assert_eq!(list_reqs[0].line, 3);
        assert_eq!(list_reqs[1].line, 5);

        let local_reqs =
            effective_requirements(&found, &CommandPath::root().child("pr").child("help-local"));
        assert!(local_reqs.is_empty());

        let script = "#!/usr/bin/env nus\n# comment\n#NUSAGE nusage-require \"net\"\n";
        let script_reqs = parse_script_header_requirements(script, Path::new("s.nu")).unwrap();
        assert_eq!(script_reqs.len(), 1);
        assert_eq!(script_reqs[0].line, 3);
    }

    #[test]
    fn a_generated_definition_keeps_the_mark_of_a_secret() {
        for (declared, secret) in [
            (r#"nusage-require "env:KEY" secret=#true"#, true),
            (r#"nusage-require "db" env="KEY" secret=#true"#, true),
            (r#"nusage-require "env:KEY""#, false),
        ] {
            let source = format!("#!/usr/bin/env nus\n#NUSAGE {declared}\n");
            let found = parse_script_header_requirements(&source, Path::new("s.nu")).unwrap();
            assert_eq!(found[0].secret, secret);
            assert_eq!(found[0].variable(), Some("KEY"));
            assert_eq!(found[0].attr_text(), declared);
        }
    }

    #[test]
    fn rejects_invalid_require_nodes() {
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        for (src, expected) in [
            (r#"nusage-require"#, "missing capability"),
            (r#"nusage-require "has space""#, "without whitespace"),
            (r#"nusage-require "net" bogus="1""#, "unknown property"),
            (
                r#"nusage-require "env:KEY" secret="yes""#,
                "must be a boolean",
            ),
            (r#"nusage-require "net" secret=#true"#, "name it with `env`"),
            (
                r#"nusage-require "net"; nusage-require "net""#,
                "more than once",
            ),
        ] {
            let mut doc: KdlDocument = src.parse().unwrap();
            let err = lift(&mut doc, Path::new("spec.kdl"), &line_of(src)).unwrap_err();
            assert!(err.to_string().contains(expected), "{src}: {err}");
            assert_eq!(err.line, Some(1), "{src}: {err:?}");
        }
    }
}
