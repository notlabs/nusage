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
    /// Trusted module with an exact `lookup` (or legacy `parse`) and optional `search` export.
    pub module: PathBuf,
    /// Optional result assertion, checked against the exact export's declared return type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    /// First argument to a shared resolver and its search export. Defaults to the annotated task name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_arg: Option<String>,
}

/// Authoritative host-supplied facts needed when a script references Mise-owned constructs (`#MISE extends` or colon-scoped task-backed types).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecContext {
    /// Full environment for Usage argument binding. An empty map isolates the parser.
    /// When absent, Usage reads the caller's environment as usual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_env: Option<BTreeMap<String, String>>,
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
    /// Whether no explicit facts were supplied.
    pub fn is_empty(&self) -> bool {
        self.usage_env.is_none()
            && self.templates.is_empty()
            && self.task_types.is_empty()
            && self.mount_outputs.is_empty()
    }

    /// Parse without running choices or mounts, using only the supplied mount results.
    pub fn offline_parser<'a>(&self, spec: &'a usage::Spec) -> usage::parse::Parser<'a> {
        let mount_outputs = self
            .mount_outputs
            .iter()
            .map(|(run, raw)| {
                let clean = crate::tree::sanitize_mount_kdl_for_usage(
                    std::path::Path::new("<mount>"),
                    run,
                    raw,
                    None,
                )
                .map(|(usage_kdl, _)| usage_kdl)
                .unwrap_or_else(|_| raw.clone());
                (run.clone(), clean)
            })
            .collect();
        let parser = usage::parse::Parser::new(spec)
            .without_running_commands()
            .with_mount_outputs(mount_outputs);
        match &self.usage_env {
            Some(env) => parser.with_env(env.clone().into_iter().collect()),
            None => parser,
        }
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
