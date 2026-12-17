//! Explicitly supplied Mise facts and pure tool-name normalization helpers.
//!
//! Mise owns activation, config-fragment selection (`MISE_ENV`), `#MISE extends` template inheritance, and task discovery.
//! `nusage-spec` never walks parent directories or parses `mise.toml` / `conf.d/*.toml` files privately; callers either run standalone Usage/nusage without Mise, pass explicit [`SpecContext`] facts, or delegate live queries to native `mise` at the host CLI boundary.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// Explicitly supplied `#MISE extends` template usage KDL (for example from a host context or native Mise).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppliedTemplate {
    /// Usage KDL text contributed by the template (with any template-level `{{config_root}}` already expanded by the host).
    pub usage: String,
    /// Optional base directory for resolving relative `include file="..."` directives inside `usage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_dir: Option<PathBuf>,
}

/// Explicitly supplied resolution of a colon-scoped task-backed KDL type (such as `(env:bin)` or `(demo:item)`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppliedTaskType {
    /// Backing Nushell module file exporting `parse`, `render`, and optional `choices`.
    pub module: PathBuf,
    /// Optional declared Nushell return type; when omitted, derived from `module`'s `#USAGE output` annotation or `export def parse` return signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    /// Optional task kind argument passed first to `parse`/`render`/`choices` for shared template modules (`export def parse [kind, raw]`); when omitted, inferred from `module`'s `parse` arity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_arg: Option<String>,
}

/// Authoritative host-supplied facts needed when a script references Mise-owned constructs (`#MISE extends` or colon-scoped task-backed types).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecContext {
    /// Usage specs keyed by the exact `mount run=` declaration.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mount_outputs: BTreeMap<String, String>,
    /// Resolved `#MISE extends` template KDL by template name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, SuppliedTemplate>,
    /// Resolved task-backed KDL types by colon-scoped task name (e.g. `env:bin`, `demo:item`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_types: BTreeMap<String, SuppliedTaskType>,
}

impl SpecContext {
    /// Whether no templates or task-backed types were supplied.
    pub fn is_empty(&self) -> bool {
        self.templates.is_empty() && self.task_types.is_empty() && self.mount_outputs.is_empty()
    }
}

/// Normalize a mise `[tools]` key (e.g. `github:notlabs/nusage`, `npm:rulesync`, `jujutsu`) into candidate binary names that scripts may invoke.
pub fn normalize_mise_tool(raw: &str) -> Vec<String> {
    let base = raw
        .rsplit_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(raw)
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or_else(|| raw.rsplit_once(':').map(|(_, r)| r).unwrap_or(raw))
        .trim()
        .to_string();
    let mut out = Vec::new();
    if !base.is_empty() {
        out.push(base.clone());
    }
    for alias in match base.as_str() {
        "jujutsu" => &["jj"][..],
        "ripgrep" => &["rg"][..],
        "nodejs" | "node" => &["node", "npm", "npx"][..],
        "nushell" => &["nu"][..],
        "nusage" => &["nus"][..],
        "maven" => &["mvn"][..],
        "rust" => &["cargo", "rustc", "rustfmt"][..],
        "mr-boxington" => &["mbx"][..],
        "python" => &["python3", "python"][..],
        _ => &[][..],
    } {
        if !out.iter().any(|s| s == alias) {
            out.push((*alias).to_string());
        }
    }
    out
}
