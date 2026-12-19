//! `nusage-effect`: static effect & external-authority metadata lifted from canonical `.usage.kdl` specs before `usage` parses them.
//!
//! Effect kinds form a monotone lattice: `pure (0) < read/workspace (1) < write/workspace (2) < observe(authority) (3) < mutate(authority) (4) < unknown (5)`
//!
//! ```kdl
//! cmd "jj" {
//!     nusage-effect "read" authority="workspace"
//!     cmd "git" {
//!         cmd "fetch" { nusage-effect "observe" authority="network" }
//!         cmd "push"  { nusage-effect "mutate"  authority="network" }
//!     }
//! }
//! cmd "mergiraf" {
//!     cmd "merge" {
//!         nusage-effect "pure" authority="workspace" reads="arg:0,arg:1,arg:2" writes="flag:-o,--output"
//!     }
//! }
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use usage::kdl::{KdlDocument, KdlNode};

use crate::{CommandPath, Diagnostic};

/// The KDL node name lifted from command scopes before `usage` reads the spec.
pub const NODE: &str = "nusage-effect";

/// Effect classification of a command or Nushell builtin.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    Pure,
    Read,
    Write,
    Delegate,
    Observe,
    Mutate,
    Unknown,
}

impl EffectKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pure" => Some(Self::Pure),
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "delegate" => Some(Self::Delegate),
            "observe" => Some(Self::Observe),
            "mutate" => Some(Self::Mutate),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pure => "pure",
            Self::Read => "read",
            Self::Write => "write",
            Self::Delegate => "delegate",
            Self::Observe => "observe",
            Self::Mutate => "mutate",
            Self::Unknown => "unknown",
        }
    }

    /// Monotone lattice rank: `0 = pure`, `1 = workspace read / delegate`, `2 = workspace write`, `3 = observe`, `4 = mutate`, `5 = unknown`.
    pub fn rank(self, authority: &str) -> u8 {
        match self {
            Self::Pure => 0,
            Self::Delegate => 1,
            Self::Read => {
                if authority == "workspace" {
                    1
                } else {
                    3
                }
            }
            Self::Write => {
                if authority == "workspace" {
                    2
                } else {
                    4
                }
            }
            Self::Observe => 3,
            Self::Mutate => 4,
            Self::Unknown => 5,
        }
    }
}

/// Static effect & I/O binding metadata attached to a command path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EffectSpec {
    pub kind: EffectKind,
    pub authority: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
}

impl EffectSpec {
    pub fn rank(&self) -> u8 {
        self.kind.rank(&self.authority)
    }

    /// Auto-derive an HTTP effect from an `.http.kdl` request method.
    pub fn from_http_method(method: &str) -> Self {
        let kind = match method.to_ascii_lowercase().as_str() {
            "get" | "head" | "options" => EffectKind::Observe,
            _ => EffectKind::Mutate,
        };
        Self {
            kind,
            authority: "network".to_string(),
            reads: Vec::new(),
            writes: Vec::new(),
        }
    }

    /// Derive a static effect from Usage's native `effect="read" | "write" | "destructive"`.
    pub fn from_usage_effect(effect: usage::SpecCommandEffect) -> Self {
        let kind = match effect {
            usage::SpecCommandEffect::Read => EffectKind::Read,
            usage::SpecCommandEffect::Write => EffectKind::Write,
            usage::SpecCommandEffect::Destructive => EffectKind::Mutate,
        };
        Self {
            kind,
            authority: "workspace".to_string(),
            reads: Vec::new(),
            writes: Vec::new(),
        }
    }
}

/// Declared `nusage-effect` nodes keyed by command path (empty path = spec root).
pub type CommandEffects = BTreeMap<CommandPath, EffectSpec>;

/// Lift every `nusage-effect` node out of `doc` (root and nested `cmd` blocks) before `usage` reads it.
pub(crate) fn lift(
    doc: &mut KdlDocument,
    file: &Path,
    line_of: &impl Fn(usize) -> usize,
) -> Result<CommandEffects, Diagnostic> {
    let mut found = CommandEffects::new();
    lift_nodes(
        doc.nodes_mut(),
        &CommandPath::root(),
        file,
        line_of,
        &mut found,
    )?;
    Ok(found)
}

/// Parse `nusage-effect` declarations from a standalone KDL catalog or `.usage.kdl` file without running `usage::Spec` validation (supports multi-tool catalog files with multiple top-level `cmd`s).
pub fn parse_catalog_kdl(kdl: &str, file: &Path) -> Result<CommandEffects, Diagnostic> {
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
        let mut prefixed = CommandEffects::new();
        for (path, spec) in raw {
            let mut words = Vec::with_capacity(path.words().len() + 1);
            words.push(bin_name.clone());
            words.extend(path.words().iter().cloned());
            prefixed.insert(CommandPath(words), spec);
        }
        Ok(prefixed)
    } else {
        Ok(raw)
    }
}

fn lift_nodes(
    nodes: &mut Vec<KdlNode>,
    path: &CommandPath,
    file: &Path,
    line_of: &impl Fn(usize) -> usize,
    found: &mut CommandEffects,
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

    let at = |node: &KdlNode, what: &str| {
        let command = if path.is_root() {
            String::new()
        } else {
            format!("`{path}`: ")
        };
        let diag = Diagnostic::new(file, format!("{command}`{NODE}`: {what}"));
        let line = line_of(node.span().offset());
        if line > 0 { diag.at_line(line) } else { diag }
    };

    let [node] = lifted.as_slice() else {
        return if lifted.is_empty() {
            Ok(())
        } else {
            Err(at(
                &lifted[1],
                "declared more than once on the same command",
            ))
        };
    };

    if node.children().is_some() {
        return Err(at(node, "takes a kind and properties, not children"));
    }

    let mut kind: Option<EffectKind> = None;
    let mut authority = "workspace".to_string();
    let mut reads = Vec::new();
    let mut writes = Vec::new();

    for entry in node.entries() {
        match entry.name() {
            None => {
                if kind.is_some() {
                    return Err(at(node, "takes a single effect kind positional argument"));
                }
                let Some(raw) = entry.value().as_string() else {
                    return Err(at(
                        node,
                        &format!("kind must be a string, got `{}`", entry.value()),
                    ));
                };
                let Some(parsed) = EffectKind::parse(raw) else {
                    return Err(at(
                        node,
                        &format!(
                            "unknown effect kind `{raw}` (expected pure, read, write, observe, mutate, delegate, or unknown)"
                        ),
                    ));
                };
                kind = Some(parsed);
            }
            Some(prop) => {
                let Some(val) = entry.value().as_string() else {
                    return Err(at(
                        node,
                        &format!(
                            "property `{}` must be a string, got `{}`",
                            prop.value(),
                            entry.value()
                        ),
                    ));
                };
                match prop.value() {
                    "authority" => authority = val.to_string(),
                    "reads" => {
                        reads = val
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    "writes" => {
                        writes = val
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                    }
                    other => {
                        return Err(at(
                            node,
                            &format!(
                                "unknown property `{other}` (expected authority, reads, or writes)"
                            ),
                        ));
                    }
                }
            }
        }
    }

    let Some(kind) = kind else {
        return Err(at(node, "missing effect kind"));
    };

    found.insert(
        path.clone(),
        EffectSpec {
            kind,
            authority,
            reads,
            writes,
        },
    );
    Ok(())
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
    fn lifts_effects_and_clears_empty_cmd_blocks() {
        let src = r#"name "jj"
bin "jj"
nusage-effect "read" authority="workspace"
cmd "git" {
    cmd "fetch" { nusage-effect "observe" authority="network" }
    cmd "push" {
        nusage-effect "mutate" authority="network"
    }
}
cmd "merge" {
    nusage-effect "pure" authority="workspace" reads="arg:0,arg:1" writes="flag:-o,--output"
    flag "-o --output <file>"
}
"#;
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        let mut doc: KdlDocument = src.parse().unwrap();
        let found = lift(&mut doc, Path::new("jj.usage.kdl"), &line_of(src)).unwrap();
        let rest = doc.to_string();
        assert!(!rest.contains(NODE), "{rest}");
        assert_eq!(found[&CommandPath::root()].kind, EffectKind::Read);
        assert_eq!(
            found[&CommandPath::root().child("git").child("fetch")],
            EffectSpec {
                kind: EffectKind::Observe,
                authority: "network".into(),
                reads: vec![],
                writes: vec![],
            }
        );
        assert_eq!(
            found[&CommandPath::root().child("merge")].reads,
            vec!["arg:0", "arg:1"]
        );
        assert_eq!(
            found[&CommandPath::root().child("merge")].writes,
            vec!["flag:-o", "--output"]
        );
    }

    #[test]
    fn rejects_invalid_effect_nodes() {
        fn line_of(text: &str) -> impl Fn(usize) -> usize + '_ {
            move |offset: usize| text[..offset.min(text.len())].matches('\n').count() + 1
        }
        for (src, expected) in [
            (r#"nusage-effect "bogus""#, "unknown effect kind"),
            (r#"nusage-effect"#, "missing effect kind"),
            (r#"nusage-effect "pure" extra="x""#, "unknown property"),
            (
                r#"nusage-effect "pure"; nusage-effect "read""#,
                "more than once",
            ),
        ] {
            let mut doc: KdlDocument = src.parse().unwrap();
            let err = lift(&mut doc, Path::new("spec.kdl"), &line_of(src)).unwrap_err();
            assert!(err.to_string().contains(expected), "{src}: {err}");
            assert_eq!(err.line, Some(1), "{src}: {err:?}");
        }
        let multiline = "name \"x\"\n\nnusage-effect \"bogus\"\n";
        let mut doc: KdlDocument = multiline.parse().unwrap();
        let err = lift(&mut doc, Path::new("spec.kdl"), &line_of(multiline)).unwrap_err();
        assert_eq!(err.line, Some(3), "{err:?}");
    }
}
