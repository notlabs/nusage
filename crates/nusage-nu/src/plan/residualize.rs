//! Phase B — Invocation-Time Partial Evaluator & Canonical Residual Nushell Emitter directly over `nu_protocol::ast`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::jval_to_nu_value;
use nu_protocol::ast::{
    Argument, Assignment, Block, Boolean, Call, Expr, Expression, ExternalArgument, ListItem,
    MatchPattern, Operator, PathMember, Pattern, Pipeline, PipelineRedirection, RecordItem,
    RedirectionSource, RedirectionTarget,
};
use nu_protocol::engine::StateWorkingSet;
use nu_protocol::{BlockId, CompareTypes, DeclId, Record, Span, Type, Value, VarId};
use nusage_spec::{EffectKind, InputSpec};
use serde_json::Value as JVal;

use super::analyze::{expr_is_single_non_glob_token, try_format_nu_type};
use super::catalog::{
    BuiltinPath, EffectCatalog, FsNamedFlag, OwnedBuiltinPath, UNKNOWN_SPREAD_ARG,
    accepts_optional_closure_callback, classify_effects, classify_fs_named_flag,
    decode_encoded_arg, encode_glob_arg, encode_tilde_arg, has_nu_glob_wildcards,
    has_nu_multidot_segment, is_nu_tilde_path, lookup_builtin_effect_typed,
};
use super::{
    ConcreteCall, ParsedProgram, PartialEval, PipelineInput, PlanDiagnostic, RequirementEntry,
    build_engine, parse_program, push_requirement, resolve_run_script,
};

#[derive(Debug, Clone)]
enum AbsVal {
    Known(Value),
    /// A literal `Expr::CellPath` (e.g. `whoami`, `foo.bar?`, `$.whoami`) preserved with AST provenance so argument formatting never wraps it in `(...)` as an executable command.
    CellPath(String),
    /// An unresolved unquoted `Expr::GlobInterpolation(_, false)` (e.g. `*.($env.EXT)`) preserved unquoted and unparenthesized so live Nushell glob expansion stays intact.
    GlobInterp(String),
    Unknown(Option<String>),
    Closure {
        bid: BlockId,
        source: String,
        is_row_condition: bool,
    },
    Record {
        fields: BTreeMap<String, AbsVal>,
        source: Option<String>,
    },
    List {
        items: Vec<AbsVal>,
        source: Option<String>,
    },
}

impl AbsVal {
    fn as_known(&self) -> Option<&Value> {
        match self {
            Self::Known(v) => Some(v),
            Self::CellPath(_)
            | Self::GlobInterp(_)
            | Self::Unknown(_)
            | Self::Closure { .. }
            | Self::Record { .. }
            | Self::List { .. } => None,
        }
    }

    fn raw_cell_path(&self) -> Option<&str> {
        match self {
            Self::CellPath(source) => {
                let trimmed = source.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        }
    }

    fn as_string_val(&self) -> Option<String> {
        self.as_known()?.coerce_string().ok()
    }

    fn contains_closure(&self) -> bool {
        match self {
            Self::Closure { .. } | Self::Known(Value::Closure { .. }) => true,
            Self::Known(Value::Record { val, .. }) => val
                .values()
                .any(|v| Self::Known(v.clone()).contains_closure()),
            Self::Known(Value::List { vals, .. }) => vals
                .iter()
                .any(|v| Self::Known(v.clone()).contains_closure()),
            Self::Record { fields, .. } => fields.values().any(Self::contains_closure),
            Self::List { items, .. } => items.iter().any(Self::contains_closure),
            Self::Known(_) | Self::CellPath(_) | Self::GlobInterp(_) | Self::Unknown(_) => false,
        }
    }

    fn contains_unknown(&self) -> bool {
        match self {
            Self::Unknown(_) | Self::GlobInterp(_) => true,
            Self::Record { fields, .. } => fields.values().any(Self::contains_unknown),
            Self::List { items, .. } => items.iter().any(Self::contains_unknown),
            Self::Known(_) | Self::CellPath(_) | Self::Closure { .. } => false,
        }
    }

    fn collect_closures(&self, out: &mut Vec<BlockId>) {
        match self {
            Self::Closure { bid, .. } => {
                if !out.contains(bid) {
                    out.push(*bid);
                }
            }
            Self::Record { fields, .. } => {
                for v in fields.values() {
                    v.collect_closures(out);
                }
            }
            Self::List { items, .. } => {
                for v in items {
                    v.collect_closures(out);
                }
            }
            Self::Known(_) | Self::CellPath(_) | Self::GlobInterp(_) | Self::Unknown(_) => {}
        }
    }

    fn with_source(&self, source: String) -> Self {
        match self {
            Self::Record { fields, .. } => Self::Record {
                fields: fields.clone(),
                source: Some(source),
            },
            Self::List { items, .. } => Self::List {
                items: items.clone(),
                source: Some(source),
            },
            Self::Closure {
                bid,
                is_row_condition,
                ..
            } => Self::Closure {
                bid: *bid,
                source,
                is_row_condition: *is_row_condition,
            },
            Self::Known(_) | Self::CellPath(_) | Self::GlobInterp(_) | Self::Unknown(_) => {
                Self::Unknown(Some(source))
            }
        }
    }

    fn follow_cell_path(&self, tail: &[PathMember]) -> Option<Result<Self, ()>> {
        if tail.is_empty() {
            return Some(Ok(self.clone()));
        }
        match self {
            Self::Known(v) => Some(apply_cell_path(v, tail).map(Self::Known).ok_or(())),
            Self::Record { fields, .. } => match &tail[0] {
                PathMember::String { val, optional, .. } => match fields.get(val) {
                    Some(child) => child.follow_cell_path(&tail[1..]),
                    None if *optional => Some(Ok(Self::Known(Value::nothing(Span::unknown())))),
                    None => Some(Err(())),
                },
                PathMember::Int { .. } => Some(Err(())),
            },
            Self::List { items, .. } => match &tail[0] {
                PathMember::Int { val, optional, .. } => match items.get(*val) {
                    Some(child) => child.follow_cell_path(&tail[1..]),
                    None if *optional => Some(Ok(Self::Known(Value::nothing(Span::unknown())))),
                    None => Some(Err(())),
                },
                PathMember::String { .. } => None,
            },
            Self::CellPath(_) | Self::GlobInterp(_) | Self::Unknown(_) | Self::Closure { .. } => {
                None
            }
        }
    }

    fn interpolation_text(&self) -> Option<String> {
        match self.as_known()? {
            Value::Nothing { .. } => Some(String::new()),
            Value::String { .. }
            | Value::Glob { .. }
            | Value::Int { .. }
            | Value::Bool { .. }
            | Value::Float { .. } => self.as_string_val(),
            // Nu formats dates relative to the runtime clock and sizes using the user's config.
            _ => None,
        }
    }

    fn push_external_arg(
        &self,
        expr_is_single_non_glob: bool,
        concrete: &mut Vec<String>,
        residual: &mut Vec<String>,
        state: &mut PevalState,
    ) {
        match self {
            Self::Known(Value::Glob {
                val,
                no_expand: false,
                ..
            }) => {
                if has_nu_glob_wildcards(val) {
                    residual.push(format_ext_glob_arg(val));
                    concrete.push(encode_glob_arg(val));
                } else if is_nu_tilde_path(val) {
                    residual.push(format_ext_glob_arg(val));
                    concrete.push(encode_tilde_arg(val));
                } else if has_nu_multidot_segment(val) {
                    residual.push(format_ext_glob_arg(val));
                    concrete.push(val.clone());
                } else {
                    residual.push(format_ext_arg(val));
                    concrete.push(val.clone());
                }
            }
            Self::GlobInterp(src) => {
                concrete.push(UNKNOWN_SPREAD_ARG.into());
                residual.push(src.clone());
            }
            _ => {
                if let Some(text) = self.as_string_val() {
                    residual.push(format_ext_arg(&text));
                    concrete.push(text);
                } else {
                    let is_single_non_glob = expr_is_single_non_glob
                        || matches!(
                            self,
                            Self::Known(
                                Value::Duration { .. }
                                    | Value::Filesize { .. }
                                    | Value::Date { .. }
                            )
                        );
                    concrete.push(if is_single_non_glob {
                        "<unknown>".into()
                    } else {
                        UNKNOWN_SPREAD_ARG.into()
                    });
                    match self.try_to_nu_expr() {
                        Ok(expr_text) => {
                            // A bare NUON unit literal would become text in an external call, and a
                            // command/subexpression/pipeline must stay parenthesized as a single
                            // argument.
                            residual.push(match self {
                                Self::Known(_) => format!("({expr_text})"),
                                _ => format_arg_val(self, &expr_text),
                            });
                        }
                        Err(reason) => {
                            state.push_unsupported(reason);
                        }
                    }
                }
            }
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Known(v) => v.as_bool().ok(),
            _ => None,
        }
    }

    fn try_to_nu_expr(&self) -> Result<String, String> {
        match self {
            Self::Known(Value::Glob {
                val,
                no_expand: false,
                ..
            }) if has_nu_glob_wildcards(val)
                || is_nu_tilde_path(val)
                || has_nu_multidot_segment(val) =>
            {
                Ok(format!(
                    "({} | into glob)",
                    serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\""))
                ))
            }
            Self::Known(v) => crate::try_default_text(v)
                .map_err(|err| format!("runtime value cannot be serialized as NUON: {err}")),
            Self::CellPath(source) => {
                let trimmed = source.trim();
                if trimmed.is_empty() {
                    Err("empty cell-path literal has no replayable residual".into())
                } else if trimmed.starts_with("$.") {
                    Ok(trimmed.to_string())
                } else {
                    Ok(format!("$.{trimmed}"))
                }
            }
            Self::GlobInterp(source) if !source.is_empty() => Ok(source.clone()),
            Self::Unknown(Some(s))
            | Self::Record {
                source: Some(s), ..
            }
            | Self::List {
                source: Some(s), ..
            } if !s.is_empty() => Ok(s.clone()),
            Self::GlobInterp(_) | Self::Unknown(_) | Self::Record { .. } | Self::List { .. } => {
                Err("unresolved runtime expression has no replayable residual".into())
            }
            Self::Closure { source, .. } => Ok(source.clone()),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct EnvScope {
    by_id: HashMap<VarId, AbsVal>,
}

impl EnvScope {
    fn set(&mut self, id: Option<VarId>, val: AbsVal) {
        if let Some(vid) = id {
            self.by_id.insert(vid, val);
        }
    }

    fn get(&self, id: VarId) -> Option<&AbsVal> {
        self.by_id.get(&id)
    }
}

#[derive(Default)]
struct PevalState {
    calls: Vec<ConcreteCall>,
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    mise_tasks: BTreeSet<String>,
    env_reads: BTreeMap<String, JVal>,
    mutated_env_keys: BTreeSet<String>,
    mutated_all_env: bool,
    missing_requirements: Vec<RequirementEntry>,
    unsupported_reasons: Vec<String>,
    pruned_branches: usize,
    folded_const_calls: usize,
    statements: Vec<String>,
    diagnostics: Vec<PlanDiagnostic>,
}

impl PevalState {
    fn push_unsupported(&mut self, reason: String) {
        if !reason.is_empty() && !self.unsupported_reasons.contains(&reason) {
            self.unsupported_reasons.push(reason);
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
    inlining: HashSet<DeclId>,
    inlining_blocks: HashSet<BlockId>,
    visited_files: HashSet<PathBuf>,
}

/// Output of Phase B partial evaluation, including missing requirements, unsupported reasons, and any residual parse error detail for tri-state `Analysis`.
pub(crate) struct PartialEvalOutput {
    pub partial_eval: PartialEval,
    pub diagnostics: Vec<PlanDiagnostic>,
    pub missing_requirements: Vec<RequirementEntry>,
    pub unsupported_reasons: Vec<String>,
    pub residual_parse_error: Option<String>,
    pub known_output: Option<Value>,
}

/// Run Phase B partial evaluation on `prog` with concrete argument/var/pipeline bindings.
pub(crate) fn partial_eval(
    prog: &ParsedProgram<'_>,
    pure_decls: &HashSet<DeclId>,
    input: &super::PlanInput,
    open_mise: bool,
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
            && let Some(param) = crate::check::main_usage_param(&sig)
        {
            scope.set(param.var_id, AbsVal::Known(usage_record.clone()));
        } else {
            bind_signature_params(&sig, args, &mut scope);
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
        inlining: HashSet::new(),
        inlining_blocks: HashSet::new(),
        visited_files: initial_files,
    };

    let (last_val, last_emitted) = if let Some(main_id) = prog.entrypoint_decl {
        if let Some(bid) = prog.working_set.get_decl(main_id).block_id() {
            ctx.inlining.insert(main_id);
            eval_def_body(
                &mut ctx,
                bid,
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

    // Never silently drop an unresolved runtime return value from the entrypoint!
    if !last_emitted {
        match &last_val {
            AbsVal::GlobInterp(expr_src)
            | AbsVal::Unknown(Some(expr_src))
            | AbsVal::Record {
                source: Some(expr_src),
                ..
            }
            | AbsVal::List {
                source: Some(expr_src),
                ..
            } if !expr_src.is_empty() => {
                state.statements.push(expr_src.clone());
            }
            AbsVal::GlobInterp(_)
            | AbsVal::Unknown(_)
            | AbsVal::Closure { .. }
            | AbsVal::Record { .. }
            | AbsVal::List { .. } => {
                state.push_unsupported(
                    "script returns an unresolved runtime value that was not preserved in the residual program"
                        .into(),
                );
            }
            AbsVal::CellPath(_) => match last_val.try_to_nu_expr() {
                Ok(text) => state.statements.push(text),
                Err(reason) => state.push_unsupported(reason),
            },
            AbsVal::Known(v) if !v.is_nothing() => {
                // A preceding effect does not consume the return value.
                match crate::try_default_text(v) {
                    Ok(text) => state.statements.push(text),
                    Err(err) => state.push_unsupported(format!(
                        "script returns a runtime value that cannot be serialized as NUON: {err}"
                    )),
                }
            }
            AbsVal::Known(_) => {
                // Even when the final expression folds to `nothing` (e.g. a fully-folded or empty
                // `for` loop, pruned `if`, unmatched `match`, `let`, or `null`), explicitly
                // terminate with `null` whenever earlier residual statements were emitted so the
                // preceding pipeline's value is never exposed as the script's output.
                if !state.statements.is_empty()
                    && state.statements.last().map(String::as_str) != Some("null")
                {
                    state.statements.push("null".into());
                }
            }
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
        AbsVal::Known(v) if !last_emitted => Some(v.clone()),
        _ => None,
    };

    PartialEvalOutput {
        partial_eval,
        diagnostics: state.diagnostics,
        missing_requirements: state.missing_requirements,
        unsupported_reasons: state.unsupported_reasons,
        residual_parse_error,
        known_output,
    }
}

fn bind_signature_params(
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
            .or_else(|| p.default_value.clone())
            .unwrap_or_else(|| Value::nothing(Span::unknown()));
        scope.set(p.var_id, AbsVal::Known(val));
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
            .or_else(|| f.default_value.clone())
            .unwrap_or_else(|| {
                if f.arg.is_none() {
                    Value::bool(false, Span::unknown())
                } else {
                    Value::nothing(Span::unknown())
                }
            });
        scope.set(f.var_id, AbsVal::Known(val));
    }
}

/// Evaluate a custom `def` or closure body block, binding incoming pipeline input (`$in`) into `scope` without unwrapping a returned closure value.
fn eval_def_body(
    ctx: &mut PevalCtx<'_>,
    bid: BlockId,
    scope: &mut EnvScope,
    pipe_in: Option<&AbsVal>,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> (AbsVal, bool) {
    if let Some(pin) = pipe_in {
        scope.set(Some(nu_protocol::IN_VARIABLE_ID), pin.clone());
    }
    let block = ctx.prog.working_set.get_block(bid).clone();
    eval_block_ref(ctx, &block, scope, pipe_in, guard, state, false, emit_stmt)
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
    let start = state.statements.len();
    let block = ctx.prog.working_set.get_block(bid).clone();
    let (val, last_emitted) = eval_block_ref(
        ctx,
        &block,
        scope,
        None,
        guard,
        state,
        skip_preamble,
        emit_stmt,
    );
    if emit_stmt
        && !last_emitted
        && state.statements.len() > start
        && matches!(&val, AbsVal::Known(v) if v.is_nothing())
        && state.statements.last().map(String::as_str) != Some("null")
    {
        state.statements.push("null".into());
    }
    val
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
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    let mut last = AbsVal::Known(Value::nothing(Span::unknown()));
    let mut last_emitted = false;
    let mut first_real = true;
    // Inside an expression, the preceding pipelines belong to the value's own
    // scope. Keep their order, including fallible calls with no declared effects.
    let local = !emit_stmt && block.pipelines.len() > 1;
    let start = state.statements.len();
    for (index, pipeline) in block.pipelines.iter().enumerate() {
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
            && pipeline.elements[0].expr.span.start < preamble_end
            && let Expr::Collect(vid, inner) = &pipeline.elements[0].expr.expr
            && let Expr::Block(bid) = inner.expr
        {
            if let Some(pin) = initial_pipe_in {
                scope.set(Some(*vid), pin.clone());
            }
            let inner_blk = ctx.prog.working_set.get_block(bid).clone();
            return eval_block_ref(
                ctx,
                &inner_blk,
                scope,
                initial_pipe_in,
                guard,
                state,
                true,
                emit_stmt,
            );
        }
        let stmts_before = state.statements.len();
        let pipe_seed = if first_real {
            first_real = false;
            initial_pipe_in
        } else {
            None
        };
        last = eval_pipeline(
            ctx,
            pipeline,
            pipe_seed,
            scope,
            guard,
            state,
            emit_stmt || local,
        );
        last_emitted = state.statements.len() > stmts_before;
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
    if local && state.statements.len() > start {
        let mut pipelines = state.statements.split_off(start);
        if !last_emitted {
            match last.try_to_nu_expr() {
                Ok(text) => pipelines.push(text),
                Err(reason) => {
                    state.push_unsupported(reason);
                    return (AbsVal::Unknown(None), false);
                }
            }
        }
        return (
            AbsVal::Unknown(Some(format!("({})", pipelines.join("; ")))),
            false,
        );
    }
    (last, last_emitted)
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
    if pipeline.elements.len() == 1 {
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
                if let (Some(lhs), Some(rhs)) =
                    (call.positional_iter().next(), call.positional_iter().nth(1))
                {
                    let (vid, vname) = var_decl_info(ctx, lhs);
                    let (declared_ty, is_explicit_ty) =
                        binding_type_annotation(ctx, lhs, rhs.span.start, vid);
                    let enforced_ty = declared_ty.as_ref().filter(|t| **t != Type::Any);
                    let calls_before = state.calls.len();
                    let stmts_before = state.statements.len();
                    let mut val = eval_expr(ctx, rhs, initial_pipe_in, scope, guard, state, false);
                    let had_effects = state.calls.len() > calls_before;
                    let emitted_inlined = state.statements.len() > stmts_before;
                    let is_mut = name == "mut";

                    // Apply Nu's runtime `StoreVariable` type check and `: glob` coercion on
                    // concrete values so folding never erases a `type_mismatch` or drops glob
                    // conversion.
                    let mut known_type_rejected = false;
                    if let AbsVal::Known(ref v) = val
                        && let Some(ty) = enforced_ty
                    {
                        if *ty == Type::Glob {
                            match v {
                                Value::String { val: s, .. } | Value::Glob { val: s, .. } => {
                                    val = AbsVal::Known(Value::glob(s.clone(), false, v.span()));
                                }
                                _ => {
                                    known_type_rejected = true;
                                }
                            }
                        } else if !v.is_assignable_to(ty) {
                            known_type_rejected = true;
                        }
                    }
                    if known_type_rejected {
                        let label = vname.as_deref().unwrap_or("_");
                        let ty_display =
                            enforced_ty.map_or_else(|| "unknown".into(), ToString::to_string);
                        let actual = val
                            .as_known()
                            .map_or_else(|| "unknown".into(), |v| v.get_type().to_string());
                        state.push_unsupported(format!(
                            "binding `${label}: {ty_display}` rejects concrete value of type `{actual}` at runtime"
                        ));
                        scope.set(vid, AbsVal::Unknown(None));
                        return AbsVal::Known(Value::nothing(Span::unknown()));
                    }

                    let needs_runtime_type_check =
                        enforced_ty.is_some() && !matches!(&val, AbsVal::Known(_));
                    if is_mut || had_effects || val.contains_unknown() || needs_runtime_type_check {
                        let mut emitted_binding =
                            emitted_inlined && !needs_runtime_type_check && !is_mut;
                        let mut expr_binding: Option<String> = None;
                        let type_suffix: Option<String> = match declared_ty.as_ref() {
                            Some(ty) if is_explicit_ty || *ty != Type::Any => {
                                match try_format_nu_type(ty) {
                                    Some(rendered) => Some(format!(": {rendered}")),
                                    None => {
                                        let label = vname.as_deref().unwrap_or("_");
                                        state.push_unsupported(format!(
                                            "binding `${label}` requires runtime type `{ty}` that cannot be faithfully preserved in a residual"
                                        ));
                                        None
                                    }
                                }
                            }
                            _ => Some(String::new()),
                        };
                        if !emitted_inlined
                            && let Some(suffix) = type_suffix.as_deref()
                            && let Some(vn) = vname.as_deref()
                            && let Ok(s) = val.try_to_nu_expr()
                            && !s.is_empty()
                        {
                            let stmt = format!("{name} {vn}{suffix} = {s}");
                            if emit_stmt {
                                state.statements.push(stmt);
                                emitted_binding = true;
                            } else if is_mut || had_effects || needs_runtime_type_check {
                                expr_binding = Some(format!("({stmt}; null)"));
                                emitted_binding = true;
                            }
                        }
                        if (emit_stmt || is_mut || had_effects || needs_runtime_type_check)
                            && (is_mut || had_effects || needs_runtime_type_check)
                            && !emitted_binding
                        {
                            let label = vname.as_deref().unwrap_or("_");
                            state.push_unsupported(format!(
                                "binding `${label}` depends on effectful/runtime computation that could not be reduced into a self-contained residual"
                            ));
                        }
                        if type_suffix.is_none() {
                            scope.set(vid, AbsVal::Unknown(None));
                        } else if is_mut {
                            if let Some(vn) = vname.as_ref() {
                                scope.set(vid, AbsVal::Unknown(Some(format!("${vn}"))));
                            } else {
                                scope.set(vid, AbsVal::Unknown(None));
                            }
                        } else if !emitted_binding
                            && !had_effects
                            && !needs_runtime_type_check
                            && val.try_to_nu_expr().is_ok()
                        {
                            scope.set(vid, val);
                        } else if let Some(vn) = vname.as_ref() {
                            scope.set(vid, val.with_source(format!("${vn}")));
                        } else {
                            scope.set(vid, AbsVal::Unknown(None));
                        }
                        if let Some(expr_src) = expr_binding {
                            return AbsVal::Unknown(Some(expr_src));
                        }
                    } else {
                        scope.set(vid, val);
                    }
                }
                return AbsVal::Known(Value::nothing(Span::unknown()));
            }
        }
    }

    // Evaluate pipeline stages left-to-right, tracking concrete value, residual segments, and exact
    // pipe routing (`|`, `e>|`, `o+e>|`) between stages.
    let mut cur_val: Option<AbsVal> = initial_pipe_in.cloned();
    let mut residual_stages: Vec<(String, &'static str)> = Vec::new();
    let mut prev_pipe_op: &'static str = " | ";
    let calls_before = state.calls.len();
    let stmts_before = state.statements.len();

    for (idx, elem) in pipeline.elements.iter().enumerate() {
        let pipe_in = cur_val.take();
        let has_file_redir = elem.redirection.as_ref().is_some_and(redirection_has_file);
        let pipe_op = pipe_op_for_redirection(elem.redirection.as_ref());
        let non_stdout_pipe = has_non_stdout_pipe_routing(elem.redirection.as_ref());
        let next = eval_expr(
            ctx,
            &elem.expr,
            pipe_in.as_ref(),
            scope,
            guard,
            state,
            emit_stmt && pipeline.elements.len() == 1 && !has_file_redir && !non_stdout_pipe,
        );
        let redir_suffix = elem
            .redirection
            .as_ref()
            .and_then(|r| eval_redirection(ctx, r, scope, guard, state));
        if redir_suffix.is_some() || non_stdout_pipe {
            if residual_stages.is_empty()
                && idx > 0
                && let Some(prev) = &pipe_in
            {
                match prev.try_to_nu_expr() {
                    Ok(text) => residual_stages.push((text, prev_pipe_op)),
                    Err(reason) => state.push_unsupported(reason),
                }
            }
            let stage_head = match &next {
                AbsVal::Known(v) => match crate::try_default_text(v) {
                    Ok(text) => Some(format!("echo {text}")),
                    Err(err) => {
                        state.push_unsupported(format!(
                            "redirected value cannot be serialized as NUON: {err}"
                        ));
                        None
                    }
                },
                other => match other.try_to_nu_expr() {
                    Ok(text) => Some(text),
                    Err(reason) => {
                        state.push_unsupported(reason);
                        None
                    }
                },
            };
            if let Some(head) = stage_head {
                let stage = match redir_suffix {
                    Some(suffix) => format!("{head} {suffix}"),
                    None => head,
                };
                residual_stages.push((stage.clone(), pipe_op));
                cur_val = Some(AbsVal::Unknown(Some(stage)));
            } else {
                cur_val = Some(AbsVal::Unknown(None));
            }
            prev_pipe_op = pipe_op;
            continue;
        }
        match &next {
            AbsVal::Known(_) | AbsVal::CellPath(_) => {
                // If an earlier stage already produced residual text, append this stage too;
                // otherwise the whole prefix folded purely!
                if !residual_stages.is_empty() {
                    residual_stages.push((ctx.prog.span_text(elem.expr.span), pipe_op));
                }
            }
            AbsVal::GlobInterp(t) => {
                if residual_stages.is_empty()
                    && idx > 0
                    && let Some(prev) = &pipe_in
                {
                    match prev.try_to_nu_expr() {
                        Ok(text) => residual_stages.push((text, prev_pipe_op)),
                        Err(reason) => state.push_unsupported(reason),
                    }
                }
                if !t.is_empty() {
                    residual_stages.push((t.clone(), pipe_op));
                }
            }
            AbsVal::Unknown(res_txt)
            | AbsVal::Record {
                source: res_txt, ..
            }
            | AbsVal::List {
                source: res_txt, ..
            } => {
                if residual_stages.is_empty()
                    && idx > 0
                    && let Some(prev) = &pipe_in
                {
                    match prev.try_to_nu_expr() {
                        Ok(text) => residual_stages.push((text, prev_pipe_op)),
                        Err(reason) => state.push_unsupported(reason),
                    }
                }
                if let Some(t) = res_txt
                    && !t.is_empty()
                {
                    residual_stages.push((t.clone(), pipe_op));
                }
            }
            AbsVal::Closure { .. } => {
                // Never paste a raw closure literal directly as a pipeline stage.
            }
        }
        cur_val = Some(next);
        prev_pipe_op = pipe_op;
    }

    let final_val = cur_val.unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
    let produced_calls = state.calls.len() > calls_before;
    let already_emitted_stmts = state.statements.len() > stmts_before;

    if !residual_stages.is_empty() {
        let joined = join_residual_stages(&residual_stages);
        if emit_stmt && produced_calls && !already_emitted_stmts {
            state.statements.push(joined.clone());
        }
        if pipeline.elements.len() == 1
            && matches!(final_val, AbsVal::Record { .. } | AbsVal::List { .. })
        {
            return final_val;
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
    state: &mut PevalState,
) -> AbsVal {
    let mut source = prog.span_text(expr.span);
    for (part, value) in parts.into_iter().rev() {
        if matches!(value, AbsVal::Unknown(None)) || matches!(part.expr, Expr::String(_)) {
            continue;
        }
        let range = part.span.start - expr.span.start..part.span.end - expr.span.start;
        let original = &source[range.clone()];
        let mut text = match value.try_to_nu_expr() {
            Ok(text) => text,
            Err(reason) => {
                state.push_unsupported(reason);
                return AbsVal::Unknown(None);
            }
        };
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
        Expr::String(s) | Expr::RawString(s) | Expr::Filepath(s, _) | Expr::Directory(s, _) => {
            AbsVal::Known(Value::string(s, expr.span))
        }
        Expr::GlobPattern(s, no_expand) => AbsVal::Known(Value::glob(s, *no_expand, expr.span)),
        Expr::Keyword(kw) => eval_expr(ctx, &kw.expr, pipe_in, scope, guard, state, emit_stmt),
        Expr::Collect(vid, inner) => {
            if let Some(pin) = pipe_in {
                scope.set(Some(*vid), pin.clone());
            } else if let Some(in_val) = scope.get(nu_protocol::IN_VARIABLE_ID).cloned() {
                scope.set(Some(*vid), in_val);
            }
            eval_expr(ctx, inner, pipe_in, scope, guard, state, emit_stmt)
        }
        Expr::Var(vid) if *vid == ctx.prog.usage_id => AbsVal::Known(ctx.usage.clone()),
        Expr::Var(vid) if *vid == ctx.prog.mise_id => ctx
            .mise
            .cloned()
            .map(AbsVal::Known)
            .unwrap_or_else(|| AbsVal::Unknown(Some("$mise".into()))),
        Expr::Var(vid) if *vid == nu_protocol::IN_VARIABLE_ID => pipe_in
            .or_else(|| scope.get(*vid))
            .cloned()
            .unwrap_or_else(|| AbsVal::Unknown(Some("$in".into()))),
        Expr::Var(vid) => scope
            .get(*vid)
            .cloned()
            .unwrap_or_else(|| AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)))),
        Expr::FullCellPath(fcp) => {
            eval_full_cell_path(ctx, expr, fcp, pipe_in, scope, guard, state)
        }
        Expr::StringInterpolation(parts) => {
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
                residual_composite(ctx.prog, expr, evaluated, state)
            }
        }
        Expr::GlobInterpolation(parts, no_expand) => {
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
                AbsVal::Known(Value::glob(out, *no_expand, expr.span))
            } else {
                let res = residual_composite(ctx.prog, expr, evaluated, state);
                if !*no_expand && let AbsVal::Unknown(Some(src)) = res {
                    AbsVal::GlobInterp(src)
                } else {
                    res
                }
            }
        }
        Expr::List(items) => {
            let mut out = Vec::new();
            let mut abs_items = Vec::new();
            let mut all_known = true;
            let mut has_closure = false;
            let mut has_unknown_spread = false;
            let mut evaluated = Vec::new();
            for item in items {
                match item {
                    ListItem::Item(e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if v.contains_closure() {
                            has_closure = true;
                        }
                        if let Some(k) = v.as_known() {
                            out.push(k.clone());
                        } else {
                            all_known = false;
                        }
                        abs_items.push(v.clone());
                        evaluated.push((e, v));
                    }
                    ListItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if v.contains_closure() {
                            has_closure = true;
                        }
                        if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                            for elem in arr {
                                out.push(elem.clone());
                                abs_items.push(AbsVal::Known(elem.clone()));
                            }
                        } else if let AbsVal::List { items: inner, .. } = &v {
                            all_known = false;
                            abs_items.extend(inner.iter().cloned());
                        } else {
                            all_known = false;
                            has_unknown_spread = true;
                        }
                        evaluated.push((e, v));
                    }
                }
            }
            if all_known {
                AbsVal::Known(Value::list(out, expr.span))
            } else {
                let res = residual_composite(ctx.prog, expr, evaluated, state);
                if has_closure && !has_unknown_spread {
                    let source = match res {
                        AbsVal::Unknown(src) => src,
                        _ => None,
                    };
                    AbsVal::List {
                        items: abs_items,
                        source,
                    }
                } else {
                    res
                }
            }
        }
        Expr::Record(items) => {
            let mut map = Record::new();
            let mut abs_fields: BTreeMap<String, AbsVal> = BTreeMap::new();
            let mut all_known = true;
            let mut has_closure = false;
            let mut all_keys_known = true;
            let mut evaluated = Vec::new();
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        let kv = eval_expr(ctx, k, None, scope, guard, state, false);
                        let vv = eval_expr(ctx, v, None, scope, guard, state, false);
                        if vv.contains_closure() {
                            has_closure = true;
                        }
                        if let Some(ks) = kv.as_string_val() {
                            if let Some(vk) = vv.as_known() {
                                map.insert(ks.clone(), vk.clone());
                            } else {
                                all_known = false;
                            }
                            abs_fields.insert(ks, vv.clone());
                        } else {
                            all_known = false;
                            all_keys_known = false;
                        }
                        evaluated.push((k, kv));
                        evaluated.push((v, vv));
                    }
                    RecordItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if v.contains_closure() {
                            has_closure = true;
                        }
                        if let Some(Value::Record { val, .. }) = v.as_known() {
                            for (key, item) in val.iter() {
                                map.insert(key, item.clone());
                                abs_fields.insert(key.clone(), AbsVal::Known(item.clone()));
                            }
                        } else if let AbsVal::Record { fields, .. } = &v {
                            all_known = false;
                            for (key, item) in fields {
                                abs_fields.insert(key.clone(), item.clone());
                            }
                        } else {
                            all_known = false;
                            all_keys_known = false;
                        }
                        evaluated.push((e, v));
                    }
                }
            }
            if all_known {
                AbsVal::Known(Value::record(map, expr.span))
            } else {
                let res = residual_composite(ctx.prog, expr, evaluated, state);
                if has_closure && all_keys_known {
                    let source = match res {
                        AbsVal::Unknown(src) => src,
                        _ => None,
                    };
                    AbsVal::Record {
                        fields: abs_fields,
                        source,
                    }
                } else {
                    res
                }
            }
        }
        Expr::Table(tbl) => {
            let mut col_names: Vec<Option<String>> = Vec::with_capacity(tbl.columns.len());
            let mut all_known = true;
            let mut has_closure = false;
            let mut evaluated = Vec::new();
            for col in tbl.columns.iter() {
                let cv = eval_expr(ctx, col, None, scope, guard, state, false);
                let name = cv.as_string_val();
                if name.is_none() {
                    all_known = false;
                }
                col_names.push(name);
                evaluated.push((col, cv));
            }
            let mut rows_known = Vec::with_capacity(tbl.rows.len());
            let mut rows_abs = Vec::with_capacity(tbl.rows.len());
            for row in tbl.rows.iter() {
                let mut rec_known = Record::new();
                let mut rec_abs = BTreeMap::new();
                for (ci, cell) in row.iter().enumerate() {
                    let cv = eval_expr(ctx, cell, None, scope, guard, state, false);
                    if cv.contains_closure() {
                        has_closure = true;
                    }
                    if let Some(Some(col_name)) = col_names.get(ci) {
                        if let Some(vk) = cv.as_known() {
                            rec_known.insert(col_name.clone(), vk.clone());
                        } else {
                            all_known = false;
                        }
                        rec_abs.insert(col_name.clone(), cv.clone());
                    } else {
                        all_known = false;
                    }
                    evaluated.push((cell, cv));
                }
                rows_known.push(Value::record(rec_known, expr.span));
                rows_abs.push(AbsVal::Record {
                    fields: rec_abs,
                    source: None,
                });
            }
            if all_known {
                AbsVal::Known(Value::list(rows_known, expr.span))
            } else {
                let res = residual_composite(ctx.prog, expr, evaluated, state);
                if has_closure && col_names.iter().all(Option::is_some) {
                    let source = match res {
                        AbsVal::Unknown(src) => src,
                        _ => None,
                    };
                    AbsVal::List {
                        items: rows_abs,
                        source,
                    }
                } else {
                    res
                }
            }
        }
        Expr::Range(r) => {
            let mut evaluated = Vec::new();
            if let Some(f) = &r.from {
                let v = eval_expr(ctx, f, None, scope, guard, state, false);
                evaluated.push((f, v));
            }
            if let Some(n) = &r.next {
                let v = eval_expr(ctx, n, None, scope, guard, state, false);
                evaluated.push((n, v));
            }
            if let Some(t) = &r.to {
                let v = eval_expr(ctx, t, None, scope, guard, state, false);
                evaluated.push((t, v));
            }
            residual_composite(ctx.prog, expr, evaluated, state)
        }
        Expr::UnaryNot(inner) => {
            let v = eval_expr(ctx, inner, None, scope, guard, state, false);
            if let Some(b) = v.as_bool() {
                AbsVal::Known(Value::bool(!b, Span::unknown()))
            } else {
                match v.try_to_nu_expr() {
                    Ok(text) => AbsVal::Unknown(Some(format!("not ({text})"))),
                    Err(reason) => {
                        state.push_unsupported(reason);
                        AbsVal::Unknown(None)
                    }
                }
            }
        }
        Expr::BinaryOp(lhs, op_expr, rhs) => {
            let Expr::Operator(op) = &op_expr.expr else {
                return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
            };
            if let Operator::Assignment(assign_op) = op {
                let env_target = match &lhs.expr {
                    Expr::FullCellPath(fcp) if matches!(fcp.head.expr, Expr::Var(vid) if vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(fcp.head.span) == "$env") =>
                    {
                        let key = fcp.tail.first().map(|m| match m {
                            PathMember::String { val, .. } => val.clone(),
                            PathMember::Int { val, .. } => val.to_string(),
                        });
                        Some(key)
                    }
                    Expr::Var(vid)
                        if *vid == nu_protocol::ENV_VARIABLE_ID
                            || ctx.prog.span_text(lhs.span) == "$env" =>
                    {
                        Some(None)
                    }
                    _ => None,
                };
                if env_target.is_some() && *assign_op != Assignment::Assign {
                    // Compound `$env.FOO += ...` reads `$env.FOO` before writing it.
                    let _ = eval_expr(ctx, lhs, None, scope, guard, state, false);
                }
                let right = eval_expr(ctx, rhs, None, scope, guard, state, false);
                if let Some(env_key) = env_target {
                    match env_key {
                        Some(ref k) => {
                            state.mutated_env_keys.insert(normalize_env_key(k));
                        }
                        None => {
                            state.mutated_all_env = true;
                        }
                    }
                    state.calls.push(ConcreteCall {
                        phase: if guard.is_none() { "must" } else { "may" }.into(),
                        kind: EffectKind::Mutate,
                        authority: "env".into(),
                        command: "$env".into(),
                        args: env_key.into_iter().collect(),
                        escaped: false,
                        guard: guard.map(str::to_string),
                        line: ctx.prog.line_of(expr.span),
                    });
                } else {
                    // Invalidate any stale constant value on the assigned `mut` variable.
                    let target_var = match &lhs.expr {
                        Expr::Var(vid) | Expr::VarDecl(vid) => {
                            Some((*vid, ctx.prog.span_text(lhs.span)))
                        }
                        Expr::FullCellPath(fcp) => match fcp.head.expr {
                            Expr::Var(vid) | Expr::VarDecl(vid) => {
                                Some((vid, ctx.prog.span_text(fcp.head.span)))
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some((vid, var_src)) = target_var {
                        scope.set(Some(vid), AbsVal::Unknown(Some(var_src)));
                    }
                }
                // Preserve `lhs` verbatim as an L-value; only substitute `rhs`.
                return residual_composite(ctx.prog, expr, vec![(rhs, right)], state);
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
            residual_composite(ctx.prog, expr, vec![(lhs, left), (rhs, right)], state)
        }
        Expr::Subexpression(bid) => {
            let block = ctx.prog.working_set.get_block(*bid).clone();
            eval_block_ref(ctx, &block, scope, pipe_in, guard, state, false, false).0
        }
        Expr::CellPath(_) => AbsVal::CellPath(ctx.prog.span_text(expr.span)),
        Expr::Block(bid) => eval_block(ctx, *bid, scope, guard, state, false, emit_stmt),
        Expr::Closure(bid) => AbsVal::Closure {
            bid: *bid,
            source: ctx.prog.span_text(expr.span),
            is_row_condition: false,
        },
        Expr::RowCondition(bid) => AbsVal::Closure {
            bid: *bid,
            source: ctx.prog.span_text(expr.span),
            is_row_condition: true,
        },
        Expr::ExternalCall(head, args) => {
            eval_external_call(ctx, expr, head, args, scope, guard, state, emit_stmt)
        }
        Expr::Call(call) => eval_call(ctx, expr, call, pipe_in, scope, guard, state, emit_stmt),
        _ => AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
    }
}

fn normalize_env_key(key: &str) -> String {
    key.to_ascii_lowercase()
}

fn lookup_env_var<'a>(
    env_vars: &'a BTreeMap<String, JVal>,
    key: &str,
) -> Option<(&'a str, &'a JVal)> {
    if let Some((k, v)) = env_vars.get_key_value(key) {
        return Some((k.as_str(), v));
    }
    let mut matches = env_vars.iter().filter(|(k, _)| k.eq_ignore_ascii_case(key));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((first.0.as_str(), first.1))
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
    // Handle `$env.<KEY>` with concrete `--var` overrides (case-insensitive, matching Nushell).
    if let Expr::Var(vid) = fcp.head.expr
        && (vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(fcp.head.span) == "$env")
        && let Some(first) = fcp.tail.first()
    {
        let key = match first {
            PathMember::String { val, .. } => val.as_str(),
            PathMember::Int { .. } => return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
        };
        let norm_key = normalize_env_key(key);
        if state.mutated_all_env || state.mutated_env_keys.contains(&norm_key) {
            return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
        }
        if let Some((actual_key, val)) = lookup_env_var(ctx.env_vars, key) {
            state.env_reads.insert(actual_key.to_string(), val.clone());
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
    if let Some(resolved) = head_val.follow_cell_path(&fcp.tail) {
        return match resolved {
            Ok(res) => res,
            Err(()) => {
                state.push_unsupported(format!(
                    "cell-path access `{}` fails on concrete value",
                    ctx.prog.span_text(expr.span)
                ));
                AbsVal::Unknown(None)
            }
        };
    }
    residual_composite(ctx.prog, expr, vec![(&fcp.head, head_val)], state)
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
    let mut closure_bids = Vec::new();
    for arg in args {
        match arg {
            ExternalArgument::Regular(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                v.collect_closures(&mut closure_bids);
                v.push_external_arg(
                    expr_is_single_non_glob_token(ctx.prog, e),
                    &mut concrete_args,
                    &mut residual_args,
                    state,
                );
            }
            ExternalArgument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                v.collect_closures(&mut closure_bids);
                if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                    for item in arr {
                        AbsVal::Known(item.clone()).push_external_arg(
                            !matches!(
                                item,
                                Value::Glob {
                                    no_expand: false,
                                    ..
                                }
                            ),
                            &mut concrete_args,
                            &mut residual_args,
                            state,
                        );
                    }
                } else {
                    match v.try_to_nu_expr() {
                        Ok(text) => residual_args.push(format_spread_arg(&text)),
                        Err(reason) => state.push_unsupported(reason),
                    }
                    concrete_args.push(UNKNOWN_SPREAD_ARG.into());
                }
            }
        }
    }
    let static_bin = match &head_val {
        AbsVal::Known(Value::Glob {
            val,
            no_expand: false,
            ..
        }) if has_nu_glob_wildcards(val)
            || is_nu_tilde_path(val)
            || has_nu_multidot_segment(val) =>
        {
            None
        }
        AbsVal::GlobInterp(_) => None,
        _ => head_val.as_string_val(),
    };
    for bid in closure_bids {
        let cb_guard = join_guard(guard, static_bin.as_deref().unwrap_or("external"));
        let mut closure_scope = scope.clone();
        let _ = eval_def_body(
            ctx,
            bid,
            &mut closure_scope,
            None,
            Some(&cb_guard),
            state,
            false,
        );
    }

    let Some(bin) = static_bin else {
        // Executing any external command updates `$env.LAST_EXIT_CODE` at runtime.
        state.mutated_env_keys.insert("last_exit_code".into());
        let head_src = match head_val.try_to_nu_expr() {
            Ok(text) => text,
            Err(reason) => {
                state.push_unsupported(reason);
                "<unknown>".into()
            }
        };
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
            args: concrete_args
                .into_iter()
                .map(|a| decode_encoded_arg(&a).to_string())
                .collect(),
            escaped,
            guard: guard.map(str::to_string),
            line,
        });
        if emit_stmt {
            state.statements.push(residual.clone());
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
    // Executing any external/wrapped CLI command updates `$env.LAST_EXIT_CODE` at runtime,
    // so invalidate any prior `--var LAST_EXIT_CODE` fact case-insensitively before subsequent
    // expressions are evaluated.
    state.mutated_env_keys.insert("last_exit_code".into());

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
        args: concrete_args
            .into_iter()
            .map(|a| decode_encoded_arg(&a).to_string())
            .collect(),
        escaped,
        guard: guard.map(str::to_string),
        line,
    });
    if emit_stmt {
        state.statements.push(residual.clone());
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

    match name.as_str() {
        "if" => return eval_if(ctx, call, scope, guard, state),
        "match" => return eval_match(ctx, call, scope, guard, state),
        "for" => return eval_for(ctx, call, scope, guard, state, emit_stmt),
        "try" => return eval_try(ctx, call, scope, guard, state, emit_stmt),
        "while" | "loop" => {
            let loop_guard = join_guard(guard, &name);
            if name == "while" {
                if let Some(cond) = call.positional_iter().next() {
                    let _ = eval_expr(ctx, cond, None, scope, guard, state, false);
                }
                if let Some(b) = call.positional_iter().nth(1) {
                    let _ = eval_expr(ctx, b, None, scope, Some(&loop_guard), state, false);
                }
            } else if let Some(b) = call.positional_iter().next() {
                let _ = eval_expr(ctx, b, None, scope, Some(&loop_guard), state, false);
            }
            state.push_unsupported(format!(
                "`{name}` loop cannot be reduced into a self-contained residual"
            ));
            return AbsVal::Unknown(None);
        }
        _ => {}
    }

    if name == "let"
        && call.positional_iter().nth(1).is_none()
        && let Some(lhs) = call.positional_iter().next()
    {
        return eval_piped_let(ctx, expr, lhs, pipe_in, scope, state);
    }

    // Evaluate arguments once.
    let mut pos_vals: Vec<AbsVal> = Vec::new();
    let mut pos_is_spread: Vec<bool> = Vec::new();
    let mut pos_is_cell_path: Vec<bool> = Vec::new();
    let mut pos_is_single_non_glob: Vec<bool> = Vec::new();
    let mut pos_arg_types: Vec<Type> = Vec::new();
    let mut named_vals: BTreeMap<String, Option<AbsVal>> = BTreeMap::new();
    let mut named_is_cell_path: BTreeSet<String> = BTreeSet::new();
    let mut named_is_single_non_glob: BTreeMap<String, bool> = BTreeMap::new();
    let mut named_arg_types: BTreeMap<String, Type> = BTreeMap::new();
    for arg in &call.arguments {
        match arg {
            Argument::Positional(e) | Argument::Unknown(e) => {
                pos_is_cell_path.push(is_literal_cell_path_expr(e));
                pos_is_single_non_glob.push(expr_is_single_non_glob_token(ctx.prog, e));
                pos_arg_types.push(e.ty.clone());
                pos_vals.push(eval_expr(ctx, e, None, scope, guard, state, false));
                pos_is_spread.push(false);
            }
            Argument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                if let Some(arr) = v.as_known().and_then(|v| v.as_list().ok()) {
                    for item in arr {
                        pos_is_single_non_glob.push(!matches!(
                            item,
                            Value::Glob {
                                no_expand: false,
                                ..
                            }
                        ));
                        pos_arg_types.push(item.get_type());
                        pos_vals.push(AbsVal::Known(item.clone()));
                        pos_is_spread.push(false);
                        pos_is_cell_path.push(false);
                    }
                } else {
                    pos_vals.push(v);
                    pos_is_spread.push(true);
                    pos_is_cell_path.push(false);
                    pos_is_single_non_glob.push(false);
                    pos_arg_types.push(Type::Any);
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
                if val_e.as_ref().is_some_and(is_literal_cell_path_expr) {
                    named_is_cell_path.insert(key.clone());
                }
                named_is_single_non_glob.insert(
                    key.clone(),
                    val_e
                        .as_ref()
                        .is_some_and(|e| expr_is_single_non_glob_token(ctx.prog, e)),
                );
                if let Some(e) = val_e {
                    named_arg_types.insert(key.clone(), e.ty.clone());
                }
                let evaluated = val_e
                    .as_ref()
                    .map(|e| eval_expr(ctx, e, None, scope, guard, state, false));
                named_vals.insert(key, evaluated);
            }
        }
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
                .is_none_or(|s| s.start < ctx.prog.base_offset)
        });
        if has_usage_attr || is_imported {
            let mut concrete_args: Vec<String> =
                subwords.iter().map(|s| (*s).to_string()).collect();
            let mut residual_args: Vec<String> =
                subwords.iter().map(|s| (*s).to_string()).collect();
            for ((v, is_spread), is_single) in pos_vals
                .iter()
                .zip(pos_is_spread.iter().copied())
                .zip(pos_is_single_non_glob.iter().copied())
            {
                if is_spread {
                    match v.try_to_nu_expr() {
                        Ok(text) => residual_args.push(format_spread_arg(&text)),
                        Err(reason) => state.push_unsupported(reason),
                    }
                    concrete_args.push(UNKNOWN_SPREAD_ARG.into());
                } else {
                    v.push_external_arg(is_single, &mut concrete_args, &mut residual_args, state);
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
                                AbsVal::Known(item.clone()).push_external_arg(
                                    !matches!(
                                        item,
                                        Value::Glob {
                                            no_expand: false,
                                            ..
                                        }
                                    ),
                                    &mut concrete_args,
                                    &mut residual_args,
                                    state,
                                );
                            }
                            continue;
                        }
                        concrete_args.push(flag.clone());
                        residual_args.push(flag);
                        v.push_external_arg(
                            named_is_single_non_glob.get(k).copied().unwrap_or(false),
                            &mut concrete_args,
                            &mut residual_args,
                            state,
                        );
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

    // 2. Check custom user `def` (either statically pure/@const -> fold! or effectful -> specialize inline!).
    if let Some(bid) = decl.block_id()
        && !ctx.inlining.contains(&call.decl_id)
    {
        let has_unresolved_spread = pos_is_spread.iter().any(|&s| s);
        if has_unresolved_spread {
            let mut fn_scope = EnvScope::default();
            ctx.inlining.insert(call.decl_id);
            let _ = eval_def_body(ctx, bid, &mut fn_scope, pipe_in, guard, state, false);
            ctx.inlining.remove(&call.decl_id);
            state.push_unsupported(format!(
                "helper `{name}` called with unresolved spread cannot be reduced into a self-contained residual"
            ));
            return AbsVal::Unknown(format_builtin_call(
                &name,
                &pos_vals,
                &pos_is_spread,
                &pos_is_cell_path,
                &named_vals,
                &named_is_cell_path,
                state,
            ));
        }

        let sig = decl.signature();
        let mut fn_scope = EnvScope::default();
        let mut param_checks: Vec<String> = Vec::new();
        let mut bind_checked_param = |var_id: Option<VarId>,
                                      param_label: &str,
                                      mut val: AbsVal,
                                      arg_ty: Option<&Type>,
                                      fn_scope: &mut EnvScope,
                                      state: &mut PevalState| {
            let param_ty = var_id.map(|id| ctx.prog.working_set.get_variable(id).ty.clone());
            if let Some(ty) = param_ty
                && ty != Type::Any
            {
                if let AbsVal::Known(ref v) = val {
                    if ty == Type::Glob {
                        match v {
                            Value::String { val: s, .. } | Value::Glob { val: s, .. } => {
                                val = AbsVal::Known(Value::glob(s.clone(), false, v.span()));
                            }
                            _ => {
                                state.push_unsupported(format!(
                                        "helper `{name}` parameter `{param_label}: glob` rejects concrete value of type `{}` at runtime",
                                        v.get_type()
                                    ));
                                val = AbsVal::Unknown(None);
                            }
                        }
                    } else if !v.is_assignable_to(&ty) {
                        state.push_unsupported(format!(
                                "helper `{name}` parameter `{param_label}: {ty}` rejects concrete value of type `{}` at runtime",
                                v.get_type()
                            ));
                        val = AbsVal::Unknown(None);
                    }
                } else {
                    let caller_satisfies =
                        arg_ty.is_some_and(|t| *t != Type::Any && t.is_subtype_of(&ty));
                    if !caller_satisfies {
                        match (try_format_nu_type(&ty), val.try_to_nu_expr()) {
                            (Some(ty_str), Ok(arg_src)) if !arg_src.is_empty() => {
                                let check_var = format!("__nusage_arg_{}", param_checks.len());
                                param_checks.push(format!("let {check_var}: {ty_str} = {arg_src}"));
                                val = val.with_source(format!("${check_var}"));
                            }
                            (None, _) => {
                                state.push_unsupported(format!(
                                        "helper `{name}` parameter `{param_label}` requires runtime type `{ty}` that cannot be faithfully preserved in a residual"
                                    ));
                                val = AbsVal::Unknown(None);
                            }
                            (_, Err(reason)) => {
                                state.push_unsupported(reason);
                                val = AbsVal::Unknown(None);
                            }
                            (_, Ok(_)) => {
                                state.push_unsupported(format!(
                                        "helper `{name}` parameter `{param_label}: {ty}` could not preserve runtime type check in residual"
                                    ));
                                val = AbsVal::Unknown(None);
                            }
                        }
                    }
                }
            }
            fn_scope.set(var_id, val);
        };
        for (p_idx, p) in sig
            .required_positional
            .iter()
            .chain(sig.optional_positional.iter())
            .enumerate()
        {
            let (val, arg_ty) = match pos_vals.get(p_idx) {
                Some(v) => (v.clone(), pos_arg_types.get(p_idx)),
                None => (
                    p.default_value
                        .clone()
                        .map(AbsVal::Known)
                        .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown()))),
                    None,
                ),
            };
            bind_checked_param(p.var_id, &p.name, val, arg_ty, &mut fn_scope, state);
        }
        for f in &sig.named {
            if f.long == "help" {
                continue;
            }
            let short_key = f.short.map(|c| c.to_string());
            let (val, arg_ty) = match named_vals
                .get(&f.long)
                .or_else(|| short_key.as_ref().and_then(|s| named_vals.get(s)))
            {
                Some(Some(v)) => (
                    v.clone(),
                    named_arg_types
                        .get(&f.long)
                        .or_else(|| short_key.as_ref().and_then(|s| named_arg_types.get(s))),
                ),
                Some(None) => (AbsVal::Known(Value::bool(true, Span::unknown())), None),
                None => (
                    f.default_value
                        .clone()
                        .map(AbsVal::Known)
                        .unwrap_or_else(|| {
                            if f.arg.is_none() {
                                AbsVal::Known(Value::bool(false, Span::unknown()))
                            } else {
                                AbsVal::Known(Value::nothing(Span::unknown()))
                            }
                        }),
                    None,
                ),
            };
            bind_checked_param(f.var_id, &f.long, val, arg_ty, &mut fn_scope, state);
        }

        let helper_block = ctx.prog.working_set.get_block(bid).clone();
        if block_contains_loop_control_flow(&ctx.prog.working_set, &helper_block, true)
            == Some("return")
        {
            ctx.inlining.insert(call.decl_id);
            let _ = eval_def_body(ctx, bid, &mut fn_scope, pipe_in, guard, state, false);
            ctx.inlining.remove(&call.decl_id);
            state.push_unsupported(format!(
                "helper `{name}` containing `return` cannot be inlined into a self-contained residual"
            ));
            return AbsVal::Unknown(None);
        }

        let is_pure = ctx.pure_decls.contains(&call.decl_id);
        let all_known = param_checks.is_empty()
            && pos_vals.iter().all(|v| v.as_known().is_some())
            && named_vals
                .values()
                .all(|v| v.as_ref().is_none_or(|a| a.as_known().is_some()))
            && pipe_in.is_none_or(|p| p.as_known().is_some());

        if is_pure && all_known {
            ctx.inlining.insert(call.decl_id);
            let mut scratch = PevalState::default();
            let (result, _) =
                eval_def_body(ctx, bid, &mut fn_scope, pipe_in, guard, &mut scratch, false);
            ctx.inlining.remove(&call.decl_id);
            if result.as_known().is_some()
                && scratch.calls.is_empty()
                && scratch.unsupported_reasons.is_empty()
                && scratch.missing_requirements.is_empty()
            {
                state.folded_const_calls += 1;
                return result;
            }
        }

        // Specialize helper inline so callers see live calls, env reads, and effects cleanly.
        // Evaluate with `emit_stmt = false` so multi-statement helpers stay scoped and never drop
        // their final value expression behind preceding emitted statements.
        let calls_before = state.calls.len();
        let stmts_before = state.statements.len();
        ctx.inlining.insert(call.decl_id);
        let (res, _) = eval_def_body(ctx, bid, &mut fn_scope, pipe_in, guard, state, false);
        ctx.inlining.remove(&call.decl_id);
        let produced_calls = state.calls.len() > calls_before;
        let emitted = state.statements.len() > stmts_before;
        if !param_checks.is_empty() {
            match res.try_to_nu_expr() {
                Ok(body_src) => {
                    let mut parts = param_checks;
                    parts.push(if body_src.is_empty() {
                        "null".into()
                    } else {
                        body_src
                    });
                    let wrapped = format!("({})", parts.join("; "));
                    if emit_stmt && !produced_calls && !emitted {
                        state.statements.push(wrapped.clone());
                    }
                    return AbsVal::Unknown(Some(wrapped));
                }
                Err(reason) => {
                    state.push_unsupported(reason);
                    return AbsVal::Unknown(None);
                }
            }
        }
        if produced_calls && !emitted && !emit_stmt {
            state.push_unsupported(format!(
                "helper `{name}` performs effects that could not be faithfully emitted into a self-contained residual"
            ));
        }
        return res;
    }

    // 2b. Handle `run <script>` by inspecting the target script's live requirements and effects.
    if name == "run" {
        state.mutated_env_keys.insert("last_exit_code".into());
        let raw_target = pos_vals.first().and_then(|v| v.as_string_val());
        if let Some(raw_path) = &raw_target
            && let Some(resolved_path) = resolve_run_script(
                raw_path,
                ctx.prog.file.as_deref(),
                ctx.workspace_root,
                ctx.nu_lib_dirs,
            )
        {
            if ctx.visited_files.insert(resolved_path.clone())
                && let Ok(child_src) = std::fs::read_to_string(&resolved_path)
            {
                eval_run_child(ctx, &resolved_path, &child_src, line, guard, state);
            }
            state.push_unsupported(format!(
                "`run {raw_path}` executes another script whose runtime result cannot be folded into a self-contained residual"
            ));
            return AbsVal::Unknown(format_builtin_call(
                &name,
                &pos_vals,
                &pos_is_spread,
                &pos_is_cell_path,
                &named_vals,
                &named_is_cell_path,
                state,
            ));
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
        return AbsVal::Unknown(format_builtin_call(
            &name,
            &pos_vals,
            &pos_is_spread,
            &pos_is_cell_path,
            &named_vals,
            &named_is_cell_path,
            state,
        ));
    }

    // 2c. Handle dynamic closure invocation (`do`), binding closure arguments to the target's parameters.
    if name == "do" {
        let target_bid = pos_vals.first().and_then(|target| match target {
            AbsVal::Closure { bid, .. } => Some(*bid),
            AbsVal::Known(Value::Closure { val, .. })
                if val.block_id.get() < ctx.prog.working_set.num_blocks() =>
            {
                Some(val.block_id)
            }
            _ => None,
        });
        if let Some(bid) = target_bid
            && ctx.inlining_blocks.insert(bid)
        {
            let sig = ctx.prog.working_set.get_block(bid).signature.clone();
            let mut closure_scope = scope.clone();
            let extra_vals = pos_vals.get(1..).unwrap_or(&[]);
            let extra_spreads = pos_is_spread.get(1..).unwrap_or(&[]);
            let first_spread = extra_spreads.iter().position(|&s| s);
            let param_count = sig.required_positional.len() + sig.optional_positional.len();
            for (p_idx, p) in sig
                .required_positional
                .iter()
                .chain(sig.optional_positional.iter())
                .enumerate()
            {
                let val = if first_spread.is_some_and(|sp| p_idx >= sp) {
                    AbsVal::Unknown(None)
                } else {
                    extra_vals
                        .get(p_idx)
                        .cloned()
                        .or_else(|| p.default_value.clone().map(AbsVal::Known))
                        .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())))
                };
                closure_scope.set(p.var_id, val);
            }
            if let Some(rest) = &sig.rest_positional {
                if first_spread.is_some() {
                    closure_scope.set(rest.var_id, AbsVal::Unknown(None));
                } else {
                    let rest_items: Vec<AbsVal> =
                        extra_vals.iter().skip(param_count).cloned().collect();
                    let rest_val = if rest_items.iter().all(|v| v.as_known().is_some()) {
                        AbsVal::Known(Value::list(
                            rest_items
                                .iter()
                                .filter_map(|v| v.as_known().cloned())
                                .collect(),
                            Span::unknown(),
                        ))
                    } else {
                        AbsVal::List {
                            items: rest_items,
                            source: None,
                        }
                    };
                    closure_scope.set(rest.var_id, rest_val);
                }
            }
            let _ = eval_def_body(ctx, bid, &mut closure_scope, pipe_in, guard, state, false);
            ctx.inlining_blocks.remove(&bid);
        } else {
            state.mutated_all_env = true;
        }
        state.mutated_env_keys.insert("last_exit_code".into());
        state.calls.push(ConcreteCall {
            phase: if guard.is_none() { "must" } else { "may" }.into(),
            kind: EffectKind::Unknown,
            authority: "nu:dynamic".into(),
            command: "do".into(),
            args: pos_vals
                .iter()
                .map(|v| v.as_string_val().unwrap_or_else(|| "<closure>".into()))
                .collect(),
            escaped: false,
            guard: guard.map(str::to_string),
            line,
        });
        state.push_unsupported(
            "dynamic closure invocation `do` cannot be reduced into a self-contained residual"
                .into(),
        );
        return AbsVal::Unknown(format_builtin_call(
            &name,
            &pos_vals,
            &pos_is_spread,
            &pos_is_cell_path,
            &named_vals,
            &named_is_cell_path,
            state,
        ));
    }

    // 3. Try folding pure Nushell builtins when inputs & args are concrete (never with unresolved spreads).
    let has_unresolved_spread = pos_is_spread.iter().any(|&s| s);
    if !has_unresolved_spread
        && let Some(folded) = try_fold_builtin(&name, pipe_in, &pos_vals, &named_vals)
    {
        return AbsVal::Known(folded);
    }

    // `echo` with a single non-spread argument passes through values (including closures/records)
    // without invoking them, so `echo $cb | describe` stays pure while `let f = (echo $cb); do $f`
    // still resolves `$f` to `$cb`. Spread arguments (`echo ...($xs)`) unpack dynamically at
    // runtime (e.g. a 1-element list becomes a scalar, not a list) and must NEVER be forwarded.
    if name == "echo" && named_vals.is_empty() && pos_vals.len() == 1 && !pos_is_spread[0] {
        return pos_vals.into_iter().next().unwrap();
    }

    // 4. Builtin effect lookup (FS reads/writes, named path flags, `http *`, `date now`, higher-order callbacks, etc.).
    let sig = decl.signature();
    let pos_paths: Vec<OwnedBuiltinPath> =
        if matches!(name.as_str(), "path exists" | "path type" | "path expand")
            && pos_vals.is_empty()
        {
            vec![pipe_in.map_or(OwnedBuiltinPath::Dynamic, abs_val_builtin_path)]
        } else {
            pos_vals
                .iter()
                .zip(pos_is_spread.iter().copied())
                .map(|(v, is_spread)| {
                    if is_spread {
                        OwnedBuiltinPath::Dynamic
                    } else {
                        abs_val_builtin_path(v)
                    }
                })
                .collect()
        };
    let mut extra_reads: Vec<OwnedBuiltinPath> = Vec::new();
    let mut extra_writes: Vec<OwnedBuiltinPath> = Vec::new();
    for (k, v_opt) in &named_vals {
        let short = (k.len() == 1).then_some(k.as_str());
        if let Some(flag_kind) = classify_fs_named_flag(&name, &sig, k, short) {
            let path = v_opt
                .as_ref()
                .map_or(OwnedBuiltinPath::Dynamic, abs_val_builtin_path);
            match flag_kind {
                FsNamedFlag::Read => extra_reads.push(path),
                FsNamedFlag::Write => extra_writes.push(path),
            }
        }
    }
    let path_refs: Vec<BuiltinPath<'_>> = pos_paths.iter().map(OwnedBuiltinPath::as_ref).collect();
    let read_refs: Vec<BuiltinPath<'_>> =
        extra_reads.iter().map(OwnedBuiltinPath::as_ref).collect();
    let write_refs: Vec<BuiltinPath<'_>> =
        extra_writes.iter().map(OwnedBuiltinPath::as_ref).collect();
    let mut eff = lookup_builtin_effect_typed(
        &name,
        &path_refs,
        &read_refs,
        &write_refs,
        ctx.workspace_root,
    );

    // Invalidate ambient `$env` facts BEFORE evaluating callback bodies (so `with-env` /
    // `export-env` closures never fold stale outer `--var` values) and invalidate `pwd` / `oldpwd`
    // case-insensitively on directory changes (`cd`).
    if matches!(
        name.as_str(),
        "load-env" | "hide-env" | "export-env" | "with-env" | "source-env"
    ) || name.starts_with("overlay ")
    {
        state.mutated_all_env = true;
    } else if name == "cd" {
        state.mutated_env_keys.insert("pwd".into());
        state.mutated_env_keys.insert("oldpwd".into());
    } else if matches!(
        name.as_str(),
        "complete"
            | "run-external"
            | "exec"
            | "source"
            | "eval"
            | "run-internal"
            | "tee"
            | "watch"
            | "job spawn"
            | "start"
    ) || eff.kind == EffectKind::Unknown
    {
        state.mutated_env_keys.insert("last_exit_code".into());
    }

    // Only inspect and evaluate callback arguments on builtins that can actually invoke a closure
    // (higher-order / non-pure builtins plus `accepts_optional_closure_callback`). Value-passing
    // pure builtins like `echo` or `describe` never execute closure values passed through them.
    let may_invoke_callbacks =
        eff.kind != EffectKind::Pure || accepts_optional_closure_callback(&name);
    if may_invoke_callbacks {
        let mut closure_bids: Vec<BlockId> = Vec::new();
        for val in pos_vals
            .iter()
            .chain(named_vals.values().filter_map(|v| v.as_ref()))
        {
            val.collect_closures(&mut closure_bids);
        }
        for arg in &call.arguments {
            match arg {
                Argument::Positional(e)
                | Argument::Unknown(e)
                | Argument::Spread(e)
                | Argument::Named((_, _, Some(e))) => {
                    collect_nested_block_ids(e, &mut closure_bids)
                }
                Argument::Named((_, _, None)) => {}
            }
        }
        for &bid in &closure_bids {
            let cb_guard = join_guard(guard, &name);
            let mut closure_scope = scope.clone();
            let _ = eval_def_body(
                ctx,
                bid,
                &mut closure_scope,
                None,
                Some(&cb_guard),
                state,
                false,
            );
        }

        let has_closure_val = !closure_bids.is_empty()
            || pos_vals
                .iter()
                .chain(named_vals.values().filter_map(|v| v.as_ref()))
                .any(AbsVal::contains_closure);
        let has_unknown_cb = accepts_optional_closure_callback(&name)
            && pos_vals
                .iter()
                .chain(named_vals.values().filter_map(|v| v.as_ref()))
                .any(AbsVal::contains_unknown);
        if (has_closure_val || has_unknown_cb) && eff.kind == EffectKind::Pure {
            eff.kind = EffectKind::Unknown;
            eff.authority = format!("nu:higher-order:{name}");
        }
    }

    let residual_call = format_builtin_call(
        &name,
        &pos_vals,
        &pos_is_spread,
        &pos_is_cell_path,
        &named_vals,
        &named_is_cell_path,
        state,
    );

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
        let concrete_args: Vec<String> = pos_vals
            .iter()
            .map(|v| v.as_string_val().unwrap_or_else(|| "<unknown>".into()))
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
        if emit_stmt && let Some(ref text) = residual_call {
            state.statements.push(text.clone());
        }
    }

    AbsVal::Unknown(residual_call)
}

fn redirection_has_file(redir: &PipelineRedirection) -> bool {
    match redir {
        PipelineRedirection::Single { target, .. } => {
            matches!(target, RedirectionTarget::File { .. })
        }
        PipelineRedirection::Separate { out, err } => {
            matches!(out, RedirectionTarget::File { .. })
                || matches!(err, RedirectionTarget::File { .. })
        }
    }
}

fn pipe_op_for_redirection(redir: Option<&PipelineRedirection>) -> &'static str {
    match redir {
        Some(PipelineRedirection::Single {
            source: RedirectionSource::Stderr,
            target: RedirectionTarget::Pipe { .. },
        })
        | Some(PipelineRedirection::Separate {
            err: RedirectionTarget::Pipe { .. },
            ..
        }) => " e>| ",
        Some(PipelineRedirection::Single {
            source: RedirectionSource::StdoutAndStderr,
            target: RedirectionTarget::Pipe { .. },
        }) => " o+e>| ",
        _ => " | ",
    }
}

fn has_non_stdout_pipe_routing(redir: Option<&PipelineRedirection>) -> bool {
    matches!(
        redir,
        Some(PipelineRedirection::Single {
            source: RedirectionSource::Stderr | RedirectionSource::StdoutAndStderr,
            target: RedirectionTarget::Pipe { .. },
        }) | Some(PipelineRedirection::Separate {
            err: RedirectionTarget::Pipe { .. },
            ..
        })
    )
}

fn join_residual_stages(stages: &[(String, &'static str)]) -> String {
    let mut joined = String::new();
    for (i, (stage, _)) in stages.iter().enumerate() {
        if i > 0 {
            joined.push_str(stages[i - 1].1);
        }
        joined.push_str(stage);
    }
    joined
}

fn eval_redirection_target(
    ctx: &mut PevalCtx<'_>,
    source: RedirectionSource,
    target: &RedirectionTarget,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> Option<String> {
    let RedirectionTarget::File { expr, append, span } = target else {
        return None;
    };
    let val = eval_expr(ctx, expr, None, scope, guard, state, false);
    let typed_path = abs_val_builtin_path(&val);
    let ext = typed_path
        .as_ref()
        .is_external("redirection", ctx.workspace_root);
    let path = typed_path.as_str().map(str::to_string);
    if let Some(ref p) = path {
        state.writes.insert(p.clone());
    }
    state.calls.push(ConcreteCall {
        phase: if guard.is_none() { "must" } else { "may" }.into(),
        kind: if ext {
            EffectKind::Mutate
        } else {
            EffectKind::Write
        },
        authority: if ext { "external-fs" } else { "workspace" }.into(),
        command: "redirection".into(),
        args: vec![path.unwrap_or_else(|| "<unknown>".into())],
        escaped: false,
        guard: guard.map(str::to_string),
        line: ctx.prog.line_of(*span),
    });
    let op = match (source, *append) {
        (RedirectionSource::Stdout, false) => "o>",
        (RedirectionSource::Stdout, true) => "o>>",
        (RedirectionSource::Stderr, false) => "e>",
        (RedirectionSource::Stderr, true) => "e>>",
        (RedirectionSource::StdoutAndStderr, false) => "o+e>",
        (RedirectionSource::StdoutAndStderr, true) => "o+e>>",
    };
    match val.try_to_nu_expr() {
        Ok(dest) => Some(format!("{op} {}", format_arg_val(&val, &dest))),
        Err(reason) => {
            state.push_unsupported(reason);
            None
        }
    }
}

fn eval_redirection(
    ctx: &mut PevalCtx<'_>,
    redir: &PipelineRedirection,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> Option<String> {
    let mut parts = Vec::new();
    match redir {
        PipelineRedirection::Single { source, target } => {
            if let Some(part) = eval_redirection_target(ctx, *source, target, scope, guard, state) {
                parts.push(part);
            }
        }
        PipelineRedirection::Separate { out, err } => {
            if let Some(part) =
                eval_redirection_target(ctx, RedirectionSource::Stdout, out, scope, guard, state)
            {
                parts.push(part);
            }
            if let Some(part) =
                eval_redirection_target(ctx, RedirectionSource::Stderr, err, scope, guard, state)
            {
                parts.push(part);
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn collect_nested_block_ids(expr: &Expression, out: &mut Vec<BlockId>) {
    match &expr.expr {
        Expr::Closure(bid) | Expr::RowCondition(bid) => {
            if !out.contains(bid) {
                out.push(*bid);
            }
        }
        Expr::Keyword(kw) => collect_nested_block_ids(&kw.expr, out),
        Expr::AttributeBlock(ab) => collect_nested_block_ids(&ab.item, out),
        Expr::List(items) => {
            for item in items {
                collect_nested_block_ids(item.expr(), out);
            }
        }
        Expr::Record(items) => {
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        collect_nested_block_ids(k, out);
                        collect_nested_block_ids(v, out);
                    }
                    RecordItem::Spread(_, e) => collect_nested_block_ids(e, out),
                }
            }
        }
        _ => {}
    }
}

fn eval_if(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> AbsVal {
    let mut args = call.positional_iter();
    let Some(cond_e) = args.next() else {
        return AbsVal::Known(Value::nothing(Span::unknown()));
    };
    let then = args.next();
    let otherwise = args.next();
    let cond = eval_expr(ctx, cond_e, None, scope, guard, state, false);
    if let Some(b) = cond.as_bool() {
        state.pruned_branches += 1;
        return (if b { then } else { otherwise })
            .map(|branch| eval_expr(ctx, branch, None, &mut scope.clone(), guard, state, false))
            .unwrap_or(AbsVal::Known(Value::nothing(Span::unknown())));
    }

    // Each arm is an expression. Its block keeps any preceding statements
    // together with the value of its last pipeline, even inside another call.
    let cond = match cond.try_to_nu_expr() {
        Ok(text) => text,
        Err(reason) => {
            state.push_unsupported(reason);
            return AbsVal::Unknown(None);
        }
    };
    let Some(then) = then else {
        return AbsVal::Unknown(None);
    };
    let yes_val = eval_expr(
        ctx,
        then,
        None,
        &mut scope.clone(),
        Some(&join_guard(guard, &cond)),
        state,
        false,
    );
    let no_val = otherwise.map(|other| {
        eval_expr(
            ctx,
            other,
            None,
            &mut scope.clone(),
            Some(&join_guard(guard, &format!("not ({cond})"))),
            state,
            false,
        )
    });
    let yes = match yes_val.try_to_nu_expr() {
        Ok(text) => text,
        Err(reason) => {
            state.push_unsupported(reason);
            return AbsVal::Unknown(None);
        }
    };
    let mut source = format!("if ({cond}) {{ {yes} }}");
    if let Some(no_val) = no_val {
        let no = match no_val.try_to_nu_expr() {
            Ok(text) => text,
            Err(reason) => {
                state.push_unsupported(reason);
                return AbsVal::Unknown(None);
            }
        };
        source.push_str(&format!(" else {{ {no} }}"));
    }
    AbsVal::Unknown(Some(source))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchOutcome {
    DefiniteMatch,
    DefiniteNoMatch,
    Unknown,
}

fn eval_match(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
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
    if let Some(k) = scrut_val.as_known() {
        for (idx, (pat, body)) in arms.iter().enumerate() {
            let mut bound = scope.clone();
            match pattern_matches(&ctx.prog.working_set, pat, k, &mut bound) {
                MatchOutcome::DefiniteNoMatch => continue,
                MatchOutcome::DefiniteMatch => {
                    if let Some(guard_expr) = &pat.guard {
                        let calls_before = state.calls.len();
                        let stmts_before = state.statements.len();
                        let gval =
                            eval_expr(ctx, guard_expr, None, &mut bound, guard, state, false);
                        let guard_effectful = state.calls.len() > calls_before
                            || state.statements.len() > stmts_before;
                        if !guard_effectful && gval.as_bool() == Some(true) {
                            state.pruned_branches += arms.len().saturating_sub(1);
                            return eval_expr(ctx, body, None, &mut bound, guard, state, false);
                        }
                        if !guard_effectful && gval.as_bool() == Some(false) {
                            continue;
                        }
                        // Effectful or dynamic guard: audit this arm's body and all remaining arms
                        // without leaking sub-arm statements into the top-level residual.
                        let pat_src = ctx.prog.span_text(pat.span);
                        let arm_guard = join_guard(guard, &format!("match {pat_src}"));
                        let _ =
                            eval_expr(ctx, body, None, &mut bound, Some(&arm_guard), state, false);
                        for (rem_pat, rem_body) in &arms[idx + 1..] {
                            let rem_src = ctx.prog.span_text(rem_pat.span);
                            let rem_guard = join_guard(guard, &format!("match {rem_src}"));
                            let mut rem_scope = scope.clone();
                            if let Some(rg) = &rem_pat.guard {
                                let _ = eval_expr(
                                    ctx,
                                    rg,
                                    None,
                                    &mut rem_scope,
                                    Some(&rem_guard),
                                    state,
                                    false,
                                );
                            }
                            let _ = eval_expr(
                                ctx,
                                rem_body,
                                None,
                                &mut rem_scope,
                                Some(&rem_guard),
                                state,
                                false,
                            );
                        }
                        state.push_unsupported(
                            "`match` with effectful or dynamic guard cannot be reduced into a self-contained residual"
                                .into(),
                        );
                        return AbsVal::Unknown(None);
                    }
                    state.pruned_branches += arms.len().saturating_sub(1);
                    return eval_expr(ctx, body, None, &mut bound, guard, state, false);
                }
                MatchOutcome::Unknown => {
                    for (rem_pat, rem_body) in &arms[idx..] {
                        let rem_src = ctx.prog.span_text(rem_pat.span);
                        let rem_guard = join_guard(guard, &format!("match {rem_src}"));
                        let mut rem_scope = scope.clone();
                        if let Some(rg) = &rem_pat.guard {
                            let _ = eval_expr(
                                ctx,
                                rg,
                                None,
                                &mut rem_scope,
                                Some(&rem_guard),
                                state,
                                false,
                            );
                        }
                        let _ = eval_expr(
                            ctx,
                            rem_body,
                            None,
                            &mut rem_scope,
                            Some(&rem_guard),
                            state,
                            false,
                        );
                    }
                    state.push_unsupported(
                        "unresolved `match` pattern cannot be reduced into a self-contained residual"
                            .into(),
                    );
                    return AbsVal::Unknown(None);
                }
            }
        }
        state.pruned_branches += arms.len();
        return AbsVal::Known(Value::nothing(Span::unknown()));
    }

    // Sound widening: scrutinee unknown -> visit every arm (including guards) under `may` guard
    // without leaking branch statements into the top-level residual.
    for (pat, body) in arms {
        let pat_src = ctx.prog.span_text(pat.span);
        let arm_guard = join_guard(guard, &format!("match {pat_src}"));
        let mut arm_scope = scope.clone();
        if let Some(g) = &pat.guard {
            let _ = eval_expr(ctx, g, None, &mut arm_scope, Some(&arm_guard), state, false);
        }
        let _ = eval_expr(
            ctx,
            body,
            None,
            &mut arm_scope,
            Some(&arm_guard),
            state,
            false,
        );
    }
    state.push_unsupported(
        "unresolved `match` cannot be reduced into a self-contained residual".into(),
    );
    AbsVal::Unknown(None)
}

fn pattern_matches(
    working_set: &StateWorkingSet<'_>,
    pat: &MatchPattern,
    val: &Value,
    scope: &mut EnvScope,
) -> MatchOutcome {
    match &pat.pattern {
        Pattern::IgnoreValue => MatchOutcome::DefiniteMatch,
        Pattern::Variable(vid) => {
            scope.set(Some(*vid), AbsVal::Known(val.clone()));
            MatchOutcome::DefiniteMatch
        }
        Pattern::Value(v) => match v {
            Value::Range { val: range, .. } => {
                if range.contains(val) {
                    MatchOutcome::DefiniteMatch
                } else {
                    MatchOutcome::DefiniteNoMatch
                }
            }
            _ => {
                if val == v {
                    MatchOutcome::DefiniteMatch
                } else {
                    MatchOutcome::DefiniteNoMatch
                }
            }
        },
        Pattern::Expression(e) => match nu_protocol::eval_const::eval_constant(working_set, e) {
            Ok(Value::Range { val: range, .. }) => {
                if range.contains(val) {
                    MatchOutcome::DefiniteMatch
                } else {
                    MatchOutcome::DefiniteNoMatch
                }
            }
            Ok(pat_val) => {
                if val == &pat_val {
                    MatchOutcome::DefiniteMatch
                } else {
                    MatchOutcome::DefiniteNoMatch
                }
            }
            Err(_) => MatchOutcome::Unknown,
        },
        Pattern::Or(alts) => {
            for (idx, alt) in alts.iter().enumerate() {
                let mut alt_scope = scope.clone();
                match pattern_matches(working_set, alt, val, &mut alt_scope) {
                    MatchOutcome::DefiniteMatch => {
                        let bound_here: HashSet<VarId> = alt.variables().into_iter().collect();
                        for (other_idx, other) in alts.iter().enumerate() {
                            if other_idx == idx {
                                continue;
                            }
                            for var_id in other.variables() {
                                if !bound_here.contains(&var_id) {
                                    alt_scope.set(
                                        Some(var_id),
                                        AbsVal::Known(Value::nothing(Span::unknown())),
                                    );
                                }
                            }
                        }
                        *scope = alt_scope;
                        return MatchOutcome::DefiniteMatch;
                    }
                    MatchOutcome::DefiniteNoMatch => {}
                    MatchOutcome::Unknown => return MatchOutcome::Unknown,
                }
            }
            MatchOutcome::DefiniteNoMatch
        }
        // Any structural (`List`, `Record`), rest, garbage, or unrecognized pattern widens
        // conservatively rather than falsely returning no-match and pruning a reachable arm.
        _ => MatchOutcome::Unknown,
    }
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
    let (vid, vname) = var_decl_info(ctx, var_e);
    let iter_val = eval_expr(ctx, iter_e, None, scope, guard, state, false);
    let mut loop_ctrl = None;
    if let Some(items) = iter_val.as_known().and_then(|v| v.as_list().ok())
        && items.len() <= 16
    {
        loop_ctrl = if items.is_empty() {
            None
        } else {
            expr_contains_loop_control_flow(&ctx.prog.working_set, body_e, false)
        };
        if loop_ctrl.is_none() {
            let start = state.statements.len();
            for item in items {
                let iter_start = state.statements.len();
                let mut iter_scope = scope.clone();
                iter_scope.set(vid, AbsVal::Known(item.clone()));
                let (val, last_emitted) = eval_for_body(ctx, body_e, &mut iter_scope, guard, state);
                if !last_emitted {
                    match val {
                        AbsVal::Unknown(Some(text))
                        | AbsVal::Record {
                            source: Some(text), ..
                        }
                        | AbsVal::List {
                            source: Some(text), ..
                        } if !text.is_empty() => state.statements.push(text),
                        AbsVal::Unknown(None)
                        | AbsVal::Record { source: None, .. }
                        | AbsVal::List { source: None, .. } => state.push_unsupported(
                            "an unrolled `for` loop body could not be preserved in the residual"
                                .into(),
                        ),
                        _ => {}
                    }
                }
                if state.statements.len() > iter_start {
                    let mut iter_stmts = state.statements.split_off(iter_start);
                    // Wrap each unrolled iteration in its own subexpression lexical scope
                    // `(<stmts>; null)` so local bindings (`let`/`mut`/`const`/`def`/`alias`/
                    // `hide`) never leak into the enclosing scope or later iterations, while
                    // outer `mut` updates, `$env` mutations, `cd`, external stdout, and runtime
                    // errors still match Nu's native `for` block semantics identically.
                    if iter_stmts.last().map(String::as_str) != Some("null") {
                        iter_stmts.push("null".into());
                    }
                    state
                        .statements
                        .push(format!("({})", iter_stmts.join("; ")));
                }
            }
            if state.statements.len() > start && !emit_stmt {
                let stmts = state.statements.split_off(start);
                return AbsVal::Unknown(Some(format!("({})", stmts.join("; "))));
            }
            return AbsVal::Known(Value::nothing(Span::unknown()));
        }
    }

    let loop_guard = join_guard(
        guard,
        &format!(
            "for {}",
            iter_val
                .try_to_nu_expr()
                .unwrap_or_else(|_| "<unknown>".into())
        ),
    );
    let mut loop_scope = scope.clone();
    loop_scope.set(
        vid,
        AbsVal::Unknown(vname.as_ref().map(|n| format!("${n}"))),
    );
    let _ = eval_expr(
        ctx,
        body_e,
        None,
        &mut loop_scope,
        Some(&loop_guard),
        state,
        false,
    );
    let reason = match loop_ctrl {
        Some(ctrl) => format!(
            "`for` loop containing `{ctrl}` cannot be reduced into a self-contained residual"
        ),
        None => "unresolved `for` loop cannot be reduced into a self-contained residual".into(),
    };
    state.push_unsupported(reason);
    AbsVal::Unknown(None)
}

fn block_contains_loop_control_flow(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    inside_inner_loop: bool,
) -> Option<&'static str> {
    for pipeline in &block.pipelines {
        for elem in &pipeline.elements {
            if let Some(ctrl) =
                expr_contains_loop_control_flow(working_set, &elem.expr, inside_inner_loop)
            {
                return Some(ctrl);
            }
            if let Some(redir) = &elem.redirection
                && let Some(ctrl) =
                    redirection_contains_loop_control_flow(working_set, redir, inside_inner_loop)
            {
                return Some(ctrl);
            }
        }
    }
    None
}

fn redirection_contains_loop_control_flow(
    working_set: &StateWorkingSet<'_>,
    redir: &PipelineRedirection,
    inside_inner_loop: bool,
) -> Option<&'static str> {
    match redir {
        PipelineRedirection::Single {
            target: RedirectionTarget::File { expr, .. },
            ..
        } => expr_contains_loop_control_flow(working_set, expr, inside_inner_loop),
        PipelineRedirection::Separate { out, err } => {
            if let RedirectionTarget::File { expr, .. } = out
                && let Some(ctrl) =
                    expr_contains_loop_control_flow(working_set, expr, inside_inner_loop)
            {
                return Some(ctrl);
            }
            if let RedirectionTarget::File { expr, .. } = err {
                return expr_contains_loop_control_flow(working_set, expr, inside_inner_loop);
            }
            None
        }
        _ => None,
    }
}

fn try_arg_contains_loop_control_flow(
    working_set: &StateWorkingSet<'_>,
    expr: &Expression,
    inside_inner_loop: bool,
) -> Option<&'static str> {
    match &expr.expr {
        Expr::Keyword(kw) => {
            try_arg_contains_loop_control_flow(working_set, &kw.expr, inside_inner_loop)
        }
        Expr::AttributeBlock(ab) => {
            try_arg_contains_loop_control_flow(working_set, &ab.item, inside_inner_loop)
        }
        Expr::Closure(bid) | Expr::Block(bid) => {
            let block = working_set.get_block(*bid);
            block_contains_loop_control_flow(working_set, block, inside_inner_loop)
        }
        _ => expr_contains_loop_control_flow(working_set, expr, inside_inner_loop),
    }
}

/// Detect `break`/`continue` belonging to an enclosing `for` loop being unrolled (ignoring those owned by nested inner loops or nested definitions/closures) or `return` targeting the enclosing function/script.
fn expr_contains_loop_control_flow(
    working_set: &StateWorkingSet<'_>,
    expr: &Expression,
    inside_inner_loop: bool,
) -> Option<&'static str> {
    match &expr.expr {
        Expr::AttributeBlock(ab) => {
            for attr in &ab.attributes {
                if let Some(ctrl) =
                    expr_contains_loop_control_flow(working_set, &attr.expr, inside_inner_loop)
                {
                    return Some(ctrl);
                }
            }
            expr_contains_loop_control_flow(working_set, &ab.item, inside_inner_loop)
        }
        Expr::Keyword(kw) => {
            expr_contains_loop_control_flow(working_set, &kw.expr, inside_inner_loop)
        }
        Expr::Collect(_, inner) | Expr::UnaryNot(inner) | Expr::UnaryMinus(inner) => {
            expr_contains_loop_control_flow(working_set, inner, inside_inner_loop)
        }
        Expr::ValueWithUnit(vu) => {
            expr_contains_loop_control_flow(working_set, &vu.expr, inside_inner_loop)
        }
        Expr::FullCellPath(fcp) => {
            expr_contains_loop_control_flow(working_set, &fcp.head, inside_inner_loop)
        }
        Expr::BinaryOp(lhs, _, rhs) => {
            expr_contains_loop_control_flow(working_set, lhs, inside_inner_loop)
                .or_else(|| expr_contains_loop_control_flow(working_set, rhs, inside_inner_loop))
        }
        Expr::Range(r) => r
            .from
            .as_ref()
            .and_then(|e| expr_contains_loop_control_flow(working_set, e, inside_inner_loop))
            .or_else(|| {
                r.next.as_ref().and_then(|e| {
                    expr_contains_loop_control_flow(working_set, e, inside_inner_loop)
                })
            })
            .or_else(|| {
                r.to.as_ref().and_then(|e| {
                    expr_contains_loop_control_flow(working_set, e, inside_inner_loop)
                })
            }),
        Expr::Block(bid) | Expr::Subexpression(bid) => {
            let block = working_set.get_block(*bid);
            block_contains_loop_control_flow(working_set, block, inside_inner_loop)
        }
        // Closures and row conditions establish their own return boundary and cannot break or
        // continue an enclosing `for` loop.
        Expr::Closure(_) | Expr::RowCondition(_) => None,
        Expr::MatchBlock(arms) => {
            for (pat, body) in arms {
                if let Some(guard) = &pat.guard
                    && let Some(ctrl) =
                        expr_contains_loop_control_flow(working_set, guard, inside_inner_loop)
                {
                    return Some(ctrl);
                }
                if let Some(ctrl) =
                    expr_contains_loop_control_flow(working_set, body, inside_inner_loop)
                {
                    return Some(ctrl);
                }
            }
            None
        }
        Expr::List(items) => items.iter().find_map(|item| {
            expr_contains_loop_control_flow(working_set, item.expr(), inside_inner_loop)
        }),
        Expr::Table(tbl) => tbl
            .columns
            .iter()
            .find_map(|col| expr_contains_loop_control_flow(working_set, col, inside_inner_loop))
            .or_else(|| {
                tbl.rows.iter().find_map(|row| {
                    row.iter().find_map(|cell| {
                        expr_contains_loop_control_flow(working_set, cell, inside_inner_loop)
                    })
                })
            }),
        Expr::Record(items) => items.iter().find_map(|item| match item {
            RecordItem::Pair(k, v) => {
                expr_contains_loop_control_flow(working_set, k, inside_inner_loop)
                    .or_else(|| expr_contains_loop_control_flow(working_set, v, inside_inner_loop))
            }
            RecordItem::Spread(_, e) => {
                expr_contains_loop_control_flow(working_set, e, inside_inner_loop)
            }
        }),
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => parts
            .iter()
            .find_map(|p| expr_contains_loop_control_flow(working_set, p, inside_inner_loop)),
        Expr::ExternalCall(head, args) => {
            expr_contains_loop_control_flow(working_set, head, inside_inner_loop).or_else(|| {
                args.iter().find_map(|arg| match arg {
                    ExternalArgument::Regular(e) | ExternalArgument::Spread(e) => {
                        expr_contains_loop_control_flow(working_set, e, inside_inner_loop)
                    }
                })
            })
        }
        Expr::Call(call) => {
            let name = working_set.get_decl(call.decl_id).name();
            match name {
                "return" => Some("return"),
                "break" if !inside_inner_loop => Some("break"),
                "continue" if !inside_inner_loop => Some("continue"),
                "break" | "continue" => None,
                "def" | "export def" | "module" | "export module" => None,
                "for" => {
                    let mut pos = 0usize;
                    for arg in &call.arguments {
                        match arg {
                            Argument::Positional(e) | Argument::Unknown(e) => {
                                let inner = pos == 2 || inside_inner_loop;
                                pos += 1;
                                if let Some(ctrl) =
                                    expr_contains_loop_control_flow(working_set, e, inner)
                                {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Spread(e) | Argument::Named((_, _, Some(e))) => {
                                if let Some(ctrl) = expr_contains_loop_control_flow(
                                    working_set,
                                    e,
                                    inside_inner_loop,
                                ) {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Named((_, _, None)) => {}
                        }
                    }
                    None
                }
                "while" => {
                    let mut pos = 0usize;
                    for arg in &call.arguments {
                        match arg {
                            Argument::Positional(e) | Argument::Unknown(e) => {
                                let inner = pos == 1 || inside_inner_loop;
                                pos += 1;
                                if let Some(ctrl) =
                                    expr_contains_loop_control_flow(working_set, e, inner)
                                {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Spread(e) | Argument::Named((_, _, Some(e))) => {
                                if let Some(ctrl) = expr_contains_loop_control_flow(
                                    working_set,
                                    e,
                                    inside_inner_loop,
                                ) {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Named((_, _, None)) => {}
                        }
                    }
                    None
                }
                "loop" => {
                    let mut pos = 0usize;
                    for arg in &call.arguments {
                        match arg {
                            Argument::Positional(e) | Argument::Unknown(e) => {
                                let inner = pos == 0 || inside_inner_loop;
                                pos += 1;
                                if let Some(ctrl) =
                                    expr_contains_loop_control_flow(working_set, e, inner)
                                {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Spread(e) | Argument::Named((_, _, Some(e))) => {
                                if let Some(ctrl) = expr_contains_loop_control_flow(
                                    working_set,
                                    e,
                                    inside_inner_loop,
                                ) {
                                    return Some(ctrl);
                                }
                            }
                            Argument::Named((_, _, None)) => {}
                        }
                    }
                    None
                }
                "try" => call.arguments.iter().find_map(|arg| match arg {
                    Argument::Positional(e)
                    | Argument::Unknown(e)
                    | Argument::Spread(e)
                    | Argument::Named((_, _, Some(e))) => {
                        try_arg_contains_loop_control_flow(working_set, e, inside_inner_loop)
                    }
                    Argument::Named((_, _, None)) => None,
                }),
                _ => call.arguments.iter().find_map(|arg| match arg {
                    Argument::Positional(e)
                    | Argument::Unknown(e)
                    | Argument::Spread(e)
                    | Argument::Named((_, _, Some(e))) => {
                        expr_contains_loop_control_flow(working_set, e, inside_inner_loop)
                    }
                    Argument::Named((_, _, None)) => None,
                }),
            }
        }
        _ => None,
    }
}

fn eval_for_body(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> (AbsVal, bool) {
    match &expr.expr {
        Expr::AttributeBlock(ab) => eval_for_body(ctx, &ab.item, scope, guard, state),
        Expr::Keyword(kw) => eval_for_body(ctx, &kw.expr, scope, guard, state),
        Expr::Block(bid) => {
            let block = ctx.prog.working_set.get_block(*bid).clone();
            eval_block_ref(ctx, &block, scope, None, guard, state, false, true)
        }
        _ => {
            let before = state.statements.len();
            let val = eval_expr(ctx, expr, None, scope, guard, state, true);
            (val, state.statements.len() > before)
        }
    }
}

fn eval_try(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    _emit_stmt: bool,
) -> AbsVal {
    let try_guard = join_guard(guard, "try");
    if let Some(body) = call.positional_iter().next() {
        let mut try_scope = scope.clone();
        let _ = eval_expr(
            ctx,
            body,
            None,
            &mut try_scope,
            Some(&try_guard),
            state,
            false,
        );
    }
    state.mutated_env_keys.insert("last_exit_code".into());
    if let Some(catch_e) = call.positional_iter().nth(1) {
        let catch_guard = join_guard(guard, "catch");
        let mut catch_scope = scope.clone();
        eval_try_clause(ctx, catch_e, &mut catch_scope, Some(&catch_guard), state);
    }
    if let Some(finally_e) = call.positional_iter().nth(2) {
        let finally_guard = join_guard(guard, "finally");
        let mut finally_scope = scope.clone();
        eval_try_clause(
            ctx,
            finally_e,
            &mut finally_scope,
            Some(&finally_guard),
            state,
        );
    }
    state.push_unsupported(
        "`try` control flow cannot be reduced into a self-contained residual".into(),
    );
    AbsVal::Unknown(None)
}

fn eval_try_clause(
    ctx: &mut PevalCtx<'_>,
    expr: &Expression,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) {
    let inner = match &expr.expr {
        Expr::Keyword(kw) => &kw.expr,
        _ => expr,
    };
    match &inner.expr {
        Expr::Closure(bid) | Expr::Block(bid) => {
            let _ = eval_def_body(ctx, *bid, scope, None, guard, state, false);
        }
        _ => {
            let val = eval_expr(ctx, inner, None, scope, guard, state, false);
            match val {
                AbsVal::Closure { bid, .. } => {
                    let _ = eval_def_body(ctx, bid, scope, None, guard, state, false);
                }
                AbsVal::Known(Value::Closure { val: clo, .. })
                    if clo.block_id.get() < ctx.prog.working_set.num_blocks() =>
                {
                    let _ = eval_def_body(ctx, clo.block_id, scope, None, guard, state, false);
                }
                _ => {
                    state.calls.push(ConcreteCall {
                        phase: if guard.is_none() { "must" } else { "may" }.into(),
                        kind: EffectKind::Unknown,
                        authority: "nu:dynamic".into(),
                        command: "try".into(),
                        args: vec![ctx.prog.span_text(inner.span)],
                        escaped: false,
                        guard: guard.map(str::to_string),
                        line: ctx.prog.line_of(inner.span),
                    });
                }
            }
        }
    }
}

fn try_fold_builtin(
    name: &str,
    pipe_in: Option<&AbsVal>,
    pos_vals: &[AbsVal],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
) -> Option<Value> {
    use nu_protocol::{PipelineData, Spanned, Type, eval_const::eval_constant_with_input};
    let span = Span::unknown();
    let input = match pipe_in {
        Some(val) => Some(val.as_known()?),
        None => None,
    };
    if name == "default" && named_vals.is_empty() {
        let v = input?;
        let fallback = pos_vals.first()?.as_known()?;
        if matches!(fallback, Value::Closure { .. }) {
            return None;
        }
        return if v.is_nothing() {
            Some(fallback.clone())
        } else {
            Some(v.clone())
        };
    }
    // Preserve native values through the few scalar folds without a const command.
    if named_vals.is_empty()
        && pos_vals.is_empty()
        && let Some(v) = input
    {
        match name {
            "length" => return Some(Value::int(v.as_list().ok()?.len() as i64, span)),
            "is-empty" => return Some(Value::bool(v.is_empty(), span)),
            "is-not-empty" => return Some(Value::bool(!v.is_empty(), span)),
            "into int" => {
                return match v {
                    Value::Int { .. } => Some(v.clone()),
                    Value::String { val, .. } => Some(Value::int(val.trim().parse().ok()?, span)),
                    Value::Bool { val, .. } => Some(Value::int(i64::from(*val), span)),
                    _ => None,
                };
            }
            "into bool" => {
                return match v {
                    Value::Bool { .. } => Some(v.clone()),
                    Value::String { val, .. } => Some(Value::bool(val.parse().ok()?, span)),
                    _ => None,
                };
            }
            "into string"
                if matches!(
                    v,
                    Value::String { .. }
                        | Value::Int { .. }
                        | Value::Bool { .. }
                        | Value::Float { .. }
                ) =>
            {
                return Some(Value::string(v.coerce_string().ok()?, span));
            }
            _ => {}
        }
    }

    // Only fold the planner's pure builtins, using Nu's own const implementation.
    if !matches!(
        name,
        "echo"
            | "path join"
            | "path dirname"
            | "path basename"
            | "str trim"
            | "str downcase"
            | "str upcase"
            | "str length"
            | "str starts-with"
            | "str ends-with"
            | "str contains"
            | "str join"
            | "str replace"
            | "split row"
            | "first"
            | "last"
    ) {
        return None;
    }
    let mut constants = StateWorkingSet::new(&crate::check::ENGINE);
    let mut call = Call::new(span);
    call.decl_id = constants.find_decl(name.as_bytes())?;
    for v in pos_vals {
        call.add_positional(constant(&mut constants, v.as_known()?));
    }
    for (flag, val) in named_vals {
        let expr = match val {
            Some(val) => Some(constant(&mut constants, val.as_known()?)),
            None => None,
        };
        call.add_named((
            Spanned {
                item: flag.clone(),
                span,
            },
            None,
            expr,
        ));
    }
    let expr = Expression::new_unknown(Expr::Call(Box::new(call)), span, Type::Any);
    let data = input.map_or_else(PipelineData::empty, |v| {
        PipelineData::value(v.clone(), None)
    });
    eval_constant_with_input(&constants, &expr, data)
        .ok()?
        .into_value(span)
        .ok()?
        .unwrap_error()
        .ok()
}

fn is_single_nu_item(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let (tokens, err) = nu_parser::lex(trimmed.as_bytes(), 0, &[], &[], false);
    if err.is_some() {
        return false;
    }
    let mut significant = tokens.into_iter().filter(|t| {
        !matches!(
            t.contents,
            nu_parser::TokenContents::Comment | nu_parser::TokenContents::Eol
        )
    });
    match (significant.next(), significant.next()) {
        (Some(tok), None) => {
            tok.contents == nu_parser::TokenContents::Item
                && tok.span.start == 0
                && tok.span.end == trimmed.len()
        }
        _ => false,
    }
}

fn is_balanced_delimited(trimmed: &str, open: char, close: char) -> bool {
    if !trimmed.starts_with(open) || !trimmed.ends_with(close) || trimmed.len() < 2 {
        return false;
    }
    let inner = &trimmed[open.len_utf8()..trimmed.len() - close.len_utf8()];
    nu_parser::lex(inner.as_bytes(), 0, &[], &[], false)
        .1
        .is_none()
}

/// Return `true` only when `text` is a genuinely atomic non-command Nu expression (already-parenthesized subexpression, variable/cell-path, quoted/interpolated/raw string, list, record/closure, binary literal, or `true`/`false`/`null`).
/// Bare command names such as `whoami`, `version`, or `^whoami` MUST return `false` so argument formatting preserves their parentheses `(...)` instead of turning them into literal strings.
fn is_atomic_nu_expr(text: &str) -> bool {
    let trimmed = text.trim();
    if !is_single_nu_item(trimmed) {
        return false;
    }
    if is_balanced_delimited(trimmed, '(', ')')
        || is_balanced_delimited(trimmed, '[', ']')
        || is_balanced_delimited(trimmed, '{', '}')
    {
        return true;
    }
    if trimmed.starts_with('$') {
        return true;
    }
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
        || (trimmed.starts_with('`') && trimmed.ends_with('`') && trimmed.len() >= 2)
        || (trimmed.starts_with("r#") && trimmed.ends_with('#'))
    {
        return true;
    }
    if (trimmed.starts_with("0x[") || trimmed.starts_with("0b[") || trimmed.starts_with("0o["))
        && trimmed.ends_with(']')
    {
        return true;
    }
    matches!(trimmed, "true" | "false" | "null")
}

fn is_literal_cell_path_expr(expr: &Expression) -> bool {
    match &expr.expr {
        Expr::CellPath(_) => true,
        Expr::Keyword(kw) => is_literal_cell_path_expr(&kw.expr),
        Expr::AttributeBlock(ab) => is_literal_cell_path_expr(&ab.item),
        _ => false,
    }
}

fn format_arg_val(val: &AbsVal, text: &str) -> String {
    let trimmed = text.trim();
    if matches!(
        val,
        AbsVal::CellPath(_)
            | AbsVal::GlobInterp(_)
            | AbsVal::Closure {
                is_row_condition: true,
                ..
            }
    ) || (matches!(val, AbsVal::Known(_)) && is_single_nu_item(trimmed))
        || is_atomic_nu_expr(trimmed)
    {
        trimmed.to_string()
    } else {
        format!("({trimmed})")
    }
}

fn format_spread_arg(text: &str) -> String {
    let trimmed = text.trim();
    if is_atomic_nu_expr(trimmed)
        && (trimmed.starts_with('$') || trimmed.starts_with('(') || trimmed.starts_with('['))
    {
        format!("...{trimmed}")
    } else {
        format!("...({trimmed})")
    }
}

fn format_builtin_call(
    name: &str,
    pos_vals: &[AbsVal],
    pos_is_spread: &[bool],
    pos_is_cell_path: &[bool],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
    named_is_cell_path: &BTreeSet<String>,
    state: &mut PevalState,
) -> Option<String> {
    let mut parts = vec![name.to_string()];
    for (k, v_opt) in named_vals {
        let flag = if k.len() == 1 {
            format!("-{k}")
        } else {
            format!("--{k}")
        };
        match v_opt {
            None => parts.push(flag),
            Some(v) => {
                if named_is_cell_path.contains(k)
                    && let Some(raw) = v.raw_cell_path()
                {
                    parts.push(format!("{flag}={raw}"));
                } else {
                    match v.try_to_nu_expr() {
                        Ok(text) => parts.push(format!("{flag}={}", format_arg_val(v, &text))),
                        Err(reason) => {
                            state.push_unsupported(reason);
                            return None;
                        }
                    }
                }
            }
        }
    }
    for ((v, is_spread), is_cell_path) in pos_vals
        .iter()
        .zip(pos_is_spread.iter().copied())
        .zip(pos_is_cell_path.iter().copied())
    {
        if !is_spread
            && is_cell_path
            && let Some(raw) = v.raw_cell_path()
        {
            parts.push(raw.to_string());
            continue;
        }
        match v.try_to_nu_expr() {
            Ok(text) => {
                if is_spread {
                    parts.push(format_spread_arg(&text));
                } else {
                    parts.push(format_arg_val(v, &text));
                }
            }
            Err(reason) => {
                state.push_unsupported(reason);
                return None;
            }
        }
    }
    Some(parts.join(" "))
}

fn abs_val_builtin_path(v: &AbsVal) -> OwnedBuiltinPath {
    match v {
        AbsVal::Known(Value::Glob {
            val,
            no_expand: false,
            ..
        }) if has_nu_glob_wildcards(val) => OwnedBuiltinPath::Glob(val.clone()),
        AbsVal::Known(Value::Glob { val, .. }) => OwnedBuiltinPath::Literal(val.clone()),
        AbsVal::GlobInterp(_) => OwnedBuiltinPath::Dynamic,
        _ => v
            .as_string_val()
            .map_or(OwnedBuiltinPath::Dynamic, OwnedBuiltinPath::Literal),
    }
}

/// Extract a binding's declared or inferred Nu type `(ty, is_explicit)` for `let`/`mut`/`const`.
///
/// Preserves explicit `: any` annotations (which prevent parse-time `TypeMismatch` in residuals when a subsequent binding narrows the variable with `: string`) as well as any non-`Any` type enforced at runtime by Nu's `StoreVariable`.
fn binding_type_annotation(
    ctx: &PevalCtx<'_>,
    lhs: &Expression,
    after_lhs_end: usize,
    vid: Option<VarId>,
) -> (Option<Type>, bool) {
    if lhs.ty != Type::Any {
        return (Some(lhs.ty.clone()), true);
    }
    // `nu_parser::parse_var_with_opt_type` trims the trailing `:` from `lhs.span` whenever an
    // explicit type annotation (including `: any`) was written in source.
    if lhs.span.end < after_lhs_end
        && ctx
            .prog
            .span_text(Span::new(lhs.span.end, after_lhs_end))
            .starts_with(':')
    {
        return (Some(Type::Any), true);
    }
    if let Some(id) = vid {
        let var_ty = ctx.prog.working_set.get_variable(id).ty.clone();
        if var_ty != Type::Any {
            return (Some(var_ty), false);
        }
    }
    (None, false)
}

fn eval_piped_let(
    ctx: &PevalCtx<'_>,
    expr: &Expression,
    lhs: &Expression,
    pipe_in: Option<&AbsVal>,
    scope: &mut EnvScope,
    state: &mut PevalState,
) -> AbsVal {
    let (vid, vname) = var_decl_info(ctx, lhs);
    let (declared_ty, is_explicit_ty) = binding_type_annotation(ctx, lhs, expr.span.end, vid);
    let enforced_ty = declared_ty.as_ref().filter(|t| **t != Type::Any);

    if let Some(AbsVal::Known(v)) = pipe_in {
        if let Some(ty) = enforced_ty {
            if *ty == Type::Glob {
                match v {
                    Value::String { val: s, .. } | Value::Glob { val: s, .. } => {
                        let coerced = AbsVal::Known(Value::glob(s.clone(), false, v.span()));
                        scope.set(vid, coerced.clone());
                        return coerced;
                    }
                    _ => {
                        let label = vname.as_deref().unwrap_or("_");
                        state.push_unsupported(format!(
                            "binding `${label}: glob` rejects concrete value of type `{}` at runtime",
                            v.get_type()
                        ));
                        scope.set(vid, AbsVal::Unknown(None));
                        return AbsVal::Unknown(None);
                    }
                }
            } else if !v.is_assignable_to(ty) {
                let label = vname.as_deref().unwrap_or("_");
                state.push_unsupported(format!(
                    "binding `${label}: {ty}` rejects concrete value of type `{}` at runtime",
                    v.get_type()
                ));
                scope.set(vid, AbsVal::Unknown(None));
                return AbsVal::Unknown(None);
            }
        }
        let known = AbsVal::Known(v.clone());
        scope.set(vid, known.clone());
        return known;
    }

    let type_suffix: Option<String> = match declared_ty.as_ref() {
        Some(ty) if is_explicit_ty || *ty != Type::Any => match try_format_nu_type(ty) {
            Some(rendered) => Some(format!(": {rendered}")),
            None => {
                let label = vname.as_deref().unwrap_or("_");
                state.push_unsupported(format!(
                    "binding `${label}` requires runtime type `{ty}` that cannot be faithfully preserved in a residual"
                ));
                None
            }
        },
        _ => Some(String::new()),
    };

    if let (Some(vn), Some(suffix)) = (vname.as_deref(), type_suffix.as_deref()) {
        let bound = match pipe_in {
            Some(p) => p.with_source(format!("${vn}")),
            None => AbsVal::Unknown(Some(format!("${vn}"))),
        };
        scope.set(vid, bound);
        AbsVal::Unknown(Some(format!("let {vn}{suffix}")))
    } else {
        scope.set(vid, AbsVal::Unknown(None));
        AbsVal::Unknown(None)
    }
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

fn is_bare_ext_glob(arg: &str) -> bool {
    if arg.is_empty()
        || arg.starts_with('$')
        || arg.starts_with('[')
        || arg.starts_with('{')
        || arg.starts_with("...[")
        || arg.starts_with("...(")
        || arg.starts_with("...$")
    {
        return false;
    }
    let mut bracket_depth = 0usize;
    for ch in arg.chars() {
        match ch {
            '[' => bracket_depth += 1,
            ']' => {
                if bracket_depth == 0 {
                    return false;
                }
                bracket_depth -= 1;
            }
            c if c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '_' | '.' | '/' | ':' | '@' | '=' | '+' | '-' | '*' | '?' | '~'
                ) => {}
            _ => return false,
        }
    }
    bracket_depth == 0
}

fn format_ext_glob_arg(arg: &str) -> String {
    if is_bare_ext_glob(arg) {
        arg.to_string()
    } else if !arg.contains('`') && !arg.chars().any(char::is_control) {
        format!("`{arg}`")
    } else {
        format!(
            "({} | into glob)",
            serde_json::to_string(arg).unwrap_or_else(|_| format!("\"{arg}\""))
        )
    }
}

fn format_ext_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".into();
    }
    let simple = arg.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '@' | '=' | '+' | '-')
    }) && !arg.starts_with('$')
        && !arg.starts_with('~')
        && !has_nu_multidot_segment(arg);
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

fn eval_run_child(
    ctx: &PevalCtx<'_>,
    child_path: &Path,
    child_src: &str,
    call_line: usize,
    guard: Option<&str>,
    state: &mut PevalState,
) {
    let child_engine = build_engine(Some(child_path), ctx.nu_lib_dirs);
    let child_prog = parse_program(&child_engine, child_src, Some(child_path));
    let mut child_scope = EnvScope::default();
    let mut child_state = PevalState::default();
    let mut child_ctx = PevalCtx {
        prog: &child_prog,
        usage: ctx.usage,
        mise: ctx.mise,
        pure_decls: &HashSet::new(),
        catalog: ctx.catalog,
        env_vars: ctx.env_vars,
        workspace_root: ctx.workspace_root,
        nu_lib_dirs: ctx.nu_lib_dirs,
        inlining: HashSet::new(),
        inlining_blocks: HashSet::new(),
        visited_files: ctx.visited_files.clone(),
    };
    if let Some(main_id) = child_prog.entrypoint_decl {
        let sig = child_prog.working_set.get_decl(main_id).signature();
        bind_signature_params(&sig, &serde_json::Map::new(), &mut child_scope);
        if let Some(bid) = child_prog.working_set.get_decl(main_id).block_id() {
            child_ctx.inlining.insert(main_id);
            let _ = eval_def_body(
                &mut child_ctx,
                bid,
                &mut child_scope,
                None,
                guard,
                &mut child_state,
                false,
            );
        }
    } else {
        let root_block = child_prog.root_block.clone();
        let _ = eval_block_ref(
            &mut child_ctx,
            &root_block,
            &mut child_scope,
            None,
            guard,
            &mut child_state,
            true,
            false,
        );
    }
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
    if child_state.mutated_all_env {
        state.mutated_all_env = true;
    }
    state.mutated_env_keys.extend(child_state.mutated_env_keys);
    for mut req in child_state.missing_requirements {
        req.line = call_line;
        push_requirement(&mut state.missing_requirements, req);
    }
    for r in child_state.unsupported_reasons {
        state.push_unsupported(r);
    }
}

/// Verify the emitted canonical residual script parses and compiles cleanly in `nu_parser`.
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
    } else if let Some(first) = working_set.compile_errors.first() {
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
            // `do` remains dynamic. Its capture still needs to be visible.
            ("do { $mise.task.name }", AnalysisKind::Unsupported),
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
    fn clock_dependent_builtins_never_certify_pure() {
        for src in [
            "\"2026-01-01\" | into datetime",
            "\"tomorrow\" | into datetime",
            "seq date -n 3",
            "format date --list",
            "\"12:00\" | format date \"%Y-%m-%d\"",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(!report.analysis.pure, "expected {src} NOT to be pure");
            assert_eq!(
                report.static_audit.verdict, "observe",
                "static verdict for {src}"
            );
            assert_eq!(
                report.partial_eval.verdict, "observe",
                "partial_eval verdict for {src}"
            );
            assert_eq!(
                report.analysis.effect_status,
                EffectStatus::Effectful,
                "effect_status for {src}"
            );
        }
    }

    #[test]
    fn effectful_closures_and_higher_order_builtins_never_certify_pure() {
        for src in [
            "[1] | each {|| touch marker } | length",
            "[1] | filter {|x| touch marker; true }",
            "[1] | where {|x| touch marker; true }",
            "[{a: 1}] | where a == (touch marker; 1)",
            "do { touch marker }",
            "{a: 1} | update a {|r| touch marker; 2 }",
            "[{a: 1}] | sort-by {|x| touch marker; $x.a }",
            "null | default {|| touch marker; 1 }",
            "try { 1 } catch { touch marker }",
            "try { 1 } finally { touch marker }",
            "let cb = {|| touch marker }; try { 1 / 0 } catch $cb",
            "let opts = {cb: {|x| touch marker; true}}; [1] | split list $opts.cb | length",
            "let cbs = [{|x| touch marker; true}]; [1] | split list $cbs.0 | length",
            "while (touch marker; false) { 1 }",
            "[[x]; [(touch marker; 1)]]",
            "match 1 { 1 if (touch marker; true) => 2 }",
            "(touch marker; 1)..3",
            "let cb = {|| touch marker }; let f = (echo $cb); do $f",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(
                !report.analysis.pure,
                "expected effectful closure script to NOT certify pure: {src}\nreport: {report:?}"
            );
            assert!(
                report
                    .partial_eval
                    .concrete_writes
                    .contains(&"marker".to_string()),
                "expected partial_eval to capture `touch marker` write for `{src}`, got writes={:?}, calls={:?}",
                report.partial_eval.concrete_writes,
                report.partial_eval.concrete_calls
            );
        }

        // Dynamic unknown callback passed to an optionally higher-order builtin never certifies pure.
        for src in [
            "let cb = $mise.cb\n{a: 1} | update a $cb",
            "let cb = $mise.cb\n[1] | split list $cb | length",
            "let cb = $mise.cb\ntry { 1 / 0 } catch $cb",
        ] {
            let dyn_cb = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(!dyn_cb.analysis.pure, "{src}");
            assert_eq!(
                dyn_cb.analysis.effect_status,
                EffectStatus::Unknown,
                "{src}"
            );
        }

        // Value-passing pure builtins like `echo` and `describe` do NOT invoke closures passed through them.
        let inert_cb = plan_script(&PlanInput {
            source: "let cb = {|| touch marker }; echo $cb | describe".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(inert_cb.static_audit.verdict, "pure");
        assert!(inert_cb.static_audit.must_effects.is_empty());
        assert!(inert_cb.static_audit.may_effects.is_empty());
        assert_eq!(inert_cb.analysis.kind, AnalysisKind::Closed);
        assert_eq!(inert_cb.analysis.effect_status, EffectStatus::EffectFree);
        assert!(inert_cb.analysis.pure);
        assert!(inert_cb.partial_eval.concrete_writes.is_empty());
    }

    #[test]
    fn match_range_patterns_and_unsupported_patterns_never_prune_reachable_writes() {
        // Guarded range match: `2` is contained in `1..3`, so `touch marker` is reachable and MUST NOT be pruned!
        let guarded_range = plan_script(&PlanInput {
            source: "match 2 { 1..3 if (touch marker; true) => 7, _ => 0 }".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(guarded_range.analysis.kind, AnalysisKind::Unsupported);
        assert!(!guarded_range.analysis.pure);
        assert!(
            guarded_range
                .partial_eval
                .concrete_writes
                .contains(&"marker".to_string()),
            "must not prune `touch marker` in guarded range arm: {guarded_range:?}"
        );
        assert_ne!(guarded_range.partial_eval.residual_script.trim(), "0");

        // All Nu range forms: inclusive `..`, exclusive `..<`, stepped `..s..`, unbounded `1..` / `..3`,
        // decreasing `3..1`, and mixed int/float bounds.
        for (src, expected_residual) in [
            ("match 2 { 1..3 => 7, _ => 0 }", "7"),
            ("match 3 { 1..3 => 7, _ => 0 }", "7"),
            ("match 3 { 1..<3 => (touch marker; 7), _ => 0 }", "0"),
            ("match 2 { 1..<3 => 7, _ => 0 }", "7"),
            ("match 3 { 1..3..5 => 7, _ => 0 }", "7"),
            ("match 2 { 1..3..5 => (touch marker; 7), _ => 0 }", "0"),
            ("match 100 { 1.. => 7, _ => 0 }", "7"),
            ("match 0 { ..3 => 7, _ => 0 }", "7"),
            ("match 2 { 3..1 => 7, _ => 0 }", "7"),
            ("match 2.0 { 1..3 => 7, _ => 0 }", "7"),
            ("match 2 { 1.0..3.0 => 7, _ => 0 }", "7"),
            ("match 2.5 { 1.0..3.0 => (touch marker; 7), _ => 0 }", "0"),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(report.analysis.kind, AnalysisKind::Closed, "{src}");
            assert!(report.analysis.pure, "{src}");
            assert_eq!(
                report.partial_eval.residual_script.trim(),
                expected_residual,
                "{src}"
            );
        }

        // Reachable writes in inclusive/unbounded/float/decreasing range arms are NEVER pruned.
        for src in [
            "match 100 { 1.. if (touch marker; true) => 7, _ => 0 }",
            "match 2.0 { 1..3 if (touch marker; true) => 7, _ => 0 }",
            "match 2 { 1.0..3.0 if (touch marker; true) => 7, _ => 0 }",
            "match 2 { 3..1 if (touch marker; true) => 7, _ => 0 }",
            // Unsupported structural patterns must widen conservatively and NEVER prune reachable writes.
            "match {a: 1} { {a: 1} => (touch marker; 7), _ => 0 }",
            "match [1, 2] { [1, $x] => (touch marker; $x), _ => 0 }",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(!report.analysis.pure, "{src}");
            assert!(
                report
                    .partial_eval
                    .concrete_writes
                    .contains(&"marker".to_string()),
                "must not prune reachable write in `{src}`: {report:?}"
            );
        }
    }

    #[test]
    fn unresolved_spreads_preserve_parens_and_nu_execution_equivalence() {
        // Non-atomic external spread must preserve parentheses so `| reverse` applies to the
        // spread list, not to `^git diff`'s stdout.
        let git_spread = plan_script(&PlanInput {
            source: "^git diff ...([\"--output=/tmp/patch\" \"--stat\"] | reverse)".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(git_spread.partial_eval.verdict, "unknown");
        assert!(git_spread.partial_eval.residual_parses);
        assert!(
            git_spread
                .partial_eval
                .residual_script
                .contains("...([\"--output=/tmp/patch\", --stat] | reverse)")
                || git_spread
                    .partial_eval
                    .residual_script
                    .contains("...([\"--output=/tmp/patch\", \"--stat\"] | reverse)"),
            "expected parenthesized spread expression, got: {}",
            git_spread.partial_eval.residual_script
        );

        // `echo ...(["x"] | reverse) | length` must NOT drop `echo ...(...)` via single-arg echo
        // forwarding, because in Nu 0.117 `echo ...["x"]` produces scalar `"x"` and `| length` fails!
        let echo_spread_src = "echo ...([\"x\"] | reverse) | length";
        let echo_spread = plan_script(&PlanInput {
            source: echo_spread_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(echo_spread.partial_eval.residual_parses);
        assert_eq!(
            echo_spread.partial_eval.residual_script.trim(),
            "echo ...([x] | reverse) | length"
        );

        // Verify live Nu 0.117 execution equivalence for BOTH spread cases.
        let run_nu = |src: &str| {
            std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`")
        };
        let orig_echo = run_nu(echo_spread_src);
        let res_echo = run_nu(&echo_spread.partial_eval.residual_script);
        assert!(!orig_echo.status.success());
        assert_eq!(orig_echo.status.success(), res_echo.status.success());

        // Also check an executable external command with a non-atomic spread (`^printf`).
        let ext_src = "^printf '%s:%s' ...([\"b\" \"a\"] | reverse)";
        let ext_plan = plan_script(&PlanInput {
            source: ext_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(ext_plan.partial_eval.residual_parses);
        let orig_ext = run_nu(ext_src);
        let res_ext = run_nu(&ext_plan.partial_eval.residual_script);
        assert!(orig_ext.status.success());
        assert!(res_ext.status.success());
        assert_eq!(orig_ext.stdout, b"a:b");
        assert_eq!(orig_ext.stdout, res_ext.stdout);
    }

    #[test]
    fn residual_preserves_stderr_and_combined_pipe_routing() {
        let git_err = plan_script(&PlanInput {
            source: "^git rev-parse --show-toplevel e>| lines | length".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(git_err.partial_eval.residual_parses);
        assert_eq!(
            git_err.partial_eval.residual_script.trim(),
            "^git rev-parse --show-toplevel e>| lines | length"
        );

        let git_both = plan_script(&PlanInput {
            source: "^git rev-parse --show-toplevel o+e>| lines | length".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(git_both.partial_eval.residual_parses);
        assert_eq!(
            git_both.partial_eval.residual_script.trim(),
            "^git rev-parse --show-toplevel o+e>| lines | length"
        );

        // Live Nu 0.117 execution-equivalence verification for `e>|` and `o+e>|`.
        let run_nu = |src: &str| {
            let out = std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        for (src, expected_pipe) in [
            (
                "^sh -c 'echo out1; echo err1 >&2; echo err2 >&2' e>| lines | length",
                " e>| ",
            ),
            (
                "^sh -c 'echo out1; echo err1 >&2; echo err2 >&2' o+e>| lines | length",
                " o+e>| ",
            ),
            (
                "^sh -c 'echo out1; echo err1 >&2' out+err>| lines | length",
                " o+e>| ",
            ),
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(report.partial_eval.residual_parses, "{src}");
            assert!(
                report.partial_eval.residual_script.contains(expected_pipe),
                "expected `{expected_pipe}` in residual for `{src}`, got: {}",
                report.partial_eval.residual_script
            );
            assert_eq!(
                run_nu(&report.partial_eval.residual_script),
                run_nu(src),
                "residual output diverged from original for `{src}`:\n  residual: {}",
                report.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn control_flow_residuals_never_drop_finally_or_run_unreachable_while_bodies() {
        let try_finally = plan_script(&PlanInput {
            source: "try { touch one } finally { touch two }".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(try_finally.analysis.kind, AnalysisKind::Unsupported);
        assert!(!try_finally.analysis.pure);
        assert!(
            try_finally
                .partial_eval
                .concrete_writes
                .contains(&"one".to_string())
        );
        assert!(
            try_finally
                .partial_eval
                .concrete_writes
                .contains(&"two".to_string())
        );
        assert!(
            try_finally.partial_eval.residual_script.trim() != "touch \"one\"",
            "must not drop mandatory finally block into bare `touch \"one\"`"
        );

        let while_false = plan_script(&PlanInput {
            source: "while (touch first; false) { touch marker }".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(while_false.analysis.kind, AnalysisKind::Unsupported);
        assert!(!while_false.analysis.pure);
        assert!(
            while_false
                .partial_eval
                .concrete_writes
                .contains(&"first".to_string())
        );
        assert!(
            while_false
                .partial_eval
                .concrete_writes
                .contains(&"marker".to_string())
        );
        assert!(
            while_false.partial_eval.residual_script.trim() != "touch \"marker\"",
            "must not drop condition write and emit unreachable loop body"
        );
    }

    #[test]
    fn pipeline_redirections_capture_workspace_and_external_writes() {
        let ext = plan_script(&PlanInput {
            source: "echo hi o> /tmp/escaped".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(!ext.analysis.pure);
        assert_eq!(ext.static_audit.verdict, "mutate");
        assert_eq!(ext.partial_eval.verdict, "mutate");
        assert!(
            ext.partial_eval
                .concrete_writes
                .contains(&"/tmp/escaped".to_string())
        );
        assert!(ext.partial_eval.residual_parses);

        let local = plan_script(&PlanInput {
            source: "echo hi o> out.txt".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(!local.analysis.pure);
        assert_eq!(local.static_audit.verdict, "workspace");
        assert_eq!(local.partial_eval.verdict, "workspace");
        assert!(
            local
                .partial_eval
                .concrete_writes
                .contains(&"out.txt".to_string())
        );
        assert!(local.partial_eval.residual_parses);
    }

    #[test]
    fn multidot_and_named_path_flags_escape_in_both_phases() {
        for src in ["open .../probe", "open foo/.../bar"] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(PathBuf::from("/repo")),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                report.static_audit.verdict, "observe",
                "Phase A multidot escape failed for `{src}`"
            );
            assert_eq!(
                report.partial_eval.verdict, "observe",
                "Phase B multidot escape failed for `{src}`"
            );
            assert!(
                report
                    .partial_eval
                    .concrete_calls
                    .iter()
                    .any(|c| c.authority == "external-fs"),
                "expected external-fs authority for `{src}`"
            );
        }

        for src in [
            "\"hi\" | save -r local --stderr /tmp/errors",
            "\"hi\" | save -r local -e /tmp/errors",
            "touch local --reference /etc/passwd",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(PathBuf::from("/repo")),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                report.static_audit.verdict, "mutate",
                "Phase A named path flag escape failed for `{src}`"
            );
            assert_eq!(
                report.partial_eval.verdict, "mutate",
                "Phase B named path flag escape failed for `{src}`"
            );
            assert!(
                report
                    .partial_eval
                    .concrete_calls
                    .iter()
                    .any(|c| c.authority == "external-fs"),
                "expected external-fs authority for `{src}`"
            );
        }
    }

    #[test]
    fn cli_catalog_git_branch_and_workspace_containment_in_both_phases() {
        let git_create = plan_script(&PlanInput {
            source: "^git branch new-name".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(
            git_create.static_audit.must_effects[0].kind,
            EffectKind::Write
        );
        assert_eq!(
            git_create.partial_eval.concrete_calls[0].kind,
            EffectKind::Write
        );

        let git_delete = plan_script(&PlanInput {
            source: "^git branch -D old-name".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(
            git_delete.static_audit.must_effects[0].kind,
            EffectKind::Write
        );
        assert_eq!(
            git_delete.partial_eval.concrete_calls[0].kind,
            EffectKind::Write
        );

        let git_list = plan_script(&PlanInput {
            source: "^git branch --list".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(git_list.static_audit.must_effects[0].kind, EffectKind::Read);
        assert_eq!(
            git_list.partial_eval.concrete_calls[0].kind,
            EffectKind::Read
        );

        let nus_gen_ext = plan_script(&PlanInput {
            source: "^nus generate input.kdl -o/tmp/x=y".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(nus_gen_ext.static_audit.verdict, "unknown");
        assert_eq!(nus_gen_ext.partial_eval.verdict, "unknown");
        assert!(
            nus_gen_ext
                .partial_eval
                .concrete_writes
                .contains(&"/tmp/x=y".to_string())
        );

        let nus_gen_overlay = plan_script(&PlanInput {
            source: "^nus generate local.kdl --overlay /tmp/secret.kdl".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(nus_gen_overlay.static_audit.verdict, "unknown");
        assert_eq!(nus_gen_overlay.partial_eval.verdict, "unknown");
        assert!(
            nus_gen_overlay
                .partial_eval
                .concrete_reads
                .contains(&"/tmp/secret.kdl".to_string())
        );

        for mounted_cmd in ["^nus spec mounted.nu", "^nus generate mounted.nu"] {
            let res = plan_script(&PlanInput {
                source: mounted_cmd.into(),
                workspace_root: Some(PathBuf::from("/repo")),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(res.static_audit.verdict, "unknown", "{mounted_cmd}");
            assert_eq!(res.partial_eval.verdict, "unknown", "{mounted_cmd}");
            assert_eq!(
                res.analysis.effect_status,
                EffectStatus::Unknown,
                "{mounted_cmd}"
            );
        }

        // Non-ASCII short option never panics and fails closed on Git under the closed-world scanner.
        let non_ascii = plan_script(&PlanInput {
            source: "^git diff -é".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(non_ascii.partial_eval.verdict, "unknown");

        // Unresolved CLI spread before `--` escalates conservatively instead of certifying read/workspace.
        let spread = plan_script(&PlanInput {
            source: "^git diff ...([\"--output=/tmp/patch\"] | reverse)".into(),
            workspace_root: Some(PathBuf::from("/repo")),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(spread.static_audit.verdict, "unknown");
        assert_eq!(spread.partial_eval.verdict, "unknown");
        assert_eq!(spread.analysis.effect_status, EffectStatus::Unknown);

        // `git log` and `git show` with `--output=/tmp/...` escalate to external mutate.
        for cmd in [
            "^git log -1 --output=/tmp/log",
            "^git show --output=/tmp/patch",
        ] {
            let res = plan_script(&PlanInput {
                source: cmd.into(),
                workspace_root: Some(PathBuf::from("/repo")),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(res.static_audit.verdict, "mutate", "{cmd}");
            assert_eq!(res.partial_eval.verdict, "mutate", "{cmd}");
            assert_eq!(
                res.partial_eval.concrete_calls[0].authority, "external-fs",
                "{cmd}"
            );
        }
    }

    #[test]
    fn unserializable_known_value_marks_plan_unsupported_without_null_substitution() {
        let mut usage_rec = Record::new();
        let mut args_rec = Record::new();
        args_rec.push(
            "bad",
            Value::closure(
                nu_protocol::engine::Closure {
                    block_id: BlockId::new(0),
                    captures: Vec::new(),
                },
                Span::unknown(),
            ),
        );
        usage_rec.push("args", Value::record(args_rec, Span::unknown()));
        let usage = Value::record(usage_rec, Span::unknown());

        let report = plan_script(&PlanInput {
            source: "[$usage.args.bad $mise.task.name]".into(),
            invocation: Some(super::super::Invocation {
                usage: Some(usage),
                handler: None,
                input: None,
                requirements: vec![],
                pipeline: None,
            }),
            ..Default::default()
        });
        assert_eq!(report.analysis.kind, AnalysisKind::Unsupported);
        assert!(!report.analysis.pure);
        assert!(
            report
                .analysis
                .unsupported_reasons
                .iter()
                .any(|r| r.contains("NUON")),
            "expected NUON serialization unsupported reason, got: {:?}",
            report.analysis.unsupported_reasons
        );
        assert!(
            !report.partial_eval.residual_script.contains("[null"),
            "must not silently substitute `null` for unserializable value: {}",
            report.partial_eval.residual_script
        );
    }

    #[test]
    fn single_token_command_subexpressions_keep_parens_in_nu_execution() {
        let run_nu_in = |src: &str, cwd: &Path| {
            let out = std::process::Command::new("nu")
                .current_dir(cwd)
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // 1. `touch (whoami)` MUST stay `touch (whoami)`, creating `<username>` and NEVER literal `whoami`.
        let touch_src = "touch (whoami)";
        let touch_plan = plan_script(&PlanInput {
            source: touch_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(touch_plan.partial_eval.residual_parses);
        assert!(
            touch_plan
                .partial_eval
                .residual_script
                .contains("touch (whoami)"),
            "expected parenthesized `(whoami)`, got: {}",
            touch_plan.partial_eval.residual_script
        );

        let base =
            std::env::temp_dir().join(format!("nusage-peval-atomic-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir_orig = base.join("orig");
        let dir_res = base.join("res");
        std::fs::create_dir_all(&dir_orig).unwrap();
        std::fs::create_dir_all(&dir_res).unwrap();

        let _ = run_nu_in(touch_src, &dir_orig);
        let _ = run_nu_in(&touch_plan.partial_eval.residual_script, &dir_res);

        let list_entries = |d: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(d)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let orig_files = list_entries(&dir_orig);
        let res_files = list_entries(&dir_res);
        assert_eq!(orig_files.len(), 1, "orig created: {orig_files:?}");
        assert_eq!(orig_files, res_files, "residual created wrong filename");
        assert!(
            !dir_res.join("whoami").exists(),
            "residual must not create literal `whoami` file"
        );

        // 2. `[] | append (version) | first | describe` MUST keep `(version)` so result stays `record<...>`.
        let ver_src = "[] | append (version) | first | describe";
        let ver_plan = plan_script(&PlanInput {
            source: ver_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(ver_plan.partial_eval.residual_parses);
        assert!(
            ver_plan.partial_eval.residual_script.contains("(version)"),
            "expected parenthesized `(version)`, got: {}",
            ver_plan.partial_eval.residual_script
        );

        let orig_ver = run_nu_in(ver_src, &base);
        let res_ver = run_nu_in(&ver_plan.partial_eval.residual_script, &base);
        assert!(
            orig_ver.starts_with("record<"),
            "expected record type, got: {orig_ver}"
        );
        assert_eq!(
            orig_ver, res_ver,
            "residual diverged from original for `{ver_src}`:\n  residual: {}",
            ver_plan.partial_eval.residual_script
        );

        // 3. External single-token subexpression `touch (^whoami)` also keeps parentheses.
        let ext_plan = plan_script(&PlanInput {
            source: "touch (^whoami)".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(ext_plan.partial_eval.residual_parses);
        assert!(
            ext_plan
                .partial_eval
                .residual_script
                .contains("touch (^whoami)"),
            "expected parenthesized `(^whoami)`, got: {}",
            ext_plan.partial_eval.residual_script
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn selected_match_arm_preserves_final_value_after_preceding_statement_in_nu() {
        let run_nu = |src: &str| {
            let out = std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        for src in [
            "match 2 { 1..3 => { print ok; 7 }, _ => 0 }",
            "match 2 { 1..3 => { ^git rev-parse --is-inside-work-tree | ignore; 7 }, _ => 0 }",
            "match 2 { 1..3 => { ^git rev-parse --is-inside-work-tree; 7 }, _ => 0 }",
            "def f [] { print ok; 7 }\nf",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                report.analysis.kind,
                AnalysisKind::Closed,
                "{src}: {:?}",
                report.analysis.unsupported_reasons
            );
            assert!(
                report.partial_eval.residual_parses,
                "{src}: {}",
                report.partial_eval.residual_script
            );
            let orig_out = run_nu(src);
            let res_out = run_nu(&report.partial_eval.residual_script);
            assert!(
                orig_out.trim_end().ends_with('7'),
                "expected `7` in original output for `{src}`, got: {orig_out:?}"
            );
            assert_eq!(
                res_out, orig_out,
                "residual lost final value for `{src}`:\n  residual: {}",
                report.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn returning_closure_never_unwraps_into_executed_write() {
        let base = std::env::temp_dir().join(format!(
            "nusage-peval-returned-closure-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        for src in [
            "def mk [] { {|| touch new-marker } }\nmk",
            "def main [] { {|| touch new-marker } }",
        ] {
            let report = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(
                report.static_audit.must_effects.is_empty()
                    && report.static_audit.may_effects.is_empty(),
                "must not record execution of returned closure in Phase A for `{src}`: {:#?}",
                report.static_audit
            );
            assert!(
                report.partial_eval.concrete_calls.is_empty(),
                "must not execute returned closure calls in Phase B for `{src}`: {:?}",
                report.partial_eval.concrete_calls
            );
            assert!(
                report.partial_eval.concrete_writes.is_empty(),
                "must not execute returned closure write for `{src}`: {:?}",
                report.partial_eval.concrete_writes
            );
            assert!(
                !report
                    .partial_eval
                    .residual_script
                    .contains("touch \"new-marker\""),
                "must not emit executable `touch \"new-marker\"` for `{src}`, got: {}",
                report.partial_eval.residual_script
            );
            assert_eq!(
                report.analysis.kind,
                AnalysisKind::Unsupported,
                "unrepresentable returned closure must stay Unsupported for `{src}`"
            );
            assert!(!report.analysis.pure, "{src}");

            if !report.partial_eval.residual_script.trim().is_empty() {
                let out = std::process::Command::new("nu")
                    .current_dir(&base)
                    .args(["-n", "-c", &report.partial_eval.residual_script])
                    .output()
                    .expect("failed to execute `nu`");
                assert!(
                    out.status.success(),
                    "residual execution failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            assert!(
                !base.join("new-marker").exists(),
                "executing residual for `{src}` MUST NEVER create `new-marker`"
            );
        }

        // Passing a returned closure through `describe` stays inert and returns `"closure"`.
        let desc_src = "def mk [] { {|| touch new-marker } }\nmk | describe";
        let desc_plan = plan_script(&PlanInput {
            source: desc_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(desc_plan.static_audit.verdict, "pure");
        assert!(desc_plan.partial_eval.concrete_writes.is_empty());
        assert!(desc_plan.partial_eval.residual_parses);
        let desc_out = std::process::Command::new("nu")
            .current_dir(&base)
            .args(["-n", "-c", &desc_plan.partial_eval.residual_script])
            .output()
            .expect("failed to execute `nu`");
        assert!(desc_out.status.success());
        assert_eq!(String::from_utf8_lossy(&desc_out.stdout).trim(), "closure");
        assert!(!base.join("new-marker").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn do_binds_closure_arguments_to_parameters_in_both_phases() {
        let src = "let cb = {|| touch marker }; do {|f| do $f} $cb";
        let report = plan_script(&PlanInput {
            source: src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(!report.analysis.pure);
        assert!(
            report
                .static_audit
                .must_effects
                .iter()
                .chain(report.static_audit.may_effects.iter())
                .any(|e| e.command == "touch" && e.writes.contains(&"marker".to_string())),
            "Phase A should capture `touch marker` via bound closure param: {:?}",
            report.static_audit
        );
        assert!(
            report
                .partial_eval
                .concrete_writes
                .contains(&"marker".to_string()),
            "Phase B should capture `marker` write via bound closure param: {:?}",
            report.partial_eval.concrete_writes
        );

        // Self-applying closures terminate cleanly without stack overflow.
        let rec = plan_script(&PlanInput {
            source: "do {|f| do $f $f} {|f| do $f $f}".into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(rec.analysis.kind, AnalysisKind::Unsupported);
        assert!(!rec.analysis.pure);
    }

    #[test]
    fn literal_cell_paths_and_row_conditions_stay_unparenthesized_in_nu_execution() {
        let run_nu = |src: &str| {
            let out = std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // Determine the live host username so `{whoami: 1, <user>: 2}` distinguishes literal
        // cell-path `get whoami` (`1`) from command subexpression `get (whoami)` (`2`) on any host.
        let current_user = run_nu("whoami").trim().to_string();
        let whoami_rec = format!("{{whoami: 1, \"{current_user}\": 2}}");

        // 1. Literal `Expr::CellPath` arguments MUST NEVER be wrapped in `(...)` as commands.
        let cases = [
            (
                format!("{whoami_rec} | get whoami"),
                "get whoami",
                "get (whoami)",
                "1",
            ),
            (
                "{whoami: 1, slikts: 2} | get whoami".into(),
                "get whoami",
                "get (whoami)",
                "1",
            ),
            ("{foo: 1} | get foo".into(), "get foo", "get (foo)", "1"),
            (
                r#"{"a b": {c: 99}} | get "a b".c"#.into(),
                r#"get "a b".c"#,
                r#"get ("a b".c)"#,
                "99",
            ),
            (
                "{a: 1, b: 2} | select a | get a".into(),
                "select a",
                "select (a)",
                "1",
            ),
            (
                "{a: 1} | update a 2 | get a".into(),
                "update a 2",
                "update (a)",
                "2",
            ),
            (
                "[{a: 1} {a: 2}] | where a > 1 | get 0.a".into(),
                "where a > 1",
                "where (a > 1)",
                "2",
            ),
        ];

        for (src, must_contain, must_not_contain, expected) in &cases {
            let plan = plan_script(&PlanInput {
                source: src.clone(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}` residual failed to parse: {}",
                plan.partial_eval.residual_script
            );
            assert!(
                plan.partial_eval.residual_script.contains(must_contain),
                "`{src}` expected `{must_contain}` in residual: {}",
                plan.partial_eval.residual_script
            );
            assert!(
                !plan.partial_eval.residual_script.contains(must_not_contain),
                "`{src}` must not contain `{must_not_contain}` in residual: {}",
                plan.partial_eval.residual_script
            );
            let orig_out = run_nu(src);
            let res_out = run_nu(&plan.partial_eval.residual_script);
            assert_eq!(orig_out.trim(), *expected, "`{src}` original output");
            assert_eq!(
                res_out, orig_out,
                "`{src}` residual diverged:\n  residual: {}",
                plan.partial_eval.residual_script
            );
        }

        // 2. Actual command subexpression `get (whoami)` MUST stay parenthesized and return `2`.
        let subexpr_src = format!("{whoami_rec} | get (whoami)");
        let subexpr_plan = plan_script(&PlanInput {
            source: subexpr_src.clone(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(subexpr_plan.partial_eval.residual_parses);
        assert!(
            subexpr_plan
                .partial_eval
                .residual_script
                .contains("get (whoami)"),
            "expected parenthesized `get (whoami)`, got: {}",
            subexpr_plan.partial_eval.residual_script
        );
        assert_eq!(run_nu(&subexpr_src).trim(), "2");
        assert_eq!(
            run_nu(&subexpr_plan.partial_eval.residual_script).trim(),
            "2"
        );

        // 3. Passing a bare cell-path through a helper preserves cell-path semantics everywhere
        //    (never running `whoami` as a command even in `$p | describe`).
        for (src, expected) in [
            (
                format!("def g [p: cell-path] {{ {whoami_rec} | get $p }}\ng whoami"),
                "1",
            ),
            (
                "def g [p: cell-path] { $p | describe }\ng whoami".into(),
                "cell-path",
            ),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.clone(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}`: {}",
                plan.partial_eval.residual_script
            );
            assert_eq!(run_nu(&src).trim(), expected);
            assert_eq!(
                run_nu(&plan.partial_eval.residual_script).trim(),
                expected,
                "`{src}` residual: {}",
                plan.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn unrolled_for_loops_preserve_final_statements_and_failures_in_nu_execution() {
        let run_nu_raw = |src: &str| {
            std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`")
        };

        // 1. Final failing statement (`error make {msg: boom}`) after `print $i` MUST be emitted
        //    and fail with exit code 1 after printing `1`.
        let fail_src = "for i in [1 2] { print $i; error make {msg: boom} }";
        let fail_plan = plan_script(&PlanInput {
            source: fail_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(
            fail_plan.analysis.kind,
            AnalysisKind::Closed,
            "unsupported: {:?}",
            fail_plan.analysis.unsupported_reasons
        );
        assert!(fail_plan.partial_eval.residual_parses);
        assert!(
            fail_plan
                .partial_eval
                .residual_script
                .contains("error make"),
            "unrolled loop dropped `error make`: {}",
            fail_plan.partial_eval.residual_script
        );

        let orig_fail = run_nu_raw(fail_src);
        let res_fail = run_nu_raw(&fail_plan.partial_eval.residual_script);
        assert_eq!(orig_fail.status.code(), Some(1));
        assert_eq!(
            res_fail.status.code(),
            Some(1),
            "residual must exit 1 like original:\n  residual: {}\n  stdout: {}\n  stderr: {}",
            fail_plan.partial_eval.residual_script,
            String::from_utf8_lossy(&res_fail.stdout),
            String::from_utf8_lossy(&res_fail.stderr),
        );
        assert_eq!(
            String::from_utf8_lossy(&res_fail.stdout),
            String::from_utf8_lossy(&orig_fail.stdout),
            "stdout mismatch for `{fail_src}`"
        );
        assert_eq!(String::from_utf8_lossy(&res_fail.stdout).trim(), "1");
        assert!(
            String::from_utf8_lossy(&res_fail.stderr).contains("boom"),
            "stderr missing `boom`: {}",
            String::from_utf8_lossy(&res_fail.stderr)
        );

        // 2. Final `print end` statement after `print $i` MUST be emitted for every iteration.
        let print_src = "for i in [1 2] { print $i; print end }";
        let print_plan = plan_script(&PlanInput {
            source: print_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(print_plan.analysis.kind, AnalysisKind::Closed);
        assert!(print_plan.partial_eval.residual_parses);

        let orig_print = run_nu_raw(print_src);
        let res_print = run_nu_raw(&print_plan.partial_eval.residual_script);
        assert!(orig_print.status.success());
        assert!(
            res_print.status.success(),
            "residual failed:\n  residual: {}\n  stderr: {}",
            print_plan.partial_eval.residual_script,
            String::from_utf8_lossy(&res_print.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&orig_print.stdout),
            "1\nend\n2\nend\n"
        );
        assert_eq!(
            String::from_utf8_lossy(&res_print.stdout),
            String::from_utf8_lossy(&orig_print.stdout),
            "residual dropped `print end`:\n  residual: {}",
            print_plan.partial_eval.residual_script
        );

        // 3. Final non-void expressions (`{a: $i} | get a`, `whoami`) MUST have their return
        //    values discarded in BOTH statement and expression position, while external stdout
        //    (`^echo $i`) is still preserved.
        for (src, expected_stdout) in [
            ("for i in [1 2] { print $i; {a: $i} | get a }", "1\n2\n"),
            ("for i in [1 2] { print $i; whoami }", "1\n2\n"),
            ("for i in [1 2] { print $i; ^echo $i }", "1\n1\n2\n2\n"),
            (
                "let x = (for i in [1 2] { print $i; {a: $i} | get a }); $x | describe",
                "1\n2\nnothing\n",
            ),
            (
                "let x = (for i in [1 2] { print $i; whoami }); $x | describe",
                "1\n2\nnothing\n",
            ),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.analysis.kind,
                AnalysisKind::Closed,
                "`{src}` unsupported: {:?}",
                plan.analysis.unsupported_reasons
            );
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}` residual failed to parse: {}",
                plan.partial_eval.residual_script
            );
            let orig = run_nu_raw(src);
            let res = run_nu_raw(&plan.partial_eval.residual_script);
            assert!(
                orig.status.success(),
                "`{src}` original failed: {}",
                String::from_utf8_lossy(&orig.stderr)
            );
            assert!(
                res.status.success(),
                "`{src}` residual failed:\n  residual: {}\n  stderr: {}",
                plan.partial_eval.residual_script,
                String::from_utf8_lossy(&res.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&orig.stdout),
                expected_stdout,
                "`{src}` original stdout"
            );
            assert_eq!(
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&orig.stdout),
                "`{src}` residual leaked or altered stdout:\n  residual: {}",
                plan.partial_eval.residual_script
            );
        }

        // 4. Expression-position unrolled `for` loop also preserves every iteration's final statement.
        let expr_loop_src = "let x = (for i in [1 2] { print $i; print end }); $x";
        let expr_plan = plan_script(&PlanInput {
            source: expr_loop_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert!(expr_plan.partial_eval.residual_parses);
        let orig_expr = run_nu_raw(expr_loop_src);
        let res_expr = run_nu_raw(&expr_plan.partial_eval.residual_script);
        assert!(orig_expr.status.success());
        assert!(res_expr.status.success());
        assert_eq!(
            String::from_utf8_lossy(&res_expr.stdout),
            String::from_utf8_lossy(&orig_expr.stdout),
            "residual: {}",
            expr_plan.partial_eval.residual_script
        );
    }

    #[test]
    fn for_loops_with_break_continue_or_return_are_unsupported_without_emitting_illegal_ir() {
        let run_nu_raw = |src: &str| {
            std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`")
        };

        // 1. `break`, `continue`, and `return` inside a `for` loop must mark the plan
        //    `Unsupported` rather than emitting illegal loop-control statements outside a loop.
        for (src, kw, expected_orig_stdout) in [
            ("for i in [1 2] { print $i; break }", "break", "1\n"),
            (
                "for i in [1 2] { print $i; continue }",
                "continue",
                "1\n2\n",
            ),
            (
                "def f [] { for i in [1 2] { print $i; return 1 } }; f",
                "return",
                "1\n1\n",
            ),
            (
                "for i in [1 2] { print $i; for j in [10 20] { print $j; break } }",
                "break",
                "1\n10\n2\n10\n",
            ),
        ] {
            let orig = run_nu_raw(src);
            assert!(
                orig.status.success(),
                "`{src}` original failed: {}",
                String::from_utf8_lossy(&orig.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&orig.stdout), expected_orig_stdout);

            let plan = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.analysis.kind,
                AnalysisKind::Unsupported,
                "`{src}` should be Unsupported, got residual:\n{}",
                plan.partial_eval.residual_script
            );
            assert!(
                plan.analysis
                    .unsupported_reasons
                    .iter()
                    .any(|r| r.contains(kw)),
                "`{src}` missing `{kw}` in unsupported_reasons: {:?}",
                plan.analysis.unsupported_reasons
            );
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}` emitted uncompilable residual:\n{}",
                plan.partial_eval.residual_script
            );
        }

        // 2. Effects inside non-unrolled `for` loops with `break`/`continue` are still collected.
        for src in [
            "for i in [1 2] { touch marker; break }",
            "for i in [1 2] { if $i == 1 { continue }; touch marker }",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.analysis.kind, AnalysisKind::Unsupported, "{src}");
            assert!(
                plan.partial_eval
                    .concrete_writes
                    .contains(&"marker".to_string()),
                "`{src}` lost `touch marker` write: {:?}",
                plan.partial_eval.concrete_writes
            );
        }

        // 3. `return` inside a nested `def` belongs to that `def`, not the enclosing `for` loop
        //    (so an uncalled nested `def` does not block unrolling, while calling a helper with
        //    `return` refuses unsafe inlining rather than escaping `return` into the caller).
        let nested_def_src = "for i in [1 2] { def helper [] { return 7 }; print $i }";
        let nested_def_plan = plan_script(&PlanInput {
            source: nested_def_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(
            nested_def_plan.analysis.kind,
            AnalysisKind::Closed,
            "unsupported: {:?}",
            nested_def_plan.analysis.unsupported_reasons
        );
        assert!(nested_def_plan.partial_eval.residual_parses);
        let orig = run_nu_raw(nested_def_src);
        let res = run_nu_raw(&nested_def_plan.partial_eval.residual_script);
        assert!(orig.status.success());
        assert!(res.status.success());
        assert_eq!(
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&orig.stdout)
        );
        assert_eq!(String::from_utf8_lossy(&res.stdout), "1\n2\n");

        let called_return_helper_src =
            "for i in [1 2] { def helper [] { return 7 }; print ($i + (helper)) }";
        let called_return_plan = plan_script(&PlanInput {
            source: called_return_helper_src.into(),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(
            called_return_plan.analysis.kind,
            AnalysisKind::Unsupported,
            "calling helper with `return` must not inline `return` into caller: {}",
            called_return_plan.partial_eval.residual_script
        );

        // 4. `verify_residual_parses` also rejects Nu IR compile errors like standalone `break`.
        let engine = build_engine(None, &[]);
        let prog = parse_program(&engine, "null", None);
        let compile_err = verify_residual_parses("break", &prog, &[], false)
            .expect_err("standalone `break` must fail Nu IR compilation check");
        assert!(
            compile_err.to_lowercase().contains("loop")
                || compile_err.to_lowercase().contains("break"),
            "unexpected compile error: {compile_err}"
        );
    }

    #[test]
    fn folded_nothing_trailing_expressions_never_expose_preceding_pipeline_value_in_nu() {
        let run_nu_raw = |src: &str| {
            std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`")
        };

        for (src, expected_stdout) in [
            ("whoami; for i in [1 2] { $i }", ""),
            ("whoami; for i in [] { print $i }", ""),
            ("whoami; for i in [1 2] { print $i }", "1\n2\n"),
            (
                "let x = (whoami; for i in [] { print $i }); ($x == null)",
                "true\n",
            ),
            ("if true { whoami; for i in [1 2] { $i } }", ""),
            ("def main [] { whoami; for i in [1 2] { $i } }", ""),
            ("whoami; if false { print nope }", ""),
            ("whoami; match 1 { 2 => \"two\" }", ""),
            ("whoami; null", ""),
            ("whoami; let x = 1", ""),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.analysis.kind,
                AnalysisKind::Closed,
                "`{src}` unsupported: {:?}",
                plan.analysis.unsupported_reasons
            );
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}` residual failed to parse:\n{}",
                plan.partial_eval.residual_script
            );
            let orig = run_nu_raw(src);
            let res = run_nu_raw(&plan.partial_eval.residual_script);
            assert!(
                orig.status.success(),
                "`{src}` original failed: {}",
                String::from_utf8_lossy(&orig.stderr)
            );
            assert!(
                res.status.success(),
                "`{src}` residual failed:\n  residual: {}\n  stderr: {}",
                plan.partial_eval.residual_script,
                String::from_utf8_lossy(&res.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&orig.stdout),
                expected_stdout,
                "`{src}` original stdout mismatch"
            );
            assert_eq!(
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&orig.stdout),
                "`{src}` residual exposed preceding pipeline value:\n  residual: {}",
                plan.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn unrolled_for_loops_preserve_lexical_scoping_mut_and_env_semantics_in_nu() {
        let run_nu_raw = |src: &str| {
            std::process::Command::new("nu")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`")
        };

        // Blocker 6 reproducer plus shadowing `let`/`mut`, multi-iteration local bindings,
        // outer `mut` updates, combined outer `mut` + local shadowing, and `$env` mutation!
        for (label, src, expected_stdout) in [
            (
                "let_shadow_reproducer",
                "let x = (whoami)\nfor i in [1] {\n    let x = (whoami | is-empty)\n}\n$x | describe",
                "string\n",
            ),
            (
                "mut_shadow_isolated",
                "mut x = 1\nfor i in [1] {\n    mut x = 99\n    $x = $x + $i\n}\n$x",
                "1\n",
            ),
            (
                "multi_iter_local_let",
                "for i in [1 2] {\n    let y = (whoami | is-empty)\n    print $\"($i):($y)\"\n}",
                "1:false\n2:false\n",
            ),
            (
                "outer_mut_updated_in_for",
                "mut total = 1\nfor i in [1 2] {\n    $total = $total + $i\n}\n$total",
                "4\n",
            ),
            (
                "outer_mut_plus_local_let_shadow",
                "mut total = 0\nlet x = (whoami)\nfor i in [1 2] {\n    let x = (whoami | is-empty)\n    $total = $total + $i\n    if $x { print bad }\n}\nprint $\"($total):($x | describe)\"",
                "3:string\n",
            ),
            (
                "env_mutated_inside_for",
                "$env.LOOP_SCOPING_TEST = \"outer\"\nfor i in [1] {\n    $env.LOOP_SCOPING_TEST = \"inner\"\n}\n$env.LOOP_SCOPING_TEST",
                "inner\n",
            ),
            (
                "if_true_let_shadow_isolated",
                "let x = (whoami)\nif true {\n    let x = (whoami | is-empty)\n}\n$x | describe",
                "string\n",
            ),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.analysis.kind,
                AnalysisKind::Closed,
                "{label}: unsupported={:?}, missing={:?}",
                plan.analysis.unsupported_reasons,
                plan.analysis.still_requires
            );
            assert!(
                plan.partial_eval.residual_parses,
                "{label}: residual failed to parse:\n{}",
                plan.partial_eval.residual_script
            );

            let orig = run_nu_raw(src);
            let res = run_nu_raw(&plan.partial_eval.residual_script);
            assert!(
                orig.status.success(),
                "{label}: original failed: {}",
                String::from_utf8_lossy(&orig.stderr)
            );
            assert!(
                res.status.success(),
                "{label}: residual failed:\n  residual: {}\n  stderr: {}",
                plan.partial_eval.residual_script,
                String::from_utf8_lossy(&res.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&orig.stdout),
                expected_stdout,
                "{label}: original stdout mismatch"
            );
            assert_eq!(
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&orig.stdout),
                "{label}: residual diverged from original:\n  residual: {}",
                plan.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn nu_glob_expansion_audits_conservatively_and_stays_unquoted_in_residual_nu_execution() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // 1. Pre-`--` unquoted glob patterns (and glob interpolations / `into glob` values)
        //    escalate to `unknown` in BOTH phases (catching `*true` -> `-Otrue` pager execution!).
        for src in [
            "^git grep -e -- *true -- mise.toml",
            "^git grep -e *true -- mise.toml",
            "^git grep -e foo ?Otrue -- mise.toml",
            "let suffix = \"true\"; ^git grep -e -- *($suffix) -- mise.toml",
            "let g = (\"*true\" | into glob); ^git grep -e -- $g -- mise.toml",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.partial_eval.verdict, "unknown",
                "Phase B must escalate pre-`--` glob `{src}`: {plan:?}"
            );
            assert_eq!(
                plan.analysis.effect_status,
                EffectStatus::Unknown,
                "`{src}`"
            );
            if !src.contains("\"*true\"") {
                let residual_body: String = plan
                    .partial_eval
                    .residual_script
                    .lines()
                    .filter(|line| !line.starts_with("#MISE "))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(
                    !residual_body.contains("\"*true\""),
                    "residual body must NOT quote unquoted glob `{src}`: {}",
                    plan.partial_eval.residual_script
                );
            }
            // Ensure no raw NUL sentinel leaks into recorded call args.
            for call in &plan.partial_eval.concrete_calls {
                assert!(
                    call.args.iter().all(|a| !a.contains('\0')),
                    "NUL sentinel leaked into concrete call args: {:?}",
                    call.args
                );
            }
        }
        // Static audit (Phase A) also escalates the literal pre-`--` glob.
        let static_glob = plan_script(&PlanInput {
            source: "^git grep -e -- *true -- mise.toml".into(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(static_glob.static_audit.verdict, "unknown");
        assert!(
            static_glob
                .static_audit
                .must_effects
                .iter()
                .all(|e| e.args_summary.as_deref().is_none_or(|s| !s.contains('\0')))
        );

        // 2. Post-`--` workspace glob stays `workspace` AND stays unquoted in the residual,
        //    preserving identical live Nu 0.117 output (8 paths vs 49 when quoted)!
        let run_nu_in_ws = |src: &str| {
            let out = std::process::Command::new("nu")
                .current_dir(workspace_root)
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        for (label, src, expect_unquoted) in [
            (
                "unquoted_glob_in_for",
                "for i in [1] { ^git ls-files -- *.toml }",
                true,
            ),
            (
                "quoted_glob_in_for",
                "for i in [1] { ^git ls-files -- \"*.toml\" }",
                false,
            ),
            (
                "folded_glob_interp_in_for",
                "let ext = \"toml\"\nfor i in [1] { ^git ls-files -- *.($ext) }",
                true,
            ),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.partial_eval.verdict, "workspace", "{label}: {plan:?}");
            assert_eq!(plan.analysis.kind, AnalysisKind::Closed, "{label}");
            assert!(
                plan.partial_eval.residual_parses,
                "{label}: {}",
                plan.partial_eval.residual_script
            );
            if expect_unquoted {
                assert!(
                    plan.partial_eval.residual_script.contains(" -- *.toml"),
                    "{label}: expected unquoted `*.toml`, got:\n{}",
                    plan.partial_eval.residual_script
                );
            } else {
                assert!(
                    plan.partial_eval.residual_script.contains(" -- \"*.toml\""),
                    "{label}: expected quoted `\"*.toml\"`, got:\n{}",
                    plan.partial_eval.residual_script
                );
            }
            let orig_out = run_nu_in_ws(src);
            let res_out = run_nu_in_ws(&plan.partial_eval.residual_script);
            assert_eq!(
                res_out, orig_out,
                "{label}: residual stdout diverged from original!\n  residual: {}",
                plan.partial_eval.residual_script
            );
            if expect_unquoted {
                assert_eq!(
                    orig_out.lines().count(),
                    8,
                    "{label}: expected 8 top-level *.toml paths in workspace"
                );
            } else {
                assert!(
                    orig_out.lines().count() > 8,
                    "{label}: quoted *.toml should match nested tracked toml files too"
                );
            }
        }

        // 3. Post-`--` escaping globs and unresolved glob interpolations escalate to `external-fs`.
        for src in [
            "^git ls-files -- ../*.toml",
            "^git ls-files -- /*.toml",
            "^git ls-files -- ~/*.toml",
            "^git ls-files -- `.[.]/*`",
            "^git ls-files -- *.($env.EXT)",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.static_audit.verdict, "observe", "Phase A `{src}`");
            assert_eq!(plan.partial_eval.verdict, "observe", "Phase B `{src}`");
            assert_eq!(
                plan.partial_eval.concrete_calls[0].authority, "external-fs",
                "`{src}`"
            );
            assert!(
                plan.partial_eval.residual_parses,
                "`{src}` residual: {}",
                plan.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn env_mutation_invalidation_is_case_insensitive_and_cd_invalidates_pwd_in_nu() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // Blocker 6 reproducer 1: `$env.mixedCASE = "new"` invalidates `$env.MIXEDCASE`!
        let mixed_src = "for i in [1] { $env.mixedCASE = \"new\" }\nif $env.MIXEDCASE == \"new\" { print reached } else { print stale }";
        let mut vars = BTreeMap::new();
        vars.insert("MIXEDCASE".into(), JVal::String("old".into()));
        let mixed_plan = plan_script(&PlanInput {
            source: mixed_src.into(),
            vars,
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(mixed_plan.analysis.kind, AnalysisKind::Closed);
        assert!(mixed_plan.partial_eval.residual_parses);
        assert!(
            mixed_plan
                .partial_eval
                .residual_script
                .contains("$env.MIXEDCASE"),
            "must NOT fold stale `$env.MIXEDCASE`:\n{}",
            mixed_plan.partial_eval.residual_script
        );
        let run_with_env = |src: &str, key: &str, val: &str| {
            let out = std::process::Command::new("nu")
                .env(key, val)
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        assert_eq!(run_with_env(mixed_src, "MIXEDCASE", "old"), "reached\n");
        assert_eq!(
            run_with_env(&mixed_plan.partial_eval.residual_script, "MIXEDCASE", "old"),
            "reached\n"
        );

        // Blocker 6 reproducer 2: differently-cased Git pager injection (`$env.pager_arg` -> `$env.PAGER_ARG`).
        for src in [
            "for i in [1] { $env.pager_arg = \"-Otrue\" }\n^git grep -e foo $env.PAGER_ARG -- mise.toml",
            "with-env { pager_arg: \"-Otrue\" } { ^git grep -e foo $env.PAGER_ARG -- mise.toml }",
        ] {
            let mut pager_vars = BTreeMap::new();
            pager_vars.insert("PAGER_ARG".into(), JVal::String("--ignore-case".into()));
            let pager_plan = plan_script(&PlanInput {
                source: src.into(),
                vars: pager_vars,
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                pager_plan.partial_eval.verdict, "unknown",
                "must escalate differently-cased env pager injection `{src}`: {pager_plan:?}"
            );
            assert!(
                !pager_plan
                    .partial_eval
                    .residual_script
                    .contains("--ignore-case"),
                "must NOT substitute stale `--ignore-case` in `{src}`:\n{}",
                pager_plan.partial_eval.residual_script
            );
        }

        // Blocker 7 reproducer: `cd /tmp` invalidates `$env.PWD` and `$env.OLDPWD` case-insensitively!
        let checkout = workspace_root.to_string_lossy().into_owned();
        let cd_src = "for i in [1] { cd /tmp }\nprint $env.PWD";
        let mut pwd_vars = BTreeMap::new();
        pwd_vars.insert("PWD".into(), JVal::String(checkout.clone()));
        let cd_plan = plan_script(&PlanInput {
            source: cd_src.into(),
            vars: pwd_vars,
            workspace_root: Some(workspace_root.to_path_buf()),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(cd_plan.analysis.kind, AnalysisKind::Closed);
        assert!(cd_plan.partial_eval.residual_parses);
        assert!(
            cd_plan.partial_eval.residual_script.contains("$env.PWD"),
            "must NOT fold stale `$env.PWD` after `cd`:\n{}",
            cd_plan.partial_eval.residual_script
        );
        let run_in_ws = |src: &str| {
            let out = std::process::Command::new("nu")
                .current_dir(workspace_root)
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        assert_eq!(run_in_ws(cd_src), "/tmp\n");
        assert_eq!(run_in_ws(&cd_plan.partial_eval.residual_script), "/tmp\n");

        // Also check `$env.OLDPWD` and lowercase `$env.pwd` after `cd /tmp`.
        let oldpwd_src = "for i in [1] { cd /tmp }\nprint $\"($env.pwd)|($env.OLDPWD)\"";
        let mut both_vars = BTreeMap::new();
        both_vars.insert("PWD".into(), JVal::String(checkout.clone()));
        both_vars.insert("OLDPWD".into(), JVal::String("/stale/oldpwd".into()));
        let oldpwd_plan = plan_script(&PlanInput {
            source: oldpwd_src.into(),
            vars: both_vars,
            workspace_root: Some(workspace_root.to_path_buf()),
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(oldpwd_plan.analysis.kind, AnalysisKind::Closed);
        assert!(oldpwd_plan.partial_eval.residual_parses);
        assert!(
            !oldpwd_plan
                .partial_eval
                .residual_script
                .contains("/stale/oldpwd"),
            "must NOT fold stale `$env.OLDPWD` after `cd`:\n{}",
            oldpwd_plan.partial_eval.residual_script
        );
        assert_eq!(
            run_in_ws(&oldpwd_plan.partial_eval.residual_script),
            run_in_ws(oldpwd_src)
        );
    }

    #[test]
    fn type_erased_globs_escalate_while_typed_strings_stay_single_token() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // Blocker 1 reproducer: `Type::Any` loses `Type::Glob`, so `$glob` after `-e` must
        // fail closed to `unknown` in BOTH phases (and shadowing `$usage` cannot bypass it).
        for src in [
            "let glob: any = (\"*true\" | into glob)\n^git grep -e $glob -- mise.toml",
            "let glob = (\"*true\" | into glob)\n^git grep -e $glob -- mise.toml",
            "let usage = { flags: { pat: (\"*true\" | into glob) } }\n^git grep -e $usage.flags.pat -- mise.toml",
            "let glob: any = (\"*true\" | into glob)\n^jj log -r $glob",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into(), "jj".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.static_audit.verdict, "unknown",
                "Phase A must escalate `{src}`: {plan:?}"
            );
            assert_eq!(
                plan.partial_eval.verdict, "unknown",
                "Phase B must escalate `{src}`: {plan:?}"
            );
            assert_eq!(
                plan.analysis.effect_status,
                EffectStatus::Unknown,
                "`{src}`"
            );
        }

        // Type-erased glob after `--` on `git rev-parse` escalates to `observe`/`external-fs`.
        let post_dd_any = plan_script(&PlanInput {
            source: "let glob: any = (\"/etc/hos*\" | into glob)\n^git rev-parse -- $glob".into(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(post_dd_any.static_audit.verdict, "observe");
        assert_eq!(post_dd_any.partial_eval.verdict, "observe");
        assert_eq!(
            post_dd_any.partial_eval.concrete_calls[0].authority,
            "external-fs"
        );

        // Statically typed `string` variable stays strictly single-token (`workspace`) in both phases!
        let typed_open = plan_script(&PlanInput {
            source: "let pat: string = $env.PAT\n^git grep -e $pat -- mise.toml".into(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(typed_open.static_audit.verdict, "workspace");
        assert_eq!(typed_open.partial_eval.verdict, "workspace");
        assert_eq!(typed_open.analysis.effect_status, EffectStatus::Effectful);

        let mut vars = BTreeMap::new();
        vars.insert("PAT".into(), JVal::String("min_version".into()));
        let typed_closed = plan_script(&PlanInput {
            source: "let pat: string = $env.PAT\n^git grep -e $pat -- mise.toml".into(),
            vars,
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(typed_closed.analysis.kind, AnalysisKind::Closed);
        assert_eq!(typed_closed.partial_eval.verdict, "workspace");
    }

    #[test]
    fn residual_preserves_multidot_and_tilde_expansion_and_audits_post_dd_globs_in_live_nu() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // Blocker 4: external globs after `--` on `git rev-parse` (`GitPositionalMode::None`)
        // escalate to `observe`/`external-fs` in BOTH phases.
        for src in [
            "^git rev-parse -- /etc/hos*",
            "^git rev-parse -- ../*",
            "^git rev-parse -- /*",
            "^git rev-parse -- ~root/foo",
            "^git rev-parse -- ~/foo",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.static_audit.verdict, "observe", "Phase A `{src}`");
            assert_eq!(plan.partial_eval.verdict, "observe", "Phase B `{src}`");
            assert_eq!(
                plan.partial_eval.concrete_calls[0].authority, "external-fs",
                "`{src}`"
            );
            for call in &plan.partial_eval.concrete_calls {
                assert!(call.args.iter().all(|a| !a.contains('\0')));
            }
            assert!(
                plan.partial_eval
                    .concrete_reads
                    .iter()
                    .all(|r| !r.contains('\0'))
            );
        }

        // Blocker 5: live Nu 0.117 differential execution tests for quoted vs bare multidot and
        // tilde arguments inside unrolled `for` loops!
        let run_in_ws = |src: &str| {
            let out = std::process::Command::new("nu")
                .current_dir(workspace_root)
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        for (label, src, expected_verdict, expected_fragment) in [
            (
                "quoted_multidot",
                "for i in [1] { ^git rev-parse -- \".../foo\" }",
                "workspace",
                " -- \".../foo\"",
            ),
            (
                "bare_multidot",
                "for i in [1] { ^git rev-parse -- .../foo }",
                "workspace",
                " -- .../foo",
            ),
            (
                "quoted_nested_multidot",
                "for i in [1] { ^git rev-parse -- \"a/.../b\" }",
                "workspace",
                " -- \"a/.../b\"",
            ),
            (
                "bare_nested_multidot",
                "for i in [1] { ^git rev-parse -- a/.../b }",
                "workspace",
                " -- a/.../b",
            ),
            (
                "bare_tilde_user",
                "for i in [1] { ^git rev-parse -- ~root/foo }",
                "observe",
                " -- ~root/foo",
            ),
            (
                "quoted_tilde_user",
                "for i in [1] { ^git rev-parse -- \"~root/foo\" }",
                "workspace",
                " -- \"~root/foo\"",
            ),
            (
                "bare_tilde_home",
                "for i in [1] { ^git rev-parse -- ~/foo }",
                "observe",
                " -- ~/foo",
            ),
            (
                "quoted_tilde_home",
                "for i in [1] { ^git rev-parse -- \"~/foo\" }",
                "workspace",
                " -- \"~/foo\"",
            ),
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.analysis.kind, AnalysisKind::Closed, "{label}");
            assert_eq!(plan.partial_eval.verdict, expected_verdict, "{label}");
            assert!(
                plan.partial_eval.residual_parses,
                "{label}: {}",
                plan.partial_eval.residual_script
            );
            assert!(
                plan.partial_eval
                    .residual_script
                    .contains(expected_fragment),
                "{label}: expected `{expected_fragment}` in residual:\n{}",
                plan.partial_eval.residual_script
            );
            let orig_out = run_in_ws(src);
            let res_out = run_in_ws(&plan.partial_eval.residual_script);
            assert_eq!(
                res_out, orig_out,
                "{label}: residual stdout diverged from original!\n  residual: {}",
                plan.partial_eval.residual_script
            );
        }
    }

    #[test]
    fn external_execution_invalidates_last_exit_code_in_residual_and_strict_plan() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // Blocker 6 reproducer (both uppercase and lowercase `$env.last_exit_code`):
        // `--var LAST_EXIT_CODE=2` MUST NOT prune the branch guarded on `$env.LAST_EXIT_CODE == 0`
        // after `^git rev-parse --short HEAD` executes!
        for var_expr in ["$env.LAST_EXIT_CODE", "$env.last_exit_code"] {
            let src = format!(
                "for i in [1] {{ ^git rev-parse --short HEAD }}\nif {var_expr} == 0 {{\n    ^git grep -Otrue -- config_root mise.toml\n}}"
            );
            let mut vars = BTreeMap::new();
            vars.insert("LAST_EXIT_CODE".into(), JVal::Number(2.into()));
            let plan = plan_script(&PlanInput {
                source: src.clone(),
                vars,
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.partial_eval.verdict, "unknown",
                "stale LAST_EXIT_CODE must NOT prune `-Otrue` branch for `{var_expr}`: {plan:?}"
            );
            assert_eq!(
                plan.analysis.effect_status,
                EffectStatus::Unknown,
                "`{var_expr}`"
            );
            assert!(
                plan.partial_eval.residual_script.contains(var_expr),
                "residual must preserve `{var_expr}` check:\n{}",
                plan.partial_eval.residual_script
            );
            assert!(
                plan.partial_eval
                    .concrete_calls
                    .iter()
                    .any(|c| c.command == "git grep" && c.kind == EffectKind::Unknown),
                "expected `git grep` Unknown call in {:?}",
                plan.partial_eval.concrete_calls
            );
        }

        // Live Nu 0.117 differential test: `print $env.LAST_EXIT_CODE` after `^git rev-parse`
        // with `--var LAST_EXIT_CODE=2` prints `<sha>\n0\n` in BOTH original and residual!
        let diff_src = "for i in [1] { ^git rev-parse --short HEAD }\nprint $env.LAST_EXIT_CODE";
        let mut vars = BTreeMap::new();
        vars.insert("LAST_EXIT_CODE".into(), JVal::Number(2.into()));
        let diff_plan = plan_script(&PlanInput {
            source: diff_src.into(),
            vars,
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(diff_plan.analysis.kind, AnalysisKind::Closed);
        assert!(diff_plan.partial_eval.residual_parses);
        assert!(
            diff_plan
                .partial_eval
                .residual_script
                .contains("$env.LAST_EXIT_CODE"),
            "must NOT fold stale `$env.LAST_EXIT_CODE`:\n{}",
            diff_plan.partial_eval.residual_script
        );
        assert!(
            !diff_plan
                .partial_eval
                .concrete_env
                .contains_key("LAST_EXIT_CODE"),
            "invalidated LAST_EXIT_CODE should not be pinned as a stale `#MISE env` input"
        );
        let run_in_ws = |src: &str| {
            let out = std::process::Command::new("nu")
                .current_dir(workspace_root)
                .env("LAST_EXIT_CODE", "2")
                .args(["-n", "-c", src])
                .output()
                .expect("failed to execute `nu`");
            assert!(
                out.status.success(),
                "nu failed on `{src}`: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let orig_out = run_in_ws(diff_src);
        let res_out = run_in_ws(&diff_plan.partial_eval.residual_script);
        assert_eq!(orig_out.lines().last(), Some("0"));
        assert_eq!(res_out, orig_out);
    }

    #[test]
    fn residual_preserves_runtime_type_checks_in_live_nu() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let probe_dir =
            std::env::temp_dir().join(format!("nusage-probe-type-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&probe_dir);
        std::fs::create_dir_all(&probe_dir).unwrap();
        std::fs::write(probe_dir.join("secret-sentinel"), "do-not-enumerate").unwrap();
        let probe_glob = format!("{}/*", probe_dir.display());

        // Exact Blocker 2 reproducer: BOTH original AND emitted residual MUST fail with
        // `nu::shell::type_mismatch` (exit 1) and perform ZERO directory enumeration!
        let src = format!(
            "let g: any = (\"{probe_glob}\" | into glob)\nlet pat: string = $g\n^git rev-parse -- $pat"
        );
        let plan = plan_script(&PlanInput {
            source: src.clone(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(plan.static_audit.verdict, "workspace");
        assert_eq!(plan.partial_eval.verdict, "workspace");
        assert_eq!(plan.analysis.kind, AnalysisKind::Closed);
        assert!(
            plan.partial_eval.residual_parses,
            "residual must parse cleanly:\n{}",
            plan.partial_eval.residual_script
        );
        assert!(
            plan.partial_eval
                .residual_script
                .contains("let pat: string = $g"),
            "residual must preserve `: string` annotation:\n{}",
            plan.partial_eval.residual_script
        );
        assert!(
            plan.partial_eval.residual_script.contains("let g: any = "),
            "residual must preserve `: any` annotation:\n{}",
            plan.partial_eval.residual_script
        );

        let run_raw = |code: &str, env: Option<(&str, &str)>| {
            let mut cmd = std::process::Command::new("nu");
            cmd.current_dir(workspace_root).args(["-n", "-c", code]);
            if let Some((k, v)) = env {
                cmd.env(k, v);
            }
            cmd.output().expect("failed to execute `nu`")
        };

        let orig = run_raw(&src, None);
        let res = run_raw(&plan.partial_eval.residual_script, None);
        assert_eq!(orig.status.code(), Some(1), "original must fail");
        assert_eq!(res.status.code(), Some(1), "residual must fail");
        let orig_err = String::from_utf8_lossy(&orig.stderr);
        let res_err = String::from_utf8_lossy(&res.stderr);
        let orig_out = String::from_utf8_lossy(&orig.stdout);
        let res_out = String::from_utf8_lossy(&res.stdout);
        assert!(
            orig_err.contains("type_mismatch"),
            "original stderr={orig_err}"
        );
        assert!(
            res_err.contains("type_mismatch"),
            "residual stderr={res_err}"
        );
        assert!(
            !orig_out.contains("secret-sentinel") && !res_out.contains("secret-sentinel"),
            "must NOT enumerate probe directory! orig={orig_out:?} res={res_out:?}"
        );

        // Positive test: when `$pat: string` receives a real string, BOTH original and residual
        // succeed (exit 0) with identical stdout!
        let pos_src = "let g: any = $env.PAT_VAL\nlet pat: string = $g\n^git rev-parse -- $pat";
        let pos_open = plan_script(&PlanInput {
            source: pos_src.into(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(pos_open.partial_eval.verdict, "workspace");
        assert!(pos_open.partial_eval.residual_parses);
        assert!(
            pos_open
                .partial_eval
                .residual_script
                .contains("let pat: string = $g")
        );
        let pos_orig = run_raw(pos_src, Some(("PAT_VAL", "literal-arg")));
        let pos_res = run_raw(
            &pos_open.partial_eval.residual_script,
            Some(("PAT_VAL", "literal-arg")),
        );
        assert!(pos_orig.status.success() && pos_res.status.success());
        assert_eq!(
            String::from_utf8_lossy(&pos_res.stdout),
            String::from_utf8_lossy(&pos_orig.stdout)
        );
        assert!(String::from_utf8_lossy(&pos_res.stdout).contains("literal-arg"));

        // Additional runtime type-check paths: `mut pat: string`, piped `$g | let pat: string`,
        // and typed helper `def f [pat: string]`.
        for (label, code) in [
            (
                "mut_binding",
                format!(
                    "let g: any = (\"{probe_glob}\" | into glob)\nmut pat: string = \"ok\"\n$pat = $g\n^git rev-parse -- $pat"
                ),
            ),
            (
                "piped_let",
                format!(
                    "let g: any = (\"{probe_glob}\" | into glob)\n$g | let pat: string\n^git rev-parse -- $pat"
                ),
            ),
            (
                "typed_helper_param",
                format!(
                    "def f [pat: string] {{ ^git rev-parse -- $pat }}\nlet g: any = (\"{probe_glob}\" | into glob)\nf $g"
                ),
            ),
        ] {
            let p = plan_script(&PlanInput {
                source: code.clone(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert!(
                p.partial_eval.residual_parses,
                "{label}: residual failed to parse:\n{}",
                p.partial_eval.residual_script
            );
            let o = run_raw(&code, None);
            let r = run_raw(&p.partial_eval.residual_script, None);
            assert_eq!(o.status.code(), Some(1), "{label}: original must fail");
            assert_eq!(r.status.code(), Some(1), "{label}: residual must fail");
            assert!(
                !String::from_utf8_lossy(&r.stdout).contains("secret-sentinel"),
                "{label}: residual must not enumerate probe dir"
            );
        }

        // User `def` with an unverified return type (`nothing -> string` returning a glob) must
        // fail closed as `observe`/`external-fs` when called directly without `let`.
        let unverified_def = format!(
            "def f []: nothing -> string {{ let g: any = (\"{probe_glob}\" | into glob); $g }}\n^git rev-parse -- (f)"
        );
        let unverified_plan = plan_script(&PlanInput {
            source: unverified_def,
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(unverified_plan.static_audit.verdict, "observe");
        assert_eq!(unverified_plan.partial_eval.verdict, "observe");

        let _ = std::fs::remove_dir_all(&probe_dir);
    }

    #[test]
    fn builtin_glob_expansion_and_git_rev_parse_containment_match_in_both_phases() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");

        // Blocker 4 reproducers: `open --raw .[.]/foo`, `glob ".[.]/foo" | str join`, `ls .[.]/foo`,
        // plus `: glob` coercion and `wax` brace/repetition escapes.
        for src in [
            "open --raw .[.]/foo",
            "glob \".[.]/foo\" | str join",
            "ls .[.]/foo",
            "glob \"../*\" | str join",
            "glob \"/tmp/*\" | str join",
            "glob \"{..}/foo\" | str join",
            "glob \"<.:2>/foo\" | str join",
            "let p: glob = \".[.]/foo\"\nopen --raw $p",
            "let p = (\".[.]\" | path join \"foo\")\nglob $p | str join",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(
                plan.static_audit.verdict, "observe",
                "Phase A `{src}`: {plan:?}"
            );
            assert_eq!(
                plan.partial_eval.verdict, "observe",
                "Phase B `{src}`: {plan:?}"
            );
            assert!(
                plan.partial_eval
                    .concrete_calls
                    .iter()
                    .any(|c| c.authority == "external-fs"),
                "Phase B expected external-fs authority for `{src}`: {:?}",
                plan.partial_eval.concrete_calls
            );
        }

        // Write builtins with escaping globs escalate to `mutate`/`external-fs` in both phases.
        for src in ["cp .[.]/foo dst.txt", "mv .[.]/foo dst.txt", "rm .[.]/foo"] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.static_audit.verdict, "mutate", "Phase A `{src}`");
            assert_eq!(plan.partial_eval.verdict, "mutate", "Phase B `{src}`");
        }

        // Blocker 1: `git rev-parse` bare external operands and `--prefix` in BOTH phases.
        for src in [
            "^git rev-parse /tmp/nusage-probe/foo",
            "^git rev-parse --prefix /tmp/nusage-probe/ foo",
            "^git rev-parse --prefix=/tmp/nusage-probe/ foo",
            "^git rev-parse --prefix=/tmp/nusage-probe/",
        ] {
            let plan = plan_script(&PlanInput {
                source: src.into(),
                workspace_root: Some(workspace_root.to_path_buf()),
                declared_tools: vec!["git".into()],
                catalog: EffectCatalog::with_defaults(),
                ..Default::default()
            });
            assert_eq!(plan.static_audit.verdict, "observe", "Phase A `{src}`");
            assert_eq!(plan.partial_eval.verdict, "observe", "Phase B `{src}`");
            assert_eq!(
                plan.partial_eval.concrete_calls[0].authority, "external-fs",
                "`{src}`"
            );
            assert!(
                !plan.partial_eval.concrete_reads.is_empty(),
                "expected concrete reads for `{src}`"
            );
        }

        let safe_rev_parse = plan_script(&PlanInput {
            source: "^git rev-parse --short HEAD".into(),
            workspace_root: Some(workspace_root.to_path_buf()),
            declared_tools: vec!["git".into()],
            catalog: EffectCatalog::with_defaults(),
            ..Default::default()
        });
        assert_eq!(safe_rev_parse.static_audit.verdict, "workspace");
        assert_eq!(safe_rev_parse.partial_eval.verdict, "workspace");
    }
}
