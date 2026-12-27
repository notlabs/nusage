//! Native Rust Phase A (static effect, requirement, authority, gate, mise tool-graph, and `@const` audit) and Phase B (invocation-time partial evaluation, tri-state `Analysis`, and canonical residual Nushell emitter) built directly over `nu_parser` and `nu_protocol::ast`.

pub mod analyze;
pub mod catalog;
pub mod errors;
pub mod outputs;
pub mod residualize;
mod typed_calls;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nu_protocol::ast::Block;
use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{DeclId, Span, Value, VarId};
use nusage_spec::EffectKind;

use crate::check::{ENGINE, PLAN_ENGINE, STD_ENGINE, host_record};
pub use catalog::{Classification, EffectCatalog, classify_effects};
pub use outputs::{ExitReturn, ResultLiteral, collect_exit_returns};

/// Explicit pipeline input association: distinguishes an absent pipeline input from a supplied finite `null` value (`nusage.tonto`: *"A finite input can itself be null.
/// Its absence is a missing association."*).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PipelineInput {
    #[default]
    Absent,
    Present {
        value: serde_json::Value,
    },
}

/// An unexpanded entry in Mise's `run` list preserves individual arguments, including template expressions that only Mise can resolve.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum MiseRunEntry {
    Script(String),
    Task {
        task: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Group {
        tasks: Vec<String>,
    },
    /// Scripts that Mise runs at the same time.
    Parallel {
        parallel: Vec<String>,
    },
}

/// Mise freshness metadata. The task's output formats live in `usage_spec`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum MiseTaskOutputs {
    Files(Vec<String>),
    Auto { auto: bool },
}

/// A dependency entry in `mise tasks info --json`: `"task"`, `["task", "arg1", ...]`, or `{"task": "name", "args": [...]}`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum MiseTaskDep {
    Name(String),
    WithArgs(Vec<String>),
    Object {
        task: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        optional: bool,
    },
    Other(serde_json::Value),
}

impl MiseTaskDep {
    /// Split into `(task_name, args)`. Returns `None` for unrecognized or empty entries.
    pub fn split(&self) -> Option<(&str, &[String])> {
        match self {
            Self::Name(name) => Some((name.as_str(), &[])),
            Self::WithArgs(words) => words.split_first().map(|(h, t)| (h.as_str(), t)),
            Self::Object { task, args, .. } => Some((task.as_str(), args.as_slice())),
            Self::Other(_) => None,
        }
    }

    /// Whether Mise goes on when there is no such task.
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Object { optional: true, .. })
    }
}

/// Public Mise task metadata projected from the host (`mise tasks info --json` compatible).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MiseTaskContext {
    /// Public task name (e.g. `"nusage:mise:capture"`, `"review:architecture:criterion:findings"`).
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Primary config fragment defining the task (`source` in `mise tasks info --json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// All active config fragments contributing to this task (`config_sources`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_sources: Vec<String>,
    /// Optional template name when the task extends a Mise template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// Task working directory (`dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Backing script file when the task is file-backed (`file`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run: Vec<MiseRunEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<MiseTaskDep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_post: Vec<MiseTaskDep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_for: Vec<MiseTaskDep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<MiseTaskOutputs>,
    /// The version of each tool, without the options that Mise prints beside some.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_task_tools"
    )]
    pub tools: BTreeMap<String, String>,
    /// The config environments the task runs in, as `MISE_ENV` names them, instead of the caller's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mise_env: Option<String>,
    /// The keys that Mise resolves for the task, see [`Self::task_secrets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<String>>,
    /// The task's variables as `NAME=value`, before Mise expands the values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    /// Resolved Usage spec JSON emitted by Mise (`usage_spec`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_spec: Option<serde_json::Value>,
}

/// The config environments in a value of `MISE_ENV`, such as `ci,test`.
pub fn profiles(mise_env: &str) -> Vec<String> {
    mise_env
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

impl MiseTaskContext {
    /// The config environments that the task chooses for itself.
    pub fn profiles(&self) -> Vec<String> {
        self.mise_env.as_deref().map(profiles).unwrap_or_default()
    }

    /// The variables that hold secrets in the task.
    /// The script it runs gets them, and so does every script that one calls.
    pub fn task_secrets(&self) -> nusage_spec::TaskSecrets {
        nusage_spec::TaskSecrets::new(
            self.secrets.as_deref().unwrap_or_default(),
            self.env.as_deref().unwrap_or_default(),
        )
    }
}

/// Which host context representation supplied [`MiseContext`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiseContextKind {
    /// Native `mise tasks info --json <task>` task definition.
    TaskInfo,
    /// Native Mise run Tera template context (`mise_env`, `tools`, `config_root`, `cwd`, `vars`).
    TemplateContext,
    /// Explicit nusage `MiseContext` object (`active_profiles`, `selected_tools`, `task`, `templates`, `task_types`, ...).
    Explicit,
}

impl MiseContextKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaskInfo => "task_info",
            Self::TemplateContext => "template_context",
            Self::Explicit => "explicit",
        }
    }
}

/// Selected Mise tool entry preserving both `version` and optional installed `path` (matching Mise run Tera `tools.<name>`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiseTool {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

impl MiseTool {
    pub fn version(version: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            path: None,
        }
    }

    pub fn with_path(version: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            version: version.into(),
            path: Some(path.into()),
        }
    }
}

impl From<String> for MiseTool {
    fn from(version: String) -> Self {
        Self::version(version)
    }
}

impl From<&str> for MiseTool {
    fn from(version: &str) -> Self {
        Self::version(version)
    }
}

fn deserialize_task_tools<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum TaskTool {
        Version(String),
        WithOptions { version: String },
    }

    let tools: BTreeMap<String, TaskTool> = serde::Deserialize::deserialize(deserializer)?;
    Ok(tools
        .into_iter()
        .map(|(name, tool)| match tool {
            TaskTool::Version(version) | TaskTool::WithOptions { version } => (name, version),
        })
        .collect())
}

fn deserialize_selected_tools<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, MiseTool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum RawTool {
        Version(String),
        Full(MiseTool),
    }

    let raw: BTreeMap<String, RawTool> = serde::Deserialize::deserialize(deserializer)?;
    let mut out = BTreeMap::new();
    for (name, val) in raw {
        if name.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "`selected_tools` keys must be non-empty tool names",
            ));
        }
        let tool = match val {
            RawTool::Version(version) => MiseTool::version(version),
            RawTool::Full(tool) => tool,
        };
        if tool.version.trim().is_empty() {
            return Err(serde::de::Error::custom(format!(
                "`selected_tools.{name}.version` must be a non-empty string"
            )));
        }
        if let Some(ref p) = tool.path
            && p.as_os_str().is_empty()
        {
            return Err(serde::de::Error::custom(format!(
                "`selected_tools.{name}.path` must be a non-empty path"
            )));
        }
        out.insert(name, tool);
    }
    Ok(out)
}

/// Host-supplied activation context (`SuppliedContext` / `MiseContext`).
///
/// Activation, config discovery, caching, gates, and routing belong to the host (Mise).
/// When supplied, `nusage` treats this context as authoritative instead of rediscovering config files or inferring active profiles from file presence.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiseContext {
    /// Lexical value supplied by the host. A task description or a capability alone cannot supply it.
    /// Kept separate from the normalized, serializable context summary.
    #[serde(skip)]
    pub binding: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MiseContextKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<MiseTaskContext>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_fragments: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "deserialize_selected_tools"
    )]
    pub selected_tools: BTreeMap<String, MiseTool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, serde_json::Value>,
    /// Capabilities provided by the host (e.g. `"credential:github"`, `"network"`, `"task-context"`).
    /// Providing a capability discharges a matching `Requirement` without erasing any `Effect`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nu_lib_dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_specs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, nusage_spec::SuppliedTemplate>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_types: BTreeMap<String, nusage_spec::SuppliedTaskType>,
    /// Environment for Usage argument binding only. Supply an empty map to ignore host values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_env: Option<BTreeMap<String, String>>,
    /// Pre-resolved Usage mounts, keyed by their `run` strings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mount_outputs: BTreeMap<String, String>,
}

impl MiseContext {
    /// Extract declaration and binding facts from this context.
    pub fn spec_context(&self) -> nusage_spec::SpecContext {
        nusage_spec::SpecContext {
            usage_env: self.usage_env.clone(),
            mount_outputs: self.mount_outputs.clone(),
            templates: self.templates.clone(),
            task_types: self.task_types.clone(),
        }
    }
}

/// A Usage invocation already resolved by the host.
/// A re-exported definition may live in a file without any of its command's Usage declarations.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// Native values retained before projecting the call into its JSON report.
    pub usage: Option<Value>,
    pub pipeline: Option<Value>,
    pub handler: Option<String>,
    pub input: Option<nusage_spec::InputSpec>,
    pub requirements: Vec<nusage_spec::RequirementSpec>,
}

/// Structured inputs to [`plan_script`].
#[derive(Debug, Clone, Default)]
pub struct PlanInput {
    /// Script path on disk (used for `PWD`, `use` resolution, and report labeling).
    pub file: Option<PathBuf>,
    /// Raw Nushell script source text (or source with line 1 replaced by a synthetic script prelude).
    pub source: String,
    /// Original un-prefixed script source used to parse `#NUSAGE` / `#USAGE` / `#MISE` headers when line 1 of `source` was replaced with a synthetic prelude.
    pub header_source: Option<String>,
    pub invocation: Option<Invocation>,
    /// Concrete invocation arguments: either `$usage` record `{args: ..., flags: ...}` or `main` params.
    pub args: serde_json::Map<String, serde_json::Value>,
    /// Explicit pipeline input association (`Absent` vs `Present { value }`, where `value` may be `null`).
    pub pipeline_input: PipelineInput,
    /// Whether the caller already validated `pipeline_input` against the command's full declared `nusage-input` contract (including any external JSON Schema file and native Nu input type).
    pub input_validated: bool,
    /// Concrete `$env` overrides for partial evaluation, independent of `$mise.vars`.
    pub vars: BTreeMap<String, serde_json::Value>,
    /// Capabilities provided by the host context (discharges `nusage-require`, never erases `nusage-effect`).
    pub capabilities: Vec<String>,
    /// Optional external Mise activation context preserving public task identity and template bindings.
    pub context: Option<MiseContext>,
    /// Declared tools from workspace/host `mise` configuration.
    pub declared_tools: Vec<String>,
    /// Mapping from normalized binary name (e.g. `jj`, `nus`, `mergiraf`) to `(mise_tool_key, version)`.
    pub tool_specs: BTreeMap<String, (String, String)>,
    /// Additional `NU_LIB_DIRS` for native `nu_parser` `use` and `run` resolution.
    pub nu_lib_dirs: Vec<PathBuf>,
    /// Workspace root path (for workspace-containment FS checks and relative `run` resolution).
    pub workspace_root: Option<PathBuf>,
    /// Loaded effect/requirement/error catalog (builtin defaults + workspace/CLI `.usage.kdl` specs).
    pub catalog: EffectCatalog,
    /// Additional unresolved requirements carried from a host wrapper (e.g. unexpanded Mise `run` template vars).
    pub external_requirements: Vec<RequirementEntry>,
    /// Additional unsupported analysis reasons carried from a host wrapper (e.g. unexpanded complex Tera run template).
    pub external_unsupported: Vec<String>,
    /// Pre-built synthetic-prelude sources for nested callee scripts (keyed by absolute path).
    pub callee_sources: BTreeMap<PathBuf, CalleeSource>,
}

/// Pre-built parse source (with synthetic shadow prelude) and original header source for a nested callee script.
#[derive(Debug, Clone, Default)]
pub struct CalleeSource {
    pub source: String,
    pub header_source: String,
}

/// Current wire schema version emitted by [`PlanReport`] (`plan-report.schema.json`).
///
/// Version 3 introduces structured `context.selected_tools` (`{ version, path? }`) and explicit `context.kind`, `context.config_root`, and `context.cwd` projection fields.
pub const PLAN_REPORT_SCHEMA_VERSION: u32 = 3;

/// Complete Phase A + Phase B report matching `plan-report.schema.json` (`schema_version = 3`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlanReport {
    pub schema_version: u32,
    pub script: String,
    pub entrypoint: String,
    pub call: CallRepresentation,
    pub context: SuppliedContextSummary,
    pub analysis: Analysis,
    pub static_audit: StaticAudit,
    pub partial_eval: PartialEval,
    pub diagnostics: Vec<PlanDiagnostic>,
    /// Optional canonical content digest (`sha256:<hex>`) over the plan's normalized call, analysis, and residual content for caching and verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<String>,
    /// Folded return value when Phase B partial evaluation reduced the script's return value to a constant.
    #[serde(skip)]
    pub known_output: Option<Value>,
}

impl PlanReport {
    /// Compute a deterministic SHA-256 canonical content digest over the plan's normalized call, analysis, and residual content.
    pub fn compute_content_digest(&self) -> Option<String> {
        let payload = serde_json::json!({
            "schema_version": self.schema_version,
            "entrypoint": self.entrypoint,
            "call": {
                "bound_arguments": canonicalize_json(&serde_json::Value::Object(self.call.bound_arguments.clone())),
                "pipeline_input": canonicalize_json(&serde_json::to_value(&self.call.pipeline_input).ok()?),
            },
            "analysis": {
                "kind": self.analysis.kind,
                "effect_status": self.analysis.effect_status,
                "pure": self.analysis.pure,
                "still_requires": self.analysis.still_requires,
                "remaining_effects": self.analysis.remaining_effects,
                "unsupported_reasons": self.analysis.unsupported_reasons,
            },
            "partial_eval": {
                "verdict": self.partial_eval.verdict,
                "concrete_tools": self.partial_eval.concrete_tools,
                "concrete_env": canonicalize_json(&serde_json::to_value(&self.partial_eval.concrete_env).ok()?),
                "concrete_reads": self.partial_eval.concrete_reads,
                "concrete_writes": self.partial_eval.concrete_writes,
                "concrete_mise_tasks": self.partial_eval.concrete_mise_tasks,
                "residual_script": self.partial_eval.residual_script,
                "residual_parses": self.partial_eval.residual_parses,
            },
        });
        let bytes = serde_json::to_vec(&payload).ok()?;
        let hex = sha256_hex(&bytes)?;
        Some(format!("sha256:{hex}"))
    }

    /// Recompute and store [`Self::content_digest`].
    pub fn refresh_content_digest(&mut self) {
        self.content_digest = self.compute_content_digest();
    }
}

fn canonicalize_json(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&String, serde_json::Value> =
                map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

fn sha256_hex(bytes: &[u8]) -> Option<String> {
    use nu_protocol::engine::Stack;
    use nu_protocol::{PipelineData, ir};
    let span = Span::unknown();
    let decl_id = ENGINE.find_decl(b"hash sha256", &[])?;
    let cmd = ENGINE.get_decl(decl_id);
    let mut stack = Stack::new();
    let input = PipelineData::value(Value::binary(bytes.to_vec(), span), None);
    let call = ir::Call::build(decl_id, span).finish();
    let out = cmd.run(&ENGINE, &mut stack, &call, input).ok()?;
    out.into_value(span).ok()?.as_str().ok().map(str::to_string)
}

/// Preserved call binding (`CallRepresentation` / `BoundCall`), keeping public Mise task identity separate from any underlying helper script.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CallRepresentation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_script: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_run: Vec<MiseRunEntry>,
    pub bound_arguments: serde_json::Map<String, serde_json::Value>,
    pub pipeline_input: PipelineInput,
}

/// Summary of the host-supplied context (`SuppliedContext` / `MiseContext`) used for analysis.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SuppliedContextSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<MiseContextKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_fragments: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provided_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub selected_tools: BTreeMap<String, MiseTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// Disjoint complete partition of [`Analysis`] (`nusage.tonto`: `analysisKinds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisKind {
    Open,
    Closed,
    Unsupported,
}

/// Orthogonal effect classification (`nusage.tonto`: `knownEffects` plus unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    EffectFree,
    Effectful,
    Unknown,
}

/// A capability requirement (`nusage.tonto`: `Requirement`) that must be supplied by host context.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct RequirementEntry {
    pub capability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub line: usize,
}

impl RequirementEntry {
    /// The variables that supply the capability: its `env`, and the name in a capability written `env:NAME`.
    fn variables(&self) -> impl Iterator<Item = &str> {
        self.env
            .as_deref()
            .into_iter()
            .chain(self.capability.strip_prefix("env:"))
    }
}

/// One remaining concrete effect (`nusage.tonto`: `Effect`) on an [`EffectStatus::Effectful`] analysis.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EffectSummary {
    pub operation: String,
    pub kind: EffectKind,
    pub authority: String,
    pub command: String,
    pub line: usize,
}

/// Tri-state analysis result orthogonal to effectivity (`nusage.tonto`: `Analysis`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Analysis {
    pub kind: AnalysisKind,
    pub effect_status: EffectStatus,
    /// `PureAnalysis` (`Closed && EffectFree`).
    /// Never true when `Open`, `Unsupported`, `Effectful`, or `Unknown`.
    pub pure: bool,
    /// Unsatisfied capability/env/input requirements (`stillRequires`).
    #[serde(default)]
    pub still_requires: Vec<RequirementEntry>,
    /// Concrete non-pure effects that remain after partial evaluation (`remainingEffect`).
    #[serde(default)]
    pub remaining_effects: Vec<EffectSummary>,
    /// Blocking reasons explaining why the analysis is `Unsupported`.
    #[serde(default)]
    pub unsupported_reasons: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StaticAudit {
    pub verdict: String,
    pub must_effects: Vec<EffectEntry>,
    pub may_effects: Vec<EffectEntry>,
    #[serde(default)]
    pub requirements: Vec<RequirementEntry>,
    pub gates: Vec<Gate>,
    pub tools: ToolAudit,
    pub env_reads: Vec<EnvRead>,
    pub mise_task_calls: Vec<MiseTaskCall>,
    pub const_functions: Vec<ConstFunction>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EffectEntry {
    pub kind: EffectKind,
    pub authority: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args_summary: Option<String>,
    pub escaped: bool,
    pub guard: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
    pub line: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Gate {
    pub guard: String,
    pub kind: String,
    pub line: usize,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ToolAudit {
    pub declared_must: Vec<String>,
    pub declared_may: Vec<String>,
    pub undeclared: Vec<String>,
    pub escaped: Vec<String>,
    pub dynamic: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EnvRead {
    pub name: String,
    pub conditional: bool,
    pub guard: Option<String>,
    pub line: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MiseTaskCall {
    pub task: String,
    pub conditional: bool,
    pub guard: Option<String>,
    pub dynamic: bool,
    pub line: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConstFunction {
    pub name: String,
    pub declared_const: bool,
    pub inferred_pure: bool,
    pub violations: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PartialEval {
    pub bindings: serde_json::Map<String, serde_json::Value>,
    pub pruned_branches: usize,
    pub folded_const_calls: usize,
    pub verdict: String,
    pub concrete_calls: Vec<ConcreteCall>,
    pub concrete_reads: Vec<String>,
    pub concrete_writes: Vec<String>,
    pub concrete_mise_tasks: Vec<String>,
    pub concrete_tools: BTreeMap<String, String>,
    pub concrete_env: BTreeMap<String, serde_json::Value>,
    pub residual_script: String,
    pub residual_parses: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConcreteCall {
    pub phase: String,
    pub kind: EffectKind,
    pub authority: String,
    pub command: String,
    pub args: Vec<String>,
    pub escaped: bool,
    pub guard: Option<String>,
    pub line: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlanDiagnostic {
    pub level: String,
    pub code: String,
    pub message: String,
    pub line: usize,
}

/// Parsed `#MISE` header metadata extracted from script comments.
#[derive(Debug, Clone, Default)]
pub(crate) struct MiseHeader {
    pub tags: Vec<String>,
    pub sources: Vec<String>,
    pub outputs: Vec<String>,
    pub tools: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

/// Parsed program state held over a single `EngineState` / `StateWorkingSet`.
pub(crate) struct ParsedProgram<'a> {
    pub working_set: StateWorkingSet<'a>,
    pub usage_id: VarId,
    pub mise_id: VarId,
    pub nus_mise_id: Option<VarId>,
    pub root_block: Arc<Block>,
    /// Where the modules of the prelude start, which come before `base_offset`.
    pub first_offset: usize,
    pub base_offset: usize,
    pub preamble_len: usize,
    pub orig_source: String,
    pub has_synthetic_prelude: bool,
    pub file: Option<PathBuf>,
    pub entrypoint_name: String,
    pub entrypoint_decl: Option<DeclId>,
    pub local_decls: Vec<DeclId>,
    pub mise_header: MiseHeader,
    /// What has another value in another run or on another machine: see [`host_consts`].
    pub host_consts: BTreeSet<VarId>,
    /// Whether there is an error other than a constant or a default without a value.
    /// In a script that parses with `$nu`, that is an import or a name that depends on it.
    pub depends_on_host: bool,
    /// See [`open_defaults`].
    pub open_defaults: BTreeMap<VarId, String>,
}

impl<'a> ParsedProgram<'a> {
    /// The value of a constant, unless it comes from `$nu`.
    pub fn constant(&self, id: VarId) -> Option<&Value> {
        if self.host_consts.contains(&id) {
            return None;
        }
        self.working_set.get_constant(id).ok()
    }

    /// Convert a span in the parsed source into a 1-based line number in the original script.
    pub fn line_of(&self, span: Span) -> usize {
        if span.start >= self.base_offset + self.preamble_len {
            let rel = span.start - (self.base_offset + self.preamble_len);
            let clamped = rel.min(self.orig_source.len());
            self.orig_source[..clamped].matches('\n').count() + 1
        } else {
            1
        }
    }

    /// Return the source text for any `Span` (including imported modules).
    pub fn span_text(&self, span: Span) -> String {
        String::from_utf8_lossy(self.working_set.get_span_contents(span)).into_owned()
    }

    /// Whether `span` is immediately preceded by `^` (explicit external escape).
    pub fn has_caret_prefix(&self, span: Span) -> bool {
        if span.start == 0 {
            return false;
        }
        let prev = Span::new(span.start - 1, span.start);
        self.working_set.get_span_contents(prev) == b"^"
    }

    /// Whether `decl_id` was synthesized on line 1 as part of a script prelude.
    pub fn is_prelude_decl(&self, decl_id: DeclId) -> bool {
        self.has_synthetic_prelude
            && self
                .working_set
                .get_decl(decl_id)
                .block_id()
                .and_then(|bid| self.working_set.get_block(bid).span)
                .is_some_and(|s| self.line_of(s) == 1)
    }

    /// Whether `decl_id` is a helper that takes a name and a closure and runs the closure, so its effects are the closure's and it adds none.
    /// These are the generated `nus output` of an imported module, which copies stderr, and the `with-span` of the prelude, which records a step.
    pub fn runs_its_closure(&self, decl_id: DeclId) -> bool {
        let decl = self.working_set.get_decl(decl_id);
        decl.block_id().is_some()
            && match decl.name() {
                "nus output" => !self.local_decls.contains(&decl_id),
                "with-span" => self.is_prelude_decl(decl_id),
                _ => false,
            }
    }

    /// Whether `vid` refers to the host `$mise` binding (directly or via prelude `__nus_mise`).
    pub fn is_mise_var(&self, vid: VarId) -> bool {
        vid == self.mise_id || self.nus_mise_id == Some(vid)
    }
}

/// Build an `EngineState` configured with `PWD` and `NU_LIB_DIRS` for native `use` resolution.
/// It parses as `nu` does, with the value of `$nu`.
pub(crate) fn build_engine(file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    engine_from(&STD_ENGINE, file, nu_lib_dirs)
}

/// [`build_engine`] for evaluating a script in a plan, where `$nu` has no value: see [`PLAN_ENGINE`].
/// A constant or a default that uses `$nu` is a parse error in it, which says nothing about the script.
pub(crate) fn build_plan_engine(file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    engine_from(&PLAN_ENGINE, file, nu_lib_dirs)
}

fn engine_from(base: &EngineState, file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    let mut engine_state = base.clone();
    let dir = file
        .and_then(|f| f.parent())
        .and_then(|d| std::path::absolute(d).ok())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    engine_state.add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::unknown()),
    );
    let dirs: Vec<Value> = nu_lib_dirs
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| Value::string(d.to_string_lossy(), Span::unknown()))
        .collect();
    if !dirs.is_empty() {
        engine_state.add_env_var("NU_LIB_DIRS".into(), Value::list(dirs, Span::unknown()));
    }
    engine_state
}

/// Resolve a `run <target>` relative path against the calling script's directory, `workspace_root`, and supplied `nu_lib_dirs` (matching Nushell's `run` lookup without reading ambient environment variables).
pub(crate) fn resolve_run_script(
    raw: &str,
    caller_file: Option<&Path>,
    workspace_root: &str,
    nu_lib_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    let mut candidates = Vec::new();
    if let Some(dir) = caller_file.and_then(Path::parent) {
        candidates.push(dir.join(p));
    }
    if !workspace_root.is_empty() {
        candidates.push(Path::new(workspace_root).join(p));
    }
    for dir in nu_lib_dirs {
        candidates.push(dir.join(p));
    }
    for cand in candidates {
        if cand.is_file() {
            return Some(std::path::absolute(&cand).unwrap_or(cand));
        }
    }
    None
}

pub(crate) fn lookup_callee_source<'a>(
    callee_sources: &'a BTreeMap<PathBuf, CalleeSource>,
    resolved_path: &Path,
) -> Option<&'a CalleeSource> {
    if let Some(found) = callee_sources.get(resolved_path) {
        return Some(found);
    }
    let abs = std::path::absolute(resolved_path).ok()?;
    if let Some(found) = callee_sources.get(&abs) {
        return Some(found);
    }
    let canon = std::fs::canonicalize(resolved_path).ok()?;
    callee_sources.get(&canon)
}
pub(crate) fn parse_mise_header(source: &str) -> MiseHeader {
    let mut header = MiseHeader::default();
    for line in source.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('#') && !trimmed.is_empty() {
            break;
        }
        let Some(rest) = trimmed.strip_prefix("#MISE") else {
            continue;
        };
        let rest = rest.trim();
        if let Ok(val) = toml::from_str::<toml::Value>(rest) {
            if let Some(arr) = val.get("tags").and_then(|v| v.as_array()) {
                header
                    .tags
                    .extend(arr.iter().filter_map(|v| v.as_str().map(str::to_string)));
            }
            if let Some(arr) = val.get("sources").and_then(|v| v.as_array()) {
                header
                    .sources
                    .extend(arr.iter().filter_map(|v| v.as_str().map(str::to_string)));
            }
            if let Some(arr) = val.get("outputs").and_then(|v| v.as_array()) {
                header
                    .outputs
                    .extend(arr.iter().filter_map(|v| v.as_str().map(str::to_string)));
            }
            if let Some(tbl) = val.get("tools").and_then(|v| v.as_table()) {
                for (k, v) in tbl {
                    if let Some(ver) = v.as_str() {
                        header.tools.insert(k.clone(), ver.to_string());
                    } else if let Some(ver) = v
                        .as_table()
                        .and_then(|t| t.get("version"))
                        .and_then(|s| s.as_str())
                    {
                        header.tools.insert(k.clone(), ver.to_string());
                    }
                }
            }
            if let Some(tbl) = val.get("env").and_then(|v| v.as_table()) {
                for (k, v) in tbl {
                    if let Some(s) = v.as_str() {
                        header.env.insert(k.clone(), s.to_string());
                    } else if let Some(b) = v.as_bool() {
                        header.env.insert(k.clone(), b.to_string());
                    } else if let Some(n) = v.as_integer() {
                        header.env.insert(k.clone(), n.to_string());
                    }
                }
            }
        }
    }
    header
}

/// Parse a script whose line 1 may contain a synthetic prelude while reading header metadata from `header_source`.
pub(crate) fn parse_program_with_header<'a>(
    engine_state: &'a EngineState,
    source: &str,
    header_source: &str,
    file: Option<&Path>,
) -> ParsedProgram<'a> {
    parse_program_inner(engine_state, source, header_source, file, true)
}

/// The parameters whose default Nushell couldn't evaluate when it parsed them, with what is written there.
/// In a plan that is a default that uses `$nu`, and the signature has none for it.
fn open_defaults(working_set: &StateWorkingSet) -> BTreeMap<VarId, String> {
    let mut found = BTreeMap::new();
    for error in &working_set.parse_errors {
        let nu_protocol::ParseError::NonConstantDefaultValue(span) = error else {
            continue;
        };
        // A default follows the name and the type of its parameter, so no other variable is declared between them.
        let declared = |id: usize| {
            let variable = working_set.get_variable(VarId::new(id));
            (variable.declaration_span.end <= span.start)
                .then_some((variable.declaration_span.start, VarId::new(id)))
        };
        let permanent = working_set.permanent_state.num_vars();
        let ids = permanent..permanent + working_set.delta.num_vars();
        let Some(start) = ids
            .clone()
            .filter_map(declared)
            .map(|(start, _)| start)
            .max()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(working_set.get_span_contents(*span)).into_owned();
        // Nushell reads a signature more than once, and each time declares its parameters.
        for (at, id) in ids.filter_map(declared) {
            if at == start {
                found.insert(id, text.clone());
            }
        }
    }
    found
}

/// `$nu` and the constants that get their value from it, directly or through another constant, and where these are declared.
/// Where `$nu` has no value, they are the constants without one.
fn host_consts(
    working_set: &StateWorkingSet,
    root: &Block,
) -> (BTreeSet<VarId>, Vec<(Span, Span)>) {
    use nu_protocol::ast::{Expr, Traverse};
    let mut constants: Vec<(VarId, Vec<VarId>)> = Vec::new();
    let mut found = BTreeSet::from([nu_protocol::NU_VARIABLE_ID]);
    let mut without_value = Vec::new();
    let elements = working_set
        .delta
        .blocks
        .iter()
        .map(|block| block.as_ref())
        .chain([root])
        .flat_map(|block| &block.pipelines)
        .flat_map(|pipeline| &pipeline.elements);
    for element in elements {
        let Expr::Call(call) = &element.expr.expr else {
            continue;
        };
        if !matches!(
            working_set.get_decl(call.decl_id).name(),
            "const" | "export const"
        ) {
            continue;
        }
        let mut positional = call.positional_iter();
        let (Some(name), Some(value)) = (positional.next(), positional.next()) else {
            continue;
        };
        let ids = match &name.expr {
            Expr::VarDecl(id) => vec![*id],
            Expr::Pattern(pattern) => pattern.variables(),
            _ => continue,
        };
        let mut used = Vec::new();
        value.flat_map(
            working_set,
            &|expr| match &expr.expr {
                Expr::Var(id) => vec![*id],
                _ => Vec::new(),
            },
            &mut used,
        );
        for id in ids {
            if working_set.get_constant(id).is_err() {
                found.insert(id);
                without_value.push((
                    element.expr.span,
                    working_set.get_variable(id).declaration_span,
                ));
            }
            constants.push((id, used.clone()));
        }
    }
    loop {
        let before = found.len();
        for (id, used) in &constants {
            if used.iter().any(|id| found.contains(id)) {
                found.insert(*id);
            }
        }
        if found.len() == before {
            return (found, without_value);
        }
    }
}

/// Parse the prelude alone first, so that the modules it imports don't see the commands the script defines.
/// Nushell declares a file's commands before it reads the file's first `use`, and a module resolves its calls among them: a script with its own `first` would change what `first` is in the module.
/// A run gives the script to Nushell after the prelude, so there the module never sees them.
/// Nushell finds a module it has read already when the script is parsed after this.
fn load_prelude_modules(working_set: &mut StateWorkingSet, preamble: &str, source: &str) {
    let line = source.lines().next().unwrap_or_default();
    let start = working_set.next_span_start();
    let own = Span::new(start, start + preamble.len() + line.len());
    working_set.enter_scope();
    nu_parser::parse(
        working_set,
        None,
        format!("{preamble}{line}").as_bytes(),
        false,
    );
    working_set.exit_scope();
    // What is wrong with the line itself is found again with the script. What is wrong in a module isn't.
    working_set
        .parse_errors
        .retain(|err| !own.contains_span(err.span()));
    working_set
        .parse_warnings
        .retain(|warning| !own.contains_span(warning.span()));
}

fn parse_program_inner<'a>(
    engine_state: &'a EngineState,
    source: &str,
    header_source: &str,
    file: Option<&Path>,
    bind_host_records: bool,
) -> ParsedProgram<'a> {
    let preamble =
        "alias \"attr const\" = echo\nalias \"attr usage\" = echo\nalias \"attr mise\" = echo\n";
    let preamble_len = preamble.len();
    let full_source = format!("{preamble}{source}");
    let has_synthetic_prelude = source != header_source;

    let mut working_set = StateWorkingSet::new(engine_state);
    if let Some(path) = file {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let _ = working_set.files.push(abs, Span::unknown());
    }
    let (usage_id, mise_id) = if bind_host_records {
        (
            host_record(&mut working_set, "usage"),
            host_record(&mut working_set, "mise"),
        )
    } else {
        (VarId::new(usize::MAX), VarId::new(usize::MAX))
    };
    let first_offset = working_set.next_span_start();
    if has_synthetic_prelude {
        load_prelude_modules(&mut working_set, preamble, source);
    }
    let base_offset = working_set.next_span_start();
    let fname = file.map(|f| f.to_string_lossy().into_owned());
    let root_block = nu_parser::parse(
        &mut working_set,
        fname.as_deref(),
        full_source.as_bytes(),
        false,
    );

    let line_of_span = |span: Span| -> usize {
        if span.start >= base_offset + preamble_len {
            let rel = span.start - (base_offset + preamble_len);
            let clamped = rel.min(source.len());
            source[..clamped].matches('\n').count() + 1
        } else {
            1
        }
    };

    let mut nus_mise_id = None;
    if bind_host_records && has_synthetic_prelude {
        nus_mise_id = find_prelude_nus_mise_var(&working_set, &root_block, mise_id, &line_of_span);
    }

    let engine_decls = engine_state.num_decls();
    let mut local_decls = Vec::new();
    let mut entrypoint_decl = None;

    for id in engine_decls..working_set.num_decls() {
        let decl_id = DeclId::new(id);
        let decl = working_set.get_decl(decl_id);
        if let Some(bid) = decl.block_id() {
            let blk = working_set.get_block(bid);
            let in_this_file = blk.span.is_some_and(|s| {
                s.start >= base_offset && s.end <= base_offset + full_source.len()
            });
            if in_this_file {
                let is_prelude =
                    has_synthetic_prelude && blk.span.is_some_and(|s| line_of_span(s) == 1);
                if decl.name() == "main" && !is_prelude {
                    entrypoint_decl = Some(decl_id);
                }
                local_decls.push(decl_id);
            }
        }
    }

    let entrypoint_name = if entrypoint_decl.is_some() {
        "main".to_string()
    } else {
        "<script>".to_string()
    };

    let (host_consts, without_value) = host_consts(&working_set, &root_block);
    let text = |span| {
        let text = String::from_utf8_lossy(working_set.get_span_contents(span));
        text.trim_matches(['"', '\'', '`']).to_string()
    };
    let depends_on_host = working_set.parse_errors.iter().any(|error| match error {
        nu_protocol::ParseError::NonConstantDefaultValue(_) => false,
        // `use module.nu name` doesn't find a constant without a value.
        nu_protocol::ParseError::ExportNotFound(span) => !without_value
            .iter()
            .any(|(_, name)| text(*name) == text(*span)),
        error => !without_value
            .iter()
            .any(|(constant, _)| constant.contains_span(error.span())),
    });
    ParsedProgram {
        host_consts,
        depends_on_host,
        open_defaults: open_defaults(&working_set),
        working_set,
        usage_id,
        mise_id,
        nus_mise_id,
        root_block,
        first_offset,
        base_offset,
        preamble_len,
        orig_source: source.to_string(),
        has_synthetic_prelude,
        file: file.map(Path::to_path_buf),
        entrypoint_name,
        entrypoint_decl,
        local_decls,
        mise_header: parse_mise_header(header_source),
    }
}

/// Request parameters for a single-pass static analysis over one shared `ParsedProgram`.
#[derive(Debug, Clone)]
pub struct StaticScriptCheck<'a> {
    pub parse_source: &'a str,
    pub header_source: &'a str,
    pub file: Option<&'a Path>,
    pub nu_lib_dirs: &'a [PathBuf],
    pub catalog: &'a EffectCatalog,
    pub has_synthetic_prelude: bool,
    pub check_closed_usage: bool,
    pub extra_usage: &'a crate::UsageCheckFields,
    pub output_handlers: Vec<Option<String>>,
}

/// Combined results from a single-pass static analysis over one shared `ParsedProgram`.
#[derive(Debug, Clone, Default)]
pub struct StaticScriptAnalysis {
    pub syntax_errors: Vec<crate::ScriptCheckError>,
    pub error_diagnostics: Vec<PlanDiagnostic>,
    pub handler_exits: Vec<(Option<String>, Vec<ExitReturn>)>,
}

/// Parse a script once into a shared `ParsedProgram` and run syntax/type checks, `$usage` field checks, typed-error exhaustiveness/propagation checks and per-handler exit-return collection.
pub fn analyze_script_static(req: &StaticScriptCheck<'_>) -> StaticScriptAnalysis {
    let engine = build_engine(req.file, req.nu_lib_dirs);
    let prog = parse_program_inner(
        &engine,
        req.parse_source,
        req.header_source,
        req.file,
        false,
    );
    let syntax_errors = check_program_syntax(
        &prog,
        req.has_synthetic_prelude,
        req.check_closed_usage,
        req.extra_usage,
    );
    let error_diagnostics =
        errors::check_program_errors_with_header(&prog, req.header_source, req.catalog, req.file);
    let mut handler_exits = Vec::with_capacity(req.output_handlers.len());
    if prog.working_set.parse_errors.is_empty() {
        let has_prelude = req.has_synthetic_prelude || req.parse_source != req.header_source;
        for handler in &req.output_handlers {
            let exits = outputs::collect_from_program(&prog, handler.as_deref(), has_prelude);
            handler_exits.push((handler.clone(), exits));
        }
    }
    StaticScriptAnalysis {
        syntax_errors,
        error_diagnostics,
        handler_exits,
    }
}

/// The file that an error is in.
/// One at the end of a file, where the next begins, is of the file that ends there.
fn file_of<'a>(
    working_set: &'a StateWorkingSet<'_>,
    span: Span,
) -> Option<&'a nu_protocol::engine::CachedFile> {
    let ends_here = |file: &&nu_protocol::engine::CachedFile| {
        span.start == span.end && !file.covered_span.is_empty() && file.covered_span.end == span.end
    };
    working_set
        .files()
        .find(ends_here)
        .or_else(|| working_set.find_file_by_span(span))
}

fn check_program_syntax(
    prog: &ParsedProgram<'_>,
    has_synthetic_prelude: bool,
    check_closed_usage: bool,
    extra_usage: &crate::UsageCheckFields,
) -> Vec<crate::ScriptCheckError> {
    use nu_protocol::Type;
    use nu_protocol::ast::{Expr, PathMember};

    let working_set = &prog.working_set;
    let content_start = prog.base_offset + prog.preamble_len;
    let mut errors = Vec::new();
    let mut missing_modules = BTreeSet::new();
    for err in &working_set.parse_errors {
        let span = err.span();
        // Both module lookup and `use` can report the same missing import.
        if matches!(err, nu_protocol::ParseError::ModuleNotFound(..))
            && !missing_modules.insert((span.start, span.end))
        {
            continue;
        }
        let message = match err {
            nu_protocol::ParseError::ModuleNotFound(_, name) => {
                format!("Module `{name}` not found.")
            }
            nu_protocol::ParseError::VariableNotFound(_, _)
                if span.start >= content_start
                    && span.end <= content_start + prog.orig_source.len()
                    && matches!(working_set.get_span_contents(span), b"$usage" | b"$mise")
                    && prog
                        .orig_source
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("#!"))
                        .is_some_and(|line| {
                            line.split_whitespace()
                                .any(|word| word == "nu" || word.ends_with("/nu"))
                        }) =>
            {
                format!(
                    "{} is unavailable because this shebang starts plain Nushell. Use `#!/usr/bin/env nus`.",
                    prog.span_text(span)
                )
            }
            _ => err.to_string(),
        };
        let source_end = content_start + prog.orig_source.len();
        if let Some(origin) = file_of(working_set, span)
            && origin.covered_span.start != prog.base_offset
        {
            let rel = span
                .start
                .saturating_sub(origin.covered_span.start)
                .min(origin.content.len());
            let imp_line = origin.content[..rel]
                .iter()
                .filter(|b| **b == b'\n')
                .count()
                + 1;
            errors.push(crate::ScriptCheckError {
                line: 1,
                code: "nu_parse_error",
                message: format!("{}:{imp_line}: {message}", origin.name),
                at_end: Some(err.one_line_message()),
            });
        } else {
            errors.push(crate::ScriptCheckError {
                line: prog.line_of(span),
                code: "nu_parse_error",
                message,
                at_end: (span.start >= source_end).then(|| err.one_line_message()),
            });
        }
    }

    if !has_synthetic_prelude || !check_closed_usage {
        return errors;
    }

    let effective_block: &Block = if let [pipe] = prog.root_block.pipelines.as_slice()
        && let [elem] = pipe.elements.as_slice()
        && let Expr::Collect(_, inner) = &elem.expr.expr
        && let Expr::Block(bid) = inner.expr
    {
        working_set.get_block(bid)
    } else {
        &prog.root_block
    };

    let mut usage_binding: Option<(VarId, Type)> = None;
    let mut user_pipelines = Vec::new();
    for pipe in &effective_block.pipelines {
        let first_span = pipe.elements.first().map(|e| e.expr.span);
        let is_preamble = first_span.is_some_and(|s| s.end <= content_start);
        if is_preamble {
            continue;
        }
        if first_span.is_some_and(|s| prog.line_of(s) == 1) {
            for elem in &pipe.elements {
                if let Expr::Call(call) = &elem.expr.expr
                    && working_set.get_decl(call.decl_id).name() == "let"
                    && let Some(lhs) = call.positional_iter().next()
                    && let Some(vid) = lhs.as_var()
                    && working_set.get_span_contents(lhs.span) == b"usage"
                {
                    let ty = working_set.get_variable(vid).ty.clone();
                    if matches!(ty, Type::Record(_)) {
                        usage_binding = Some((vid, ty));
                    }
                }
            }
        } else {
            user_pipelines.push(pipe.clone());
        }
    }

    if let Some((usage_vid, usage_ty)) = usage_binding {
        let mut user_block = Block::new();
        user_block.pipelines = user_pipelines;
        let mut reads = crate::check::handler_reads(working_set, &user_block, usage_vid);

        if let Some(main_id) = working_set.find_decl(b"main") {
            let decl = working_set.get_decl(main_id);
            let sig = decl.signature();
            if let [param] = sig.required_positional.as_slice()
                && sig.optional_positional.is_empty()
                && sig.rest_positional.is_none()
                && sig.named.iter().all(|f| f.long == "help")
                && matches!(param.shape.to_type(), Type::Any | Type::Record(_))
                && let Some(param_vid) = param.var_id
                && let Some(bid) = decl.block_id()
            {
                let main_block = working_set.get_block(bid);
                if main_block
                    .span
                    .is_some_and(|s| s.start >= content_start && prog.line_of(s) > 1)
                {
                    reads.extend(crate::check::handler_reads(
                        working_set,
                        main_block,
                        param_vid,
                    ));
                }
            }
        }

        let mut seen = BTreeSet::new();
        for (field, span) in reads {
            let valid = usage_ty.follow_cell_path(&field.members).is_some()
                || (extra_usage.allow_external
                    && matches!(field.members.as_slice(), [PathMember::String { val, .. }] if val == "external"))
                || matches!(
                    field.members.as_slice(),
                    [
                        PathMember::String { val: section, .. },
                        PathMember::String { val: key, .. }
                    ] if (section == "args" && extra_usage.extra_args.iter().any(|k| k == key))
                        || (section == "flags"
                            && extra_usage.extra_flags.iter().any(|k| k == key))
                );
            if !valid {
                let line = prog.line_of(span);
                let col = field.to_column_name();
                if seen.insert((line, col.clone())) {
                    errors.push(crate::ScriptCheckError {
                        line,
                        code: "undeclared_usage_field",
                        message: format!("undeclared field `$usage.{col}`"),
                        at_end: None,
                    });
                }
            }
        }
    }

    errors
}

fn find_prelude_nus_mise_var(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    mise_id: VarId,
    line_of_span: &impl Fn(Span) -> usize,
) -> Option<VarId> {
    use nu_protocol::ast::Expr;
    for pipeline in &block.pipelines {
        for elem in &pipeline.elements {
            if let Expr::Collect(_, inner) = &elem.expr.expr
                && let Expr::Block(bid) | Expr::Subexpression(bid) = inner.expr
                && let Some(found) = find_prelude_nus_mise_var(
                    working_set,
                    working_set.get_block(bid),
                    mise_id,
                    line_of_span,
                )
            {
                return Some(found);
            }
            if line_of_span(elem.expr.span) != 1 {
                continue;
            }
            if let Expr::Call(call) = &elem.expr.expr
                && working_set.get_decl(call.decl_id).name() == "let"
                && let (Some(lhs), Some(rhs)) =
                    (call.positional_iter().next(), call.positional_iter().nth(1))
                && let Expr::VarDecl(vid) = lhs.expr
                && matches!(rhs.expr, Expr::Var(rvid) if rvid == mise_id)
                && working_set.get_span_contents(lhs.span) == b"__nus_mise"
            {
                return Some(vid);
            }
        }
    }
    None
}

/// Run the full Phase A static audit + Phase B partial evaluation, tri-state `Analysis`, and residualization on a script.
pub fn plan_script(input: &PlanInput) -> PlanReport {
    let engine_state = build_plan_engine(input.file.as_deref(), &input.nu_lib_dirs);
    let header_source = input.header_source.as_deref().unwrap_or(&input.source);
    let mut program = parse_program_with_header(
        &engine_state,
        &input.source,
        header_source,
        input.file.as_deref(),
    );
    if let Some(handler) = input.invocation.as_ref().and_then(|i| i.handler.as_ref()) {
        program.entrypoint_decl = program
            .working_set
            .find_decl(handler.as_bytes())
            .filter(|id| program.local_decls.contains(id) && !program.is_prelude_decl(*id));
        program.entrypoint_name = handler.clone();
    }
    let workspace_root = input
        .workspace_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let file_ref = input
        .file
        .as_deref()
        .unwrap_or_else(|| Path::new("<inline>"));
    let (declared_input, declared_reqs) = match &input.invocation {
        Some(invocation) => (invocation.input.clone(), invocation.requirements.clone()),
        None => (
            nusage_spec::input::parse_script_header_input(header_source, file_ref)
                .ok()
                .flatten(),
            nusage_spec::require::parse_script_header_requirements(header_source, file_ref)
                .unwrap_or_default(),
        ),
    };

    let (
        mut static_audit,
        pure_decls,
        mut diagnostics,
        static_unsupported,
        static_reads_top_level_in,
    ) = analyze::analyze_static(
        &program,
        &input.catalog,
        &input.declared_tools,
        &workspace_root,
        &input.nu_lib_dirs,
        &input.callee_sources,
        declared_input.is_some(),
    );

    for req in &declared_reqs {
        push_requirement(
            &mut static_audit.requirements,
            RequirementEntry {
                capability: req.capability.clone(),
                env: req.env.clone(),
                source: Some("nusage-require".into()),
                detail: req.help.clone(),
                line: req.line,
            },
        );
    }

    // The parser recovers from an error, so what it made of the script is not what the author wrote.
    let mut syntax_errors = Vec::new();
    if !program.working_set.parse_errors.is_empty() {
        // Without the errors that only come from `$nu` having no value in a plan.
        let engine = build_engine(input.file.as_deref(), &input.nu_lib_dirs);
        let file = input.file.as_deref();
        let parsed = parse_program_with_header(&engine, &input.source, header_source, file);
        syntax_errors = check_program_syntax(
            &parsed,
            parsed.has_synthetic_prelude,
            false,
            &crate::UsageCheckFields::default(),
        );
    }
    let has_syntax_errors = !syntax_errors.is_empty();
    diagnostics.extend(syntax_errors.into_iter().map(|error| PlanDiagnostic {
        level: "error".into(),
        code: error.code.into(),
        message: error.message,
        line: error.line,
    }));
    diagnostics.extend(errors::check_program_errors_with_header(
        &program,
        header_source,
        &input.catalog,
        input.file.as_deref(),
    ));

    // Validate supplied `PipelineInput::Present` against the declared `nusage-input` contract
    // using native Nushell type semantics BEFORE binding it as `Known` in partial evaluation.
    let mut input_unsupported: Vec<String> = Vec::new();
    let effective_pipeline_input = match &input.pipeline_input {
        PipelineInput::Absent => PipelineInput::Absent,
        PipelineInput::Present { value } => match &declared_input {
            Some(inp) if input.input_validated => PipelineInput::Present {
                value: value.clone(),
            },
            Some(inp) => {
                if inp.schema.is_some() {
                    input_unsupported.push(format!(
                        "pipeline input `{}` declares a JSON Schema that was not validated before partial evaluation",
                        inp.name
                    ));
                    PipelineInput::Absent
                } else if let Some(ty_str) = declared_input_type_str(inp) {
                    match check_pipeline_input_type(value, &ty_str) {
                        InputTypeCheck::Valid => PipelineInput::Present {
                            value: value.clone(),
                        },
                        InputTypeCheck::Mismatch { expected, actual } => {
                            let msg = format!(
                                "invalid pipeline input `{}`: expected `{expected}`, got `{actual}`",
                                inp.name
                            );
                            diagnostics.push(PlanDiagnostic {
                                level: "error".into(),
                                code: "invalid_pipeline_input".into(),
                                message: msg.clone(),
                                line: inp.line,
                            });
                            input_unsupported.push(msg);
                            PipelineInput::Absent
                        }
                        InputTypeCheck::Unprovable(reason) => {
                            input_unsupported.push(reason);
                            PipelineInput::Absent
                        }
                    }
                } else {
                    input_unsupported.push(format!(
                        "pipeline input `{}` type could not be proven statically",
                        inp.name
                    ));
                    PipelineInput::Absent
                }
            }
            None => {
                // Never bind undeclared stdin as a known pure input.
                input_unsupported.push(
                    "pipeline input was supplied but script declares no `nusage-input`".into(),
                );
                PipelineInput::Absent
            }
        },
    };

    let mise = input.context.as_ref().and_then(|ctx| ctx.binding.as_ref());
    let peval_out = residualize::partial_eval(
        &program,
        &pure_decls,
        input,
        &effective_pipeline_input,
        &workspace_root,
        declared_input.as_ref(),
    );
    let partial_eval = peval_out.partial_eval;
    let known_output = peval_out.known_output;
    diagnostics.extend(peval_out.diagnostics);

    // Collect blocking unsupported reasons across host wrapper, input validation, static audit, and partial eval.
    let mut unsupported_reasons: Vec<String> = Vec::new();
    let mut push_unsupported = |reason: String| {
        if !reason.is_empty() && !unsupported_reasons.contains(&reason) {
            unsupported_reasons.push(reason);
        }
    };
    if has_syntax_errors {
        push_unsupported("the script does not parse".into());
    }
    if program.depends_on_host && !has_syntax_errors {
        push_unsupported(
            "what the script imports depends on `$nu`, which a plan doesn't know".into(),
        );
    }
    if program.entrypoint_decl.is_none()
        && let Some(handler) = input.invocation.as_ref().and_then(|i| i.handler.as_ref())
    {
        push_unsupported(format!("cannot resolve selected handler `{handler}`"));
    }
    for r in &input.external_unsupported {
        push_unsupported(r.clone());
    }
    for r in input_unsupported {
        push_unsupported(r);
    }
    let has_static_unsupported = !static_unsupported.is_empty();
    for r in static_unsupported {
        push_unsupported(r);
    }
    for r in peval_out.unsupported_reasons {
        push_unsupported(r);
    }

    if !partial_eval.residual_parses {
        let detail = peval_out
            .residual_parse_error
            .unwrap_or_else(|| "emitted residual Nushell script failed parse validation".into());
        diagnostics.push(PlanDiagnostic {
            level: "error".into(),
            code: "residual_parse_error".into(),
            message: format!("Emitted residual Nushell script failed parse check: {detail}"),
            line: 0,
        });
        push_unsupported(format!(
            "emitted residual Nushell script does not parse: {detail}"
        ));
    }

    // Build set of provided capabilities from `input.capabilities` + `input.context.capabilities`.
    let mut provided_caps: BTreeSet<String> = input.capabilities.iter().cloned().collect();
    let mut secrets = nusage_spec::TaskSecrets::default();
    if let Some(ctx) = &input.context {
        provided_caps.extend(ctx.capabilities.iter().cloned());
        if ctx.task.is_some() || mise.is_some() {
            provided_caps.insert("task-context".into());
        }
        if let Some(task) = &ctx.task {
            secrets = task.task_secrets();
            provided_caps.extend(secrets.supplied.iter().map(|name| format!("env:{name}")));
        }
    }
    let is_satisfied = |req: &RequirementEntry| -> bool {
        provided_caps.contains(&req.capability)
            || req.variables().any(|name| {
                input.vars.contains_key(name) || provided_caps.contains(&format!("env:{name}"))
            })
    };

    // Collect unsatisfied requirements (stillRequires) from live Phase B execution.
    let mut still_requires: Vec<RequirementEntry> = Vec::new();
    if let Some(req) = peval_out.missing_mise {
        push_requirement(&mut still_requires, req);
    }
    for req in &input.external_requirements {
        if !is_satisfied(req) {
            push_requirement(&mut still_requires, req.clone());
        }
    }
    for req in &declared_reqs {
        let entry = RequirementEntry {
            capability: req.capability.clone(),
            env: req.env.clone(),
            source: Some("nusage-require".into()),
            detail: req.help.clone(),
            line: req.line,
        };
        if !is_satisfied(&entry) {
            push_requirement(&mut still_requires, entry);
        }
    }
    for req in peval_out.missing_requirements {
        if !is_satisfied(&req) {
            push_requirement(&mut still_requires, req);
        }
    }
    // Check declared `nusage-input` requirement vs explicit `PipelineInput::Absent`.
    if let Some(ref inp) = declared_input
        && inp.required
        && matches!(input.pipeline_input, PipelineInput::Absent)
    {
        push_requirement(
            &mut still_requires,
            RequirementEntry {
                capability: format!("input:{}", inp.name),
                env: None,
                source: Some("nusage-input".into()),
                detail: Some(format!(
                    "command declares required `nusage-input \"{}\"` but no pipeline input was supplied",
                    inp.name
                )),
                line: inp.line,
            },
        );
    }
    // Undeclared `$in` read is NEVER silently treated as a declared input.
    if static_reads_top_level_in && declared_input.is_none() {
        push_requirement(
            &mut static_audit.requirements,
            RequirementEntry {
                capability: "stdin:undeclared".into(),
                env: None,
                source: Some("undeclared_in".into()),
                detail: Some("script reads `$in` without declaring `nusage-input`".into()),
                line: 1,
            },
        );
    }
    if peval_out.reads_top_level_in && declared_input.is_none() {
        let entry = RequirementEntry {
            capability: "stdin:undeclared".into(),
            env: None,
            source: Some("undeclared_in".into()),
            detail: Some("script reads `$in` without declaring `nusage-input`".into()),
            line: peval_out.top_level_in_line.unwrap_or(1),
        };
        if !is_satisfied(&entry) {
            push_requirement(&mut still_requires, entry);
        }
    }
    // Live CLI invocations: attach any `nusage-require` declarations from the catalog.
    for call in &partial_eval.concrete_calls {
        let head = call
            .command
            .split_whitespace()
            .next()
            .unwrap_or(&call.command)
            .trim_start_matches('^');
        let mut full_args: Vec<String> = call
            .command
            .split_whitespace()
            .skip(1)
            .map(str::to_string)
            .collect();
        full_args.extend(call.args.iter().cloned());
        for req in input.catalog.resolve_requirements(head, &full_args) {
            let entry = RequirementEntry {
                capability: req.capability,
                env: req.env,
                source: Some(format!("command:{}", call.command)),
                detail: req.help,
                line: call.line,
            };
            if !is_satisfied(&entry) {
                push_requirement(&mut still_requires, entry);
            }
        }
    }

    for req in &mut still_requires {
        let Some(name) = req.variables().find(|name| secrets.unclear.contains(*name)) else {
            continue;
        };
        let why = format!(
            "an `env` value of the Mise task refers to `{name}`, and `mise tasks info` does not say whether its `secrets` lists that too; if it does, pass `--capability env:{name}`"
        );
        req.detail = Some(match req.detail.take() {
            Some(detail) => format!("{detail}; {why}"),
            None => why,
        });
    }

    // Collect remaining concrete effects and unknown-effect flag (orthogonal to requirements!).
    let mut remaining_effects: Vec<EffectSummary> = Vec::new();
    let mut has_unknown_effect = false;
    for call in &partial_eval.concrete_calls {
        match call.kind {
            EffectKind::Pure => {}
            EffectKind::Unknown => {
                has_unknown_effect = true;
            }
            other => {
                remaining_effects.push(EffectSummary {
                    operation: format!("{}:{}:{}", other.as_str(), call.authority, call.command),
                    kind: other,
                    authority: call.authority.clone(),
                    command: call.command.clone(),
                    line: call.line,
                });
            }
        }
    }

    // Emit blocking `unsupported_analysis` diagnostics for every unsupported reason (skipping the
    // residual parse reason when `residual_parse_error` was already recorded).
    for reason in &unsupported_reasons {
        if reason.starts_with("emitted residual Nushell script does not parse:") {
            continue;
        }
        diagnostics.push(PlanDiagnostic {
            level: "error".into(),
            code: "unsupported_analysis".into(),
            message: reason.clone(),
            line: 0,
        });
    }

    let kind = if !unsupported_reasons.is_empty() {
        AnalysisKind::Unsupported
    } else if !still_requires.is_empty() {
        AnalysisKind::Open
    } else {
        AnalysisKind::Closed
    };

    let effect_status = if has_unknown_effect {
        EffectStatus::Unknown
    } else if !remaining_effects.is_empty() {
        EffectStatus::Effectful
    } else if kind == AnalysisKind::Unsupported {
        // Unsupported analysis cannot prove the computation effect-free.
        EffectStatus::Unknown
    } else {
        EffectStatus::EffectFree
    };

    let pure = kind == AnalysisKind::Closed && effect_status == EffectStatus::EffectFree;

    let (public_task, template, mut tags, task_run) =
        match input.context.as_ref().and_then(|c| c.task.as_ref()) {
            Some(t) => (
                Some(t.name.clone()),
                t.template.clone(),
                t.tags.clone(),
                t.run.clone(),
            ),
            None => (None, None, Vec::new(), Vec::new()),
        };
    for tag in &program.mise_header.tags {
        if !tags.contains(tag) {
            tags.push(tag.clone());
        }
    }

    let mut partial_eval = partial_eval;
    if effect_status == EffectStatus::Unknown && partial_eval.verdict == "pure" {
        partial_eval.verdict = "unknown".into();
    }
    if ((input.file.is_none() && effect_status == EffectStatus::Unknown) || has_static_unsupported)
        && static_audit.verdict == "pure"
    {
        static_audit.verdict = "unknown".into();
    }

    let script_label = input
        .file
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| public_task.clone())
        .unwrap_or_else(|| "<inline>".into());

    let helper_script = input
        .file
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let call = CallRepresentation {
        public_task,
        template,
        tags,
        helper_script,
        task_run,
        bound_arguments: input.args.clone(),
        pipeline_input: input.pipeline_input.clone(),
    };

    let mut selected_tools: BTreeMap<String, MiseTool> = BTreeMap::new();
    for (spec_key, ver) in input.tool_specs.values() {
        selected_tools.insert(spec_key.clone(), MiseTool::version(ver.clone()));
    }
    let (context_kind, active_profiles, active_fragments, config_root, cwd) = match &input.context {
        Some(ctx) => {
            let mut frags = ctx.active_fragments.clone();
            if let Some(t) = &ctx.task {
                for src in &t.config_sources {
                    if !frags.contains(src) {
                        frags.push(src.clone());
                    }
                }
                if let Some(src) = &t.source
                    && !frags.contains(src)
                {
                    frags.push(src.clone());
                }
            }
            for (k, tool) in &ctx.selected_tools {
                selected_tools.insert(k.clone(), tool.clone());
            }
            let config_root = ctx
                .workspace_root
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            let cwd = ctx
                .cwd
                .as_ref()
                .or_else(|| ctx.task.as_ref().and_then(|t| t.dir.as_ref()))
                .map(|p| p.to_string_lossy().into_owned());
            (
                ctx.kind,
                ctx.active_profiles.clone(),
                frags,
                config_root,
                cwd,
            )
        }
        None => (None, Vec::new(), Vec::new(), None, None),
    };

    let context_summary = SuppliedContextSummary {
        kind: context_kind,
        active_profiles,
        active_fragments,
        provided_capabilities: provided_caps.into_iter().collect(),
        selected_tools,
        config_root,
        cwd,
    };

    let mut report = PlanReport {
        schema_version: PLAN_REPORT_SCHEMA_VERSION,
        script: script_label,
        entrypoint: program.entrypoint_name.clone(),
        call,
        context: context_summary,
        analysis: Analysis {
            kind,
            effect_status,
            pure,
            still_requires,
            remaining_effects,
            unsupported_reasons,
        },
        static_audit,
        partial_eval,
        diagnostics,
        content_digest: None,
        known_output,
    };
    report.refresh_content_digest();
    report
}

/// What the script behind a generated definition requires, for the script that calls it at `line`.
pub(crate) fn called_script_requirements(
    prog: &ParsedProgram<'_>,
    catalog: &EffectCatalog,
    decl_id: DeclId,
    line: usize,
) -> Vec<RequirementEntry> {
    if !prog.is_prelude_decl(decl_id) {
        return Vec::new();
    }
    let name = prog.working_set.get_decl(decl_id).name();
    let mut words = name.split(' ').map(str::to_string);
    let script = words.next().unwrap_or_default();
    catalog
        .resolve_requirements(&script, &words.collect::<Vec<_>>())
        .into_iter()
        .map(|req| RequirementEntry {
            capability: req.capability,
            env: req.env,
            source: Some(format!("script:{name}")),
            detail: req.help,
            line,
        })
        .collect()
}

/// Add a requirement, unless the list has it.
/// One capability can come from different variables, and a host that supplies one of them may not supply the other.
pub(crate) fn push_requirement(list: &mut Vec<RequirementEntry>, entry: RequirementEntry) {
    let same = |existing: &RequirementEntry| {
        let (one, other) = (existing.variables().next(), entry.variables().next());
        existing.capability == entry.capability
            && (one == other || one.is_none() || other.is_none())
    };
    if !list.iter().any(same) {
        list.push(entry);
    }
}

/// Outcome of checking a finite JSON pipeline value against a declared Nushell input type using `nu_parser` and native `nu_protocol::CompareTypes::is_assignable_to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputTypeCheck {
    /// Value satisfies the declared native Nushell type.
    Valid,
    /// Value violates the declared native Nushell type.
    Mismatch { expected: String, actual: String },
    /// Type could not be proven natively (e.g. unparseable type or opaque non-JSON Nu type).
    Unprovable(String),
}

/// Check a finite JSON value against a Nushell input type expression (e.g. `"oneof<record<x: int>, nothing>"`) using `nu_parser` and native `Value::is_assignable_to` — the same check Nushell's own engine executes at runtime.
pub fn check_pipeline_input_type(value: &serde_json::Value, ty_str: &str) -> InputTypeCheck {
    check_decoded_input_type(&jval_to_nu_value(value), ty_str)
}

/// Check the value that reaches the handler after declared JSON conversions.
pub fn check_decoded_input_type(nu_val: &Value, ty_str: &str) -> InputTypeCheck {
    use nu_protocol::CompareTypes;

    let expected = match parse_nu_type(ty_str) {
        Ok(ty) => ty,
        Err(reason) => return InputTypeCheck::Unprovable(reason),
    };
    if let Some(opaque) = find_unprovable_nu_type(&expected) {
        return InputTypeCheck::Unprovable(format!(
            "cannot prove JSON pipeline input against opaque Nushell type `{opaque}` inside `{ty_str}`"
        ));
    }
    if nu_val.is_assignable_to(&expected) {
        InputTypeCheck::Valid
    } else {
        InputTypeCheck::Mismatch {
            expected: expected.to_string(),
            actual: nu_val.get_type().to_string(),
        }
    }
}

fn parse_nu_type(ty_str: &str) -> Result<nu_protocol::Type, String> {
    let engine = nu_cmd_lang::create_default_context();
    let mut working_set = nu_protocol::engine::StateWorkingSet::new(&engine);
    let src = format!("def __nusage_type_probe []: {ty_str} -> any {{ $in }}\n");
    let _ = nu_parser::parse(&mut working_set, None, src.as_bytes(), false);
    if let Some(err) = working_set.parse_errors.first() {
        return Err(format!(
            "cannot parse declared Nushell input type `{ty_str}`: {err}"
        ));
    }
    let decl_id = working_set
        .find_decl(b"__nusage_type_probe")
        .ok_or_else(|| format!("Nushell failed to resolve declared input type `{ty_str}`"))?;
    let sig = working_set.get_decl(decl_id).signature();
    sig.input_output_types
        .first()
        .map(|(in_ty, _)| in_ty.clone())
        .ok_or_else(|| format!("Nushell produced no input signature type for `{ty_str}`"))
}

fn find_unprovable_nu_type(ty: &nu_protocol::Type) -> Option<String> {
    use nu_protocol::Type;
    match ty {
        Type::Block | Type::CellPath | Type::Closure | Type::Custom(_) | Type::Error => {
            Some(ty.to_string())
        }
        Type::List(inner) => find_unprovable_nu_type(inner),
        Type::Record(cols) | Type::Table(cols) => cols
            .iter()
            .find_map(|(_, col_ty)| find_unprovable_nu_type(col_ty)),
        Type::OneOf(oneof) => oneof.iter().find_map(find_unprovable_nu_type),
        _ => None,
    }
}

fn jval_to_nu_value(val: &serde_json::Value) -> Value {
    use nu_protocol::IntoValue;
    use serde::Deserialize;
    nu_json::Value::deserialize(val)
        .expect("every JSON value has a Nu JSON representation")
        .into_value(Span::unknown())
}

fn declared_input_type_str(inp: &nusage_spec::InputSpec) -> Option<String> {
    let base = if let Some(ty) = &inp.ty {
        ty.clone()
    } else if inp.schema.is_some() {
        return None;
    } else if inp.framing.as_deref() == Some("jsonl") {
        "list<any>".to_string()
    } else if inp.framing.as_deref() == Some("json") || inp.media_type.is_some() {
        "any".to_string()
    } else {
        "string".to_string()
    };
    if inp.required
        || matches!(base.as_str(), "any" | "nothing")
        || (base.starts_with("oneof<") && base.contains("nothing"))
    {
        Some(base)
    } else {
        Some(format!("oneof<{base}, nothing>"))
    }
}

#[cfg(test)]
mod input_type_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_nu_input_type_check_matches_runtime_semantics() {
        let ty = "oneof<record<x: int>, nothing>";
        assert_eq!(
            check_pipeline_input_type(&json!({"x": 42}), ty),
            InputTypeCheck::Valid
        );
        assert_eq!(
            check_pipeline_input_type(&json!({"x": 42, "extra": "ok"}), ty),
            InputTypeCheck::Valid
        );
        assert_eq!(
            check_pipeline_input_type(&json!(null), ty),
            InputTypeCheck::Valid
        );

        for invalid in [
            json!({"x": "42"}),
            json!({}),
            json!("wrong"),
            json!({"x": null}),
        ] {
            assert!(
                matches!(
                    check_pipeline_input_type(&invalid, ty),
                    InputTypeCheck::Mismatch { .. }
                ),
                "expected mismatch for {invalid}, got {:?}",
                check_pipeline_input_type(&invalid, ty)
            );
        }

        assert!(matches!(
            check_pipeline_input_type(&json!({}), "closure"),
            InputTypeCheck::Unprovable(_)
        ));
    }

    #[test]
    fn analyze_script_static_shares_one_parse_across_checks() {
        let mut catalog = EffectCatalog::with_defaults();
        catalog.insert_errors(&["gate", "check"], &["Missing"]);
        let prelude = "let usage: record<cmd: list<string>, args: record<id: int>, flags: record<>> = ($env.NUS_USAGE? | default \"{}\" | from nuon); let mise: record = {}; let __nus_mise = $mise";
        let header = "#!/usr/bin/env nus\n#USAGE arg (int)\"<id>\"\nlet _ = $usage.args.typo\nmatch (gate check) {\n  { _tag: \"Ok\", value: $v } => $v\n}\n42\n";
        let parse_src = format!("{prelude}\n{}", header.split_once('\n').unwrap().1);
        let result = analyze_script_static(&StaticScriptCheck {
            parse_source: &parse_src,
            header_source: header,
            file: Some(Path::new("/tmp/shared-check.nu")),
            nu_lib_dirs: &[],
            catalog: &catalog,
            has_synthetic_prelude: true,
            check_closed_usage: true,
            extra_usage: &crate::UsageCheckFields::default(),
            output_handlers: vec![None],
        });
        assert!(
            result
                .syntax_errors
                .iter()
                .any(|e| e.code == "undeclared_usage_field"
                    && e.message.contains("$usage.args.typo")),
            "expected undeclared_usage_field: {:?}",
            result.syntax_errors
        );
        assert!(
            result
                .error_diagnostics
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match" && d.message.contains("Missing")),
            "expected non_exhaustive_result_match: {:?}",
            result.error_diagnostics
        );
        assert_eq!(result.handler_exits.len(), 1);
        assert!(
            result.handler_exits[0]
                .1
                .iter()
                .any(|e| e.ty == nu_protocol::Type::Int),
            "expected int exit return: {:?}",
            result.handler_exits
        );
    }
}
