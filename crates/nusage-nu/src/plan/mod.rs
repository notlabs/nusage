//! Native Rust Phase A (static effect, authority, gate, mise tool-graph, and `@const` audit)
//! + Phase B (invocation-time partial evaluation and canonical residual Nushell emitter)
//! built directly over `nu_parser` and `nu_protocol::ast`.

pub mod analyze;
pub mod catalog;
pub mod residualize;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nu_protocol::ast::Block;
use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{DeclId, Span, Value};
use nusage_spec::EffectKind;

use crate::check::ENGINE;
pub use catalog::{Classification, EffectCatalog, classify_effects};

/// Structured inputs to [`plan_script`].
#[derive(Debug, Clone, Default)]
pub struct PlanInput {
    /// Script path on disk (used for `PWD`, `use` resolution, and report labeling).
    pub file: Option<PathBuf>,
    /// Raw Nushell script source text.
    pub source: String,
    /// Concrete invocation arguments: either `$usage` record `{args: ..., flags: ...}` or `main` params.
    pub args: serde_json::Map<String, serde_json::Value>,
    /// Concrete `$env` / template var overrides for partial evaluation.
    pub vars: BTreeMap<String, serde_json::Value>,
    /// Declared tools from workspace `mise` configuration.
    pub declared_tools: Vec<String>,
    /// Mapping from normalized binary name (e.g. `jj`, `nus`, `mergiraf`) to `(mise_tool_key, version)`.
    pub tool_specs: BTreeMap<String, (String, String)>,
    /// Additional `NU_LIB_DIRS` for native `nu_parser` `use` module resolution.
    pub nu_lib_dirs: Vec<PathBuf>,
    /// Workspace root path (for workspace-containment FS checks).
    pub workspace_root: Option<PathBuf>,
    /// Loaded effect catalog (builtin defaults + workspace/CLI `.usage.kdl` specs).
    pub catalog: EffectCatalog,
}

/// Complete Phase A + Phase B report matching `plan-report.schema.json` (schema_version = 1).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlanReport {
    pub schema_version: u32,
    pub script: String,
    pub entrypoint: String,
    pub state_model: StateModel,
    pub static_audit: StaticAudit,
    pub partial_eval: PartialEval,
    pub diagnostics: Vec<PlanDiagnostic>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StateModel {
    pub state: String,
    pub transition: String,
    pub verdict: String,
    pub cell_kind: String,
    pub cacheable: bool,
    pub auto_converge: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StaticAudit {
    pub verdict: String,
    pub must_effects: Vec<EffectEntry>,
    pub may_effects: Vec<EffectEntry>,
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
    pub cell_kind: String,
    pub cacheable: bool,
    pub auto_converge: bool,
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
    pub root_block: Arc<Block>,
    pub base_offset: usize,
    pub preamble_len: usize,
    pub orig_source: String,
    pub entrypoint_name: String,
    pub entrypoint_decl: Option<DeclId>,
    pub local_decls: Vec<DeclId>,
    pub mise_header: MiseHeader,
}

impl<'a> ParsedProgram<'a> {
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
}

/// Build an `EngineState` configured with `PWD` and `NU_LIB_DIRS` for native `use` resolution.
pub(crate) fn build_engine(file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    let mut engine_state = ENGINE.clone();
    let dir = file
        .and_then(|f| f.parent())
        .and_then(|d| std::path::absolute(d).ok())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    engine_state.add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::unknown()),
    );
    let mut dirs: Vec<Value> = nu_lib_dirs
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| Value::string(d.to_string_lossy(), Span::unknown()))
        .collect();
    if let Ok(env_dirs) = std::env::var("NU_LIB_DIRS") {
        for part in env_dirs.split([':', ';']) {
            if !part.is_empty() {
                dirs.push(Value::string(part, Span::unknown()));
            }
        }
    }
    if !dirs.is_empty() {
        engine_state.add_env_var("NU_LIB_DIRS".into(), Value::list(dirs, Span::unknown()));
    }
    engine_state
}

/// Parse `#MISE tags=[...]`, `sources=[...]`, `outputs=[...]` comment lines.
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
                header.tags.extend(
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string)),
                );
            }
            if let Some(arr) = val.get("sources").and_then(|v| v.as_array()) {
                header.sources.extend(
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string)),
                );
            }
            if let Some(arr) = val.get("outputs").and_then(|v| v.as_array()) {
                header.outputs.extend(
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string)),
                );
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

/// Parse a script with an attribute preamble (`attr const`, `attr usage`, `attr mise`, and a
/// placeholder `let usage = {}` when the script references `$usage` directly).
pub(crate) fn parse_program<'a>(
    engine_state: &'a EngineState,
    source: &str,
    file: Option<&Path>,
) -> ParsedProgram<'a> {
    let mut preamble = String::from(
        "alias \"attr const\" = echo\nalias \"attr usage\" = echo\nalias \"attr mise\" = echo\n",
    );
    if source.contains("$usage") && !source.contains("let usage") {
        preamble.push_str("let usage = {args: {}, flags: {}}\n");
    }
    let preamble_len = preamble.len();
    let full_source = format!("{preamble}{source}");

    let mut working_set = StateWorkingSet::new(engine_state);
    let base_offset = working_set.next_span_start();
    let fname = file.map(|f| f.to_string_lossy().into_owned());
    let root_block = nu_parser::parse(
        &mut working_set,
        fname.as_deref(),
        full_source.as_bytes(),
        false,
    );

    let engine_decls = engine_state.num_decls();
    let mut local_decls = Vec::new();
    let mut entrypoint_decl = None;

    for id in engine_decls..working_set.num_decls() {
        let decl_id = DeclId::new(id);
        let decl = working_set.get_decl(decl_id);
        if let Some(bid) = decl.block_id() {
            // Only treat declarations defined directly in this script (not imported via `use`)
            // as local defs or the script's own `main` entrypoint.
            let blk = working_set.get_block(bid);
            let in_this_file = blk.span.is_some_and(|s| {
                s.start >= base_offset && s.end <= base_offset + full_source.len()
            });
            if in_this_file {
                if decl.name() == "main" {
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

    ParsedProgram {
        working_set,
        root_block,
        base_offset,
        preamble_len,
        orig_source: source.to_string(),
        entrypoint_name,
        entrypoint_decl,
        local_decls,
        mise_header: parse_mise_header(source),
    }
}

/// Run the full Phase A static audit + Phase B partial evaluation & residualization on a script.
pub fn plan_script(input: &PlanInput) -> PlanReport {
    let engine_state = build_engine(input.file.as_deref(), &input.nu_lib_dirs);
    let program = parse_program(&engine_state, &input.source, input.file.as_deref());
    let workspace_root = input
        .workspace_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let (static_audit, pure_decls, mut diagnostics) = analyze::analyze_static(
        &program,
        &input.catalog,
        &input.declared_tools,
        &workspace_root,
    );

    let (partial_eval, peval_diags) = residualize::partial_eval(
        &program,
        &pure_decls,
        &input.catalog,
        &input.args,
        &input.vars,
        &input.tool_specs,
        &workspace_root,
    );
    diagnostics.extend(peval_diags);

    if !partial_eval.residual_parses {
        diagnostics.push(PlanDiagnostic {
            level: "warn".into(),
            code: "residual_parse_warning".into(),
            message: "Emitted residual Nushell script reported a parse error on round-trip check"
                .into(),
            line: 0,
        });
    }

    let script_label = input
        .file
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<inline>".into());
    let transition = input
        .file
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.entrypoint_name.clone());

    PlanReport {
        schema_version: 1,
        script: script_label,
        entrypoint: program.entrypoint_name.clone(),
        state_model: StateModel {
            state: "jj-revset".into(),
            transition,
            verdict: partial_eval.verdict.clone(),
            cell_kind: partial_eval.cell_kind.clone(),
            cacheable: partial_eval.cacheable,
            auto_converge: partial_eval.auto_converge,
        },
        static_audit,
        partial_eval,
        diagnostics,
    }
}
