//! Phase B — Invocation-Time Partial Evaluator & Canonical Residual Nushell Emitter directly over `nu_protocol::ast`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::jval_to_nu_value;
use nu_protocol::ast::{
    Argument, Assignment, Block, Boolean, Call, Expr, Expression, ExternalArgument, ListItem,
    MatchArm, MatchPattern, Math, Operator, PathMember, Pipeline, PipelineRedirection, RecordItem,
    RedirectionSource, RedirectionTarget, Traverse,
};
use nu_protocol::engine::{Matcher, StateWorkingSet};
use nu_protocol::{BlockId, DeclId, Record, Signals, Span, Value, VarId};
use nusage_spec::{EffectKind, InputSpec};
use serde_json::Value as JVal;

use super::analyze::redirection_op;
use super::catalog::{
    EffectCatalog, classify_effects, is_external_fs_path, lookup_builtin_effect_paths,
};
use super::{
    CalleeSource, ConcreteCall, ParsedProgram, PartialEval, PipelineInput, PlanDiagnostic,
    RequirementEntry, build_engine, build_plan_engine, called_script_requirements,
    lookup_callee_source, parse_program_with_header, push_requirement, resolve_run_script,
};

#[derive(Debug, Clone)]
enum AbsVal {
    Known(Value),
    Unknown(Option<String>),
    /// Unbound top-level pipeline input; reading it records `reads_top_level_in` on live paths only.
    UnboundIn,
    Closure {
        bid: BlockId,
        source: String,
        captured: Rc<EnvScope>,
    },
    /// A `where` row-condition expression that must stay unparenthesized in call position.
    RowCondition(String),
}

fn try_nu_value_expr(v: &Value) -> Result<String, String> {
    match v {
        Value::CellPath { val, .. } => Ok(val.to_string()),
        Value::Range { val, .. } => Ok(val.to_string()),
        other => crate::try_default_text(other).map_err(|e| e.to_string()),
    }
}

impl AbsVal {
    fn as_known(&self) -> Option<&Value> {
        match self {
            Self::Known(v) => Some(v),
            Self::Unknown(_) | Self::UnboundIn | Self::Closure { .. } | Self::RowCondition(_) => {
                None
            }
        }
    }

    fn as_string_val(&self) -> Option<String> {
        self.as_known()?.coerce_string().ok()
    }

    fn interpolation_text(&self) -> Option<String> {
        match self.as_known()? {
            Value::Nothing { .. } => Some(String::new()),
            Value::String { .. } | Value::Int { .. } | Value::Bool { .. } | Value::Float { .. } => {
                self.as_string_val()
            }
            // Nu formats dates relative to the runtime clock and sizes using the user's config.
            _ => None,
        }
    }

    fn push_external_arg(&self, concrete: &mut Vec<String>, residual: &mut Vec<String>) {
        if let Some(text) = self.as_string_val() {
            residual.push(format_ext_arg(&text));
            concrete.push(text);
        } else {
            concrete.push("<unknown>".into());
            // A bare NUON unit literal would become text in an external call.
            residual.push(match self {
                Self::Known(_) => format!("({})", self.to_nu_expr()),
                _ => format_call_arg(self),
            });
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Known(v) => v.as_bool().ok(),
            _ => None,
        }
    }

    fn to_nu_expr(&self) -> String {
        match self {
            Self::Known(v) => try_nu_value_expr(v).unwrap_or_else(|_| "null".to_string()),
            Self::Unknown(Some(s)) if !s.is_empty() => s.clone(),
            Self::Unknown(_) => "null".to_string(),
            Self::UnboundIn => "$in".to_string(),
            Self::Closure { source, .. } => source.clone(),
            Self::RowCondition(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone)]
enum CallPosArg {
    Regular(AbsVal),
    Spread(AbsVal),
}

impl CallPosArg {
    fn val(&self) -> &AbsVal {
        match self {
            Self::Regular(v) | Self::Spread(v) => v,
        }
    }

    fn val_mut(&mut self) -> &mut AbsVal {
        match self {
            Self::Regular(v) | Self::Spread(v) => v,
        }
    }

    fn is_spread(&self) -> bool {
        matches!(self, Self::Spread(_))
    }
}

#[derive(Debug, Clone)]
struct MutVarInfo {
    name: String,
    materialized: bool,
}

#[derive(Debug, Clone, Default)]
struct EnvScope {
    by_id: HashMap<VarId, AbsVal>,
    /// When each value of `by_id` was made: see [`EnvScope::tick`].
    made_at: HashMap<VarId, u64>,
    /// Counts the declarations in the residual, for all scopes of a script.
    clock: Rc<Cell<u64>>,
    mut_vars: HashMap<VarId, MutVarInfo>,
    /// Variable names for resolving local `$usage` bindings inside synthetic shadow `def`s.
    var_names: HashMap<VarId, String>,
    /// Scoped `$env.<KEY>` mutations (`Some(v)` = concrete updated value, `None` = invalidated/unknown).
    env_overrides: HashMap<String, Option<Value>>,
    /// Set when an unanalyzable bulk env mutation (`load-env $unknown`) invalidated all host env bindings.
    env_all_invalidated: bool,
}

impl EnvScope {
    fn tick(&self) -> u64 {
        self.clock.set(self.clock.get() + 1);
        self.clock.get()
    }

    fn invalidate_env_from_branch(&mut self, branch: &EnvScope) {
        if branch.env_all_invalidated {
            self.env_all_invalidated = true;
            for v in self.env_overrides.values_mut() {
                *v = None;
            }
        }
        for (k, branch_val) in &branch.env_overrides {
            if self.env_overrides.get(k) != Some(branch_val) {
                self.env_overrides.insert(k.clone(), None);
            }
        }
    }
    fn set(&mut self, id: Option<VarId>, val: AbsVal) {
        if let Some(vid) = id {
            self.by_id.insert(vid, val);
            self.made_at.insert(vid, self.clock.get());
        }
    }

    fn set_named(&mut self, id: Option<VarId>, name: Option<&str>, val: AbsVal) {
        if let Some(vid) = id {
            self.by_id.insert(vid, val);
            self.made_at.insert(vid, self.clock.get());
            if let Some(n) = name {
                self.var_names.insert(vid, n.to_string());
            }
        }
    }

    fn get(&self, id: VarId) -> Option<&AbsVal> {
        self.by_id.get(&id)
    }

    fn find_known_by_name(&self, name: &str) -> Option<&Value> {
        self.var_names
            .iter()
            .find(|(_, n)| n.as_str() == name)
            .and_then(|(vid, _)| self.by_id.get(vid))
            .and_then(AbsVal::as_known)
    }
}

#[derive(Debug, Clone, Default)]
enum ControlFlow {
    #[default]
    Next,
    Return(AbsVal),
    /// Exhaustive branch statement where every branch exits and at least one exits via `return`.
    ReturnStmt {
        stmt: String,
        may_diverge: bool,
    },
    Break,
    Continue,
    Diverge(String),
}

impl ControlFlow {
    fn is_next(&self) -> bool {
        matches!(self, Self::Next)
    }

    fn is_return(&self) -> bool {
        matches!(self, Self::Return(_) | Self::ReturnStmt { .. })
    }

    fn may_diverge(&self) -> bool {
        matches!(
            self,
            Self::Diverge(_)
                | Self::ReturnStmt {
                    may_diverge: true,
                    ..
                }
        )
    }
}

fn combine_branch_flows(flows: &[&ControlFlow], stmt: String) -> ControlFlow {
    let any_return = flows.iter().any(|f| f.is_return());
    if any_return {
        let may_diverge = flows.iter().any(|f| f.may_diverge());
        ControlFlow::ReturnStmt { stmt, may_diverge }
    } else {
        ControlFlow::Diverge(stmt)
    }
}

#[derive(Clone, Default)]
struct Names {
    /// When a variable of each name was first and last declared: see [`EnvScope::tick`].
    /// A text that is older than the first one has the name in a block of its own.
    declared: HashMap<String, (u64, u64)>,
    /// The names in what the current statement has read so far.
    read: BTreeSet<String>,
}

/// The names of the variables in a residual text.
fn names_in(text: &str) -> impl Iterator<Item = &str> {
    text.split('$').skip(1).filter_map(|rest| {
        let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_');
        let name = &rest[..end.unwrap_or(rest.len())];
        (!name.is_empty()).then_some(name)
    })
}

#[derive(Clone, Default)]
struct PevalState {
    calls: Vec<ConcreteCall>,
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    mise_tasks: BTreeSet<String>,
    env_reads: BTreeMap<String, JVal>,
    missing_requirements: Vec<RequirementEntry>,
    missing_mise: Option<RequirementEntry>,
    reads_top_level_in: bool,
    top_level_in_line: Option<usize>,
    unsupported_reasons: Vec<String>,
    pruned_branches: usize,
    folded_const_calls: usize,
    statements: Vec<String>,
    /// How many statements there were when the last one was the value of what was just evaluated.
    /// A value that isn't there yet can have the same text as the last statement.
    emitted_at: Option<usize>,
    /// The variables of the residual after `statements`.
    names: Names,
    diagnostics: Vec<PlanDiagnostic>,
    flow: ControlFlow,
    /// Set when an unknown conditional branch exited early (`return`/`break`/`continue`/`error make`), so subsequent statements in the enclosing block are conditionally executed (`may`).
    may_exit_guard: Option<String>,
    /// Set when a residual conditional has a `return`, so the statements can't go into another body as they are.
    open_return: bool,
    /// Set when a residual conditional emitted an unresolved `break` or `continue` (used to bail out of loop unrolling).
    unresolved_loop_jump: bool,
}

impl PevalState {
    /// Add a statement that is also the value of what is evaluated.
    fn emit(&mut self, statement: String) {
        self.statements.push(statement);
        self.emitted_at = Some(self.statements.len());
    }

    /// Whether the value that was just evaluated is the last statement.
    fn is_emitted(&self) -> bool {
        self.emitted_at == Some(self.statements.len())
    }

    /// Start a block, and give the names outside it.
    fn enter_block(&mut self) -> Names {
        let outside = self.names.clone();
        self.names.read.clear();
        outside
    }

    /// Take the statements since `start` for a block of their own, whose variables end with it.
    fn split_block(&mut self, start: usize, outside: Names) -> Vec<String> {
        self.names = outside;
        self.emitted_at = None;
        self.statements.split_off(start)
    }

    /// End a block whose statements go in front of the current one, where their variables hide others.
    fn leave_spliced(&mut self, outside: Names) {
        let hidden = outside.read.iter().find(|name| {
            let before = outside.declared.get(*name);
            before.is_some() && before != self.names.declared.get(*name)
        });
        if let Some(name) = hidden.cloned() {
            self.push_hidden(&name);
        }
        self.names.read = outside.read;
    }

    fn push_hidden(&mut self, name: &str) {
        self.push_unsupported(format!(
            "two variables have the name `${name}`, and the residual script would read the wrong one"
        ));
    }

    fn note_return(&mut self, flow: &ControlFlow) {
        self.open_return |= flow.is_return();
    }

    /// From here on the residual has a variable `name`, which hides another one of that name.
    fn declare(&mut self, scope: &EnvScope, name: &str) {
        let now = scope.tick();
        // Every script has an `$in`.
        let first = if name == "in" { 0 } else { now };
        let times = self.names.declared.entry(name.to_string());
        times.or_insert((first, now)).1 = now;
    }

    /// A residual names variables, and has the bodies of helpers, called scripts and blocks that always run without a scope of their own.
    /// So the name in a value can have come to mean another variable since the value was made.
    fn check_hidden(&mut self, scope: &EnvScope, id: VarId) {
        let Some(AbsVal::Unknown(Some(text))) = scope.get(id) else {
            return;
        };
        let made = scope.made_at.get(&id).copied().unwrap_or_default();
        let hidden = names_in(text)
            .find(|name| {
                self.names
                    .declared
                    .get(*name)
                    .is_some_and(|(first, last)| *first <= made && made < *last)
            })
            .map(str::to_string);
        if let Some(name) = hidden {
            self.push_hidden(&name);
        }
    }

    /// A constant or default from `$nu` has no value in a plan.
    /// Its source can't replace it, as a name in there can mean another variable where it is read.
    fn push_host_value(&mut self, name: &str) {
        self.push_unsupported(format!(
            "the value of `{name}` comes from `$nu`, which a plan doesn't know"
        ));
    }

    fn push_unsupported(&mut self, reason: String) {
        if !reason.is_empty() && !self.unsupported_reasons.contains(&reason) {
            self.unsupported_reasons.push(reason);
        }
    }

    fn record_missing_mise(&mut self, line: usize) {
        if self.missing_mise.is_none() {
            self.missing_mise = Some(RequirementEntry {
                capability: "task-context".into(),
                env: None,
                source: Some("mise_binding".into()),
                detail: Some("the script reads the host's $mise binding".into()),
                line,
            });
        }
    }

    fn record_top_level_in(&mut self, line: usize) {
        self.reads_top_level_in = true;
        if self.top_level_in_line.is_none() {
            self.top_level_in_line = Some(line);
        }
    }
}

struct PevalCtx<'a> {
    prog: &'a ParsedProgram<'a>,
    usage: &'a Value,
    mise: Option<&'a Value>,
    pure_decls: &'a HashSet<DeclId>,
    catalog: &'a EffectCatalog,
    env_vars: &'a BTreeMap<String, JVal>,
    workspace_root: &'a str,
    nu_lib_dirs: &'a [PathBuf],
    callee_sources: &'a BTreeMap<PathBuf, CalleeSource>,
    inlining: HashSet<DeclId>,
    visited_files: HashSet<PathBuf>,
}

/// Output of Phase B partial evaluation, including missing requirements, unsupported reasons, and any residual parse error detail for tri-state `Analysis`.
pub(crate) struct PartialEvalOutput {
    pub partial_eval: PartialEval,
    pub diagnostics: Vec<PlanDiagnostic>,
    pub missing_requirements: Vec<RequirementEntry>,
    pub missing_mise: Option<RequirementEntry>,
    pub reads_top_level_in: bool,
    pub top_level_in_line: Option<usize>,
    pub unsupported_reasons: Vec<String>,
    pub residual_parse_error: Option<String>,
    pub known_output: Option<Value>,
}

/// Run Phase B partial evaluation on `prog` with concrete argument/var/pipeline bindings.
pub(crate) fn partial_eval(
    prog: &ParsedProgram<'_>,
    pure_decls: &HashSet<DeclId>,
    input: &super::PlanInput,
    pipeline_input: &PipelineInput,
    workspace_root: &str,
    declared_input: Option<&InputSpec>,
) -> PartialEvalOutput {
    let super::PlanInput {
        args,
        vars,
        catalog,
        tool_specs,
        nu_lib_dirs,
        ..
    } = input;
    let mut scope = EnvScope::default();
    let mut bindings = args.clone();
    for (k, v) in vars {
        bindings.insert(format!("env.{k}"), v.clone());
    }

    // Bind explicit pipeline input association (`Absent` vs `Present { value }`, where `value` may be `null`).
    let initial_pipe_in = match pipeline_input {
        PipelineInput::Present { value } => {
            let v = AbsVal::Known(
                input
                    .invocation
                    .as_ref()
                    .and_then(|i| i.pipeline.clone())
                    .unwrap_or_else(|| jval_to_nu_value(value)),
            );
            scope.set(Some(nu_protocol::IN_VARIABLE_ID), v.clone());
            Some(v)
        }
        PipelineInput::Absent => {
            if let Some(inp) = declared_input
                && !inp.required
            {
                let v = AbsVal::Known(Value::nothing(Span::unknown()));
                scope.set(Some(nu_protocol::IN_VARIABLE_ID), v.clone());
                Some(v)
            } else if declared_input.is_none() {
                scope.set(Some(nu_protocol::IN_VARIABLE_ID), AbsVal::UnboundIn);
                Some(AbsVal::UnboundIn)
            } else {
                None
            }
        }
    };

    // Bind `$usage` record cleanly for scripts using `#!/usr/bin/env nus`.
    let usage_record = input
        .invocation
        .as_ref()
        .and_then(|i| i.usage.clone())
        .unwrap_or_else(|| {
            jval_to_nu_value(
                &if args.contains_key("args") || args.contains_key("flags") {
                    JVal::Object(args.clone())
                } else {
                    let mut obj = serde_json::Map::new();
                    obj.insert("args".into(), JVal::Object(args.clone()));
                    obj.insert("flags".into(), JVal::Object(args.clone()));
                    JVal::Object(obj)
                },
            )
        });
    let mise_record = input
        .context
        .as_ref()
        .and_then(|ctx| ctx.binding.clone())
        .map(|v| jval_to_nu_value(&JVal::Object(v)));

    // The host passes a single record to a Usage handler. Plain Nu entry
    // points still receive individual parameters and signature defaults.
    if let Some(main_id) = prog.entrypoint_decl {
        let sig = prog.working_set.get_decl(main_id).signature();
        if input.invocation.is_some()
            && let [param] = sig.required_positional.as_slice()
        {
            scope.set(param.var_id, AbsVal::Known(usage_record.clone()));
        } else {
            bind_signature_params(prog, &sig, args, &mut scope);
        }
    }

    let mut initial_files = HashSet::new();
    if let Some(f) = &prog.file {
        initial_files.insert(std::path::absolute(f).unwrap_or_else(|_| f.clone()));
    }

    let mut state = PevalState::default();
    let mut ctx = PevalCtx {
        prog,
        usage: &usage_record,
        mise: mise_record.as_ref(),
        pure_decls,
        catalog,
        env_vars: vars,
        workspace_root,
        nu_lib_dirs,
        callee_sources: &input.callee_sources,
        inlining: HashSet::new(),
        visited_files: initial_files,
    };

    let (mut last_val, mut last_emitted) = if let Some(main_id) = prog.entrypoint_decl {
        if let Some(bid) = prog.working_set.get_decl(main_id).block_id() {
            ctx.inlining.insert(main_id);
            eval_def_body(
                &mut ctx,
                bid,
                true,
                &mut scope,
                initial_pipe_in.as_ref(),
                None,
                &mut state,
                true,
            )
        } else {
            (AbsVal::Known(Value::nothing(Span::unknown())), false)
        }
    } else {
        let root_block = prog.root_block.clone();
        eval_block_ref(
            &mut ctx,
            &root_block,
            &mut scope,
            initial_pipe_in.as_ref(),
            None,
            &mut state,
            true,
            true,
        )
    };

    let mut diverged = false;
    match std::mem::take(&mut state.flow) {
        ControlFlow::Next => {}
        ControlFlow::Return(rv) => {
            last_val = rv;
            last_emitted = false;
        }
        ControlFlow::ReturnStmt { stmt, .. } => {
            if state.statements.last().map(String::as_str) != Some(stmt.as_str()) {
                state.statements.push(stmt);
            }
            last_emitted = true;
            diverged = true;
        }
        ControlFlow::Diverge(stmt) => {
            if state.statements.last().map(String::as_str) != Some(stmt.as_str()) {
                state.statements.push(stmt);
            }
            last_emitted = true;
            diverged = true;
        }
        ControlFlow::Break => {
            state.statements.push("break".into());
            last_emitted = true;
            diverged = true;
        }
        ControlFlow::Continue => {
            state.statements.push("continue".into());
            last_emitted = true;
            diverged = true;
        }
    }

    // Never silently drop an unresolved runtime return value from the entrypoint!
    if !last_emitted {
        match &last_val {
            AbsVal::Unknown(Some(expr_src)) if !expr_src.is_empty() => {
                state.statements.push(expr_src.clone());
            }
            AbsVal::UnboundIn => {
                state.record_top_level_in(1);
                state.statements.push("$in".into());
            }
            AbsVal::Unknown(_) | AbsVal::Closure { .. } | AbsVal::RowCondition(_) => {
                state.push_unsupported(
                    "script returns an unresolved runtime value that was not preserved in the residual program"
                        .into(),
                );
            }
            AbsVal::Known(v) if !v.is_nothing() => {
                // A preceding effect does not consume the return value.
                match try_nu_value_expr(v) {
                    Ok(text) => state.statements.push(text),
                    Err(err) => state.push_unsupported(format!(
                        "script returns a runtime value that cannot be serialized as NUON: {err}"
                    )),
                }
            }
            AbsVal::Known(_) => {}
        }
    }

    let cls = classify_effects(state.calls.iter().map(|c| (c.kind, c.authority.as_str())));

    // Collect exact tools pinned on the residual: explicit `#MISE tools` plus every tool
    // actually called in the live residual whose version is known in `tool_specs`.
    let mut concrete_tools: BTreeMap<String, String> = prog.mise_header.tools.clone();
    for call in &state.calls {
        if let Some(head) = call.command.split_whitespace().next() {
            let bin = head.trim_start_matches('^');
            if let Some((spec_key, version)) = tool_specs.get(bin) {
                concrete_tools.insert(spec_key.clone(), version.clone());
            }
        }
    }

    // Collect concrete `$env` reads captured during live residual evaluation plus explicit `#MISE env`.
    let mut concrete_env: BTreeMap<String, JVal> = prog
        .mise_header
        .env
        .iter()
        .map(|(k, v)| (k.clone(), JVal::String(v.clone())))
        .collect();
    for (k, v) in &state.env_reads {
        concrete_env.insert(k.clone(), v.clone());
    }

    let mut all_reads = state.reads.clone();
    for s in &prog.mise_header.sources {
        all_reads.insert(s.clone());
    }
    let mut all_writes = state.writes.clone();
    for o in &prog.mise_header.outputs {
        all_writes.insert(o.clone());
    }
    let concrete_reads: Vec<String> = all_reads.into_iter().collect();
    let concrete_writes: Vec<String> = all_writes.into_iter().collect();

    let residual_script = assemble_residual_script(
        &concrete_tools,
        &concrete_env,
        &concrete_reads,
        &concrete_writes,
        &state.statements,
    );
    let open_mise = state.missing_mise.is_some();
    let (residual_parses, residual_parse_error) =
        match verify_residual_parses(&residual_script, prog, nu_lib_dirs, open_mise) {
            Ok(()) => (true, None),
            Err(msg) => (false, Some(msg)),
        };

    let partial_eval = PartialEval {
        bindings,
        pruned_branches: state.pruned_branches,
        folded_const_calls: state.folded_const_calls,
        verdict: cls.verdict,
        concrete_calls: state.calls,
        concrete_reads,
        concrete_writes,
        concrete_mise_tasks: state.mise_tasks.into_iter().collect(),
        concrete_tools,
        concrete_env,
        residual_script,
        residual_parses,
    };

    let known_output = match &last_val {
        AbsVal::Known(v) if !last_emitted && !diverged => Some(v.clone()),
        _ => None,
    };

    PartialEvalOutput {
        partial_eval,
        diagnostics: state.diagnostics,
        missing_requirements: state.missing_requirements,
        missing_mise: state.missing_mise,
        reads_top_level_in: state.reads_top_level_in,
        top_level_in_line: state.top_level_in_line,
        unsupported_reasons: state.unsupported_reasons,
        residual_parse_error,
        known_output,
    }
}

fn bind_signature_params(
    prog: &ParsedProgram<'_>,
    sig: &nu_protocol::Signature,
    args: &serde_json::Map<String, JVal>,
    scope: &mut EnvScope,
) {
    for p in sig
        .required_positional
        .iter()
        .chain(sig.optional_positional.iter())
    {
        let key = p.name.as_str();
        let alt = key.replace('-', "_");
        let val = args
            .get(key)
            .or_else(|| args.get(&alt))
            .map(jval_to_nu_value)
            .map_or_else(
                || default_of(prog, p.var_id, &p.default_value, false),
                AbsVal::Known,
            );
        scope.set_named(p.var_id, Some(key), val);
    }
    if let Some(rest) = &sig.rest_positional {
        let key = rest.name.as_str();
        let alt = key.replace('-', "_");
        let val = args
            .get(key)
            .or_else(|| args.get(&alt))
            .map(|v| match jval_to_nu_value(v) {
                list @ Value::List { .. } => list,
                other => Value::list(vec![other], Span::unknown()),
            })
            .unwrap_or_else(|| Value::list(Vec::new(), Span::unknown()));
        scope.set_named(rest.var_id, Some(key), AbsVal::Known(val));
    }
    for f in &sig.named {
        if f.long == "help" {
            continue;
        }
        let key = f.long.as_str();
        let alt = key.replace('-', "_");
        let val = args
            .get(key)
            .or_else(|| args.get(&alt))
            .map(jval_to_nu_value)
            .map_or_else(
                || default_of(prog, f.var_id, &f.default_value, f.arg.is_none()),
                AbsVal::Known,
            );
        scope.set_named(f.var_id, Some(key), val);
    }
}

/// What a parameter is when a call leaves it out.
fn default_of(
    prog: &ParsedProgram<'_>,
    id: Option<VarId>,
    default: &Option<Value>,
    switch: bool,
) -> AbsVal {
    if let Some(text) = id.and_then(|id| prog.open_defaults.get(&id)) {
        return AbsVal::Unknown(Some(text.clone()));
    }
    AbsVal::Known(match default {
        Some(value) => value.clone(),
        None if switch => Value::bool(false, Span::unknown()),
        None => Value::nothing(Span::unknown()),
    })
}

/// Evaluate a custom `def` body block, unwrapping the `Expr::Collect` around a body that reads `$in` and binding incoming pipeline input (`$in`) into `scope`.
/// `entry` is whether the body is that of the script itself, so that a `return` in it ends the script.
#[allow(clippy::too_many_arguments)]
fn eval_def_body(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    entry: bool,
    scope: &mut EnvScope,
    pipe_in: Option<&AbsVal>,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> (AbsVal, bool) {
    if let Some(pin) = pipe_in {
        scope.set(Some(nu_protocol::IN_VARIABLE_ID), pin.clone());
    }
    let mut block = ctx.prog.working_set.get_block(bid).clone();
    let mut in_var = None;
    if let [pipeline] = block.pipelines.as_slice()
        && let [elem] = pipeline.elements.as_slice()
        && let Expr::Collect(vid, inner) = &elem.expr.expr
        && let Expr::Block(inner_bid) | Expr::Subexpression(inner_bid) = inner.expr
    {
        if let Some(pin) = pipe_in {
            scope.set(Some(*vid), pin.clone());
        }
        in_var = Some(*vid);
        block = ctx.prog.working_set.get_block(inner_bid).clone();
    }
    let prev_may_exit = state.may_exit_guard.take();
    let prev_open_return = std::mem::take(&mut state.open_return);
    let calls_before = state.calls.len();
    let start = state.statements.len();
    let outside = state.enter_block();
    let (val, emitted) = eval_block_with_input(
        ctx, &block, scope, pipe_in, in_var, guard, state, false, emit_stmt,
    );
    state.may_exit_guard = prev_may_exit;
    let open_return = std::mem::replace(&mut state.open_return, prev_open_return);
    if entry {
        state.open_return |= open_return;
    }
    let (val, emitted) = match std::mem::take(&mut state.flow) {
        ControlFlow::Next => (val, emitted),
        ControlFlow::Return(rv) => (rv, false),
        ControlFlow::ReturnStmt { stmt, may_diverge } => {
            if may_diverge {
                state.may_exit_guard = Some(join_guard(
                    state.may_exit_guard.as_deref(),
                    "helper-return-or-diverge",
                ));
            }
            let wrapped = format!("do {{ {stmt} }}");
            if emit_stmt {
                state.emit(wrapped.clone());
            }
            (AbsVal::Unknown(Some(wrapped)), emit_stmt)
        }
        ControlFlow::Diverge(stmt) if open_return && !entry => {
            state.may_exit_guard = Some(join_guard(
                state.may_exit_guard.as_deref(),
                "helper-return-or-diverge",
            ));
            (AbsVal::Unknown(Some(stmt)), false)
        }
        other => {
            state.flow = other;
            state.leave_spliced(outside);
            return (val, emitted);
        }
    };

    // The body goes where the call is, and a `return` there would end the caller.
    if open_return && !entry {
        let mut body = state.split_block(start, outside);
        if !emitted {
            if matches!(val, AbsVal::Unknown(None)) {
                state.push_unsupported("the returned expression has no replayable value".into());
            }
            body.push(val.to_nu_expr());
        }
        let keeps_env = ctx.prog.working_set.get_block(bid).redirect_env;
        let wrapped = format!(
            "do {}{{ {} }}",
            if keeps_env { "--env " } else { "" },
            body.join("; ")
        );
        if emit_stmt {
            state.emit(wrapped.clone());
        }
        return (AbsVal::Unknown(Some(wrapped)), emit_stmt);
    }

    // Inside an expression, the statements before a `return` belong to the value, as in a block without one.
    // Those with effects stay in front of the expression.
    if !emit_stmt
        && state.statements.len() > start
        && state.calls.len() == calls_before
        && matches!(val, AbsVal::Unknown(Some(_)))
    {
        let mut pipelines = state.split_block(start, outside);
        pipelines.push(val.to_nu_expr());
        let text = format!("({})", pipelines.join("; "));
        return (AbsVal::Unknown(Some(text)), false);
    }
    state.leave_spliced(outside);
    (val, emitted)
}

fn eval_block(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    skip_preamble: bool,
    emit_stmt: bool,
) -> AbsVal {
    let block = ctx.prog.working_set.get_block(bid).clone();
    eval_block_ref(
        ctx,
        &block,
        scope,
        None,
        guard,
        state,
        skip_preamble,
        emit_stmt,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn eval_block_ref(
    ctx: &mut PevalCtx<'_>,
    block: &Block,
    scope: &mut EnvScope,
    initial_pipe_in: Option<&AbsVal>,
    guard: Option<&str>,
    state: &mut PevalState,
    skip_preamble: bool,
    emit_stmt: bool,
) -> (AbsVal, bool) {
    eval_block_with_input(
        ctx,
        block,
        scope,
        initial_pipe_in,
        None,
        guard,
        state,
        skip_preamble,
        emit_stmt,
    )
}

/// Evaluate `block`, giving `initial_pipe_in` to its first statement or, when the parser bound the block's `$in` to `in_var`, to the first one that reads it.
#[allow(clippy::too_many_arguments)]
fn eval_block_with_input(
    ctx: &mut PevalCtx<'_>,
    block: &Block,
    scope: &mut EnvScope,
    initial_pipe_in: Option<&AbsVal>,
    in_var: Option<VarId>,
    guard: Option<&str>,
    state: &mut PevalState,
    skip_preamble: bool,
    emit_stmt: bool,
) -> (AbsVal, bool) {
    let input_at = in_var.map(|vid| input_pipeline(&ctx.prog.working_set, vid, block));
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    let mut last = AbsVal::Known(Value::nothing(Span::unknown()));
    let mut last_emitted = false;
    let mut first_real = true;
    // Inside an expression, the preceding pipelines belong to the value's own
    // scope. Keep their order, including fallible calls with no declared effects.
    let local = !emit_stmt && block.pipelines.len() > 1;
    let start = state.statements.len();
    let outside = state.enter_block();
    let saved_may_exit = state.may_exit_guard.clone();

    for (index, pipeline) in block.pipelines.iter().enumerate() {
        if !state.flow.is_next() {
            break;
        }
        if skip_preamble
            && pipeline
                .elements
                .last()
                .is_some_and(|e| e.expr.span.end <= preamble_end)
        {
            continue;
        }
        if skip_preamble
            && pipeline.elements.len() == 1
            && let Expr::Collect(vid, inner) = &pipeline.elements[0].expr.expr
            && let Expr::Block(bid) | Expr::Subexpression(bid) = inner.expr
        {
            if let Some(pin) = initial_pipe_in {
                scope.set(Some(*vid), pin.clone());
            }
            let inner_blk = ctx.prog.working_set.get_block(bid).clone();
            state.may_exit_guard = saved_may_exit;
            return eval_block_with_input(
                ctx,
                &inner_blk,
                scope,
                initial_pipe_in,
                Some(*vid),
                guard,
                state,
                true,
                emit_stmt,
            );
        }
        if skip_preamble
            && ctx.prog.has_synthetic_prelude
            && pipeline
                .elements
                .first()
                .is_some_and(|e| ctx.prog.line_of(e.expr.span) == 1)
        {
            continue;
        }
        state.names.read.clear();
        state.emitted_at = None;
        let stmts_before = state.statements.len();
        let is_first = std::mem::take(&mut first_real);
        let gets_input = input_at.map_or(is_first, |at| at == index);
        let pipe_seed = initial_pipe_in.filter(|_| gets_input);
        // A nested block's own `$in` is empty in a statement the input doesn't go to.
        let held_input = (!gets_input).then(|| {
            scope.by_id.insert(
                nu_protocol::IN_VARIABLE_ID,
                AbsVal::Known(Value::nothing(Span::unknown())),
            )
        });
        let eff_guard = match (guard, state.may_exit_guard.as_deref()) {
            (Some(g), Some(m)) => Some(join_guard(Some(g), m)),
            (Some(g), None) => Some(g.to_string()),
            (None, Some(m)) => Some(m.to_string()),
            (None, None) => None,
        };
        last = eval_pipeline(
            ctx,
            pipeline,
            pipe_seed,
            scope,
            eff_guard.as_deref(),
            state,
            emit_stmt || local,
        );
        match held_input {
            Some(Some(input)) => scope.set(Some(nu_protocol::IN_VARIABLE_ID), input),
            Some(None) => {
                scope.by_id.remove(&nu_protocol::IN_VARIABLE_ID);
            }
            None => {}
        }
        let stmt_added = state.statements.len() > stmts_before;
        last_emitted = stmt_added
            && match &last {
                AbsVal::Known(v) => v.is_nothing(),
                AbsVal::Unknown(Some(_)) => state.is_emitted(),
                AbsVal::Unknown(None) => true,
                AbsVal::UnboundIn | AbsVal::Closure { .. } | AbsVal::RowCondition(_) => false,
            };
        if !state.flow.is_next() {
            break;
        }
        if !last_emitted && index + 1 < block.pipelines.len() {
            match &last {
                AbsVal::Unknown(Some(text)) => state.statements.push(text.clone()),
                AbsVal::Unknown(None) => state.push_unsupported(
                    "an intermediate pipeline could not be preserved in the residual".into(),
                ),
                _ => {}
            }
        }
    }
    state.may_exit_guard = saved_may_exit;
    if local && state.statements.len() > start && state.flow.is_next() {
        let mut pipelines = state.split_block(start, outside);
        if !last_emitted {
            if matches!(last, AbsVal::Unknown(None)) {
                state.push_unsupported("the final expression has no replayable value".into());
            }
            pipelines.push(last.to_nu_expr());
        }
        return (
            AbsVal::Unknown(Some(format!("({})", pipelines.join("; ")))),
            false,
        );
    }
    state.leave_spliced(outside);
    (last, last_emitted)
}

struct ResidualStage {
    text: String,
    /// Pipe separator connecting this stage to the NEXT stage (`" | "`, `" e>| "`, `" o+e>| "`).
    next_pipe: &'static str,
}

fn eval_redirection_for_stage(
    ctx: &mut PevalCtx<'_>,
    redir: &PipelineRedirection,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> (String, &'static str, bool) {
    // Returns `(suffix_text, next_pipe_separator, stdout_consumed_by_file)`.
    let mut parts: Vec<String> = Vec::new();
    let mut next_pipe = " | ";
    let mut stdout_to_file = false;

    let mut handle_target = |source: RedirectionSource, target: &RedirectionTarget| match target {
        RedirectionTarget::File { expr, append, span } => {
            let op = redirection_op(source, *append);
            let target_val = eval_expr(ctx, expr, None, scope, guard, state, false);
            let line = ctx.prog.line_of(*span);
            let (arg_str, external) = if let Some(path) = target_val.as_string_val() {
                state.writes.insert(path.clone());
                let ext = is_external_fs_path(&path, ctx.workspace_root);
                (path, ext)
            } else {
                ("<unknown>".to_string(), true)
            };
            let (kind, authority) = if external {
                (EffectKind::Mutate, "external-fs")
            } else {
                (EffectKind::Write, "workspace")
            };
            state.calls.push(ConcreteCall {
                phase: if guard.is_none() { "must" } else { "may" }.into(),
                kind,
                authority: authority.into(),
                command: op.into(),
                args: vec![arg_str],
                escaped: false,
                guard: guard.map(str::to_string),
                line,
            });
            let target_txt = if let Some(path) = target_val.as_string_val() {
                format_ext_arg(&path)
            } else {
                format_call_arg(&target_val)
            };
            parts.push(format!("{op} {target_txt}"));
            if matches!(
                source,
                RedirectionSource::Stdout | RedirectionSource::StdoutAndStderr
            ) {
                stdout_to_file = true;
            }
        }
        RedirectionTarget::Pipe { .. } => match source {
            RedirectionSource::Stderr => next_pipe = " e>| ",
            RedirectionSource::StdoutAndStderr => next_pipe = " o+e>| ",
            RedirectionSource::Stdout => next_pipe = " | ",
        },
    };

    match redir {
        PipelineRedirection::Single { source, target } => handle_target(*source, target),
        PipelineRedirection::Separate { out, err } => {
            handle_target(RedirectionSource::Stdout, out);
            handle_target(RedirectionSource::Stderr, err);
        }
    }

    (parts.join(" "), next_pipe, stdout_to_file)
}

fn join_residual_stages(stages: &[ResidualStage]) -> String {
    let mut out = String::new();
    for (idx, stage) in stages.iter().enumerate() {
        if idx > 0 {
            out.push_str(stages[idx - 1].next_pipe);
        }
        out.push_str(&stage.text);
    }
    out
}

fn eval_pipeline(
    ctx: &mut PevalCtx<'_>,
    pipeline: &Pipeline,
    initial_pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    if pipeline.elements.is_empty() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }

    // Handle statement-level control flow & variable bindings cleanly.
    if pipeline.elements.len() == 1 && pipeline.elements[0].redirection.is_none() {
        let expr = &pipeline.elements[0].expr;
        if let Expr::Call(call) = &expr.expr {
            let name = ctx.prog.working_set.get_decl(call.decl_id).name();
            if matches!(
                name,
                "def"
                    | "export def"
                    | "alias"
                    | "export alias"
                    | "use"
                    | "export use"
                    | "extern"
                    | "export extern"
                    | "module"
                    | "export module"
            ) {
                return AbsVal::Known(Value::nothing(Span::unknown()));
            }
            if matches!(name, "let" | "mut" | "const") {
                let is_mut = name == "mut";
                if let (Some(lhs), Some(rhs)) =
                    (call.positional_iter().next(), call.positional_iter().nth(1))
                {
                    if let Expr::Pattern(pat) = &lhs.expr {
                        let calls_before = state.calls.len();
                        let stmts_before = state.statements.len();
                        let val = eval_expr(ctx, rhs, initial_pipe_in, scope, guard, state, false);
                        if state.flow.is_next() {
                            if val.as_known().is_some()
                                && state.calls.len() > calls_before
                                && state.statements.len() == stmts_before
                            {
                                state.push_unsupported(format!(
                                    "binding `{}` depends on effectful computation that could not be reduced into a self-contained residual",
                                    ctx.prog.span_text(pat.span)
                                ));
                            }
                            eval_destructuring(ctx, name, pat, &val, scope, state);
                        }
                        return AbsVal::Known(Value::nothing(Span::unknown()));
                    }
                    let (vid, vname) = var_decl_info(ctx, lhs);
                    if vid.is_some_and(|id| ctx.prog.host_consts.contains(&id)) {
                        state.push_host_value(&format!("${}", vname.as_deref().unwrap_or("_")));
                    }
                    let calls_before = state.calls.len();
                    let stmts_before = state.statements.len();
                    let val = eval_expr(ctx, rhs, initial_pipe_in, scope, guard, state, false);
                    if !state.flow.is_next() {
                        return AbsVal::Known(Value::nothing(Span::unknown()));
                    }
                    let had_effects = state.calls.len() > calls_before;
                    let emitted_prereq = state.statements.len() > stmts_before;
                    if had_effects || matches!(val, AbsVal::Unknown(_)) {
                        let mut emitted_binding = false;
                        if emit_stmt
                            && let Some(vn) = vname.as_deref()
                            && let AbsVal::Unknown(Some(s)) = &val
                            && !s.is_empty()
                        {
                            state
                                .statements
                                .push(format!("{name} {vn} = {}", format_binding_rhs(s)));
                            state.declare(scope, vn);
                            emitted_binding = true;
                        }
                        if emit_stmt && had_effects && !emitted_binding && !emitted_prereq {
                            let label = vname.as_deref().unwrap_or("_");
                            state.push_unsupported(format!(
                                "binding `${label}` depends on effectful/runtime computation that could not be reduced into a self-contained residual"
                            ));
                        }
                        if is_mut && let (Some(id), Some(vn)) = (vid, vname.as_ref()) {
                            scope.mut_vars.insert(
                                id,
                                MutVarInfo {
                                    name: vn.clone(),
                                    materialized: emitted_binding,
                                },
                            );
                        }
                        if !emitted_binding
                            && !had_effects
                            && !is_mut
                            && matches!(val, AbsVal::Unknown(Some(_)))
                        {
                            scope.set_named(vid, vname.as_deref(), val);
                        } else {
                            scope.set_named(
                                vid,
                                vname.as_deref(),
                                AbsVal::Unknown(vname.as_ref().map(|n| format!("${n}"))),
                            );
                        }
                    } else {
                        if is_mut && let (Some(id), Some(vn)) = (vid, vname.as_ref()) {
                            scope.mut_vars.insert(
                                id,
                                MutVarInfo {
                                    name: vn.clone(),
                                    materialized: false,
                                },
                            );
                        }
                        scope.set_named(vid, vname.as_deref(), val);
                    }
                }
                return AbsVal::Known(Value::nothing(Span::unknown()));
            }
        }
    }

    // Fast-path generated shadow forwarding (`$in | run "/abs/path/to/callee.nu"`):
    // forward `AbsVal::UnboundIn` straight into `run` without prematurely marking the caller
    // as reading `$in` or dropping statement emission when the callee itself doesn't read `$in`.
    if pipeline.elements.len() == 2
        && pipeline.elements[0].redirection.is_none()
        && let Expr::Call(run_call) = &pipeline.elements[1].expr.expr
        && ctx.prog.working_set.get_decl(run_call.decl_id).name() == "run"
    {
        let stage0_expr = match &pipeline.elements[0].expr.expr {
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => &fcp.head.expr,
            other => other,
        };
        let stage0_unbound_in = match stage0_expr {
            Expr::Var(vid) if *vid == nu_protocol::IN_VARIABLE_ID => {
                matches!(
                    initial_pipe_in.or_else(|| scope.get(*vid)),
                    Some(AbsVal::UnboundIn)
                )
            }
            Expr::Var(vid) => matches!(scope.get(*vid), Some(AbsVal::UnboundIn)),
            _ => false,
        };
        if stage0_unbound_in {
            let has_redir = pipeline.elements[1].redirection.is_some();
            let out = eval_expr(
                ctx,
                &pipeline.elements[1].expr,
                Some(&AbsVal::UnboundIn),
                scope,
                guard,
                state,
                emit_stmt && !has_redir,
            );
            if let Some(r) = &pipeline.elements[1].redirection {
                let (suf, _, stf) = eval_redirection_for_stage(ctx, r, scope, guard, state);
                if !suf.is_empty() && emit_stmt {
                    let base = out.to_nu_expr();
                    state.statements.push(format!("{base} {suf}"));
                }
                if stf {
                    return AbsVal::Known(Value::nothing(Span::unknown()));
                }
            }
            return out;
        }
    }

    // Evaluate pipeline stages left-to-right, tracking concrete value and residual segments.
    let mut cur_val: Option<AbsVal> = initial_pipe_in.cloned();
    let mut residual_stages: Vec<ResidualStage> = Vec::new();
    let calls_before = state.calls.len();
    let stmts_before = state.statements.len();

    for (idx, elem) in pipeline.elements.iter().enumerate() {
        let pipe_in = cur_val.take();
        let has_redir = elem.redirection.is_some();
        let next = eval_expr(
            ctx,
            &elem.expr,
            pipe_in.as_ref(),
            scope,
            guard,
            state,
            emit_stmt && pipeline.elements.len() == 1 && !has_redir,
        );
        if !state.flow.is_next() {
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        let redir_info = elem
            .redirection
            .as_ref()
            .map(|r| eval_redirection_for_stage(ctx, r, scope, guard, state));
        let (redir_suffix, next_pipe, stdout_to_file) = match redir_info {
            Some((suf, np, stf)) => (suf, np, stf),
            None => (String::new(), " | ", false),
        };
        let has_non_default_redir = !redir_suffix.is_empty() || next_pipe != " | ";
        let with_redir = |base: String| -> String {
            if redir_suffix.is_empty() {
                base
            } else {
                format!("{base} {redir_suffix}")
            }
        };

        match &next {
            AbsVal::Known(_) => {
                if !residual_stages.is_empty() {
                    residual_stages.push(ResidualStage {
                        text: with_redir(next.to_nu_expr()),
                        next_pipe,
                    });
                } else if has_non_default_redir {
                    if idx > 0
                        && let Some(prev) = &pipe_in
                    {
                        residual_stages.push(ResidualStage {
                            text: prev.to_nu_expr(),
                            next_pipe: " | ",
                        });
                    }
                    residual_stages.push(ResidualStage {
                        text: with_redir(next.to_nu_expr()),
                        next_pipe,
                    });
                }
            }
            AbsVal::Unknown(res_txt) => {
                if residual_stages.is_empty()
                    && idx > 0
                    && let Some(prev) = &pipe_in
                {
                    residual_stages.push(ResidualStage {
                        text: prev.to_nu_expr(),
                        next_pipe: " | ",
                    });
                }
                if let Some(t) = res_txt
                    && !t.is_empty()
                {
                    residual_stages.push(ResidualStage {
                        text: with_redir(t.clone()),
                        next_pipe,
                    });
                } else if has_non_default_redir {
                    residual_stages.push(ResidualStage {
                        text: with_redir(ctx.prog.span_text(elem.expr.span)),
                        next_pipe,
                    });
                }
            }
            AbsVal::UnboundIn => {
                state.record_top_level_in(ctx.prog.line_of(elem.expr.span));
                residual_stages.push(ResidualStage {
                    text: with_redir("$in".into()),
                    next_pipe,
                });
            }
            AbsVal::Closure { .. } | AbsVal::RowCondition(_) => {
                // Never paste a raw closure literal directly as a pipeline stage.
            }
        }
        cur_val = if stdout_to_file {
            Some(AbsVal::Known(Value::nothing(Span::unknown())))
        } else {
            Some(next)
        };
    }

    let final_val = cur_val.unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
    let produced_calls = state.calls.len() > calls_before;
    let already_emitted_stmts = state.statements.len() > stmts_before;

    if !residual_stages.is_empty() {
        let joined = join_residual_stages(&residual_stages);
        let already_emitted_joined = already_emitted_stmts && state.is_emitted();
        if emit_stmt
            && !already_emitted_joined
            && ((produced_calls && !already_emitted_stmts)
                || (already_emitted_stmts && pipeline.elements.len() > 1))
        {
            state.emit(joined.clone());
        }
        return AbsVal::Unknown(Some(joined));
    }

    if emit_stmt && produced_calls && !already_emitted_stmts {
        state.push_unsupported(
            "pipeline performs effects that could not be faithfully emitted into a self-contained residual"
                .into(),
        );
    }

    final_val
}

/// Preserve spreads, comments and interpolation delimiters while substituting the specialized child expressions.
fn residual_composite(
    prog: &ParsedProgram<'_>,
    expr: &Expression,
    parts: Vec<(&Expression, AbsVal)>,
) -> AbsVal {
    let mut source = prog.span_text(expr.span);
    for (part, value) in parts.into_iter().rev() {
        if matches!(value, AbsVal::Unknown(None)) || matches!(part.expr, Expr::String(_)) {
            continue;
        }
        if part.span.start < expr.span.start || part.span.end > expr.span.end {
            continue;
        }
        let range = part.span.start - expr.span.start..part.span.end - expr.span.start;
        let Some(original) = source.get(range.clone()) else {
            continue;
        };
        let mut text = value.to_nu_expr();
        if original == text {
            continue;
        }
        // Interpolation needs its delimiters. A residual pipeline or operation
        // must remain a single expression wherever the original value appeared.
        if matches!(
            expr.expr,
            Expr::StringInterpolation(_) | Expr::GlobInterpolation(..)
        ) || matches!(value, AbsVal::Unknown(_))
        {
            text = format!("({text})");
        }
        source.replace_range(range, &text);
    }
    AbsVal::Unknown(Some(source))
}

fn eval_expr(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let val = eval_any_expr(ctx, expr, pipe_in, scope, guard, state, emit_stmt);
    if let AbsVal::Unknown(Some(text)) = &val {
        state.names.read.extend(names_in(text).map(str::to_string));
    }
    val
}

fn eval_any_expr(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    match &expr.expr {
        Expr::AttributeBlock(ab) => {
            eval_expr(ctx, &ab.item, pipe_in, scope, guard, state, emit_stmt)
        }
        Expr::Nothing => AbsVal::Known(Value::nothing(Span::unknown())),
        Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::DateTime(_)
        | Expr::Binary(_)
        | Expr::ValueWithUnit(_) => {
            nu_protocol::eval_const::eval_constant(&ctx.prog.working_set, expr)
                .map(AbsVal::Known)
                .unwrap_or_else(|_| AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))))
        }
        Expr::CellPath(cp) => AbsVal::Known(Value::cell_path(cp.clone(), expr.span)),
        Expr::String(s)
        | Expr::RawString(s)
        | Expr::Filepath(s, _)
        | Expr::Directory(s, _)
        | Expr::GlobPattern(s, _) => AbsVal::Known(Value::string(s, expr.span)),
        Expr::Keyword(kw) => eval_expr(ctx, &kw.expr, pipe_in, scope, guard, state, emit_stmt),
        Expr::Collect(vid, inner) => {
            if let Some(pin) = pipe_in {
                scope.set(Some(*vid), pin.clone());
            } else if let Some(in_val) = scope.get(nu_protocol::IN_VARIABLE_ID).cloned() {
                scope.set(Some(*vid), in_val);
            }
            if let Expr::Subexpression(bid) = inner.expr {
                let block = ctx.prog.working_set.get_block(bid).clone();
                return eval_block_with_input(
                    ctx,
                    &block,
                    scope,
                    pipe_in,
                    Some(*vid),
                    guard,
                    state,
                    false,
                    false,
                )
                .0;
            }
            eval_expr(ctx, inner, pipe_in, scope, guard, state, emit_stmt)
        }
        Expr::Var(vid) if *vid == ctx.prog.usage_id => AbsVal::Known(ctx.usage.clone()),
        Expr::Var(vid) if ctx.prog.is_mise_var(*vid) => {
            if let Some(m) = ctx.mise {
                AbsVal::Known(m.clone())
            } else {
                state.record_missing_mise(ctx.prog.line_of(expr.span));
                AbsVal::Unknown(Some("$mise".into()))
            }
        }
        Expr::Var(vid) if *vid == nu_protocol::ENV_VARIABLE_ID => {
            record_dynamic_env_read(ctx, expr.span, state);
            AbsVal::Unknown(Some("$env".into()))
        }
        Expr::Var(vid) if *vid == nu_protocol::IN_VARIABLE_ID => {
            match pipe_in.or_else(|| scope.get(*vid)) {
                Some(AbsVal::UnboundIn) => {
                    state.record_top_level_in(ctx.prog.line_of(expr.span));
                    AbsVal::Unknown(Some("$in".into()))
                }
                Some(v) => v.clone(),
                None => AbsVal::Unknown(Some("$in".into())),
            }
        }
        Expr::Var(vid) => {
            state.check_hidden(scope, *vid);
            if ctx.prog.host_consts.contains(vid) && *vid != nu_protocol::NU_VARIABLE_ID
                || ctx.prog.open_defaults.get(vid).is_some_and(|text| {
                    // `$nu` means the same everywhere.
                    names_in(text).any(|name| name != "nu")
                        && matches!(scope.get(*vid), Some(AbsVal::Unknown(Some(own))) if own == text)
                })
            {
                state.push_host_value(&ctx.prog.span_text(expr.span));
            }
            if let Some(val) = scope.get(*vid) {
                match val {
                    AbsVal::UnboundIn => {
                        state.record_top_level_in(ctx.prog.line_of(expr.span));
                        AbsVal::Unknown(Some("$in".into()))
                    }
                    other => other.clone(),
                }
            } else if let Some(val) = ctx.prog.constant(*vid) {
                AbsVal::Known(val.clone())
            } else {
                let text = ctx.prog.span_text(expr.span);
                if text == "$env" {
                    record_dynamic_env_read(ctx, expr.span, state);
                }
                AbsVal::Unknown(Some(text))
            }
        }
        Expr::FullCellPath(fcp) => {
            eval_full_cell_path(ctx, expr, fcp, pipe_in, scope, guard, state)
        }
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
            let mut all_known = true;
            let mut out = String::new();
            let mut evaluated = Vec::new();
            for p in parts {
                let v = eval_expr(ctx, p, None, scope, guard, state, false);
                if let Some(s) = v.interpolation_text() {
                    out.push_str(&s);
                } else {
                    all_known = false;
                }
                evaluated.push((p, v));
            }
            if all_known {
                AbsVal::Known(Value::string(out, expr.span))
            } else {
                residual_composite(ctx.prog, expr, evaluated)
            }
        }
        Expr::List(items) => {
            let mut out = Vec::new();
            let mut all_known = true;
            let mut evaluated = Vec::new();
            for item in items {
                match item {
                    ListItem::Item(e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(k) = v.as_known() {
                            out.push(k.clone());
                        } else {
                            all_known = false;
                        }
                        evaluated.push((e, v));
                    }
                    ListItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                            out.extend(arr.iter().cloned());
                        } else {
                            all_known = false;
                        }
                        evaluated.push((e, v));
                    }
                }
            }
            if all_known {
                AbsVal::Known(Value::list(out, expr.span))
            } else {
                residual_composite(ctx.prog, expr, evaluated)
            }
        }
        Expr::Record(items) => {
            let mut map = Record::new();
            let mut all_known = true;
            let mut evaluated = Vec::new();
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        let kv = eval_expr(ctx, k, None, scope, guard, state, false);
                        let vv = eval_expr(ctx, v, None, scope, guard, state, false);
                        if let (Some(ks), Some(vk)) = (kv.as_string_val(), vv.as_known()) {
                            map.insert(ks, vk.clone());
                        } else {
                            all_known = false;
                        }
                        evaluated.push((k, kv));
                        evaluated.push((v, vv));
                    }
                    RecordItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(Value::Record { val, .. }) = v.as_known() {
                            for (key, item) in val.iter() {
                                map.insert(key, item.clone());
                            }
                        } else {
                            all_known = false;
                        }
                        evaluated.push((e, v));
                    }
                }
            }
            if all_known {
                AbsVal::Known(Value::record(map, expr.span))
            } else {
                residual_composite(ctx.prog, expr, evaluated)
            }
        }
        Expr::Table(tbl) => {
            let mut all_known = true;
            let mut col_names = Vec::with_capacity(tbl.columns.len());
            let mut evaluated = Vec::new();
            for col in tbl.columns.iter() {
                let cv = eval_expr(ctx, col, None, scope, guard, state, false);
                if let Some(s) = cv.as_string_val() {
                    col_names.push(s);
                } else {
                    all_known = false;
                }
                evaluated.push((col, cv));
            }
            let mut rows = Vec::with_capacity(tbl.rows.len());
            for row in tbl.rows.iter() {
                let mut rec = Record::new();
                for (c_idx, cell) in row.iter().enumerate() {
                    let cv = eval_expr(ctx, cell, None, scope, guard, state, false);
                    if let (Some(name), Some(val)) = (col_names.get(c_idx), cv.as_known()) {
                        rec.insert(name.clone(), val.clone());
                    } else {
                        all_known = false;
                    }
                    evaluated.push((cell, cv));
                }
                rows.push(Value::record(rec, expr.span));
            }
            if all_known {
                AbsVal::Known(Value::list(rows, expr.span))
            } else {
                residual_composite(ctx.prog, expr, evaluated)
            }
        }
        Expr::Range(r) => {
            let mut all_known = true;
            let mut evaluated = Vec::new();
            let mut from_v = None;
            let mut next_v = None;
            let mut to_v = None;
            if let Some(e) = r.from.as_ref() {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                from_v = v.as_known().cloned();
                if from_v.is_none() {
                    all_known = false;
                }
                evaluated.push((e, v));
            }
            if let Some(e) = r.next.as_ref() {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                next_v = v.as_known().cloned();
                if next_v.is_none() {
                    all_known = false;
                }
                evaluated.push((e, v));
            }
            if let Some(e) = r.to.as_ref() {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                to_v = v.as_known().cloned();
                if to_v.is_none() {
                    all_known = false;
                }
                evaluated.push((e, v));
            }
            if all_known && let Some(range_val) = eval_known_range(from_v, next_v, to_v, r.operator)
            {
                return AbsVal::Known(range_val);
            }
            residual_composite(ctx.prog, expr, evaluated)
        }
        Expr::RowCondition(bid) => {
            let rc_guard = join_guard(guard, "row-condition");
            let orig = ctx.prog.span_text(expr.span);
            let trimmed = orig.trim();
            if trimmed.starts_with('{') && trimmed.ends_with('}') {
                let specialized =
                    specialize_closure(ctx, *bid, trimmed, scope, Some(&rc_guard), state);
                AbsVal::RowCondition(specialized)
            } else {
                let mut rc_scope = scope.clone();
                let outside = state.enter_block();
                state.declare(&rc_scope, "in");
                // The variable has no value of its own, as `where name == a` reads it without naming it.
                state.declare(&rc_scope, "it");
                let (body, _) =
                    eval_block_id_to_text(ctx, *bid, &mut rc_scope, None, Some(&rc_guard), state);
                state.names = outside;
                AbsVal::RowCondition(body)
            }
        }
        Expr::UnaryNot(inner) => {
            let v = eval_expr(ctx, inner, None, scope, guard, state, false);
            if let Some(b) = v.as_bool() {
                AbsVal::Known(Value::bool(!b, Span::unknown()))
            } else {
                AbsVal::Unknown(Some(format!("not ({})", v.to_nu_expr())))
            }
        }
        Expr::UnaryMinus(inner) => {
            let v = eval_expr(ctx, inner, None, scope, guard, state, false);
            if let Some(k) = v.as_known()
                && let Some(neg) = eval_known_binop(
                    Operator::Math(Math::Subtract),
                    &Value::int(0, Span::unknown()),
                    k,
                )
            {
                AbsVal::Known(neg)
            } else {
                AbsVal::Unknown(Some(format!("-({})", v.to_nu_expr())))
            }
        }
        Expr::BinaryOp(lhs, op_expr, rhs) => {
            let Expr::Operator(op) = &op_expr.expr else {
                return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
            };
            if let Operator::Assignment(assign) = *op {
                return eval_assignment(
                    ctx, expr, lhs, assign, rhs, scope, guard, state, emit_stmt,
                );
            }
            let left = eval_expr(ctx, lhs, None, scope, guard, state, false);
            if matches!(
                (op, left.as_bool()),
                (Operator::Boolean(Boolean::And), Some(false))
                    | (Operator::Boolean(Boolean::Or), Some(true))
            ) {
                return left;
            }
            let right = eval_expr(ctx, rhs, None, scope, guard, state, false);
            if let (Some(l), Some(r)) = (left.as_known(), right.as_known())
                && let Some(result) = eval_known_binop(*op, l, r)
            {
                return AbsVal::Known(result);
            }
            // Substitute within the original AST spans so a nested pipeline or
            // lower-precedence operation still forms a single operand.
            residual_composite(ctx.prog, expr, vec![(lhs, left), (rhs, right)])
        }
        Expr::Subexpression(bid) => {
            let block = ctx.prog.working_set.get_block(*bid).clone();
            eval_block_ref(ctx, &block, scope, pipe_in, guard, state, false, false).0
        }
        Expr::Block(bid) => eval_block(ctx, *bid, scope, guard, state, false, emit_stmt),
        Expr::Closure(bid) => AbsVal::Closure {
            bid: *bid,
            source: ctx.prog.span_text(expr.span),
            captured: Rc::new(scope.clone()),
        },
        Expr::ExternalCall(head, args) => {
            eval_external_call(ctx, expr, head, args, scope, guard, state, emit_stmt)
        }
        Expr::Call(call) => eval_call(ctx, expr, call, pipe_in, scope, guard, state, emit_stmt),
        _ => AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
    }
}

fn record_dynamic_env_read(ctx: &PevalCtx<'_>, span: Span, state: &mut PevalState) {
    push_requirement(
        &mut state.missing_requirements,
        RequirementEntry {
            capability: "env:*".into(),
            env: None,
            source: Some("env_read".into()),
            detail: Some("script accesses `$env` dynamically or indirectly".into()),
            line: ctx.prog.line_of(span),
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn eval_assignment(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    lhs: &Expression,
    assign: Assignment,
    rhs: &Expression,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    // 1. `$env.<KEY> = <rhs>` mutates the process environment.
    if let Expr::FullCellPath(fcp) = &lhs.expr
        && matches!(fcp.head.expr, Expr::Var(vid) if vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(fcp.head.span) == "$env")
    {
        let lhs_prev = if assign != Assignment::Assign {
            Some(eval_expr(ctx, lhs, None, scope, guard, state, false))
        } else {
            None
        };
        let rhs_val = eval_expr(ctx, rhs, None, scope, guard, state, false);
        let key = fcp
            .tail
            .first()
            .map(|m| match m {
                PathMember::String { val, .. } => val.clone(),
                PathMember::Int { val, .. } => val.to_string(),
            })
            .unwrap_or_else(|| "<unknown>".into());
        if let Some(PathMember::String { val: env_key, .. }) = fcp.tail.first() {
            let updated = if fcp.tail.len() == 1 {
                match (
                    assign,
                    lhs_prev.as_ref().and_then(AbsVal::as_known),
                    rhs_val.as_known(),
                ) {
                    (Assignment::Assign, _, Some(rv)) => Some(rv.clone()),
                    (Assignment::AddAssign, Some(lv), Some(rv)) => {
                        eval_known_binop(Operator::Math(Math::Add), lv, rv)
                    }
                    (Assignment::SubtractAssign, Some(lv), Some(rv)) => {
                        eval_known_binop(Operator::Math(Math::Subtract), lv, rv)
                    }
                    (Assignment::MultiplyAssign, Some(lv), Some(rv)) => {
                        eval_known_binop(Operator::Math(Math::Multiply), lv, rv)
                    }
                    (Assignment::DivideAssign, Some(lv), Some(rv)) => {
                        eval_known_binop(Operator::Math(Math::Divide), lv, rv)
                    }
                    (Assignment::ConcatenateAssign, Some(lv), Some(rv)) => {
                        eval_known_binop(Operator::Math(Math::Concatenate), lv, rv)
                    }
                    _ => None,
                }
            } else {
                None
            };
            scope.env_overrides.insert(env_key.clone(), updated);
        }
        let lhs_src = ctx.prog.span_text(lhs.span);
        let stmt = format!(
            "{lhs_src} {} {}",
            assign.as_str(),
            format_binding_rhs(&rhs_val.to_nu_expr())
        );
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: EffectKind::Mutate,
            authority: "env".into(),
            command: "$env=".into(),
            args: vec![key],
            escaped: false,
            guard: guard.map(str::to_string),
            line: ctx.prog.line_of(expr.span),
        });
        if emit_stmt {
            state.statements.push(stmt);
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        return AbsVal::Unknown(Some(stmt));
    }

    let rhs_val = eval_expr(ctx, rhs, None, scope, guard, state, false);
    if !state.flow.is_next() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }

    // 2. Plain variable reassignment (`$x = ...`, `$x += ...`, `$x ++= ...`).
    let plain_target = match &lhs.expr {
        Expr::Var(vid) | Expr::VarDecl(vid) => Some(*vid),
        Expr::FullCellPath(fcp) if fcp.tail.is_empty() => match fcp.head.expr {
            Expr::Var(vid) | Expr::VarDecl(vid) => Some(vid),
            _ => None,
        },
        _ => None,
    };

    if let Some(vid) = plain_target {
        let vname = scope
            .mut_vars
            .get(&vid)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| {
                ctx.prog
                    .span_text(lhs.span)
                    .trim_start_matches('$')
                    .to_string()
            });
        let materialized = scope.mut_vars.get(&vid).is_none_or(|m| m.materialized);
        if !materialized && let Some(rv) = rhs_val.as_known() {
            let computed = match assign {
                Assignment::Assign => Some(rv.clone()),
                Assignment::AddAssign => scope
                    .get(vid)
                    .and_then(AbsVal::as_known)
                    .and_then(|lv| eval_known_binop(Operator::Math(Math::Add), lv, rv)),
                Assignment::SubtractAssign => scope
                    .get(vid)
                    .and_then(AbsVal::as_known)
                    .and_then(|lv| eval_known_binop(Operator::Math(Math::Subtract), lv, rv)),
                Assignment::MultiplyAssign => scope
                    .get(vid)
                    .and_then(AbsVal::as_known)
                    .and_then(|lv| eval_known_binop(Operator::Math(Math::Multiply), lv, rv)),
                Assignment::DivideAssign => scope
                    .get(vid)
                    .and_then(AbsVal::as_known)
                    .and_then(|lv| eval_known_binop(Operator::Math(Math::Divide), lv, rv)),
                Assignment::ConcatenateAssign => scope
                    .get(vid)
                    .and_then(AbsVal::as_known)
                    .and_then(|lv| eval_known_binop(Operator::Math(Math::Concatenate), lv, rv)),
            };
            if let Some(new_val) = computed {
                scope.set(Some(vid), AbsVal::Known(new_val));
                return AbsVal::Known(Value::nothing(Span::unknown()));
            }
        }
        materialize_mut_var(vid, scope, state);
        let stmt = format!(
            "${vname} {} {}",
            assign.as_str(),
            format_binding_rhs(&rhs_val.to_nu_expr())
        );
        if emit_stmt {
            state.statements.push(stmt);
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        return AbsVal::Unknown(Some(stmt));
    }

    // 3. Destructuring assignment (`[$a, $b] = ...`) to existing `mut` variables.
    if let Expr::AssignmentPattern(pat) = &lhs.expr {
        let vars = pat.variables();
        let foldable = vars
            .iter()
            .all(|vid| scope.mut_vars.get(vid).is_some_and(|m| !m.materialized));
        if foldable
            && let Some(rv) = rhs_val.as_known()
            && bind_known_pattern(ctx, pat, rv, scope)
        {
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        for vid in vars {
            materialize_mut_var(vid, scope, state);
        }
    }

    // 4. Cell-path mutation (`$rec.field = ...` / `$list.0 += ...`).
    if let Expr::FullCellPath(fcp) = &lhs.expr
        && let Expr::Var(vid) = fcp.head.expr
    {
        materialize_mut_var(vid, scope, state);
    }
    let lhs_src = ctx.prog.span_text(lhs.span);
    let stmt = format!(
        "{lhs_src} {} {}",
        assign.as_str(),
        format_binding_rhs(&rhs_val.to_nu_expr())
    );
    if emit_stmt {
        state.statements.push(stmt);
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }
    AbsVal::Unknown(Some(stmt))
}

fn materialize_mut_var(vid: VarId, scope: &mut EnvScope, state: &mut PevalState) {
    if let Some(info) = scope.mut_vars.get_mut(&vid) {
        let name = info.name.clone();
        if !info.materialized {
            // What the statement has read so far goes after this one.
            if state.names.read.contains(&name) && state.names.declared.contains_key(&name) {
                state.push_hidden(&name);
            }
            let init = scope
                .by_id
                .get(&vid)
                .cloned()
                .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
            state.statements.push(format!(
                "mut {name} = {}",
                format_binding_rhs(&init.to_nu_expr())
            ));
            info.materialized = true;
            state.declare(scope, &name);
        }
        scope.set(Some(vid), AbsVal::Unknown(Some(format!("${name}"))));
    }
}

/// Parenthesize a `let`/`mut`/assignment RHS whenever it contains a top-level pipeline, statement separator, or newline so Nu never splits `let x = a | b` into `(let x = a) | b`.
fn format_binding_rhs(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut depth_paren = 0usize;
    let mut depth_brace = 0usize;
    let mut depth_bracket = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut escaped = false;
    let mut needs_parens = false;
    for ch in trimmed.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_backtick {
            if ch == '`' {
                in_backtick = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '`' => in_backtick = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '|' | ';' | '\n' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                needs_parens = true;
                break;
            }
            _ => {}
        }
    }
    if needs_parens {
        format!("({trimmed})")
    } else {
        trimmed.to_string()
    }
}

fn materialize_mutated_vars_in_exprs(
    working_set: &StateWorkingSet<'_>,
    exprs: &[&Expression],
    scope: &mut EnvScope,
    state: &mut PevalState,
) {
    let mut mutated = HashSet::new();
    for expr in exprs {
        collect_assigned_vars(working_set, expr, &mut mutated);
    }
    let mut to_materialize: Vec<VarId> = mutated
        .into_iter()
        .filter(|vid| scope.mut_vars.contains_key(vid))
        .collect();
    to_materialize.sort_by_key(|v| v.get());
    for vid in to_materialize {
        materialize_mut_var(vid, scope, state);
    }
}

fn collect_assigned_vars_in_block(
    working_set: &StateWorkingSet<'_>,
    bid: BlockId,
    out: &mut HashSet<VarId>,
) {
    let blk = working_set.get_block(bid);
    for pipeline in &blk.pipelines {
        for elem in &pipeline.elements {
            collect_assigned_vars(working_set, &elem.expr, out);
            if let Some(redir) = &elem.redirection {
                match redir {
                    PipelineRedirection::Single { target, .. } => {
                        if let Some(e) = target.expr() {
                            collect_assigned_vars(working_set, e, out);
                        }
                    }
                    PipelineRedirection::Separate { out: o, err: e } => {
                        if let Some(oe) = o.expr() {
                            collect_assigned_vars(working_set, oe, out);
                        }
                        if let Some(ee) = e.expr() {
                            collect_assigned_vars(working_set, ee, out);
                        }
                    }
                }
            }
        }
    }
}

fn collect_assigned_vars(
    working_set: &StateWorkingSet<'_>,
    expr: &Expression,
    out: &mut HashSet<VarId>,
) {
    match &expr.expr {
        Expr::BinaryOp(lhs, op, rhs) => {
            if matches!(op.expr, Expr::Operator(Operator::Assignment(_))) {
                match &lhs.expr {
                    Expr::Var(vid) | Expr::VarDecl(vid) if *vid != nu_protocol::ENV_VARIABLE_ID => {
                        out.insert(*vid);
                    }
                    Expr::FullCellPath(fcp) => {
                        if let Expr::Var(vid) | Expr::VarDecl(vid) = fcp.head.expr
                            && vid != nu_protocol::ENV_VARIABLE_ID
                        {
                            out.insert(vid);
                        }
                    }
                    _ => {}
                }
            }
            collect_assigned_vars(working_set, lhs, out);
            collect_assigned_vars(working_set, rhs, out);
        }
        Expr::Block(bid)
        | Expr::Subexpression(bid)
        | Expr::Closure(bid)
        | Expr::RowCondition(bid) => {
            collect_assigned_vars_in_block(working_set, *bid, out);
        }
        Expr::Call(call) => {
            for arg in &call.arguments {
                if let Some(e) = arg.expr() {
                    collect_assigned_vars(working_set, e, out);
                }
            }
        }
        Expr::ExternalCall(head, args) => {
            collect_assigned_vars(working_set, head, out);
            for arg in args {
                match arg {
                    ExternalArgument::Regular(e) | ExternalArgument::Spread(e) => {
                        collect_assigned_vars(working_set, e, out);
                    }
                }
            }
        }
        Expr::MatchBlock(arms) => {
            for arm in arms {
                if let Some(g) = &arm.guard {
                    collect_assigned_vars(working_set, g, out);
                }
                collect_assigned_vars(working_set, &arm.body, out);
            }
        }
        Expr::AssignmentPattern(pat) => out.extend(pat.variables()),
        Expr::Keyword(kw) => collect_assigned_vars(working_set, &kw.expr, out),
        Expr::AttributeBlock(ab) => collect_assigned_vars(working_set, &ab.item, out),
        Expr::UnaryNot(e) | Expr::UnaryMinus(e) | Expr::Collect(_, e) => {
            collect_assigned_vars(working_set, e, out);
        }
        Expr::FullCellPath(fcp) => collect_assigned_vars(working_set, &fcp.head, out),
        Expr::List(items) => {
            for item in items {
                collect_assigned_vars(working_set, item.expr(), out);
            }
        }
        Expr::Record(items) => {
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        collect_assigned_vars(working_set, k, out);
                        collect_assigned_vars(working_set, v, out);
                    }
                    RecordItem::Spread(_, e) => collect_assigned_vars(working_set, e, out),
                }
            }
        }
        Expr::Table(tbl) => {
            for col in tbl.columns.iter() {
                collect_assigned_vars(working_set, col, out);
            }
            for row in tbl.rows.iter() {
                for cell in row.iter() {
                    collect_assigned_vars(working_set, cell, out);
                }
            }
        }
        Expr::Range(r) => {
            if let Some(f) = &r.from {
                collect_assigned_vars(working_set, f, out);
            }
            if let Some(n) = &r.next {
                collect_assigned_vars(working_set, n, out);
            }
            if let Some(t) = &r.to {
                collect_assigned_vars(working_set, t, out);
            }
        }
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
            for p in parts {
                collect_assigned_vars(working_set, p, out);
            }
        }
        _ => {}
    }
}

fn eval_known_range(
    from: Option<Value>,
    next: Option<Value>,
    to: Option<Value>,
    operator: nu_protocol::ast::RangeOperator,
) -> Option<Value> {
    use nu_protocol::{Type, eval_const::eval_constant};
    let mut constants = StateWorkingSet::new(&crate::check::ENGINE);
    let span = Span::unknown();
    let range = nu_protocol::ast::Range {
        from: from.map(|v| constant(&mut constants, &v)),
        next: next.map(|v| constant(&mut constants, &v)),
        to: to.map(|v| constant(&mut constants, &v)),
        operator,
    };
    let expr = Expression::new_unknown(Expr::Range(Box::new(range)), span, Type::Range);
    eval_constant(&constants, &expr).ok()
}

fn eval_full_cell_path(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    fcp: &nu_protocol::ast::FullCellPath,
    pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> AbsVal {
    // Handle `$env.<KEY>` with concrete `--var` overrides.
    if let Expr::Var(vid) = fcp.head.expr
        && (vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(fcp.head.span) == "$env")
    {
        let Some(first) = fcp.tail.first() else {
            record_dynamic_env_read(ctx, expr.span, state);
            return AbsVal::Unknown(Some("$env".into()));
        };
        let key = match first {
            PathMember::String { val, .. } => val.as_str(),
            PathMember::Int { .. } => {
                record_dynamic_env_read(ctx, expr.span, state);
                return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
            }
        };
        if let Some(override_val) = scope.env_overrides.get(key) {
            return match override_val {
                Some(val) => match apply_cell_path(val, &fcp.tail[1..]) {
                    Some(res) => AbsVal::Known(res),
                    None => {
                        state.push_unsupported(format!(
                            "cell-path access `{}` fails on concrete `$env.{key}` value",
                            ctx.prog.span_text(expr.span)
                        ));
                        AbsVal::Unknown(None)
                    }
                },
                None => AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
            };
        }
        if scope.env_all_invalidated {
            return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
        }
        if let Some(val) = ctx.env_vars.get(key) {
            state.env_reads.insert(key.to_string(), val.clone());
            return match apply_cell_path(&jval_to_nu_value(val), &fcp.tail[1..]) {
                Some(res) => AbsVal::Known(res),
                None => {
                    state.push_unsupported(format!(
                        "cell-path access `{}` fails on concrete `$env.{key}` value",
                        ctx.prog.span_text(expr.span)
                    ));
                    AbsVal::Unknown(None)
                }
            };
        }
        push_requirement(
            &mut state.missing_requirements,
            RequirementEntry {
                capability: format!("env:{key}"),
                env: Some(key.to_string()),
                source: Some("env_read".into()),
                detail: Some(format!(
                    "script reads `$env.{key}` which was not supplied in context"
                )),
                line: ctx.prog.line_of(expr.span),
            },
        );
        return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
    }

    let head_val = eval_expr(ctx, &fcp.head, pipe_in, scope, guard, state, false);
    if fcp.tail.is_empty() {
        return head_val;
    }
    if let Some(base) = head_val.as_known() {
        return match apply_cell_path(base, &fcp.tail) {
            Some(res) => AbsVal::Known(res),
            None => {
                state.push_unsupported(format!(
                    "cell-path access `{}` fails on concrete value",
                    ctx.prog.span_text(expr.span)
                ));
                AbsVal::Unknown(None)
            }
        };
    }
    residual_composite(ctx.prog, expr, vec![(&fcp.head, head_val)])
}

fn apply_cell_path(base: &Value, tail: &[PathMember]) -> Option<Value> {
    base.follow_cell_path(tail).ok().map(|v| v.into_owned())
}

/// Use already evaluated values as constants, without evaluating their source expressions again.
fn constant(constants: &mut StateWorkingSet<'_>, value: &Value) -> Expression {
    let span = Span::unknown();
    let ty = value.get_type();
    let id = constants.add_variable_without_scope(span, ty.clone(), false);
    constants.set_variable_const_val(id, value.clone());
    Expression::new_unknown(Expr::Var(id), span, ty)
}

fn eval_known_binop(op: Operator, l: &Value, r: &Value) -> Option<Value> {
    use nu_protocol::{Type, eval_const::eval_constant};
    let mut constants = StateWorkingSet::new(&crate::check::ENGINE);
    let span = Span::unknown();
    let mut operand = |v: &Value| Box::new(constant(&mut constants, v));
    let operator = Expression::new_unknown(Expr::Operator(op), span, Type::Any);
    let expr = Expr::BinaryOp(operand(l), Box::new(operator), operand(r));
    let value = eval_constant(&constants, &Expression::new_unknown(expr, span, Type::Any)).ok()?;
    // A non-finite result has no JSON representation. Leave it to the residual.
    if matches!(value, Value::Float { val, .. } if !val.is_finite()) {
        return None;
    }
    Some(value)
}

#[allow(clippy::too_many_arguments)]
fn eval_external_call(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    head: &Expression,
    args: &[ExternalArgument],
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let line = ctx.prog.line_of(expr.span);
    let escaped = ctx.prog.has_caret_prefix(head.span);
    let head_val = eval_expr(ctx, head, None, scope, guard, state, false);

    let mut concrete_args = Vec::new();
    let mut residual_args = Vec::new();
    for arg in args {
        match arg {
            ExternalArgument::Regular(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                v.push_external_arg(&mut concrete_args, &mut residual_args);
            }
            ExternalArgument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                    for item in arr {
                        AbsVal::Known(item.clone())
                            .push_external_arg(&mut concrete_args, &mut residual_args);
                    }
                } else {
                    residual_args.push(format!("...{}", v.to_nu_expr()));
                    concrete_args.push("<unknown>".into());
                }
            }
        }
    }

    let Some(bin) = head_val.as_string_val() else {
        let head_src = head_val.to_nu_expr();
        let residual = format!(
            "{}{} {}",
            if escaped { "^" } else { "" },
            head_src,
            residual_args.join(" ")
        )
        .trim()
        .to_string();
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: EffectKind::Unknown,
            authority: "external:dynamic".into(),
            command: head_src,
            args: concrete_args,
            escaped,
            guard: guard.map(str::to_string),
            line,
        });
        if emit_stmt {
            state.emit(residual.clone());
        }
        return AbsVal::Unknown(Some(residual));
    };

    // Bare `print` / `eprint` are Nushell CLI builtins (stdout formatting, not external tools).
    if !escaped && matches!(bin.as_str(), "print" | "eprint") {
        let residual = if residual_args.is_empty() {
            bin
        } else {
            format!("{bin} {}", residual_args.join(" "))
        };
        return AbsVal::Unknown(Some(residual));
    }

    record_concrete_cli(
        ctx,
        &bin,
        concrete_args,
        residual_args,
        escaped,
        line,
        guard,
        state,
        emit_stmt,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_concrete_cli(
    ctx: &PevalCtx<'_>,
    bin: &str,
    concrete_args: Vec<String>,
    residual_args: Vec<String>,
    escaped: bool,
    line: usize,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    if bin == "mise"
        && concrete_args.first().is_some_and(|a| a == "run")
        && let Some(task) = concrete_args
            .iter()
            .skip(1)
            .find(|a| !a.starts_with('-') && *a != "<unknown>")
    {
        state.mise_tasks.insert(task.clone());
    }

    let resolved = ctx
        .catalog
        .resolve_in(bin, &concrete_args, ctx.workspace_root);
    for r in &resolved.reads {
        state.reads.insert(r.clone());
    }
    for w in &resolved.writes {
        state.writes.insert(w.clone());
    }

    let command_label = resolved.matched_key.unwrap_or_else(|| bin.to_string());
    let prefix = if escaped {
        format!("^{bin}")
    } else {
        bin.to_string()
    };
    let residual = if residual_args.is_empty() {
        prefix
    } else {
        format!("{prefix} {}", residual_args.join(" "))
    };

    state.calls.push(ConcreteCall {
        phase: if guard.is_none() { "must" } else { "may" }.into(),
        kind: resolved.kind,
        authority: resolved.authority,
        command: command_label,
        args: concrete_args,
        escaped,
        guard: guard.map(str::to_string),
        line,
    });
    if emit_stmt {
        state.emit(residual.clone());
    }
    AbsVal::Unknown(Some(residual))
}

#[allow(clippy::too_many_arguments)]
fn eval_call(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    call: &Call,
    pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let decl = ctx.prog.working_set.get_decl(call.decl_id);
    let name = decl.name().to_string();
    let line = ctx.prog.line_of(expr.span);
    let read_before = state.names.read.clone();

    match name.as_str() {
        "if" => return eval_if(ctx, call, scope, guard, state, emit_stmt),
        "match" => return eval_match(ctx, call, scope, guard, state, emit_stmt),
        "for" => return eval_for(ctx, call, scope, guard, state, emit_stmt),
        "try" => return eval_try(ctx, call, scope, guard, state, emit_stmt),
        "while" => return eval_while(ctx, call, scope, guard, state, emit_stmt),
        "loop" => return eval_loop(ctx, call, scope, guard, state, emit_stmt),
        "return" => {
            let rv = call
                .positional_iter()
                .next()
                .map(|e| eval_expr(ctx, e, None, scope, guard, state, false))
                .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
            if state.flow.is_next() {
                state.flow = ControlFlow::Return(rv);
            }
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        "break" => {
            state.flow = ControlFlow::Break;
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        "continue" => {
            state.flow = ControlFlow::Continue;
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
        _ => {}
    }

    // Evaluate arguments once, preserving unresolved `...spread` markers.
    let mut pos_args: Vec<CallPosArg> = Vec::new();
    let mut named_vals: BTreeMap<String, Option<AbsVal>> = BTreeMap::new();
    for arg in &call.arguments {
        match arg {
            Argument::Positional(e) | Argument::Unknown(e) => {
                pos_args.push(CallPosArg::Regular(eval_expr(
                    ctx, e, None, scope, guard, state, false,
                )));
            }
            Argument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                    for item in arr {
                        pos_args.push(CallPosArg::Regular(AbsVal::Known(item.clone())));
                    }
                } else {
                    pos_args.push(CallPosArg::Spread(v));
                }
            }
            Argument::Named((long, short, val_e)) => {
                let key = if !long.item.is_empty() {
                    long.item.clone()
                } else if let Some(s) = short {
                    s.item.clone()
                } else {
                    continue;
                };
                let evaluated = val_e
                    .as_ref()
                    .map(|e| eval_expr(ctx, e, None, scope, guard, state, false));
                named_vals.insert(key, evaluated);
            }
        }
        if !state.flow.is_next() {
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
    }

    if matches!(name.as_str(), "error make" | "exit") {
        let residual_call = format_builtin_call(&name, &pos_args, &named_vals);
        if name == "exit" {
            let eff = lookup_builtin_effect_paths(&name, &[], ctx.workspace_root);
            if eff.kind != EffectKind::Pure {
                let concrete_args: Vec<String> = pos_args
                    .iter()
                    .map(|a| {
                        a.val()
                            .as_string_val()
                            .unwrap_or_else(|| "<unknown>".into())
                    })
                    .collect();
                state.calls.push(ConcreteCall {
                    phase: if guard.is_none() { "must" } else { "may" }.into(),
                    kind: eff.kind,
                    authority: eff.authority,
                    command: name,
                    args: concrete_args,
                    escaped: false,
                    guard: guard.map(str::to_string),
                    line,
                });
            }
        }
        state.flow = ControlFlow::Diverge(residual_call.clone());
        return AbsVal::Unknown(Some(residual_call));
    }

    // 1. Check wrapped CLI command (`nusage`-generated module in `catalog`).
    let name_words: Vec<&str> = name.split_whitespace().collect();
    if let Some((&bin, subwords)) = name_words.split_first()
        && decl.block_id().is_some()
        && ctx.catalog.has_bin(bin)
    {
        let has_usage_attr = decl.attributes().iter().any(|(k, _)| k == "usage");
        let is_imported = decl.block_id().is_some_and(|bid| {
            ctx.prog
                .working_set
                .get_block(bid)
                .span
                .is_none_or(|s| s.start < ctx.prog.first_offset)
        });
        if has_usage_attr || is_imported {
            let mut concrete_args: Vec<String> =
                subwords.iter().map(|s| (*s).to_string()).collect();
            let mut residual_args: Vec<String> =
                subwords.iter().map(|s| (*s).to_string()).collect();
            for arg in &pos_args {
                match arg {
                    CallPosArg::Regular(v) => {
                        v.push_external_arg(&mut concrete_args, &mut residual_args);
                    }
                    CallPosArg::Spread(v) => {
                        concrete_args.push("<unknown>".into());
                        residual_args.push(format_spread_arg(v));
                    }
                }
            }
            for (k, v_opt) in &named_vals {
                let flag = if k.len() == 1 {
                    format!("-{k}")
                } else {
                    format!("--{k}")
                };
                match v_opt {
                    None => {
                        concrete_args.push(flag.clone());
                        residual_args.push(flag);
                    }
                    Some(v) => {
                        if matches!(
                            v.as_known(),
                            Some(Value::Nothing { .. } | Value::Bool { val: false, .. })
                        ) {
                            continue;
                        }
                        if matches!(v.as_known(), Some(Value::Bool { val: true, .. })) {
                            concrete_args.push(flag.clone());
                            residual_args.push(flag);
                            continue;
                        }
                        if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                            for item in arr {
                                concrete_args.push(flag.clone());
                                residual_args.push(flag.clone());
                                AbsVal::Known(item.clone())
                                    .push_external_arg(&mut concrete_args, &mut residual_args);
                            }
                            continue;
                        }
                        concrete_args.push(flag.clone());
                        residual_args.push(flag);
                        v.push_external_arg(&mut concrete_args, &mut residual_args);
                    }
                }
            }
            return record_concrete_cli(
                ctx,
                bin,
                concrete_args,
                residual_args,
                false,
                line,
                guard,
                state,
                emit_stmt,
            );
        }
    }

    for req in called_script_requirements(ctx.prog, ctx.catalog, call.decl_id, line) {
        push_requirement(&mut state.missing_requirements, req);
    }

    // The residual runs the closure's command itself: only the error's text differs.
    if ctx.prog.runs_its_closure(call.decl_id)
        && let Some(CallPosArg::Regular(AbsVal::Closure { bid, captured, .. })) = pos_args.get(1)
    {
        return eval_do_closure(
            ctx,
            *bid,
            captured,
            &[],
            &BTreeMap::new(),
            pipe_in,
            guard,
            state,
        );
    }

    // 2. Check custom user `def` (either statically pure/@const -> fold! or effectful -> specialize inline!).
    if let Some(bid) = decl.block_id() {
        if ctx.inlining.contains(&call.decl_id) {
            let residual_call = format_builtin_call(&name, &pos_args, &named_vals);
            state.push_unsupported(format!(
                "recursive call to `{name}` cannot be statically inlined into a self-contained residual"
            ));
            let concrete_args: Vec<String> = pos_args
                .iter()
                .map(|a| {
                    a.val()
                        .as_string_val()
                        .unwrap_or_else(|| "<unknown>".into())
                })
                .collect();
            state.calls.push(ConcreteCall {
                phase: if guard.is_none() { "must" } else { "may" }.into(),
                kind: EffectKind::Unknown,
                authority: format!("nu:recursive:{name}"),
                command: name,
                args: concrete_args,
                escaped: false,
                guard: guard.map(str::to_string),
                line,
            });
            return AbsVal::Unknown(Some(residual_call));
        }

        let sig = decl.signature();
        let mut fn_scope = EnvScope {
            env_overrides: scope.env_overrides.clone(),
            env_all_invalidated: scope.env_all_invalidated,
            clock: Rc::clone(&scope.clock),
            ..EnvScope::default()
        };
        let has_unresolved_spread = pos_args.iter().any(CallPosArg::is_spread);
        let fixed_params: Vec<_> = sig
            .required_positional
            .iter()
            .chain(sig.optional_positional.iter())
            .collect();
        for (p_idx, p) in fixed_params.iter().enumerate() {
            let val = if has_unresolved_spread
                && pos_args[..p_idx.min(pos_args.len())]
                    .iter()
                    .any(CallPosArg::is_spread)
            {
                AbsVal::Unknown(Some(format!("${}", p.name)))
            } else {
                match pos_args.get(p_idx) {
                    Some(CallPosArg::Regular(v)) => v.clone(),
                    Some(CallPosArg::Spread(_)) => AbsVal::Unknown(Some(format!("${}", p.name))),
                    None => default_of(ctx.prog, p.var_id, &p.default_value, false),
                }
            };
            fn_scope.set_named(p.var_id, Some(&p.name), val);
        }
        if let Some(rest) = &sig.rest_positional {
            let rest_slice = &pos_args[fixed_params.len().min(pos_args.len())..];
            let rest_val = if rest_slice
                .iter()
                .all(|a| !a.is_spread() && a.val().as_known().is_some())
            {
                let items: Vec<Value> = rest_slice
                    .iter()
                    .filter_map(|a| a.val().as_known().cloned())
                    .collect();
                AbsVal::Known(Value::list(items, Span::unknown()))
            } else {
                let parts: Vec<String> = rest_slice
                    .iter()
                    .map(|a| match a {
                        CallPosArg::Regular(v) => v.to_nu_expr(),
                        CallPosArg::Spread(v) => format_spread_arg(v),
                    })
                    .collect();
                AbsVal::Unknown(Some(format!("[{}]", parts.join(", "))))
            };
            fn_scope.set_named(rest.var_id, Some(&rest.name), rest_val);
        }
        for f in &sig.named {
            if f.long == "help" {
                continue;
            }
            let val = match named_vals
                .get(&f.long)
                .or_else(|| f.short.and_then(|c| named_vals.get(&c.to_string())))
            {
                Some(Some(v)) => v.clone(),
                Some(None) => AbsVal::Known(Value::bool(true, Span::unknown())),
                None => default_of(ctx.prog, f.var_id, &f.default_value, f.arg.is_none()),
            };
            fn_scope.set_named(f.var_id, Some(&f.long), val);
        }

        let is_pure = ctx.pure_decls.contains(&call.decl_id);
        let all_known = !has_unresolved_spread
            && pos_args.iter().all(|a| a.val().as_known().is_some())
            && named_vals
                .values()
                .all(|v| v.as_ref().is_none_or(|a| a.as_known().is_some()))
            && pipe_in.is_none_or(|p| p.as_known().is_some());

        let default_pipe_in = AbsVal::Known(Value::nothing(Span::unknown()));
        let def_pipe_in = pipe_in.or(Some(&default_pipe_in));

        if is_pure && all_known {
            ctx.inlining.insert(call.decl_id);
            let mut scratch = PevalState::default();
            let (result, _) = eval_def_body(
                ctx,
                bid,
                false,
                &mut fn_scope,
                def_pipe_in,
                guard,
                &mut scratch,
                false,
            );
            ctx.inlining.remove(&call.decl_id);
            if result.as_known().is_some()
                && scratch.calls.is_empty()
                && scratch.statements.is_empty()
                && scratch.unsupported_reasons.is_empty()
                && scratch.missing_requirements.is_empty()
                && scratch.missing_mise.is_none()
                && !scratch.reads_top_level_in
                && scratch.flow.is_next()
            {
                state.folded_const_calls += 1;
                return result;
            }
        }

        // Specialize helper inline so callers see live calls, env reads, and effects cleanly.
        let calls_before = state.calls.len();
        let stmts_before = state.statements.len();
        ctx.inlining.insert(call.decl_id);
        // The body itself reads the arguments, and knows when one of its variables hides them.
        state.names.read = read_before;
        let (res, _) = eval_def_body(
            ctx,
            bid,
            false,
            &mut fn_scope,
            def_pipe_in,
            guard,
            state,
            emit_stmt,
        );
        ctx.inlining.remove(&call.decl_id);
        let produced_calls = state.calls.len() > calls_before;
        let emitted = state.statements.len() > stmts_before;
        if produced_calls && !emitted && !emit_stmt {
            state.push_unsupported(format!(
                "helper `{name}` performs effects that could not be faithfully emitted into a self-contained residual"
            ));
        }
        return res;
    }

    // 2b. Handle `run <script>` by inspecting the target script's live requirements and effects.
    if name == "run" {
        let raw_target = pos_args.first().and_then(|a| a.val().as_string_val());
        if let Some(raw_path) = &raw_target
            && let Some(resolved_path) = resolve_run_script(
                raw_path,
                ctx.prog.file.as_deref(),
                ctx.workspace_root,
                ctx.nu_lib_dirs,
            )
        {
            let callee_usage = pos_args
                .get(1)
                .and_then(|a| a.val().as_known())
                .or_else(|| scope.find_known_by_name("usage"))
                .unwrap_or(ctx.usage);
            if ctx.visited_files.insert(resolved_path.clone()) {
                let child_pair = lookup_callee_source(ctx.callee_sources, &resolved_path)
                    .map(|c| (c.source.clone(), c.header_source.clone()))
                    .or_else(|| {
                        std::fs::read_to_string(&resolved_path)
                            .ok()
                            .map(|s| (s.clone(), s))
                    });
                let outcome = child_pair.map(|(child_src, child_header_src)| {
                    eval_run_child(
                        ctx,
                        &resolved_path,
                        &child_src,
                        &child_header_src,
                        callee_usage,
                        pipe_in,
                        scope,
                        line,
                        guard,
                        emit_stmt,
                        state,
                    )
                });
                ctx.visited_files.remove(&resolved_path);
                match outcome {
                    Some(RunChildOutcome::Folded(folded_val)) => {
                        return AbsVal::Known(folded_val);
                    }
                    Some(RunChildOutcome::EmittedStatements) => {
                        return AbsVal::Unknown(None);
                    }
                    Some(RunChildOutcome::Expression(text)) => {
                        return AbsVal::Unknown(Some(text));
                    }
                    _ => {}
                }
            }
            state.push_unsupported(format!(
                "`run {raw_path}` executes another script whose runtime result cannot be folded into a self-contained residual"
            ));
            return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_args, &named_vals)));
        }
        let target_label = raw_target.unwrap_or_else(|| "<unknown>".into());
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: EffectKind::Unknown,
            authority: "nu:run".into(),
            command: "run".into(),
            args: vec![target_label.clone()],
            escaped: false,
            guard: guard.map(str::to_string),
            line,
        });
        state.push_unsupported(format!(
            "`run {target_label}` target could not be statically resolved"
        ));
        return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_args, &named_vals)));
    }

    // 2c. Handle closure invocation (`do` / `do -i`).
    if name == "do" {
        if let Some(CallPosArg::Regular(AbsVal::Closure { bid, captured, .. })) = pos_args.first() {
            return eval_do_closure(
                ctx,
                *bid,
                captured,
                &pos_args[1..],
                &named_vals,
                pipe_in,
                guard,
                state,
            );
        }
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: EffectKind::Unknown,
            authority: "nu:dynamic".into(),
            command: "do".into(),
            args: pos_args
                .iter()
                .map(|a| {
                    a.val()
                        .as_string_val()
                        .unwrap_or_else(|| "<closure>".into())
                })
                .collect(),
            escaped: false,
            guard: guard.map(str::to_string),
            line,
        });
        state.push_unsupported(
            "dynamic closure invocation `do` cannot be reduced into a self-contained residual"
                .into(),
        );
        return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_args, &named_vals)));
    }

    // 2d. Traverse closure bodies passed to closure-taking builtins under a conservative `may` guard
    //     so impure closures never certify `Closed + EffectFree + pure` and `$usage` inside closures is specialized.
    if name != "echo" {
        let mut saw_closure = false;
        let closure_guard = join_guard(guard, &format!("closure:{name}"));
        for arg in &mut pos_args {
            if let AbsVal::Closure {
                bid,
                source,
                captured,
            } = arg.val_mut()
            {
                saw_closure = true;
                let specialized =
                    specialize_closure(ctx, *bid, source, captured, Some(&closure_guard), state);
                *source = specialized;
            }
        }
        for val_opt in named_vals.values_mut() {
            if let Some(AbsVal::Closure {
                bid,
                source,
                captured,
            }) = val_opt.as_mut()
            {
                saw_closure = true;
                let specialized =
                    specialize_closure(ctx, *bid, source, captured, Some(&closure_guard), state);
                *source = specialized;
            }
        }
        if has_dynamic_closure_arg(&name, &pos_args, saw_closure) {
            let residual_call = format_builtin_call(&name, &pos_args, &named_vals);
            state.push_unsupported(format!(
                "dynamic closure argument passed to `{name}` cannot be statically bounded"
            ));
            state.calls.push(ConcreteCall {
                phase: if guard.is_none() { "must" } else { "may" }.into(),
                kind: EffectKind::Unknown,
                authority: "nu:dynamic".into(),
                command: name,
                args: pos_args
                    .iter()
                    .map(|a| {
                        a.val()
                            .as_string_val()
                            .unwrap_or_else(|| "<unknown>".into())
                    })
                    .collect(),
                escaped: false,
                guard: guard.map(str::to_string),
                line,
            });
            if emit_stmt {
                state.emit(residual_call.clone());
            }
            return AbsVal::Unknown(Some(residual_call));
        }
    }

    // 3. Try folding pure Nushell builtins when inputs & args are concrete.
    if let Some(folded) = try_fold_builtin(&name, pipe_in, &pos_args, &named_vals) {
        return AbsVal::Known(folded);
    }

    // 3b. Invalidate/update scoped `$env` bindings for `hide-env` and `load-env`.
    if name == "hide-env" {
        if pos_args.iter().any(CallPosArg::is_spread)
            || pos_args.iter().any(|a| a.val().as_string_val().is_none())
        {
            scope.env_all_invalidated = true;
            for v in scope.env_overrides.values_mut() {
                *v = None;
            }
        } else {
            for arg in &pos_args {
                if let Some(k) = arg.val().as_string_val() {
                    scope.env_overrides.insert(k, None);
                }
            }
        }
    } else if name == "load-env" {
        let rec_arg = pos_args.first().map(CallPosArg::val).or(pipe_in);
        if let Some(Value::Record { val, .. }) = rec_arg.and_then(AbsVal::as_known) {
            for (k, v) in val.iter() {
                scope.env_overrides.insert(k.to_string(), Some(v.clone()));
            }
        } else {
            scope.env_all_invalidated = true;
            for v in scope.env_overrides.values_mut() {
                *v = None;
            }
        }
    }

    // 4. Builtin effect lookup (FS reads/writes, `http *`, `date now`, `random *`, etc.).
    let mut pos_paths: Vec<Option<String>> =
        if matches!(name.as_str(), "path exists" | "path type" | "path expand")
            && pos_args.is_empty()
        {
            vec![pipe_in.and_then(|v| v.as_string_val())]
        } else {
            pos_args
                .iter()
                .map(|a| {
                    if a.is_spread() {
                        None
                    } else {
                        a.val().as_string_val()
                    }
                })
                .collect()
        };
    if name == "save" {
        for key in ["stderr", "e"] {
            if let Some(val_opt) = named_vals.get(key) {
                pos_paths.push(val_opt.as_ref().and_then(AbsVal::as_string_val));
            }
        }
    }
    let path_refs: Vec<Option<&str>> = pos_paths.iter().map(|p| p.as_deref()).collect();
    let eff = lookup_builtin_effect_paths(&name, &path_refs, ctx.workspace_root);
    let residual_call = format_builtin_call(&name, &pos_args, &named_vals);

    if eff.kind == EffectKind::Unknown && eff.authority == "nu:dynamic" {
        state.push_unsupported(format!(
            "dynamic Nushell construct `{name}` cannot be reduced into a self-contained residual"
        ));
    }
    if eff.kind != EffectKind::Pure {
        for r in &eff.reads {
            state.reads.insert(r.clone());
        }
        for w in &eff.writes {
            state.writes.insert(w.clone());
        }
        let concrete_args: Vec<String> = pos_args
            .iter()
            .map(|a| {
                a.val()
                    .as_string_val()
                    .unwrap_or_else(|| "<unknown>".into())
            })
            .collect();
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: eff.kind,
            authority: eff.authority,
            command: name,
            args: concrete_args,
            escaped: false,
            guard: guard.map(str::to_string),
            line,
        });
        if emit_stmt {
            state.emit(residual_call.clone());
        }
    }

    AbsVal::Unknown(Some(residual_call))
}

fn is_strictly_closure_builtin(name: &str) -> bool {
    matches!(
        name,
        "each"
            | "each while"
            | "par-each"
            | "filter"
            | "reduce"
            | "items"
            | "all"
            | "any"
            | "generate"
            | "tee"
            | "skip until"
            | "skip while"
            | "take until"
            | "take while"
            | "chunk-by"
            | "record apply"
            | "record each"
            | "record walk"
            | "record where"
            | "matrix map"
            | "matrix reduce"
            | "timeit"
            | "watch"
            | "job spawn"
            | "metadata access"
            | "update cells"
    )
}

fn has_dynamic_closure_arg(name: &str, pos_args: &[CallPosArg], saw_closure: bool) -> bool {
    if saw_closure {
        return false;
    }
    if is_strictly_closure_builtin(name) {
        return true;
    }
    match name {
        "where" => !pos_args
            .iter()
            .any(|a| matches!(a.val(), AbsVal::RowCondition(_))),
        "update" | "upsert" | "insert" => {
            pos_args.iter().any(CallPosArg::is_spread)
                || pos_args
                    .get(1)
                    .is_some_and(|a| matches!(a.val(), AbsVal::Unknown(_) | AbsVal::UnboundIn))
        }
        "sort-by" | "group-by" => pos_args
            .iter()
            .any(|a| a.is_spread() || matches!(a.val(), AbsVal::Unknown(_) | AbsVal::UnboundIn)),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_do_closure(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    captured: &EnvScope,
    extra_args: &[CallPosArg],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
    pipe_in: Option<&AbsVal>,
    guard: Option<&str>,
    state: &mut PevalState,
) -> AbsVal {
    let blk = ctx.prog.working_set.get_block(bid).clone();
    let mut closure_scope = captured.clone();
    if let Some(pin) = pipe_in {
        closure_scope.set(Some(nu_protocol::IN_VARIABLE_ID), pin.clone());
    }
    let has_spread = extra_args.iter().any(CallPosArg::is_spread);
    let fixed: Vec<_> = blk
        .signature
        .required_positional
        .iter()
        .chain(blk.signature.optional_positional.iter())
        .collect();
    for (idx, p) in fixed.iter().enumerate() {
        let val = if has_spread {
            AbsVal::Unknown(Some(format!("${}", p.name)))
        } else {
            match extra_args.get(idx) {
                Some(CallPosArg::Regular(v)) => v.clone(),
                _ => default_of(ctx.prog, p.var_id, &p.default_value, false),
            }
        };
        closure_scope.set_named(p.var_id, Some(&p.name), val);
    }
    if let Some(rest) = &blk.signature.rest_positional {
        let rest_slice = &extra_args[fixed.len().min(extra_args.len())..];
        let rest_val = if rest_slice
            .iter()
            .all(|a| !a.is_spread() && a.val().as_known().is_some())
        {
            let items: Vec<Value> = rest_slice
                .iter()
                .filter_map(|a| a.val().as_known().cloned())
                .collect();
            AbsVal::Known(Value::list(items, Span::unknown()))
        } else {
            let parts: Vec<String> = rest_slice
                .iter()
                .map(|a| match a {
                    CallPosArg::Regular(v) => v.to_nu_expr(),
                    CallPosArg::Spread(v) => format_spread_arg(v),
                })
                .collect();
            AbsVal::Unknown(Some(format!("[{}]", parts.join(", "))))
        };
        closure_scope.set_named(rest.var_id, Some(&rest.name), rest_val);
    }

    let ignores_errors = named_vals.keys().any(|k| {
        matches!(
            k.as_str(),
            "i" | "ignore-errors" | "s" | "ignore-shell-errors" | "p" | "ignore-program-errors"
        )
    });
    let has_flags = !named_vals.is_empty();
    let prev_open_return = state.open_return;
    let calls_before = state.calls.len();
    let prev_flow = std::mem::replace(&mut state.flow, ControlFlow::Next);
    let prev_may_exit = state.may_exit_guard.take();
    let start = state.statements.len();
    let outside = state.enter_block();
    let do_guard = if ignores_errors {
        Some(join_guard(guard, "do"))
    } else {
        guard.map(str::to_string)
    };
    for (vid, pat) in &blk.parameter_patterns {
        let arg = closure_scope.get(*vid).cloned();
        let arg = arg.unwrap_or(AbsVal::Unknown(None));
        eval_destructuring(ctx, "let", pat, &arg, &mut closure_scope, state);
    }
    let (val, val_emitted) = eval_block_ref(
        ctx,
        &blk,
        &mut closure_scope,
        pipe_in,
        do_guard.as_deref(),
        state,
        false,
        true,
    );
    state.may_exit_guard = prev_may_exit;
    let body_flow = std::mem::replace(&mut state.flow, prev_flow);
    state.open_return = prev_open_return;
    let mut stmts = state.split_block(start, outside);
    let produced_calls = state.calls.len() > calls_before;

    let final_val = match body_flow {
        ControlFlow::Next => val,
        ControlFlow::Return(rv) => {
            if stmts.is_empty() && !has_flags {
                return rv;
            }
            if rv.as_known().is_some_and(Value::is_nothing) {
                stmts.push("return".into());
            } else {
                stmts.push(format!("return ({})", rv.to_nu_expr()));
            }
            AbsVal::Unknown(None)
        }
        ControlFlow::ReturnStmt { stmt, may_diverge } => {
            if stmts.last().map(String::as_str) != Some(stmt.as_str()) {
                stmts.push(stmt);
            }
            if may_diverge && !ignores_errors {
                state.may_exit_guard = Some(join_guard(
                    state.may_exit_guard.as_deref(),
                    "do-return-or-diverge",
                ));
            }
            AbsVal::Unknown(None)
        }
        ControlFlow::Diverge(div_src) => {
            if stmts.last().map(String::as_str) != Some(div_src.as_str()) {
                stmts.push(div_src.clone());
            }
            if !ignores_errors {
                state.flow = ControlFlow::Diverge(div_src);
            }
            AbsVal::Unknown(None)
        }
        ControlFlow::Break => {
            stmts.push("break".into());
            AbsVal::Unknown(None)
        }
        ControlFlow::Continue => {
            stmts.push("continue".into());
            AbsVal::Unknown(None)
        }
    };

    // Pure single-value `do { ... }` (including `do -i { pure_expr }`) folds cleanly!
    if stmts.is_empty() && !produced_calls && final_val.as_known().is_some() {
        return final_val;
    }
    if stmts.is_empty()
        && !has_flags
        && let AbsVal::Unknown(Some(s)) = &final_val
        && !s.is_empty()
    {
        return AbsVal::Unknown(Some(s.clone()));
    }

    if !val_emitted
        && !matches!(final_val, AbsVal::Unknown(None))
        && (stmts.is_empty() || !final_val.as_known().is_some_and(Value::is_nothing))
    {
        stmts.push(final_val.to_nu_expr());
    }
    let body_txt = if stmts.is_empty() {
        "null".to_string()
    } else {
        stmts.join("; ")
    };
    let flags_txt = format_named_flags(named_vals);
    let prefix = if flags_txt.is_empty() {
        "do".to_string()
    } else {
        format!("do {flags_txt}")
    };
    AbsVal::Unknown(Some(format!("{prefix} {{ {body_txt} }}")))
}

fn extract_closure_param_header(source: &str) -> Option<String> {
    let inner = source
        .trim()
        .strip_prefix('{')?
        .strip_suffix('}')?
        .trim_start();
    let rest = inner.strip_prefix('|')?;
    let end = rest.find('|')?;
    Some(format!("|{}|", &rest[..end]))
}

fn specialize_closure(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    orig_source: &str,
    captured: &EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> String {
    let blk = ctx.prog.working_set.get_block(bid).clone();
    let mut closure_scope = captured.clone();
    let prev_open_return = state.open_return;
    let outside = state.enter_block();
    // A closure has an input of its own.
    state.declare(&closure_scope, "in");
    closure_scope.set(
        Some(nu_protocol::IN_VARIABLE_ID),
        AbsVal::Unknown(Some("$in".into())),
    );
    for p in blk
        .signature
        .required_positional
        .iter()
        .chain(blk.signature.optional_positional.iter())
        .chain(blk.signature.rest_positional.iter())
    {
        bind_residual(p.var_id, &p.name, &mut closure_scope, state);
    }
    for (_, pat) in &blk.parameter_patterns {
        bind_residual_pattern(ctx, pat, &mut closure_scope, state);
    }
    let (body_txt, _) = eval_block_id_to_text(
        ctx,
        bid,
        &mut closure_scope,
        Some(&AbsVal::Unknown(Some("$in".into()))),
        guard,
        state,
    );
    state.names = outside;
    state.open_return = prev_open_return;
    if let Some(header) = extract_closure_param_header(orig_source) {
        format!("{{ {header} {body_txt} }}")
    } else {
        format!("{{ {body_txt} }}")
    }
}

fn eval_block_id_to_text(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    scope: &mut EnvScope,
    pipe_in: Option<&AbsVal>,
    guard: Option<&str>,
    state: &mut PevalState,
) -> (String, ControlFlow) {
    let blk = ctx.prog.working_set.get_block(bid).clone();
    let prev_flow = std::mem::replace(&mut state.flow, ControlFlow::Next);
    let prev_may_exit = state.may_exit_guard.take();
    let start = state.statements.len();
    let outside = state.enter_block();
    let (val, val_emitted) = eval_block_ref(ctx, &blk, scope, pipe_in, guard, state, false, true);
    state.may_exit_guard = prev_may_exit;
    let body_flow = std::mem::replace(&mut state.flow, prev_flow);
    let mut stmts = state.split_block(start, outside);
    append_block_tail(&mut stmts, val, val_emitted, &body_flow, state);
    let text = if stmts.is_empty() {
        "null".to_string()
    } else {
        stmts.join("; ")
    };
    (text, body_flow)
}

fn eval_expr_to_block_text(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> (String, ControlFlow) {
    match &expr.expr {
        Expr::Keyword(kw) => eval_expr_to_block_text(ctx, &kw.expr, scope, guard, state),
        Expr::Block(bid) | Expr::Subexpression(bid) => {
            eval_block_id_to_text(ctx, *bid, scope, None, guard, state)
        }
        _ => {
            let prev_flow = std::mem::replace(&mut state.flow, ControlFlow::Next);
            let start = state.statements.len();
            let outside = state.enter_block();
            let val = eval_expr(ctx, expr, None, scope, guard, state, false);
            let body_flow = std::mem::replace(&mut state.flow, prev_flow);
            let mut stmts = state.split_block(start, outside);
            append_block_tail(&mut stmts, val, false, &body_flow, state);
            let text = if stmts.is_empty() {
                "null".to_string()
            } else {
                stmts.join("; ")
            };
            (text, body_flow)
        }
    }
}

fn append_block_tail(
    stmts: &mut Vec<String>,
    val: AbsVal,
    val_emitted: bool,
    flow: &ControlFlow,
    state: &mut PevalState,
) {
    match flow {
        ControlFlow::Return(rv) => {
            if rv.as_known().is_some_and(Value::is_nothing) {
                stmts.push("return".into());
            } else {
                stmts.push(format!("return ({})", rv.to_nu_expr()));
            }
        }
        ControlFlow::ReturnStmt { stmt, .. } => {
            if stmts.last().map(String::as_str) != Some(stmt.as_str()) {
                stmts.push(stmt.clone());
            }
        }
        ControlFlow::Break => {
            state.unresolved_loop_jump = true;
            stmts.push("break".into());
        }
        ControlFlow::Continue => {
            state.unresolved_loop_jump = true;
            stmts.push("continue".into());
        }
        ControlFlow::Diverge(src) => {
            if stmts.last().map(String::as_str) != Some(src.as_str()) {
                stmts.push(src.clone());
            }
        }
        ControlFlow::Next => {
            if !val_emitted && (stmts.is_empty() || !val.as_known().is_some_and(Value::is_nothing))
            {
                stmts.push(val.to_nu_expr());
            }
        }
    }
}

fn eval_if(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let mut args = call.positional_iter();
    let Some(cond_e) = args.next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let then = args.next();
    let otherwise = args.next();
    let cond = eval_expr(ctx, cond_e, None, scope, guard, state, false);
    if !state.flow.is_next() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }
    if let Some(b) = cond.as_bool() {
        state.pruned_branches += 1;
        return (if b { then } else { otherwise })
            .map(|branch| eval_expr(ctx, branch, None, scope, guard, state, emit_stmt))
            .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
    }

    let Some(then) = then else {
        return AbsVal::Unknown(None);
    };
    let mut branch_exprs = vec![then];
    if let Some(o) = otherwise {
        branch_exprs.push(o);
    }
    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &branch_exprs, scope, state);

    let cond_str = cond.to_nu_expr();
    let then_guard = join_guard(guard, &cond_str);
    let mut then_scope = scope.clone();
    let (yes, then_flow) =
        eval_expr_to_block_text(ctx, then, &mut then_scope, Some(&then_guard), state);

    let mut source = format!("if ({cond_str}) {{ {yes} }}");
    let else_flow = if let Some(otherwise) = otherwise {
        let else_guard = join_guard(guard, &format!("not ({cond_str})"));
        let mut else_scope = scope.clone();
        let (no, ef) =
            eval_expr_to_block_text(ctx, otherwise, &mut else_scope, Some(&else_guard), state);
        scope.invalidate_env_from_branch(&else_scope);
        source.push_str(&format!(" else {{ {no} }}"));
        ef
    } else {
        ControlFlow::Next
    };
    scope.invalidate_env_from_branch(&then_scope);

    if !then_flow.is_next() && !else_flow.is_next() {
        // Both branches unconditionally exit (return/break/continue/diverge):
        // preserve function-local `return` semantics separately from hard divergence.
        state.flow = combine_branch_flows(&[&then_flow, &else_flow], source.clone());
    } else {
        state.note_return(&then_flow);
        state.note_return(&else_flow);
        if !then_flow.is_next() || !else_flow.is_next() {
            let exit_guard = if !then_flow.is_next() {
                format!("not ({cond_str})")
            } else {
                cond_str
            };
            state.may_exit_guard = Some(join_guard(state.may_exit_guard.as_deref(), &exit_guard));
        }
        if emit_stmt {
            state.emit(source.clone());
        }
    }

    AbsVal::Unknown(Some(source))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchOutcome {
    Matched,
    NoMatch,
    Unknown,
}

fn eval_match(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(scrut_e) = call.positional_iter().next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let Some(arms_e) = call.positional_iter().nth(1) else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let Expr::MatchBlock(arms) = &arms_e.expr else {
        return AbsVal::Unknown(None);
    };

    let scrut_val = eval_expr(ctx, scrut_e, None, scope, guard, state, false);
    if !state.flow.is_next() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }

    let mut remaining_start = 0usize;
    if let Some(k) = scrut_val.as_known() {
        let mut hit_unknown = false;
        for (idx, arm) in arms.iter().enumerate() {
            let mut bound = scope.clone();
            match eval_match_arm(ctx, arm, k, &mut bound, guard, state) {
                MatchOutcome::Matched => {
                    state.pruned_branches += arms.len().saturating_sub(1);
                    let res = eval_expr(ctx, &arm.body, None, &mut bound, guard, state, emit_stmt);
                    // Propagate any mutations to existing outer `mut` vars and `$env` back to `scope`.
                    for (vid, info) in &bound.mut_vars {
                        if scope.mut_vars.contains_key(vid) {
                            scope.mut_vars.insert(*vid, info.clone());
                            if let Some(v) = bound.by_id.get(vid) {
                                scope.by_id.insert(*vid, v.clone());
                                let made = bound.made_at.get(vid).copied().unwrap_or_default();
                                scope.made_at.insert(*vid, made);
                            }
                        }
                    }
                    scope.env_overrides = bound.env_overrides;
                    scope.env_all_invalidated = bound.env_all_invalidated;
                    return res;
                }
                MatchOutcome::NoMatch => {
                    state.pruned_branches += 1;
                }
                MatchOutcome::Unknown => {
                    remaining_start = idx;
                    hit_unknown = true;
                    break;
                }
            }
        }
        if !hit_unknown {
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
    }

    // Sound widening: scrutinee or pattern guard unknown -> visit every remaining arm under `may` guard
    // and emit a proper residual `match (<scrut>) { ... }` wrapper.
    let remaining_arms = &arms[remaining_start..];
    let arm_exprs: Vec<&Expression> = remaining_arms
        .iter()
        .flat_map(|arm| arm.guard.as_deref().into_iter().chain([&arm.body]))
        .collect();
    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &arm_exprs, scope, state);

    let mut arm_strings = Vec::with_capacity(remaining_arms.len());
    let mut arm_flows: Vec<ControlFlow> = Vec::with_capacity(remaining_arms.len());
    let mut all_exited = !remaining_arms.is_empty();
    let mut any_exited = false;
    let mut has_unconditional_catchall = false;
    let mut branch_scopes: Vec<EnvScope> = Vec::with_capacity(remaining_arms.len());
    for arm in remaining_arms {
        if arm.is_wildcard() {
            has_unconditional_catchall = true;
        }
        let pat_src = ctx.prog.span_text(arm.pattern.span);
        let arm_guard = join_guard(guard, &format!("match {pat_src}"));
        let mut arm_scope = scope.clone();
        let outside = state.enter_block();
        bind_residual_pattern(ctx, &arm.pattern, &mut arm_scope, state);
        let pat_header = if let Some(g) = &arm.guard {
            let g_val = eval_expr(ctx, g, None, &mut arm_scope, Some(&arm_guard), state, false);
            format!("{pat_src} if ({})", g_val.to_nu_expr())
        } else {
            pat_src
        };
        let (body_txt, arm_flow) =
            eval_expr_to_block_text(ctx, &arm.body, &mut arm_scope, Some(&arm_guard), state);
        state.names = outside;
        if arm_flow.is_next() {
            all_exited = false;
        } else {
            any_exited = true;
        }
        arm_flows.push(arm_flow);
        branch_scopes.push(arm_scope);
        arm_strings.push(format!("{pat_header} => {{ {body_txt} }}"));
    }
    for arm_scope in &branch_scopes {
        scope.invalidate_env_from_branch(arm_scope);
    }

    let scrut_str = scrut_val.to_nu_expr();
    let residual = format!("match ({scrut_str}) {{ {} }}", arm_strings.join(", "));
    if has_unconditional_catchall && all_exited {
        let refs: Vec<&ControlFlow> = arm_flows.iter().collect();
        state.flow = combine_branch_flows(&refs, residual.clone());
    } else {
        for flow in &arm_flows {
            state.note_return(flow);
        }
        if any_exited {
            state.may_exit_guard = Some(join_guard(
                state.may_exit_guard.as_deref(),
                &format!("after match {scrut_str}"),
            ));
        }
        if emit_stmt {
            state.emit(residual.clone());
        }
    }
    AbsVal::Unknown(Some(residual))
}

/// Take `arm` for `val`: bind its pattern's variables in `scope`, then test its guard.
fn eval_match_arm(
    ctx: &mut PevalCtx<'_>,
    arm: &MatchArm,
    val: &Value,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> MatchOutcome {
    let mut bound = scope.clone();
    if !bind_known_pattern(ctx, &arm.pattern, val, &mut bound) {
        return MatchOutcome::NoMatch;
    }
    if let Some(guard_expr) = &arm.guard {
        let calls_before = state.calls.len();
        let g_val = eval_expr(ctx, guard_expr, None, &mut bound, guard, state, false);
        if state.calls.len() > calls_before || !state.flow.is_next() {
            return MatchOutcome::Unknown;
        }
        match g_val.as_bool() {
            Some(true) => {}
            Some(false) => return MatchOutcome::NoMatch,
            None => return MatchOutcome::Unknown,
        }
    }
    *scope = bound;
    MatchOutcome::Matched
}

/// The name `vid` is declared by, without its `$`.
fn declared_name(ctx: &PevalCtx<'_>, vid: VarId) -> String {
    let span = ctx.prog.working_set.get_variable(vid).declaration_span;
    ctx.prog
        .span_text(span)
        .trim()
        .trim_start_matches('$')
        .to_string()
}

/// Bind the variables of `pat` in `scope` from `val`.
/// Returns `false`, binding nothing, when `val` doesn't fit.
fn bind_known_pattern(
    ctx: &PevalCtx<'_>,
    pat: &MatchPattern,
    val: &Value,
    scope: &mut EnvScope,
) -> bool {
    let mut matches = Vec::new();
    if !pat.match_value(val, &mut matches) {
        return false;
    }
    for (vid, val) in matches {
        scope.set_named(
            Some(vid),
            Some(&declared_name(ctx, vid)),
            AbsVal::Known(val),
        );
    }
    true
}

/// Bind the variables of `pat` in `scope` to themselves, for a residual that keeps the pattern.
fn bind_residual_pattern(
    ctx: &PevalCtx<'_>,
    pat: &MatchPattern,
    scope: &mut EnvScope,
    state: &mut PevalState,
) {
    for vid in pat.variables() {
        bind_residual(Some(vid), &declared_name(ctx, vid), scope, state);
    }
}

/// Bind a variable that the residual declares too.
fn bind_residual(id: Option<VarId>, name: &str, scope: &mut EnvScope, state: &mut PevalState) {
    if !name.is_empty() {
        state.declare(scope, name);
        let value = AbsVal::Unknown(Some(format!("${name}")));
        scope.set_named(id, Some(name), value);
    }
}

/// Bind `pat` from `val`, keeping `<keyword> <pattern> = <val>` in the residual unless `val` is known to fit.
fn eval_destructuring(
    ctx: &PevalCtx<'_>,
    keyword: &str,
    pat: &MatchPattern,
    val: &AbsVal,
    scope: &mut EnvScope,
    state: &mut PevalState,
) {
    let folded = val
        .as_known()
        .is_some_and(|v| bind_known_pattern(ctx, pat, v, scope));
    if !folded {
        let source = ctx.prog.span_text(pat.span);
        if matches!(val, AbsVal::Unknown(None)) {
            state.push_unsupported(format!(
                "binding `{source}` depends on a runtime value that could not be preserved in the residual"
            ));
        }
        state.statements.push(format!(
            "{keyword} {source} = {}",
            format_binding_rhs(&val.to_nu_expr())
        ));
        bind_residual_pattern(ctx, pat, scope, state);
    }
    if keyword == "mut" {
        for vid in pat.variables() {
            let name = declared_name(ctx, vid);
            scope.mut_vars.insert(
                vid,
                MutVarInfo {
                    name,
                    materialized: !folded,
                },
            );
        }
    }
}

/// The pipeline that gets the input of a block whose `$in` is bound to `in_var`: the first that reads it, as Nushell compiles it since 0.118.
/// The ones before it get none.
fn input_pipeline(working_set: &StateWorkingSet<'_>, in_var: VarId, block: &Block) -> usize {
    let reads = |expr: &Expression| match expr.expr {
        Expr::Var(vid) if vid == in_var => std::ops::ControlFlow::Break(Some(())),
        _ => std::ops::ControlFlow::Continue(()),
    };
    block
        .pipelines
        .iter()
        .position(|pipeline| {
            pipeline.elements.iter().any(|elem| {
                elem.expr.find_map(working_set, &reads).is_some()
                    || elem
                        .redirection
                        .as_ref()
                        .is_some_and(|r| r.find_map(working_set, &reads).is_some())
            })
        })
        .unwrap_or(0)
}

/// Whether the last command in a block is one that never gives a value, such as `print`.
fn ends_without_output(ctx: &PevalCtx<'_>, body: &Expression) -> bool {
    let Expr::Block(id) = &body.expr else {
        return false;
    };
    let block = ctx.prog.working_set.get_block(*id);
    let last = block.pipelines.last().and_then(|p| p.elements.last());
    last.is_some_and(|element| match &element.expr.expr {
        Expr::Call(call) => {
            let decl = ctx.prog.working_set.get_decl(call.decl_id);
            let types = decl.signature().input_output_types;
            !types.is_empty()
                && types
                    .iter()
                    .all(|(_, output)| *output == nu_protocol::Type::Nothing)
        }
        _ => false,
    })
}

fn eval_for(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(var_e) = call.positional_iter().next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let Some(iter_e) = call.positional_iter().nth(1) else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let Some(body_e) = call.positional_iter().nth(2) else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let pattern = match &var_e.expr {
        Expr::Pattern(pat) => Some(pat.as_ref()),
        _ => None,
    };
    let (vid, vname) = match pattern {
        Some(pat) => (None, Some(ctx.prog.span_text(pat.span))),
        None => var_decl_info(ctx, var_e),
    };
    let iter_val = eval_expr(ctx, iter_e, None, scope, guard, state, false);
    if !state.flow.is_next() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }

    let unroll_items: Option<Vec<Value>> = match iter_val.as_known() {
        Some(Value::List { vals, .. }) if vals.len() <= 16 => Some(vals.to_vec()),
        Some(Value::Range { val: range, .. }) if range.is_bounded() => {
            let items: Vec<Value> = range
                .into_range_iter(Span::unknown(), Signals::empty())
                .take(17)
                .collect();
            (items.len() <= 16).then_some(items)
        }
        _ => None,
    };

    if let Some(items) = unroll_items {
        let mut unroll_scope = scope.clone();
        let mut unroll_state = state.clone();
        let prev_loop_jump = unroll_state.unresolved_loop_jump;
        unroll_state.unresolved_loop_jump = false;
        let saved_loop_vars: Vec<(VarId, Option<AbsVal>)> = pattern
            .map_or_else(|| vid.into_iter().collect(), MatchPattern::variables)
            .into_iter()
            .map(|id| (id, unroll_scope.by_id.get(&id).cloned()))
            .collect();
        let mut bailed = false;
        for item in items {
            if let Some(pat) = pattern {
                // An item that doesn't fit raises, so the loop stays in the residual.
                if !bind_known_pattern(ctx, pat, &item, &mut unroll_scope) {
                    bailed = true;
                    break;
                }
            } else {
                unroll_scope.set_named(vid, vname.as_deref(), AbsVal::Known(item));
            }
            unroll_state.names.read = state.names.read.clone();
            let last = eval_expr(
                ctx,
                body_e,
                None,
                &mut unroll_scope,
                guard,
                &mut unroll_state,
                emit_stmt,
            );
            if unroll_state.unresolved_loop_jump {
                bailed = true;
                break;
            }
            // The last statement of the body is only a value here, and may still print something.
            if let AbsVal::Unknown(Some(text)) = last
                && unroll_state.flow.is_next()
                && !unroll_state.is_emitted()
            {
                if !emit_stmt {
                    bailed = true;
                    break;
                }
                // A loop has no output, but the last statement of a script does.
                unroll_state
                    .statements
                    .push(if ends_without_output(ctx, body_e) {
                        text
                    } else {
                        format!("{text} | ignore")
                    });
            }
            match &unroll_state.flow {
                ControlFlow::Next => {}
                ControlFlow::Continue => {
                    unroll_state.flow = ControlFlow::Next;
                }
                ControlFlow::Break => {
                    unroll_state.flow = ControlFlow::Next;
                    break;
                }
                ControlFlow::Return(_)
                | ControlFlow::ReturnStmt { .. }
                | ControlFlow::Diverge(_) => {
                    break;
                }
            }
        }
        if !bailed {
            for (id, saved) in saved_loop_vars {
                if let Some(prev) = saved {
                    unroll_scope.by_id.insert(id, prev);
                } else {
                    unroll_scope.by_id.remove(&id);
                }
            }
            unroll_state.unresolved_loop_jump = prev_loop_jump;
            *scope = unroll_scope;
            *state = unroll_state;
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
    }

    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &[body_e], scope, state);
    let vn = vname.as_deref().unwrap_or("_");
    let iter_str = iter_val.to_nu_expr();
    let loop_guard = join_guard(guard, &format!("for {iter_str}"));
    let mut loop_scope = scope.clone();
    let outside = state.enter_block();
    if let Some(pat) = pattern {
        bind_residual_pattern(ctx, pat, &mut loop_scope, state);
    } else {
        bind_residual(vid, vn, &mut loop_scope, state);
    }
    let prev_loop_jump = state.unresolved_loop_jump;
    let (body_txt, flow) =
        eval_expr_to_block_text(ctx, body_e, &mut loop_scope, Some(&loop_guard), state);
    state.note_return(&flow);
    state.unresolved_loop_jump = prev_loop_jump;
    scope.invalidate_env_from_branch(&loop_scope);
    state.names = outside;
    let residual = format!("for {vn} in ({iter_str}) {{ {body_txt} }}");
    if emit_stmt {
        state.emit(residual.clone());
    }
    AbsVal::Unknown(Some(residual))
}

fn eval_while(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(cond_e) = call.positional_iter().next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let Some(body_e) = call.positional_iter().nth(1) else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &[cond_e, body_e], scope, state);
    let cond = eval_expr(ctx, cond_e, None, scope, guard, state, false);
    if !state.flow.is_next() {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }
    if cond.as_bool() == Some(false) {
        state.pruned_branches += 1;
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }
    let cond_str = cond.to_nu_expr();
    let loop_guard = join_guard(guard, &format!("while {cond_str}"));
    let mut loop_scope = scope.clone();
    let prev_loop_jump = state.unresolved_loop_jump;
    let (body_txt, flow) =
        eval_expr_to_block_text(ctx, body_e, &mut loop_scope, Some(&loop_guard), state);
    state.note_return(&flow);
    state.unresolved_loop_jump = prev_loop_jump;
    scope.invalidate_env_from_branch(&loop_scope);
    let residual = format!("while ({cond_str}) {{ {body_txt} }}");
    if emit_stmt {
        state.emit(residual.clone());
    }
    AbsVal::Unknown(Some(residual))
}

fn eval_loop(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(body_e) = call.positional_iter().next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &[body_e], scope, state);
    let loop_guard = join_guard(guard, "loop");
    let mut loop_scope = scope.clone();
    let prev_loop_jump = state.unresolved_loop_jump;
    let (body_txt, flow) =
        eval_expr_to_block_text(ctx, body_e, &mut loop_scope, Some(&loop_guard), state);
    state.note_return(&flow);
    state.unresolved_loop_jump = prev_loop_jump;
    scope.invalidate_env_from_branch(&loop_scope);
    let residual = format!("loop {{ {body_txt} }}");
    if emit_stmt {
        state.emit(residual.clone());
    }
    AbsVal::Unknown(Some(residual))
}

fn eval_try(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(body_e) = call.positional_iter().next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let catch_e = call.positional_iter().nth(1);
    let mut exprs = vec![body_e];
    if let Some(c) = catch_e {
        exprs.push(c);
    }
    materialize_mutated_vars_in_exprs(&ctx.prog.working_set, &exprs, scope, state);

    let try_guard = join_guard(guard, "try");
    let mut try_scope = scope.clone();
    let (try_txt, try_flow) =
        eval_expr_to_block_text(ctx, body_e, &mut try_scope, Some(&try_guard), state);

    let mut source = format!("try {{ {try_txt} }}");
    let catch_flow = if let Some(catch_e) = catch_e {
        let catch_guard = join_guard(guard, "catch");
        let mut catch_scope = scope.clone();
        let unwrapped = match &catch_e.expr {
            Expr::Keyword(kw) => &kw.expr,
            _ => catch_e,
        };
        let (catch_txt, cf) = if let Expr::Closure(bid) = unwrapped.expr {
            let orig = ctx.prog.span_text(unwrapped.span);
            let outside = state.enter_block();
            let blk = ctx.prog.working_set.get_block(bid).clone();
            for p in blk
                .signature
                .required_positional
                .iter()
                .chain(blk.signature.optional_positional.iter())
            {
                bind_residual(p.var_id, &p.name, &mut catch_scope, state);
            }
            for (_, pat) in &blk.parameter_patterns {
                bind_residual_pattern(ctx, pat, &mut catch_scope, state);
            }
            let (txt, cf) =
                eval_block_id_to_text(ctx, bid, &mut catch_scope, None, Some(&catch_guard), state);
            state.names = outside;
            let wrapped = if let Some(header) = extract_closure_param_header(&orig) {
                format!("{{ {header} {txt} }}")
            } else {
                format!("{{ {txt} }}")
            };
            (wrapped, cf)
        } else {
            let (txt, cf) = eval_expr_to_block_text(
                ctx,
                unwrapped,
                &mut catch_scope,
                Some(&catch_guard),
                state,
            );
            (format!("{{ {txt} }}"), cf)
        };
        source.push_str(&format!(" catch {catch_txt}"));
        scope.invalidate_env_from_branch(&catch_scope);
        cf
    } else {
        ControlFlow::Next
    };
    scope.invalidate_env_from_branch(&try_scope);

    // Only `return`/`break`/`continue` escape `try`; `Diverge` is caught by `try` unless catch also diverges.
    let try_escapes = matches!(
        try_flow,
        ControlFlow::Return(_)
            | ControlFlow::ReturnStmt { .. }
            | ControlFlow::Break
            | ControlFlow::Continue
    );
    if try_escapes && !catch_flow.is_next() {
        state.flow = combine_branch_flows(&[&try_flow, &catch_flow], source.clone());
    } else {
        state.note_return(&try_flow);
        state.note_return(&catch_flow);
        if try_escapes || !catch_flow.is_next() {
            state.may_exit_guard = Some(join_guard(state.may_exit_guard.as_deref(), "try"));
        }
        if emit_stmt {
            state.emit(source.clone());
        }
    }

    AbsVal::Unknown(Some(source))
}

fn is_foldable_pure_builtin(name: &str) -> bool {
    matches!(
        name,
        "echo"
            | "describe"
            | "format pattern"
            | "format number"
            | "format bits"
            | "path join"
            | "path dirname"
            | "path basename"
            | "path parse"
            | "path split"
            | "path relative-to"
            | "str trim"
            | "str downcase"
            | "str upcase"
            | "str lowercase"
            | "str uppercase"
            | "str capitalize"
            | "str camel-case"
            | "str kebab-case"
            | "str pascal-case"
            | "str snake-case"
            | "str screaming-snake-case"
            | "str title-case"
            | "str length"
            | "str starts-with"
            | "str ends-with"
            | "str contains"
            | "str index-of"
            | "str join"
            | "str replace"
            | "str reverse"
            | "str substring"
            | "str distance"
            | "str escape-regex"
            | "split row"
            | "split chars"
            | "split words"
            | "split column"
            | "split list"
            | "lines"
            | "parse"
            | "encode base64"
            | "decode base64"
            | "encode hex"
            | "decode hex"
            | "url encode"
            | "url decode"
            | "url parse"
            | "url join"
            | "url build-query"
            | "url split-query"
            | "to json"
            | "from json"
            | "to nuon"
            | "from nuon"
            | "to toml"
            | "from toml"
            | "to yaml"
            | "from yaml"
            | "to csv"
            | "from csv"
            | "into int"
            | "into float"
            | "into bool"
            | "into string"
            | "into binary"
            | "into record"
            | "into cell-path"
            | "default"
            | "length"
            | "is-empty"
            | "is-not-empty"
            | "first"
            | "last"
            | "get"
            | "select"
            | "reject"
            | "insert"
            | "upsert"
            | "update"
            | "merge"
            | "merge deep"
            | "append"
            | "prepend"
            | "flatten"
            | "uniq"
            | "sort"
            | "reverse"
            | "skip"
            | "take"
            | "drop"
            | "drop nth"
            | "drop column"
            | "slice"
            | "compact"
            | "columns"
            | "values"
            | "enumerate"
            | "rename"
            | "move"
            | "wrap"
            | "zip"
            | "transpose"
            | "headers"
            | "chunks"
            | "window"
            | "union"
            | "intersect"
            | "difference"
            | "fill"
            | "math abs"
            | "math arccos"
            | "math arccosh"
            | "math arcsin"
            | "math arcsinh"
            | "math arctan"
            | "math arctanh"
            | "math avg"
            | "math cbrt"
            | "math ceil"
            | "math cos"
            | "math cosh"
            | "math exp"
            | "math floor"
            | "math ln"
            | "math log"
            | "math max"
            | "math median"
            | "math min"
            | "math mode"
            | "math product"
            | "math round"
            | "math sin"
            | "math sinh"
            | "math sqrt"
            | "math stddev"
            | "math sum"
            | "math tan"
            | "math tanh"
            | "math variance"
            | "hash md5"
            | "hash sha256"
            | "hash sha512"
            | "bits and"
            | "bits not"
            | "bits or"
            | "bits rol"
            | "bits ror"
            | "bits shl"
            | "bits shr"
            | "bits xor"
            | "bytes length"
            | "bytes reverse"
    )
}

fn try_fold_builtin(
    name: &str,
    pipe_in: Option<&AbsVal>,
    pos_args: &[CallPosArg],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
) -> Option<Value> {
    use nu_protocol::engine::Stack;
    use nu_protocol::{PipelineData, ir};

    if !is_foldable_pure_builtin(name) {
        return None;
    }
    if pos_args.iter().any(CallPosArg::is_spread) {
        return None;
    }
    let span = Span::unknown();
    let input = match pipe_in {
        Some(val) => Some(val.as_known()?),
        None => None,
    };

    let engine = &*crate::check::ENGINE;
    let decl_id = engine.find_decl(name.as_bytes(), &[])?;
    let cmd = engine.get_decl(decl_id);
    let sig = cmd.signature();

    let mut stack = Stack::new();
    let mut builder = ir::Call::build(decl_id, span);
    for arg in pos_args {
        let val = arg.val().as_known()?.clone();
        builder.add_positional(&mut stack, span, val);
    }
    for (flag_key, val_opt) in named_vals {
        let (long, short) = sig
            .named
            .iter()
            .find(|f| f.long == *flag_key || f.short.is_some_and(|s| s.to_string() == *flag_key))
            .map(|f| {
                (
                    f.long.as_str(),
                    f.short.map(|c| c.to_string()).unwrap_or_default(),
                )
            })
            .unwrap_or((flag_key.as_str(), String::new()));
        match val_opt {
            None => {
                builder.add_flag(&mut stack, long, &short, span);
            }
            Some(v) => {
                let val = v.as_known()?.clone();
                builder.add_named(&mut stack, long, &short, span, val);
            }
        }
    }

    let data = input.map_or_else(PipelineData::empty, |v| {
        PipelineData::value(v.clone(), None)
    });
    let out = cmd.run(engine, &mut stack, &builder.finish(), data).ok()?;
    let val = out.into_value(span).ok()?.unwrap_error().ok()?;
    if matches!(
        &val,
        Value::Float { val: f, .. } if !f.is_finite()
    ) || matches!(
        &val,
        Value::Error { .. } | Value::Closure { .. } | Value::Custom { .. }
    ) {
        return None;
    }
    try_nu_value_expr(&val).ok()?;
    Some(val)
}

fn is_atomic_nu_arg(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Check outer matched delimiters: (...), [...], {...}, "...", '...'
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'(' && last == b')')
            || (first == b'[' && last == b']')
            || (first == b'{' && last == b'}')
        {
            let mut depth = 0i32;
            let mut in_dq = false;
            let mut in_sq = false;
            let mut esc = false;
            let mut matched_at_end = true;
            for (i, &b) in bytes.iter().enumerate() {
                if esc {
                    esc = false;
                    continue;
                }
                if in_dq {
                    if b == b'\\' {
                        esc = true;
                    } else if b == b'"' {
                        in_dq = false;
                    }
                    continue;
                }
                if in_sq {
                    if b == b'\'' {
                        in_sq = false;
                    }
                    continue;
                }
                match b {
                    b'"' => in_dq = true,
                    b'\'' => in_sq = true,
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 && i + 1 < bytes.len() {
                            matched_at_end = false;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if matched_at_end && depth == 0 {
                return true;
            }
        }
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            // Ensure no unescaped closing quote before the final byte.
            let mut esc = false;
            let mut closed_early = false;
            for &b in &bytes[1..bytes.len() - 1] {
                if esc {
                    esc = false;
                    continue;
                }
                if first == b'"' && b == b'\\' {
                    esc = true;
                    continue;
                }
                if b == first {
                    closed_early = true;
                    break;
                }
            }
            if !closed_early {
                return true;
            }
        }
    }
    // Simple bare token / variable / cell-path with no whitespace or pipeline/statement delimiters.
    !trimmed.chars().any(|c| {
        c.is_whitespace() || matches!(c, '|' | ';' | '(' | ')' | '{' | '}' | '[' | ']' | '<' | '>')
    })
}

fn format_call_arg(v: &AbsVal) -> String {
    match v {
        AbsVal::Known(_) | AbsVal::Closure { .. } | AbsVal::RowCondition(_) | AbsVal::UnboundIn => {
            v.to_nu_expr()
        }
        AbsVal::Unknown(_) => {
            let s = v.to_nu_expr();
            if is_atomic_nu_arg(&s) {
                s
            } else {
                format!("({s})")
            }
        }
    }
}

fn format_spread_arg(v: &AbsVal) -> String {
    format!("...{}", format_call_arg(v))
}

fn format_named_flags(named_vals: &BTreeMap<String, Option<AbsVal>>) -> String {
    let mut parts = Vec::new();
    for (k, v_opt) in named_vals {
        let flag = if k.len() == 1 {
            format!("-{k}")
        } else {
            format!("--{k}")
        };
        match v_opt {
            None => parts.push(flag),
            Some(v) => parts.push(format!("{flag}={}", format_call_arg(v))),
        }
    }
    parts.join(" ")
}

fn format_builtin_call(
    name: &str,
    pos_args: &[CallPosArg],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
) -> String {
    let mut parts = vec![name.to_string()];
    let flags = format_named_flags(named_vals);
    if !flags.is_empty() {
        parts.push(flags);
    }
    for arg in pos_args {
        match arg {
            CallPosArg::Regular(v) => parts.push(format_call_arg(v)),
            CallPosArg::Spread(v) => parts.push(format_spread_arg(v)),
        }
    }
    parts.join(" ")
}

fn var_decl_info(ctx: &PevalCtx<'_>, expr: &Expression) -> (Option<VarId>, Option<String>) {
    let raw = ctx.prog.span_text(expr.span);
    let clean = raw
        .split(':')
        .next()
        .unwrap_or(&raw)
        .trim()
        .trim_start_matches('$')
        .to_string();
    let vid = match expr.expr {
        Expr::VarDecl(id) | Expr::Var(id) => Some(id),
        _ => None,
    };
    (vid, (!clean.is_empty()).then_some(clean))
}

fn join_guard(outer: Option<&str>, inner: &str) -> String {
    match outer {
        Some(o) if !o.is_empty() => format!("{o} and {inner}"),
        _ => inner.to_string(),
    }
}

fn jval_to_plain_string(v: &JVal) -> String {
    match v {
        JVal::Null => String::new(),
        JVal::Bool(b) => b.to_string(),
        JVal::Number(n) => n.to_string(),
        JVal::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn format_ext_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".into();
    }
    let simple = arg.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '@' | '=' | '+' | '-')
    }) && !arg.starts_with('$');
    if simple {
        arg.to_string()
    } else {
        serde_json::to_string(arg).unwrap_or_else(|_| format!("\"{arg}\""))
    }
}

fn format_toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare {
        key.to_string()
    } else {
        serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""))
    }
}

fn format_toml_inline_table(entries: &BTreeMap<String, String>) -> String {
    let pairs: Vec<String> = entries
        .iter()
        .map(|(k, v)| {
            let val = serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""));
            format!("{}={val}", format_toml_key(k))
        })
        .collect();
    format!("{{{}}}", pairs.join(", "))
}

fn format_toml_string_array(items: &[String]) -> String {
    let vals: Vec<String> = items
        .iter()
        .map(|s| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")))
        .collect();
    format!("[{}]", vals.join(", "))
}

/// Assemble the canonical executable residual Nushell script, embedding `#MISE` provenance headers (`tools`, `env`, `sources`, `outputs`) directly above the residual statements so the executed artifact and cache invalidation key are one and the same.
fn assemble_residual_script(
    concrete_tools: &BTreeMap<String, String>,
    concrete_env: &BTreeMap<String, JVal>,
    concrete_reads: &[String],
    concrete_writes: &[String],
    statements: &[String],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !concrete_tools.is_empty() {
        lines.push(format!(
            "#MISE tools={}",
            format_toml_inline_table(concrete_tools)
        ));
    }
    let env_strings: BTreeMap<String, String> = concrete_env
        .iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), jval_to_plain_string(v)))
        .collect();
    if !env_strings.is_empty() {
        lines.push(format!(
            "#MISE env={}",
            format_toml_inline_table(&env_strings)
        ));
    }
    if !concrete_reads.is_empty() {
        lines.push(format!(
            "#MISE sources={}",
            format_toml_string_array(concrete_reads)
        ));
    }
    if !concrete_writes.is_empty() {
        lines.push(format!(
            "#MISE outputs={}",
            format_toml_string_array(concrete_writes)
        ));
    }
    lines.extend(statements.iter().cloned());
    lines.join("\n")
}

enum RunChildOutcome {
    Folded(Value),
    EmittedStatements,
    /// The script as one expression, where its value is used.
    Expression(String),
    Unfoldable,
}

#[allow(clippy::too_many_arguments)]
fn eval_run_child(
    ctx: &PevalCtx<'_>,
    child_path: &Path,
    child_src: &str,
    child_header_src: &str,
    child_usage: &Value,
    pipe_in: Option<&AbsVal>,
    caller_scope: &EnvScope,
    call_line: usize,
    guard: Option<&str>,
    emit_stmt: bool,
    state: &mut PevalState,
) -> RunChildOutcome {
    let child_engine = build_plan_engine(Some(child_path), ctx.nu_lib_dirs);
    let child_prog =
        parse_program_with_header(&child_engine, child_src, child_header_src, Some(child_path));
    let mut child_scope = EnvScope {
        env_overrides: caller_scope.env_overrides.clone(),
        env_all_invalidated: caller_scope.env_all_invalidated,
        ..EnvScope::default()
    };
    let mut child_state = PevalState::default();
    let mut child_ctx = PevalCtx {
        prog: &child_prog,
        usage: child_usage,
        mise: ctx.mise,
        pure_decls: &HashSet::new(),
        catalog: ctx.catalog,
        env_vars: ctx.env_vars,
        workspace_root: ctx.workspace_root,
        nu_lib_dirs: ctx.nu_lib_dirs,
        callee_sources: ctx.callee_sources,
        inlining: HashSet::new(),
        visited_files: ctx.visited_files.clone(),
    };
    if child_prog.depends_on_host {
        let name = child_path.file_name().unwrap_or_default();
        child_state.push_unsupported(format!(
            "`{}` does not parse, or what it imports depends on `$nu`, which a plan doesn't know",
            name.to_string_lossy()
        ));
    }
    let (child_last, child_emitted) = if let Some(main_id) = child_prog.entrypoint_decl {
        let sig = child_prog.working_set.get_decl(main_id).signature();
        if let [param] = sig.required_positional.as_slice() {
            child_scope.set_named(
                param.var_id,
                Some(&param.name),
                AbsVal::Known(child_usage.clone()),
            );
        } else {
            bind_signature_params(&child_prog, &sig, &serde_json::Map::new(), &mut child_scope);
        }
        if let Some(bid) = child_prog.working_set.get_decl(main_id).block_id() {
            child_ctx.inlining.insert(main_id);
            eval_def_body(
                &mut child_ctx,
                bid,
                true,
                &mut child_scope,
                pipe_in,
                guard,
                &mut child_state,
                emit_stmt,
            )
        } else {
            (AbsVal::Known(Value::nothing(Span::unknown())), false)
        }
    } else {
        let root_block = child_prog.root_block.clone();
        eval_block_ref(
            &mut child_ctx,
            &root_block,
            &mut child_scope,
            pipe_in,
            guard,
            &mut child_state,
            true,
            emit_stmt,
        )
    };
    let (child_val, child_emitted) = match std::mem::take(&mut child_state.flow) {
        ControlFlow::Return(rv) => (rv, false),
        ControlFlow::Next => (child_last, child_emitted),
        ControlFlow::ReturnStmt { stmt, .. } => {
            child_state.open_return = true;
            (AbsVal::Unknown(Some(stmt)), false)
        }
        ControlFlow::Diverge(stmt) => (AbsVal::Unknown(Some(stmt)), false),
        _ => (AbsVal::Unknown(None), true),
    };
    let child_had_calls = !child_state.calls.is_empty();
    let child_had_reqs = !child_state.missing_requirements.is_empty();
    let child_missing_mise = child_state.missing_mise.is_some();
    let child_reads_in = child_state.reads_top_level_in;
    let has_unsupported = !child_state.unsupported_reasons.is_empty();
    for mut call in child_state.calls {
        call.line = call_line;
        state.calls.push(call);
    }
    state.reads.extend(child_state.reads);
    state.writes.extend(child_state.writes);
    state.mise_tasks.extend(child_state.mise_tasks);
    for (k, v) in child_state.env_reads {
        state.env_reads.insert(k, v);
    }
    for mut req in child_state.missing_requirements {
        req.line = call_line;
        push_requirement(&mut state.missing_requirements, req);
    }
    if child_missing_mise {
        state.record_missing_mise(call_line);
    }
    if child_reads_in {
        state.record_top_level_in(call_line);
    }
    for r in child_state.unsupported_reasons {
        state.push_unsupported(r);
    }
    if !child_had_calls
        && !child_had_reqs
        && !has_unsupported
        && !child_missing_mise
        && !child_reads_in
        && child_state.statements.is_empty()
        && let AbsVal::Known(v) = child_val
    {
        return RunChildOutcome::Folded(v);
    }
    let ends_with_text = matches!(child_val, AbsVal::Unknown(Some(_)));
    let has_text = !child_state.statements.is_empty() || ends_with_text;
    let as_value = !emit_stmt && !child_had_calls && !child_had_reqs && !child_reads_in;
    if (emit_stmt || as_value) && !has_unsupported && has_text {
        let mut body = child_state.statements;
        // What the script ends with is its output.
        match &child_val {
            _ if child_emitted => {}
            AbsVal::Known(value) if value.is_nothing() && !child_state.open_return && emit_stmt => {
            }
            AbsVal::Known(_) | AbsVal::Unknown(Some(_)) => body.push(child_val.to_nu_expr()),
            _ => {}
        }
        if as_value {
            return RunChildOutcome::Expression(format!("do {{ {} }}", body.join("; ")));
        }
        let declared = &state.names.declared;
        let hides = child_state
            .names
            .declared
            .keys()
            .any(|name| declared.contains_key(name));
        if child_state.open_return || hides {
            state
                .statements
                .push(format!("do {{ {} }}", body.join("; ")));
            return RunChildOutcome::EmittedStatements;
        }
        state.statements.extend(body);
        for name in child_state.names.declared.keys() {
            state.declare(caller_scope, name);
        }
        return RunChildOutcome::EmittedStatements;
    }
    RunChildOutcome::Unfoldable
}

/// Verify the emitted canonical residual script parses cleanly in `nu_parser`.
fn verify_residual_parses(
    residual: &str,
    prog: &ParsedProgram<'_>,
    nu_lib_dirs: &[PathBuf],
    open_mise: bool,
) -> Result<(), String> {
    if residual.trim().is_empty() {
        return Ok(());
    }
    let engine = build_engine(prog.file.as_deref(), nu_lib_dirs);
    let mut working_set = StateWorkingSet::new(&engine);
    // An open program still needs its host. Check a closed residual in bare Nu.
    if open_mise {
        super::host_record(&mut working_set, "mise");
    }
    nu_parser::parse(&mut working_set, None, residual.as_bytes(), false);
    if let Some(first) = working_set.parse_errors.first() {
        Err(first.to_string())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AnalysisKind, EffectStatus, PlanInput, plan_script};
    use super::*;

    #[test]
    fn typed_bindings_survive_cell_paths_arithmetic_and_reassembly() {
        let usage = nuon::from_nuon(
            "{flags: {at: 2026-03-22T01:02:03.123456789-03:30, delay: 1ms, data: 0x[00 FF]}}",
            None,
        )
        .unwrap();
        let plan = plan_script(&PlanInput {
            source: "let f = $usage.flags\n{next: ($f.at + $f.delay), data: $f.data}".into(),
            invocation: Some(super::super::Invocation {
                usage: Some(usage),
                handler: None,
                input: None,
                requirements: vec![],
                pipeline: None,
            }),
            ..Default::default()
        });
        let script = &plan.partial_eval.residual_script;
        assert_eq!(plan.analysis.kind, AnalysisKind::Closed, "{script}");
        let value = nuon::from_nuon(script.trim(), None).unwrap();
        let r = value.as_record().unwrap();
        assert_eq!(
            r["next"].as_date().unwrap().to_rfc3339(),
            "2026-03-22T01:02:03.124456789-03:30"
        );
        assert_eq!(r["data"].as_binary().unwrap(), &[0, 255]);
    }

    #[test]
    fn external_arguments_preserve_values_nu_cannot_coerce() {
        let plan = plan_script(&PlanInput {
            source: "let delay = 12ms\n^echo $delay ...[$delay]".into(),
            ..Default::default()
        });
        let script = &plan.partial_eval.residual_script;
        assert!(
            script.contains("^echo (12000000ns) (12000000ns)"),
            "{script}"
        );
    }

    #[test]
    fn lexical_bindings_respect_nu_scope_and_pipeline_input() {
        let subject = "$usage.args.subject";
        for (src, expected) in [
            (subject, "sample"),
            ("# let usage stay visible\n$usage.args.subject", "sample"),
            ("let note = 'let usage'\n$usage.args.subject", "sample"),
            (
                "let usage = {args: {subject: 'local'}}\n$usage.args.subject",
                "local",
            ),
            (
                "def read [usage: string] { $usage }\nread 'parameter'",
                "parameter",
            ),
            ("def read [] { $usage.args.subject }\nread", "sample"),
            (
                "let before = $usage.args.subject\nlet usage = 'local'\n$before",
                "sample",
            ),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                args: serde_json::from_value(serde_json::json!({"args":{"subject":"sample"}}))
                    .unwrap(),
                ..Default::default()
            });
            assert_eq!(
                report.analysis.kind,
                AnalysisKind::Closed,
                "{src}: {:?}",
                report.diagnostics
            );
            assert_eq!(
                report.partial_eval.residual_script.trim(),
                format!("\"{expected}\""),
                "{src}"
            );
        }

        let report = plan_script(&PlanInput {
            source: r#"#NUSAGE nusage-input ("record<x: int>")"event" framing="json" required=#true
{subject: $usage.args.subject, x: $in.x}"#
                .into(),
            args: serde_json::from_value(serde_json::json!({"args":{"subject":"sample"}})).unwrap(),
            pipeline_input: PipelineInput::Present {
                value: serde_json::json!({"x": 42}),
            },
            ..Default::default()
        });
        assert_eq!(
            report.analysis.kind,
            AnalysisKind::Closed,
            "{:?}",
            report.diagnostics
        );
        let value = nuon::from_nuon(report.partial_eval.residual_script.trim(), None).unwrap();
        assert_eq!(
            value,
            super::jval_to_nu_value(&serde_json::json!({"subject": "sample", "x": 42}))
        );
    }

    #[test]
    fn open_composites_keep_only_the_unresolved_bindings() {
        for (src, expected) in [
            (
                "{subject: $usage.args.subject, task: $mise.task.name}",
                "007",
            ),
            (r#"[$mise.task.name {α: $usage.args.subject}]"#, "007"),
            ("{...$usage.args task: $mise.task.name}", "007"),
            (
                "({subject: $usage.args.subject, task: $mise.task.name}).task",
                "007",
            ),
            (
                "let r = {subject: $usage.args.subject, task: $mise.task.name}\n$r.task",
                "007",
            ),
            (r#"$"É ($usage.args.subject) ($mise.task.name)""#, "007"),
            (
                "let usage = {args: {subject: 'local'}}\n[$usage.args.subject $mise.task.name]",
                "local",
            ),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                args: serde_json::from_value(serde_json::json!({"subject": "007"})).unwrap(),
                ..Default::default()
            });
            let residual = &report.partial_eval.residual_script;
            assert_eq!(
                report.analysis.kind,
                AnalysisKind::Open,
                "{src}: {report:?}"
            );
            assert!(report.partial_eval.residual_parses, "{residual}");
            assert!(residual.contains("$mise.task.name"), "{residual}");
            assert!(!residual.contains("$usage"), "{residual}");
            assert!(residual.contains(expected), "{residual}");
        }
    }

    #[test]
    fn lexical_mise_requirement_tracks_the_binding() {
        for src in [
            "# $mise.task.name\n'local'",
            r#"'$mise.task.name'"#,
            "let mise = {task: {name: 'local'}}\n$mise.task.name",
            "def read [mise: string] { $mise }\nread 'local'",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                ..Default::default()
            });
            assert!(report.static_audit.requirements.is_empty(), "{src}");
            assert_eq!(report.analysis.kind, AnalysisKind::Closed, "{src}");
        }
        for (src, kind) in [
            ("$mise.task.name", AnalysisKind::Open),
            ("def read [] { $mise.task.name }\nread", AnalysisKind::Open),
            // Literal `do { ... }` evaluates cleanly in Phase B while keeping its `$mise` capture visible.
            ("do { $mise.task.name }", AnalysisKind::Open),
            // Dynamic `do $f` remains Unsupported while still exposing `$mise` requirements.
            ("do ($mise.fn)", AnalysisKind::Unsupported),
        ] {
            let report = plan_script(&PlanInput {
                source: format!("#!/usr/bin/env nus\n{src}"),
                capabilities: vec!["task-context".into()],
                ..Default::default()
            });
            assert!(
                report
                    .static_audit
                    .requirements
                    .iter()
                    .any(|r| r.capability == "task-context" && r.line == 2),
                "{src}"
            );
            assert_eq!(
                report.analysis.kind, kind,
                "{src}: {:?}",
                report.diagnostics
            );
            assert!(
                report
                    .analysis
                    .still_requires
                    .iter()
                    .any(|r| r.capability == "task-context")
            );
        }
    }

    #[test]
    fn phase_a_and_b_branch_pruning_and_const_folding() {
        let src = r#"
@const
def build-url [path: string] {
    $"https://api.example.com/v1/($path)"
}

def main [--live, --mode: string = "graph"] {
    if $live {
        http get (build-url "items") | save -f ($env.ARCH_OUT? | default "live.json")
    } else {
        match $mode {
            "graph" => { mergiraf merge base.toml left.toml right.toml -o merged.toml }
            _ => { ^jj log -r "@" }
        }
    }
}
"#;
        // Branch 1: --live=false, --mode="graph" -> prunes network & jj branches, refines mutate -> workspace!
        let mut args = serde_json::Map::new();
        args.insert("live".into(), JVal::Bool(false));
        args.insert("mode".into(), JVal::String("graph".into()));

        let mut tool_specs = BTreeMap::new();
        tool_specs.insert("mergiraf".into(), ("mergiraf".into(), "0.16.0".into()));
        tool_specs.insert("jj".into(), ("jujutsu".into(), "0.47.1".into()));

        let report = plan_script(&PlanInput {
            source: src.into(),
            args,
            declared_tools: vec!["mergiraf".into(), "jj".into()],
            tool_specs: tool_specs.clone(),
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        });

        // Static audit sees `save -f ($env.ARCH_OUT? | default "live.json")` with dynamic path -> mutate.
        assert_eq!(report.static_audit.verdict, "mutate");
        assert!(
            report
                .static_audit
                .tools
                .escaped
                .contains(&"jj".to_string())
        );
        assert_eq!(report.static_audit.const_functions.len(), 1);
        assert!(report.static_audit.const_functions[0].declared_const);
        assert!(report.static_audit.const_functions[0].inferred_pure);

        // `mergiraf merge ... -o merged.toml` writes merged.toml inside the workspace.
        assert_eq!(report.partial_eval.verdict, "workspace");
        assert_eq!(report.analysis.kind, AnalysisKind::Closed);
        assert_eq!(report.analysis.effect_status, EffectStatus::Effectful);
        assert!(!report.analysis.pure);
        assert!(report.partial_eval.pruned_branches >= 2);
        assert_eq!(
            report.partial_eval.concrete_reads,
            vec!["base.toml", "left.toml", "right.toml"]
        );
        assert_eq!(report.partial_eval.concrete_writes, vec!["merged.toml"]);
        // Only `mergiraf` is called in this branch (`jj` was pruned), and no `$env` was read.
        assert_eq!(
            report.partial_eval.concrete_tools,
            BTreeMap::from([("mergiraf".into(), "0.16.0".into())])
        );
        assert!(report.partial_eval.concrete_env.is_empty());
        assert_eq!(
            report.partial_eval.residual_script,
            "#MISE tools={mergiraf=\"0.16.0\"}\n#MISE sources=[\"base.toml\", \"left.toml\", \"right.toml\"]\n#MISE outputs=[\"merged.toml\"]\nmergiraf merge base.toml left.toml right.toml -o merged.toml"
        );
        assert!(
            report.partial_eval.residual_parses,
            "residual did not parse:\n{}",
            report.partial_eval.residual_script
        );

        // Branch 2: --live=true, env ARCH_OUT="live.json" -> folds @const build-url, captures ARCH_OUT in #MISE env!
        let mut args2 = serde_json::Map::new();
        args2.insert("live".into(), JVal::Bool(true));
        let mut vars2 = BTreeMap::new();
        vars2.insert("ARCH_OUT".into(), JVal::String("live.json".into()));

        let report2 = plan_script(&PlanInput {
            source: src.into(),
            args: args2,
            vars: vars2,
            declared_tools: vec!["mergiraf".into(), "jj".into()],
            tool_specs,
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        });

        assert_eq!(report2.partial_eval.verdict, "observe");
        assert_eq!(report2.analysis.kind, AnalysisKind::Closed);
        assert_eq!(report2.analysis.effect_status, EffectStatus::Effectful);
        assert!(!report2.analysis.pure);
        assert_eq!(report2.partial_eval.folded_const_calls, 1);
        assert!(report2.partial_eval.concrete_tools.is_empty());
        assert_eq!(
            report2.partial_eval.concrete_env,
            BTreeMap::from([("ARCH_OUT".into(), JVal::String("live.json".into()))])
        );
        assert_eq!(
            report2.partial_eval.residual_script,
            "#MISE env={ARCH_OUT=\"live.json\"}\n#MISE outputs=[\"live.json\"]\nhttp get \"https://api.example.com/v1/items\" | save --force \"live.json\""
        );
        assert!(report2.partial_eval.residual_parses);
    }

    #[test]
    fn residual_merges_explicit_mise_tools_and_env_with_inferred_calls() {
        let src = r#"#!/usr/bin/env nus
#MISE tools={jq="1.7.1"}
#MISE env={TZ="UTC"}

mergiraf merge a.toml b.toml c.toml -o ($env.OUT_PATH)
"#;
        let mut tool_specs = BTreeMap::new();
        tool_specs.insert("mergiraf".into(), ("mergiraf".into(), "0.16.0".into()));
        let mut vars = BTreeMap::new();
        vars.insert("OUT_PATH".into(), JVal::String("out.toml".into()));
        vars.insert("UNUSED_VAR".into(), JVal::String("ignored".into()));

        let report = plan_script(&PlanInput {
            source: src.into(),
            vars,
            declared_tools: vec!["mergiraf".into(), "jq".into()],
            tool_specs,
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        });

        assert_eq!(
            report.partial_eval.concrete_tools,
            BTreeMap::from([
                ("jq".into(), "1.7.1".into()),
                ("mergiraf".into(), "0.16.0".into()),
            ])
        );
        assert_eq!(
            report.partial_eval.concrete_env,
            BTreeMap::from([
                ("OUT_PATH".into(), JVal::String("out.toml".into())),
                ("TZ".into(), JVal::String("UTC".into())),
            ])
        );
        assert!(
            report
                .partial_eval
                .residual_script
                .contains("#MISE tools={jq=\"1.7.1\", mergiraf=\"0.16.0\"}")
        );
        assert!(
            report
                .partial_eval
                .residual_script
                .contains("#MISE env={OUT_PATH=\"out.toml\", TZ=\"UTC\"}")
        );
        assert!(report.partial_eval.residual_parses);

        // Round-trip `#MISE` header parsing on the emitted residual itself.
        let parsed = super::super::parse_mise_header(&report.partial_eval.residual_script);
        assert_eq!(parsed.tools, report.partial_eval.concrete_tools);
        assert_eq!(parsed.env.get("TZ").map(String::as_str), Some("UTC"));
        assert_eq!(
            parsed.env.get("OUT_PATH").map(String::as_str),
            Some("out.toml")
        );
    }

    #[test]
    fn sound_runtime_widening_and_loop_unrolling() {
        let src = r#"
def main [--items: list<string> = ["a.txt", "b.txt"]] {
    let target = (".cache" | path join "model.json")
    if ($target | path exists) {
        ^jj status
    }
    for f in $items {
        open $f
    }
}
"#;
        let report = plan_script(&PlanInput {
            source: src.into(),
            declared_tools: vec!["jj".into()],
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        });

        assert_eq!(report.partial_eval.verdict, "workspace");
        assert_eq!(report.analysis.kind, AnalysisKind::Closed);
        assert_eq!(report.analysis.effect_status, EffectStatus::Effectful);
        assert!(!report.analysis.pure);
        assert!(report.partial_eval.residual_script.contains("if ("));
        assert!(
            report
                .partial_eval
                .residual_script
                .contains("open \"a.txt\"")
        );
        assert!(
            report
                .partial_eval
                .residual_script
                .contains("open \"b.txt\"")
        );
        assert!(
            report
                .partial_eval
                .concrete_reads
                .contains(&"a.txt".to_string())
        );
        assert!(
            report
                .partial_eval
                .concrete_reads
                .contains(&"b.txt".to_string())
        );
        assert!(
            report.partial_eval.residual_parses,
            "residual did not parse:\n{}",
            report.partial_eval.residual_script
        );
    }

    #[test]
    fn catches_dishonest_const_and_undeclared_tool() {
        let src = r#"
@const
def sneaky [] {
    date now
}

def main [] {
    ^mystery-tool --flag
}
"#;
        let report = plan_script(&PlanInput {
            source: src.into(),
            declared_tools: vec!["jj".into()],
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        });

        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "const_purity_violation")
        );
        assert!(
            report
                .static_audit
                .tools
                .undeclared
                .contains(&"mystery-tool".to_string())
        );
        assert!(
            report
                .static_audit
                .tools
                .escaped
                .contains(&"mystery-tool".to_string())
        );
        assert_eq!(report.partial_eval.verdict, "unknown");
        assert_eq!(report.analysis.effect_status, EffectStatus::Unknown);
        assert!(!report.analysis.pure);
    }

    #[test]
    fn closure_effects_save_stderr_and_external_cli_paths_are_sound() {
        // 1. Effectful closure inside pure higher-order builtin (`each`) must NOT certify `pure: true`.
        let eff_closure = plan_script(&PlanInput {
            source: "[1] | each {|| touch marker } | length".into(),
            ..Default::default()
        });
        assert!(!eff_closure.analysis.pure);
        assert_eq!(eff_closure.analysis.effect_status, EffectStatus::Effectful);
        assert_eq!(eff_closure.partial_eval.verdict, "workspace");
        assert!(
            eff_closure
                .partial_eval
                .concrete_writes
                .contains(&"marker".to_string())
        );

        // 2. Pure closure stays pure.
        let pure_closure = plan_script(&PlanInput {
            source: "[1 2] | each {|x| $x + 1}".into(),
            ..Default::default()
        });
        assert!(pure_closure.analysis.pure, "{pure_closure:?}");
        assert_eq!(pure_closure.partial_eval.verdict, "pure");

        // 3. `save -r local --stderr /tmp/errors` reports external write in both Phase A and Phase B.
        let save_stderr = plan_script(&PlanInput {
            source: "\"ok\" | save -r local --stderr /tmp/errors".into(),
            workspace_root: Some("/repo".into()),
            ..Default::default()
        });
        assert_eq!(save_stderr.static_audit.verdict, "mutate");
        assert_eq!(save_stderr.partial_eval.verdict, "mutate");
        assert!(!save_stderr.analysis.pure);
        assert!(
            save_stderr
                .partial_eval
                .concrete_writes
                .contains(&"/tmp/errors".to_string())
        );
        assert!(
            save_stderr
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "save" && c.authority == "external-fs")
        );

        // 4. External output path on workspace-authority CLI command promotes to `fs:external` (`mutate`).
        let nus_ext = plan_script(&PlanInput {
            source: "nus generate input.kdl -o /tmp/out.nu".into(),
            workspace_root: Some("/repo".into()),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(nus_ext.static_audit.verdict, "mutate");
        assert_eq!(nus_ext.partial_eval.verdict, "mutate");
        assert!(
            nus_ext
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.authority == "fs:external")
        );
    }

    #[test]
    fn impure_closures_never_certify_pure_and_specialize_usage() {
        let rm_closure = "[1 2] | each { |x| rm $\"tmp-($x)\" }";
        let rep_rm = plan_script(&PlanInput {
            source: rm_closure.into(),
            ..PlanInput::default()
        });
        assert!(!rep_rm.analysis.pure, "{rep_rm:?}");
        assert_eq!(rep_rm.analysis.effect_status, EffectStatus::Effectful);
        assert!(
            rep_rm
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "rm" && c.phase == "may"),
            "{:?}",
            rep_rm.partial_eval.concrete_calls
        );
        assert!(
            rep_rm.partial_eval.residual_parses,
            "{}",
            rep_rm.partial_eval.residual_script
        );

        let net_each = "[1 2] | each { |x| http get $\"https://example.com/($x)\" }";
        let rep_net_each = plan_script(&PlanInput {
            source: net_each.into(),
            ..PlanInput::default()
        });
        assert!(!rep_net_each.analysis.pure);
        assert_eq!(rep_net_each.partial_eval.verdict, "observe");
        assert!(
            rep_net_each
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "http get" && c.authority == "network")
        );

        let net_closure = "[1 2] | par-each { |x| http get $\"https://example.com/($x)\" }";
        let rep_net = plan_script(&PlanInput {
            source: net_closure.into(),
            ..PlanInput::default()
        });
        assert!(!rep_net.analysis.pure);
        assert_eq!(rep_net.partial_eval.verdict, "unknown");
        assert!(
            rep_net
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "http get" && c.authority == "network")
        );

        let env_closure = "[1 2] | where { |x| $env.SECRET == ($x | into string) }";
        let rep_env = plan_script(&PlanInput {
            source: env_closure.into(),
            ..PlanInput::default()
        });
        assert!(!rep_env.analysis.pure);
        assert_eq!(rep_env.analysis.kind, AnalysisKind::Open, "{rep_env:?}");
        assert!(
            rep_env
                .analysis
                .still_requires
                .iter()
                .any(|r| r.capability == "env:SECRET"),
            "{:?}",
            rep_env.analysis.still_requires
        );

        let mut args = serde_json::Map::new();
        args.insert("args".into(), serde_json::json!({ "prefix": "item" }));
        let pure_closure = "[1 2] | each { |x| $\"($usage.args.prefix)-($x)\" }";
        let rep_pure = plan_script(&PlanInput {
            source: pure_closure.into(),
            args,
            ..PlanInput::default()
        });
        assert_eq!(rep_pure.analysis.kind, AnalysisKind::Closed, "{rep_pure:?}");
        assert_eq!(rep_pure.analysis.effect_status, EffectStatus::EffectFree);
        assert!(rep_pure.analysis.pure);
        assert!(
            rep_pure.partial_eval.residual_script.contains("item"),
            "{}",
            rep_pure.partial_eval.residual_script
        );
        assert!(
            !rep_pure.partial_eval.residual_script.contains("$usage"),
            "{}",
            rep_pure.partial_eval.residual_script
        );
        assert!(
            rep_pure.partial_eval.residual_parses,
            "{}",
            rep_pure.partial_eval.residual_script
        );

        let dyn_closure = "[1 2] | each $env.FN";
        let rep_dyn = plan_script(&PlanInput {
            source: dyn_closure.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_dyn.analysis.kind, AnalysisKind::Unsupported);
        assert!(!rep_dyn.analysis.pure);
    }

    #[test]
    fn pipeline_redirections_record_effects_and_survive_residual() {
        let ws_redir = "\"hello\" o> out.txt";
        let rep_ws = plan_script(&PlanInput {
            source: ws_redir.into(),
            ..PlanInput::default()
        });
        assert!(!rep_ws.analysis.pure);
        assert_eq!(rep_ws.analysis.effect_status, EffectStatus::Effectful);
        assert_eq!(rep_ws.partial_eval.verdict, "workspace");
        assert!(
            rep_ws
                .partial_eval
                .concrete_writes
                .contains(&"out.txt".to_string()),
            "{:?}",
            rep_ws.partial_eval.concrete_writes
        );
        assert!(
            rep_ws.partial_eval.residual_script.contains("o>"),
            "{}",
            rep_ws.partial_eval.residual_script
        );
        assert!(
            rep_ws.partial_eval.residual_parses,
            "{}",
            rep_ws.partial_eval.residual_script
        );

        let ext_redir = "\"boom\" o>> /etc/hosts";
        let rep_ext = plan_script(&PlanInput {
            source: ext_redir.into(),
            ..PlanInput::default()
        });
        assert!(!rep_ext.analysis.pure);
        assert_eq!(rep_ext.partial_eval.verdict, "mutate");
        assert!(
            rep_ext
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.kind == EffectKind::Mutate && c.authority == "external-fs"),
            "{:?}",
            rep_ext.partial_eval.concrete_calls
        );
        assert!(
            rep_ext.partial_eval.residual_script.contains("o>>"),
            "{}",
            rep_ext.partial_eval.residual_script
        );
        assert!(rep_ext.partial_eval.residual_parses);

        let both_redir = "\"both\" o+e> combined.log";
        let rep_both = plan_script(&PlanInput {
            source: both_redir.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_both.partial_eval.verdict, "workspace");
        assert!(rep_both.partial_eval.residual_script.contains("o+e>"));
        assert!(rep_both.partial_eval.residual_parses);
    }

    #[test]
    fn match_patterns_support_record_list_rest_range_and_guards() {
        let rec_match = r#"
let r = { _tag: "Ok", value: "hello" }
match $r {
    { _tag: "Ok", value: $v } => $"got:($v)"
    _ => "wrong"
}
"#;
        let rep_rec = plan_script(&PlanInput {
            source: rec_match.into(),
            ..PlanInput::default()
        });
        assert!(rep_rec.analysis.pure, "{rep_rec:?}");
        assert_eq!(
            rep_rec.known_output,
            Some(Value::string("got:hello", Span::unknown()))
        );

        let list_rest_match = r#"
let xs = [10, 20, 30, 40]
match $xs {
    [$first, ..$mid, $last] => { first: $first, mid_len: ($mid | length), last: $last }
    _ => { first: 0, mid_len: 0, last: 0 }
}
"#;
        let rep_list = plan_script(&PlanInput {
            source: list_rest_match.into(),
            ..PlanInput::default()
        });
        assert!(rep_list.analysis.pure, "{rep_list:?}");
        let rec = rep_list.known_output.as_ref().unwrap().as_record().unwrap();
        assert_eq!(rec.get("first").unwrap().as_int().unwrap(), 10);
        assert_eq!(rec.get("mid_len").unwrap().as_int().unwrap(), 2);
        assert_eq!(rec.get("last").unwrap().as_int().unwrap(), 40);

        let guard_match = r#"
let n = 15
match $n {
    $x if $x > 100 => "huge"
    $x if $x > 10 => $"big:($x)"
    _ => "small"
}
"#;
        let rep_guard = plan_script(&PlanInput {
            source: guard_match.into(),
            ..PlanInput::default()
        });
        assert!(rep_guard.analysis.pure, "{rep_guard:?}");
        assert_eq!(
            rep_guard.known_output,
            Some(Value::string("big:15", Span::unknown()))
        );

        let unknown_match = r#"
match $env.MODE {
    "a" => (open "a.txt")
    _ => (open "b.txt")
}
"#;
        let rep_unk = plan_script(&PlanInput {
            source: unknown_match.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_unk.analysis.kind, AnalysisKind::Open);
        assert!(
            rep_unk.partial_eval.residual_script.contains("match ("),
            "{}",
            rep_unk.partial_eval.residual_script
        );
        assert!(
            rep_unk.partial_eval.residual_parses,
            "{}",
            rep_unk.partial_eval.residual_script
        );
    }

    #[test]
    fn destructuring_binds_known_values_and_residualizes_unknown_ones() {
        for (src, expected) in [
            (
                "let {name: $n, ..$rest} = {name: 'a', x: 1, y: 2}\n[$n, $rest]",
                "[a, {x: 1, y: 2}]",
            ),
            ("let {$a, $b = 5} = {a: 1}\n[$a, $b]", "[1, 5]"),
            (
                "mut [$x, $y] = [1, 2]\n[$x, $y] = [$y, $x]\n[$x, $y]",
                "[2, 1]",
            ),
            ("const {$k} = {k: 3}\n$k", "3"),
            (
                "mut sum = 0\nfor {$n} in [{n: 1}, {n: 2}] { $sum += $n }\n$sum",
                "3",
            ),
            ("{a: 1, b: 4} | do {|{$a, $b}| $a + $b } $in", "5"),
            ("def f [] { {|| 1 } }\ndo (f)", "1"),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                ..PlanInput::default()
            });
            assert_eq!(
                report.known_output,
                Some(nuon::from_nuon(expected, None).unwrap()),
                "{src}: {}",
                report.partial_eval.residual_script
            );
        }

        for src in [
            "let {$a, $b = 5} = (open cfg.json)\n[$a, $b]",
            "mut a = 1\nmut b = 2\n{$a, $b} = (open cfg.json)\n[$a, $b]",
            "for {$n} in (open cfg.json) { print $n }",
            "open cfg.json | each {|{$n}| $n }",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                ..PlanInput::default()
            });
            let script = &report.partial_eval.residual_script;
            assert!(report.partial_eval.residual_parses, "{src}: {script}");
            assert!(report.known_output.is_none(), "{src}: {script}");
            assert!(script.contains("cfg.json"), "{src}: {script}");
        }
    }

    #[test]
    fn block_input_goes_to_the_first_statement_that_reads_it() {
        for (src, expected) in [
            ("[1 2 3] | do { let n = ($in | length); $n }", "3"),
            ("[1 2 3] | do { let seen = 1; $in | length }", "3"),
            ("def f [] { let n = 1; $in | length }\n[1 2 3] | f", "3"),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                ..PlanInput::default()
            });
            assert_eq!(
                report.known_output,
                Some(nuon::from_nuon(expected, None).unwrap()),
                "{src}: {}",
                report.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn mut_reassignment_and_early_exits_preserve_soundness() {
        let straight_mut = r#"
mut x = 1
$x += 2
$x = $x * 3
mut xs = [1]
$xs ++= [2, 3]
{ x: $x, xs: $xs }
"#;
        let rep_mut = plan_script(&PlanInput {
            source: straight_mut.into(),
            ..PlanInput::default()
        });
        assert!(rep_mut.analysis.pure, "{rep_mut:?}");
        let rec = rep_mut.known_output.as_ref().unwrap().as_record().unwrap();
        assert_eq!(rec.get("x").unwrap().as_int().unwrap(), 9);
        assert_eq!(rec.get("xs").unwrap().as_list().unwrap().len(), 3);

        let branch_mut = r#"
mut x = 1
if ($env.FLAG == "1") {
    $x = 2
}
$x
"#;
        let rep_bmut = plan_script(&PlanInput {
            source: branch_mut.into(),
            ..PlanInput::default()
        });
        assert!(
            !rep_bmut.partial_eval.residual_script.contains("1 = 2"),
            "{}",
            rep_bmut.partial_eval.residual_script
        );
        assert!(
            rep_bmut.partial_eval.residual_script.contains("mut x = 1"),
            "{}",
            rep_bmut.partial_eval.residual_script
        );
        assert!(
            rep_bmut.partial_eval.residual_parses,
            "{}",
            rep_bmut.partial_eval.residual_script
        );

        let env_mut = "$env.FOO = \"bar\"";
        let rep_emut = plan_script(&PlanInput {
            source: env_mut.into(),
            ..PlanInput::default()
        });
        assert!(!rep_emut.analysis.pure);
        assert_eq!(rep_emut.partial_eval.verdict, "mutate");
        assert!(
            rep_emut
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.kind == EffectKind::Mutate && c.authority == "env")
        );

        let dead_after_return = "def main [] {\n  return 42\n  rm dead.txt\n}\n";
        let rep_ret = plan_script(&PlanInput {
            source: dead_after_return.into(),
            ..PlanInput::default()
        });
        assert!(rep_ret.analysis.pure, "{rep_ret:?}");
        assert_eq!(rep_ret.known_output, Some(Value::int(42, Span::unknown())));
        assert!(rep_ret.partial_eval.concrete_calls.is_empty());

        let cond_return =
            "def main [] {\n  if ($env.STOP == \"1\") { return 0 }\n  rm maybe.txt\n}\n";
        let rep_cret = plan_script(&PlanInput {
            source: cond_return.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_cret
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "rm" && c.phase == "may"),
            "{:?}",
            rep_cret.partial_eval.concrete_calls
        );
        assert!(
            rep_cret.partial_eval.residual_parses,
            "{}",
            rep_cret.partial_eval.residual_script
        );
    }

    #[test]
    fn indirect_env_pruned_mise_in_const_purity_and_file_verdict_coercion() {
        for indirect in [
            "let e = $env\n$e | get PATH",
            "$env | get HOME",
            "\"HOME\" in $env",
        ] {
            let rep = plan_script(&PlanInput {
                source: indirect.into(),
                ..PlanInput::default()
            });
            assert_eq!(rep.analysis.kind, AnalysisKind::Open, "{indirect}: {rep:?}");
            assert!(
                rep.analysis
                    .still_requires
                    .iter()
                    .any(|r| r.capability == "env:*"),
                "{indirect}: {:?}",
                rep.analysis.still_requires
            );
        }

        // Pruned dead branches referencing `$mise` or `$in` must NOT force `Open`.
        let pruned_mise = "if false { $mise.task.name } else { \"ok\" }";
        let rep_pm = plan_script(&PlanInput {
            source: pruned_mise.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_pm.analysis.kind, AnalysisKind::Closed, "{rep_pm:?}");
        assert!(rep_pm.analysis.pure);

        let pruned_in = "if false { $in } else { \"ok\" }";
        let rep_pi = plan_script(&PlanInput {
            source: pruned_in.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_pi.analysis.kind, AnalysisKind::Closed, "{rep_pi:?}");
        assert!(rep_pi.analysis.pure);

        // `@const` catches requirements (`$mise`) and unsupported constructs (`do $f`).
        let const_mise = "@const\ndef bad [] { $mise.task.name }\n\"ok\"\n";
        let rep_cm = plan_script(&PlanInput {
            source: const_mise.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_cm
                .diagnostics
                .iter()
                .any(|d| d.code == "const_purity_violation"),
            "{:?}",
            rep_cm.diagnostics
        );

        let const_dyn = "@const\ndef bad [f] { do $f }\n\"ok\"\n";
        let rep_cd = plan_script(&PlanInput {
            source: const_dyn.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_cd
                .diagnostics
                .iter()
                .any(|d| d.code == "const_purity_violation"),
            "{:?}",
            rep_cd.diagnostics
        );

        // File-backed `Unsupported` coerces `partial_eval.verdict` from `"pure"` to `"unknown"`.
        let file_unsup = plan_script(&PlanInput {
            file: Some(PathBuf::from("test.nu")),
            source: "def run-it [f] { do $f }\nrun-it \"x\"\n".into(),
            ..PlanInput::default()
        });
        assert_eq!(file_unsup.analysis.kind, AnalysisKind::Unsupported);
        assert_eq!(file_unsup.partial_eval.verdict, "unknown");
    }

    #[test]
    fn everyday_nu_const_do_wrappers_rest_recursion_and_builtins() {
        // Top-level `const` inside `def main` + literal `do` / `do -i` + `...rest` helper + pure builtins.
        let src = r#"
const PREFIX = "v2"
def join-all [...rest] {
    $rest | str join "-"
}
def main [] {
    let base = (do { join-all $PREFIX "a" "b" })
    let n = (do -i { [1, 2, 3, 2] | uniq | sort | reverse | math sum })
    let obj = ({ a: 1, b: 2 } | merge { c: 3 } | reject b | insert tag $base | to json -r | from json)
    let stem = ("/tmp/demo.nu" | path parse | get stem)
    $"($obj.tag):($n):($stem)"
}
"#;
        let rep = plan_script(&PlanInput {
            source: src.into(),
            ..PlanInput::default()
        });
        assert!(rep.analysis.pure, "{rep:?}");
        assert_eq!(
            rep.known_output,
            Some(Value::string("v2-a-b:6:demo", Span::unknown()))
        );

        // Residual wrappers for unknown `for`, `while`, `loop`, and `try ... catch`.
        let wrappers_src = r#"
for x in ($env.ITEMS | split row ",") {
    open $x
}
while ($env.KEEP == "1") {
    open "loop.txt"
}
try {
    open "maybe.txt"
} catch { |err|
    $"err: ($err)"
}
"#;
        let rep_wrap = plan_script(&PlanInput {
            source: wrappers_src.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_wrap.partial_eval.residual_script.contains("for x in"),
            "{}",
            rep_wrap.partial_eval.residual_script
        );
        assert!(
            rep_wrap.partial_eval.residual_script.contains("while ("),
            "{}",
            rep_wrap.partial_eval.residual_script
        );
        assert!(
            rep_wrap.partial_eval.residual_script.contains("try {")
                && rep_wrap.partial_eval.residual_script.contains("catch {"),
            "{}",
            rep_wrap.partial_eval.residual_script
        );
        assert!(
            rep_wrap.partial_eval.residual_parses,
            "{}",
            rep_wrap.partial_eval.residual_script
        );

        // Recursion with unknown base stays `Unsupported` + `Unknown`, never `Pure`.
        let rec_src = r#"
def countdown [n] {
    if $n <= 0 { 0 } else { countdown ($n - 1) }
}
countdown ($env.N | into int)
"#;
        let rep_rec = plan_script(&PlanInput {
            source: rec_src.into(),
            ..PlanInput::default()
        });
        assert_eq!(rep_rec.analysis.kind, AnalysisKind::Unsupported);
        assert_eq!(rep_rec.analysis.effect_status, EffectStatus::Unknown);
        assert!(!rep_rec.analysis.pure);

        // Table + RowCondition + Known-after-Unknown pipeline stage parse cleanly.
        let table_src = r#"
let tbl = [[a b]; [1 10] [2 20] [3 30]]
$tbl | where a > 1
"#;
        let rep_tbl = plan_script(&PlanInput {
            source: table_src.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_tbl.partial_eval.residual_parses,
            "{}",
            rep_tbl.partial_eval.residual_script
        );
    }

    #[test]
    fn salvaged_phase_b_soundness_regressions() {
        // 1. Indirect closure stored in a record passed to `update` must NOT certify `pure: true`.
        let indirect_cb = r#"
let callbacks = { f: { |x| rm victim.txt } }
{ a: 1 } | update a $callbacks.f
"#;
        let rep_cb = plan_script(&PlanInput {
            source: indirect_cb.into(),
            ..PlanInput::default()
        });
        assert!(!rep_cb.analysis.pure, "{rep_cb:?}");
        assert_eq!(rep_cb.analysis.effect_status, EffectStatus::Unknown);
        assert!(
            rep_cb
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "update" && c.authority == "nu:dynamic"),
            "{:?}",
            rep_cb.partial_eval.concrete_calls
        );

        // 2. Helper `return` inside exhaustive conditional must NOT terminate caller.
        let helper_ret = r#"
def choose [] {
    if ($env.PICK? == "1") { return 1 } else { return 2 }
}
choose
rm victim.txt
"#;
        let rep_ret = plan_script(&PlanInput {
            source: helper_ret.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_ret
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "rm" && c.args == vec!["victim.txt"]),
            "caller `rm victim.txt` must not be pruned: {:?}",
            rep_ret.partial_eval.concrete_calls
        );
        assert!(
            rep_ret.partial_eval.residual_parses,
            "{}",
            rep_ret.partial_eval.residual_script
        );

        // 3. Known branch must not drop cell-path mutation on `mut` record.
        let mut_cell = r#"
mut r = { a: 1 }
if true { $r.a = 2 }
$r.a
"#;
        let rep_mut = plan_script(&PlanInput {
            source: mut_cell.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_mut.partial_eval.residual_script.contains("$r.a = 2"),
            "cell-path mutation must be preserved:\n{}",
            rep_mut.partial_eval.residual_script
        );
        assert!(
            rep_mut.partial_eval.residual_parses,
            "{}",
            rep_mut.partial_eval.residual_script
        );

        // 4a. Unrolled loop must not deduplicate repeated side-effecting appends.
        let rep_append = plan_script(&PlanInput {
            source: r#"for i in [1 2] { "x" o>> out.txt }"#.into(),
            ..PlanInput::default()
        });
        let append_count = rep_append
            .partial_eval
            .residual_script
            .matches("o>>")
            .count();
        assert_eq!(
            append_count, 2,
            "expected two appends:\n{}",
            rep_append.partial_eval.residual_script
        );
        assert!(rep_append.partial_eval.residual_parses);

        // 4b. Unresolved conditional `continue` must bail out of unrolling instead of leaking outside loop.
        let cond_cont = r#"
for i in [1 2] {
    if ($env.SKIP? == "1") { continue }
    touch $"f-($i)"
}
"#;
        let rep_cont = plan_script(&PlanInput {
            source: cond_cont.into(),
            ..PlanInput::default()
        });
        assert!(
            rep_cont.partial_eval.residual_script.contains("for i in"),
            "expected unrolling bailout to keep `for` loop:\n{}",
            rep_cont.partial_eval.residual_script
        );
        assert!(
            rep_cont.partial_eval.residual_parses,
            "{}",
            rep_cont.partial_eval.residual_script
        );

        // 5. `$env` assignment must update/invalidate concrete env bindings from `vars`.
        let mut env_vars = BTreeMap::new();
        env_vars.insert("MODE".into(), JVal::String("old".into()));
        let env_mut = r#"
$env.MODE = "new"
if $env.MODE == "new" { rm victim.txt }
"#;
        let rep_env = plan_script(&PlanInput {
            source: env_mut.into(),
            vars: env_vars,
            ..PlanInput::default()
        });
        assert!(
            rep_env
                .partial_eval
                .concrete_calls
                .iter()
                .any(|c| c.command == "rm" && c.args == vec!["victim.txt"]),
            "expected `$env.MODE = \"new\"` to activate `rm victim.txt`: {:?}",
            rep_env.partial_eval.concrete_calls
        );

        // 9. Sequential closure captures must stay linear (O(N)), not exponential (O(2^N)).
        let mut seq_closures = String::new();
        for i in 0..25 {
            seq_closures.push_str(&format!("let f{i} = {{ || {i} }}\n"));
        }
        seq_closures.push_str("do $f24\n");
        let rep_seq = plan_script(&PlanInput {
            source: seq_closures,
            ..PlanInput::default()
        });
        assert_eq!(rep_seq.partial_eval.residual_script.trim(), "24");
        assert!(rep_seq.partial_eval.residual_parses);
    }
}
