//! Phase B — Invocation-Time Partial Evaluator & Canonical Residual Nushell Emitter directly over `nu_protocol::ast`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Argument, Block, Boolean, Call, Comparison, Expr, Expression, ExternalArgument, ListItem,
    MatchPattern, Math, Operator, PathMember, Pattern, Pipeline, RecordItem,
};
use nu_protocol::engine::StateWorkingSet;
use nu_protocol::{BlockId, DeclId, Value, VarId};
use nusage_spec::{EffectKind, InputSpec};
use serde_json::Value as JVal;

use super::analyze::static_literal_string;
use super::catalog::{EffectCatalog, classify_effects, lookup_builtin_effect};
use super::{
    ConcreteCall, ParsedProgram, PartialEval, PipelineInput, PlanDiagnostic, RequirementEntry,
    build_engine, parse_program, push_requirement, resolve_run_script,
};

#[derive(Debug, Clone)]
enum AbsVal {
    Known(JVal),
    Unknown(Option<String>),
    Closure { bid: BlockId, source: String },
}

impl AbsVal {
    fn as_known(&self) -> Option<&JVal> {
        match self {
            Self::Known(v) => Some(v),
            Self::Unknown(_) | Self::Closure { .. } => None,
        }
    }

    fn as_string_val(&self) -> Option<String> {
        match self {
            Self::Known(v) => Some(jval_to_plain_string(v)),
            Self::Unknown(_) | Self::Closure { .. } => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Known(JVal::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    fn to_nu_expr(&self) -> String {
        match self {
            Self::Known(v) => jval_to_nu_literal(v),
            Self::Unknown(Some(s)) if !s.is_empty() => s.clone(),
            Self::Unknown(_) => "null".to_string(),
            Self::Closure { source, .. } => source.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct EnvScope {
    by_id: HashMap<VarId, AbsVal>,
    by_name: HashMap<String, AbsVal>,
}

impl EnvScope {
    fn set(&mut self, id: Option<VarId>, name: Option<&str>, val: AbsVal) {
        if let Some(vid) = id {
            self.by_id.insert(vid, val.clone());
        }
        if let Some(n) = name {
            self.by_name
                .insert(n.trim_start_matches('$').to_string(), val);
        }
    }

    fn get(&self, id: VarId, name: &str) -> Option<&AbsVal> {
        self.by_id
            .get(&id)
            .or_else(|| self.by_name.get(name.trim_start_matches('$')))
    }
}

#[derive(Default)]
struct PevalState {
    calls: Vec<ConcreteCall>,
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    mise_tasks: BTreeSet<String>,
    env_reads: BTreeMap<String, JVal>,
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
    pure_decls: &'a HashSet<DeclId>,
    catalog: &'a EffectCatalog,
    env_vars: &'a BTreeMap<String, JVal>,
    workspace_root: &'a str,
    nu_lib_dirs: &'a [PathBuf],
    inlining: HashSet<DeclId>,
    visited_files: HashSet<PathBuf>,
}

/// Output of Phase B partial evaluation, including missing requirements, unsupported reasons, and any residual parse error detail for tri-state `Analysis`.
pub(crate) struct PartialEvalOutput {
    pub partial_eval: PartialEval,
    pub diagnostics: Vec<PlanDiagnostic>,
    pub missing_requirements: Vec<RequirementEntry>,
    pub unsupported_reasons: Vec<String>,
    pub residual_parse_error: Option<String>,
}

/// Run Phase B partial evaluation on `prog` with concrete argument/var/pipeline bindings.
#[allow(clippy::too_many_arguments)]
pub(crate) fn partial_eval(
    prog: &ParsedProgram<'_>,
    pure_decls: &HashSet<DeclId>,
    catalog: &EffectCatalog,
    args: &serde_json::Map<String, JVal>,
    pipeline_input: &PipelineInput,
    vars: &BTreeMap<String, JVal>,
    tool_specs: &BTreeMap<String, (String, String)>,
    workspace_root: &str,
    nu_lib_dirs: &[PathBuf],
    declared_input: Option<&InputSpec>,
) -> PartialEvalOutput {
    let mut scope = EnvScope::default();
    let mut bindings = args.clone();
    for (k, v) in vars {
        bindings.insert(format!("env.{k}"), v.clone());
    }

    // Bind explicit pipeline input association (`Absent` vs `Present { value }`, where `value` may be `null`).
    let initial_pipe_in = match pipeline_input {
        PipelineInput::Present { value } => {
            let v = AbsVal::Known(value.clone());
            scope.set(Some(nu_protocol::IN_VARIABLE_ID), Some("in"), v.clone());
            Some(v)
        }
        PipelineInput::Absent => {
            if let Some(inp) = declared_input
                && !inp.required
            {
                let v = AbsVal::Known(JVal::Null);
                scope.set(Some(nu_protocol::IN_VARIABLE_ID), Some("in"), v.clone());
                Some(v)
            } else {
                None
            }
        }
    };

    // Bind `$usage` record cleanly for scripts using `#!/usr/bin/env nus`.
    let usage_record = if args.contains_key("args") || args.contains_key("flags") {
        JVal::Object(args.clone())
    } else {
        let mut obj = serde_json::Map::new();
        obj.insert("args".into(), JVal::Object(args.clone()));
        obj.insert("flags".into(), JVal::Object(args.clone()));
        JVal::Object(obj)
    };
    scope.set(None, Some("usage"), AbsVal::Known(usage_record));

    // Also bind direct `main` parameters from `args` + signature defaults.
    if let Some(main_id) = prog.entrypoint_decl {
        let sig = prog.working_set.get_decl(main_id).signature();
        bind_signature_params(&sig, args, &mut scope);
    } else {
        for (k, v) in args {
            scope.set(None, Some(k), AbsVal::Known(v.clone()));
        }
    }

    let mut initial_files = HashSet::new();
    if let Some(f) = &prog.file {
        initial_files.insert(std::path::absolute(f).unwrap_or_else(|_| f.clone()));
    }

    let mut state = PevalState::default();
    let mut ctx = PevalCtx {
        prog,
        pure_decls,
        catalog,
        env_vars: vars,
        workspace_root,
        nu_lib_dirs,
        inlining: HashSet::new(),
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
            (AbsVal::Known(JVal::Null), false)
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
            AbsVal::Unknown(Some(expr_src)) if !expr_src.is_empty() => {
                state.statements.push(expr_src.clone());
            }
            AbsVal::Unknown(_) | AbsVal::Closure { .. } => {
                state.push_unsupported(
                    "script returns an unresolved runtime value that was not preserved in the residual program"
                        .into(),
                );
            }
            AbsVal::Known(v)
                if !v.is_null() && state.statements.is_empty() && state.calls.is_empty() =>
            {
                // A closed pure script returning a concrete non-null value keeps that value in its residual.
                state.statements.push(jval_to_nu_literal(v));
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
    let (residual_parses, residual_parse_error) =
        match verify_residual_parses(&residual_script, prog, nu_lib_dirs) {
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

    PartialEvalOutput {
        partial_eval,
        diagnostics: state.diagnostics,
        missing_requirements: state.missing_requirements,
        unsupported_reasons: state.unsupported_reasons,
        residual_parse_error,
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
            .cloned()
            .or_else(|| p.default_value.as_ref().map(nu_value_to_jval))
            .unwrap_or(JVal::Null);
        scope.set(p.var_id, Some(&alt), AbsVal::Known(val));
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
            .cloned()
            .or_else(|| f.default_value.as_ref().map(nu_value_to_jval))
            .unwrap_or_else(|| {
                if f.arg.is_none() {
                    JVal::Bool(false)
                } else {
                    JVal::Null
                }
            });
        scope.set(f.var_id, Some(&alt), AbsVal::Known(val));
    }
}

/// Evaluate a custom `def` body block, unwrapping Nu 0.117+'s single-element `Expr::Closure(inner)` wrapper and binding incoming pipeline input (`$in`) into `scope`.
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
        scope.set(Some(nu_protocol::IN_VARIABLE_ID), Some("in"), pin.clone());
    }
    let block = ctx.prog.working_set.get_block(bid).clone();
    if block.pipelines.len() == 1
        && block.pipelines[0].elements.len() == 1
        && let Expr::Closure(inner) = block.pipelines[0].elements[0].expr.expr
    {
        return eval_def_body(ctx, inner, scope, pipe_in, guard, state, emit_stmt);
    }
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
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    let mut last = AbsVal::Known(JVal::Null);
    let mut last_emitted = false;
    let mut first_real = true;
    for pipeline in &block.pipelines {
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
                scope.set(Some(*vid), Some("in"), pin.clone());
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
        last = eval_pipeline(ctx, pipeline, pipe_seed, scope, guard, state, emit_stmt);
        last_emitted = state.statements.len() > stmts_before;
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
        return AbsVal::Known(JVal::Null);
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
                return AbsVal::Known(JVal::Null);
            }
            if matches!(name, "let" | "mut" | "const") {
                if let (Some(lhs), Some(rhs)) =
                    (call.positional_iter().next(), call.positional_iter().nth(1))
                {
                    let (vid, vname) = var_decl_info(ctx, lhs);
                    let calls_before = state.calls.len();
                    let stmts_before = state.statements.len();
                    let val = eval_expr(ctx, rhs, initial_pipe_in, scope, guard, state, false);
                    let had_effects = state.calls.len() > calls_before;
                    let emitted_inlined = state.statements.len() > stmts_before;
                    if had_effects || matches!(val, AbsVal::Unknown(_)) {
                        let mut emitted_binding = emitted_inlined;
                        if emit_stmt
                            && had_effects
                            && !emitted_inlined
                            && let Some(vn) = vname.as_deref()
                            && let AbsVal::Unknown(Some(s)) = &val
                            && !s.is_empty()
                            && !s.contains('$')
                        {
                            state.statements.push(format!("{name} {vn} = {s}"));
                            emitted_binding = true;
                        }
                        if emit_stmt && had_effects && !emitted_binding {
                            let label = vname.as_deref().unwrap_or("_");
                            state.push_unsupported(format!(
                                "binding `${label}` depends on effectful/runtime computation that could not be reduced into a self-contained residual"
                            ));
                        }
                        if !had_effects && matches!(val, AbsVal::Unknown(Some(_))) {
                            scope.set(vid, vname.as_deref(), val);
                        } else {
                            scope.set(
                                vid,
                                vname.as_deref(),
                                AbsVal::Unknown(vname.as_ref().map(|n| format!("${n}"))),
                            );
                        }
                    } else {
                        scope.set(vid, vname.as_deref(), val);
                    }
                }
                return AbsVal::Known(JVal::Null);
            }
        }
    }

    // Evaluate pipeline stages left-to-right, tracking concrete value and residual segments.
    let mut cur_val: Option<AbsVal> = initial_pipe_in.cloned();
    let mut residual_stages: Vec<String> = Vec::new();
    let calls_before = state.calls.len();
    let stmts_before = state.statements.len();

    for (idx, elem) in pipeline.elements.iter().enumerate() {
        let pipe_in = cur_val.take();
        let next = eval_expr(
            ctx,
            &elem.expr,
            pipe_in.as_ref(),
            scope,
            guard,
            state,
            emit_stmt && pipeline.elements.len() == 1,
        );
        match &next {
            AbsVal::Known(_) => {
                // If an earlier stage already produced residual text, append this stage too;
                // otherwise the whole prefix folded purely!
                if !residual_stages.is_empty() {
                    residual_stages.push(ctx.prog.span_text(elem.expr.span));
                }
            }
            AbsVal::Unknown(res_txt) => {
                if residual_stages.is_empty()
                    && idx > 0
                    && let Some(prev) = &pipe_in
                {
                    residual_stages.push(prev.to_nu_expr());
                }
                if let Some(t) = res_txt
                    && !t.is_empty()
                {
                    residual_stages.push(t.clone());
                }
            }
            AbsVal::Closure { .. } => {
                // Never paste a raw closure literal directly as a pipeline stage.
            }
        }
        cur_val = Some(next);
    }

    let final_val = cur_val.unwrap_or(AbsVal::Known(JVal::Null));
    let produced_calls = state.calls.len() > calls_before;
    let already_emitted_stmts = state.statements.len() > stmts_before;

    if !residual_stages.is_empty() {
        let joined = residual_stages.join(" | ");
        if emit_stmt && produced_calls && !already_emitted_stmts {
            state.statements.push(joined.clone());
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
        Expr::Nothing => AbsVal::Known(JVal::Null),
        Expr::Bool(b) => AbsVal::Known(JVal::Bool(*b)),
        Expr::Int(i) => AbsVal::Known(JVal::from(*i)),
        Expr::Float(f) => AbsVal::Known(
            serde_json::Number::from_f64(*f)
                .map(JVal::Number)
                .unwrap_or(JVal::Null),
        ),
        Expr::String(s)
        | Expr::RawString(s)
        | Expr::Filepath(s, _)
        | Expr::Directory(s, _)
        | Expr::GlobPattern(s, _) => AbsVal::Known(JVal::String(s.clone())),
        Expr::Keyword(kw) => eval_expr(ctx, &kw.expr, pipe_in, scope, guard, state, emit_stmt),
        Expr::Collect(vid, inner) => {
            if let Some(pin) = pipe_in {
                scope.set(Some(*vid), Some("in"), pin.clone());
            } else if let Some(in_val) = scope.get(nu_protocol::IN_VARIABLE_ID, "in").cloned() {
                scope.set(Some(*vid), Some("in"), in_val);
            }
            eval_expr(ctx, inner, pipe_in, scope, guard, state, emit_stmt)
        }
        Expr::Var(vid) => {
            let name = ctx.prog.span_text(expr.span);
            if *vid == nu_protocol::IN_VARIABLE_ID || name == "$in" {
                pipe_in
                    .cloned()
                    .or_else(|| scope.get(*vid, "in").cloned())
                    .unwrap_or_else(|| AbsVal::Unknown(Some("$in".into())))
            } else if let Some(val) = scope.get(*vid, &name) {
                val.clone()
            } else {
                AbsVal::Unknown(Some(name))
            }
        }
        Expr::FullCellPath(fcp) => {
            eval_full_cell_path(ctx, expr, fcp, pipe_in, scope, guard, state)
        }
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
            let mut all_known = true;
            let mut out = String::new();
            for p in parts {
                let v = eval_expr(ctx, p, None, scope, guard, state, false);
                if let Some(s) = v.as_string_val() {
                    out.push_str(&s);
                } else {
                    all_known = false;
                }
            }
            if all_known {
                AbsVal::Known(JVal::String(out))
            } else {
                AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)))
            }
        }
        Expr::List(items) => {
            let mut out = Vec::new();
            let mut all_known = true;
            for item in items {
                match item {
                    ListItem::Item(e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(k) = v.as_known() {
                            out.push(k.clone());
                        } else {
                            all_known = false;
                        }
                    }
                    ListItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(JVal::Array(arr)) = v.as_known() {
                            out.extend(arr.iter().cloned());
                        } else {
                            all_known = false;
                        }
                    }
                }
            }
            if all_known {
                AbsVal::Known(JVal::Array(out))
            } else {
                AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)))
            }
        }
        Expr::Record(items) => {
            let mut map = serde_json::Map::new();
            let mut all_known = true;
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
                    }
                    RecordItem::Spread(_, e) => {
                        let v = eval_expr(ctx, e, None, scope, guard, state, false);
                        if let Some(JVal::Object(obj)) = v.as_known() {
                            map.extend(obj.clone());
                        } else {
                            all_known = false;
                        }
                    }
                }
            }
            if all_known {
                AbsVal::Known(JVal::Object(map))
            } else {
                AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)))
            }
        }
        Expr::UnaryNot(inner) => {
            let v = eval_expr(ctx, inner, None, scope, guard, state, false);
            if let Some(b) = v.as_bool() {
                AbsVal::Known(JVal::Bool(!b))
            } else {
                AbsVal::Unknown(Some(format!("not ({})", v.to_nu_expr())))
            }
        }
        Expr::BinaryOp(lhs, op_expr, rhs) => {
            eval_binary_op(ctx, lhs, op_expr, rhs, scope, guard, state)
        }
        Expr::Subexpression(bid) => {
            let block = ctx.prog.working_set.get_block(*bid).clone();
            eval_block_ref(ctx, &block, scope, pipe_in, guard, state, false, emit_stmt).0
        }
        Expr::Block(bid) => eval_block(ctx, *bid, scope, guard, state, false, emit_stmt),
        Expr::Closure(bid) => AbsVal::Closure {
            bid: *bid,
            source: ctx.prog.span_text(expr.span),
        },
        Expr::ExternalCall(head, args) => {
            eval_external_call(ctx, expr, head, args, scope, guard, state, emit_stmt)
        }
        Expr::Call(call) => eval_call(ctx, expr, call, pipe_in, scope, guard, state, emit_stmt),
        _ => AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
    }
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
        && let Some(first) = fcp.tail.first()
    {
        let key = match first {
            PathMember::String { val, .. } => val.as_str(),
            PathMember::Int { .. } => return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span))),
        };
        if let Some(val) = ctx.env_vars.get(key) {
            state.env_reads.insert(key.to_string(), val.clone());
            return match apply_cell_path(val, &fcp.tail[1..]) {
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
    AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)))
}

fn apply_cell_path(base: &JVal, tail: &[PathMember]) -> Option<JVal> {
    let mut cur = base;
    for seg in tail {
        match seg {
            PathMember::String { val, optional, .. } => match cur {
                JVal::Object(map) => {
                    if let Some(next) = map.get(val) {
                        cur = next;
                    } else if *optional {
                        return Some(JVal::Null);
                    } else {
                        return None;
                    }
                }
                JVal::Null if *optional => return Some(JVal::Null),
                _ => return None,
            },
            PathMember::Int { val, optional, .. } => match cur {
                JVal::Array(arr) => {
                    if let Some(next) = arr.get(*val) {
                        cur = next;
                    } else if *optional {
                        return Some(JVal::Null);
                    } else {
                        return None;
                    }
                }
                JVal::Null if *optional => return Some(JVal::Null),
                _ => return None,
            },
        }
    }
    Some(cur.clone())
}

fn eval_binary_op(
    ctx: &mut PevalCtx<'_>,
    lhs_e: &Expression,
    op_expr: &Expression,
    rhs_e: &Expression,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
) -> AbsVal {
    let Expr::Operator(op) = &op_expr.expr else {
        return AbsVal::Unknown(Some(ctx.prog.span_text(op_expr.span)));
    };

    // Short-circuit boolean `and` / `or` before evaluating RHS.
    if matches!(op, Operator::Boolean(Boolean::And)) {
        let lv = eval_expr(ctx, lhs_e, None, scope, guard, state, false);
        if lv.as_bool() == Some(false) {
            return AbsVal::Known(JVal::Bool(false));
        }
        let rv = eval_expr(ctx, rhs_e, None, scope, guard, state, false);
        if lv.as_bool() == Some(true) {
            return rv;
        }
        return AbsVal::Unknown(Some(format!("{} and {}", lv.to_nu_expr(), rv.to_nu_expr())));
    }
    if matches!(op, Operator::Boolean(Boolean::Or)) {
        let lv = eval_expr(ctx, lhs_e, None, scope, guard, state, false);
        if lv.as_bool() == Some(true) {
            return AbsVal::Known(JVal::Bool(true));
        }
        let rv = eval_expr(ctx, rhs_e, None, scope, guard, state, false);
        if lv.as_bool() == Some(false) {
            return rv;
        }
        return AbsVal::Unknown(Some(format!("{} or {}", lv.to_nu_expr(), rv.to_nu_expr())));
    }

    let lv = eval_expr(ctx, lhs_e, None, scope, guard, state, false);
    let rv = eval_expr(ctx, rhs_e, None, scope, guard, state, false);

    if let (Some(l), Some(r)) = (lv.as_known(), rv.as_known())
        && let Some(res) = eval_known_binop(*op, l, r)
    {
        return AbsVal::Known(res);
    }

    AbsVal::Unknown(Some(format!(
        "{} {} {}",
        lv.to_nu_expr(),
        op.as_str(),
        rv.to_nu_expr()
    )))
}

fn eval_known_binop(op: Operator, l: &JVal, r: &JVal) -> Option<JVal> {
    match op {
        Operator::Comparison(c) => {
            let b = match c {
                Comparison::Equal => l == r,
                Comparison::NotEqual => l != r,
                Comparison::LessThan => compare_num_or_str(l, r)? < std::cmp::Ordering::Equal,
                Comparison::LessThanOrEqual => {
                    compare_num_or_str(l, r)? <= std::cmp::Ordering::Equal
                }
                Comparison::GreaterThan => compare_num_or_str(l, r)? > std::cmp::Ordering::Equal,
                Comparison::GreaterThanOrEqual => {
                    compare_num_or_str(l, r)? >= std::cmp::Ordering::Equal
                }
                Comparison::StartsWith => {
                    jval_to_plain_string(l).starts_with(&jval_to_plain_string(r))
                }
                Comparison::NotStartsWith => {
                    !jval_to_plain_string(l).starts_with(&jval_to_plain_string(r))
                }
                Comparison::EndsWith => jval_to_plain_string(l).ends_with(&jval_to_plain_string(r)),
                Comparison::NotEndsWith => {
                    !jval_to_plain_string(l).ends_with(&jval_to_plain_string(r))
                }
                Comparison::In => match r {
                    JVal::Array(arr) => arr.contains(l),
                    JVal::Object(map) => map.contains_key(&jval_to_plain_string(l)),
                    JVal::String(s) => s.contains(&jval_to_plain_string(l)),
                    _ => return None,
                },
                Comparison::NotIn => !match r {
                    JVal::Array(arr) => arr.contains(l),
                    JVal::Object(map) => map.contains_key(&jval_to_plain_string(l)),
                    JVal::String(s) => s.contains(&jval_to_plain_string(l)),
                    _ => return None,
                },
                Comparison::Has => match l {
                    JVal::Array(arr) => arr.contains(r),
                    JVal::Object(map) => map.contains_key(&jval_to_plain_string(r)),
                    _ => return None,
                },
                Comparison::NotHas => !match l {
                    JVal::Array(arr) => arr.contains(r),
                    JVal::Object(map) => map.contains_key(&jval_to_plain_string(r)),
                    _ => return None,
                },
                _ => return None,
            };
            Some(JVal::Bool(b))
        }
        Operator::Boolean(Boolean::Xor) => Some(JVal::Bool(l.as_bool()? ^ r.as_bool()?)),
        Operator::Math(m) => match m {
            Math::Add => {
                if let (Some(a), Some(b)) = (l.as_i64(), r.as_i64()) {
                    Some(JVal::from(a + b))
                } else if let (Some(a), Some(b)) = (l.as_str(), r.as_str()) {
                    Some(JVal::String(format!("{a}{b}")))
                } else {
                    None
                }
            }
            Math::Subtract => Some(JVal::from(l.as_i64()? - r.as_i64()?)),
            Math::Multiply => Some(JVal::from(l.as_i64()? * r.as_i64()?)),
            Math::Divide => {
                let b = r.as_i64()?;
                (b != 0).then(|| JVal::from(l.as_i64().unwrap_or(0) / b))
            }
            Math::Modulo => {
                let b = r.as_i64()?;
                (b != 0).then(|| JVal::from(l.as_i64().unwrap_or(0) % b))
            }
            Math::Concatenate => match (l, r) {
                (JVal::Array(a), JVal::Array(b)) => {
                    let mut out = a.clone();
                    out.extend(b.iter().cloned());
                    Some(JVal::Array(out))
                }
                (JVal::String(a), JVal::String(b)) => Some(JVal::String(format!("{a}{b}"))),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn compare_num_or_str(l: &JVal, r: &JVal) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (l.as_i64(), r.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) {
        return a.partial_cmp(&b);
    }
    if let (Some(a), Some(b)) = (l.as_str(), r.as_str()) {
        return Some(a.cmp(b));
    }
    None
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
                if let Some(s) = v.as_string_val() {
                    residual_args.push(format_ext_arg(&s));
                    concrete_args.push(s);
                } else {
                    let src = v.to_nu_expr();
                    residual_args.push(src);
                    concrete_args.push("<unknown>".into());
                }
            }
            ExternalArgument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                if let Some(JVal::Array(arr)) = v.as_known() {
                    for item in arr {
                        let s = jval_to_plain_string(item);
                        residual_args.push(format_ext_arg(&s));
                        concrete_args.push(s);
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
    if bin == "mise"
        && concrete_args.first().is_some_and(|a| a == "run")
        && let Some(task) = concrete_args
            .iter()
            .skip(1)
            .find(|a| !a.starts_with('-') && *a != "<unknown>")
    {
        state.mise_tasks.insert(task.clone());
    }

    let resolved = ctx.catalog.resolve(bin, &concrete_args);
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
        "if" => return eval_if(ctx, call, scope, guard, state, emit_stmt),
        "match" => return eval_match(ctx, call, scope, guard, state, emit_stmt),
        "for" => return eval_for(ctx, call, scope, guard, state, emit_stmt),
        "try" => return eval_try(ctx, call, scope, guard, state, emit_stmt),
        "while" | "loop" => {
            let body = if name == "while" {
                call.positional_iter().nth(1)
            } else {
                call.positional_iter().next()
            };
            let loop_guard = join_guard(guard, &name);
            if let Some(b) = body {
                eval_expr(ctx, b, None, scope, Some(&loop_guard), state, emit_stmt);
            }
            return AbsVal::Unknown(Some(ctx.prog.span_text(expr.span)));
        }
        _ => {}
    }

    // Evaluate arguments once.
    let mut pos_vals: Vec<AbsVal> = Vec::new();
    let mut named_vals: BTreeMap<String, Option<AbsVal>> = BTreeMap::new();
    for arg in &call.arguments {
        match arg {
            Argument::Positional(e) | Argument::Unknown(e) => {
                pos_vals.push(eval_expr(ctx, e, None, scope, guard, state, false));
            }
            Argument::Spread(e) => {
                let v = eval_expr(ctx, e, None, scope, guard, state, false);
                if let Some(JVal::Array(arr)) = v.as_known() {
                    for item in arr {
                        pos_vals.push(AbsVal::Known(item.clone()));
                    }
                } else {
                    pos_vals.push(v);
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
            for v in &pos_vals {
                if let Some(s) = v.as_string_val() {
                    residual_args.push(format_ext_arg(&s));
                    concrete_args.push(s);
                } else {
                    residual_args.push(v.to_nu_expr());
                    concrete_args.push("<unknown>".into());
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
                        if matches!(v.as_known(), Some(JVal::Null) | Some(JVal::Bool(false))) {
                            continue;
                        }
                        if matches!(v.as_known(), Some(JVal::Bool(true))) {
                            concrete_args.push(flag.clone());
                            residual_args.push(flag);
                            continue;
                        }
                        if let Some(JVal::Array(arr)) = v.as_known() {
                            for item in arr {
                                let s = jval_to_plain_string(item);
                                concrete_args.push(flag.clone());
                                concrete_args.push(s.clone());
                                residual_args.push(flag.clone());
                                residual_args.push(format_ext_arg(&s));
                            }
                            continue;
                        }
                        concrete_args.push(flag.clone());
                        residual_args.push(flag);
                        if let Some(s) = v.as_string_val() {
                            concrete_args.push(s.clone());
                            residual_args.push(format_ext_arg(&s));
                        } else {
                            concrete_args.push("<unknown>".into());
                            residual_args.push(v.to_nu_expr());
                        }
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
        let sig = decl.signature();
        let mut fn_scope = EnvScope::default();
        for (p_idx, p) in sig
            .required_positional
            .iter()
            .chain(sig.optional_positional.iter())
            .enumerate()
        {
            let val = pos_vals
                .get(p_idx)
                .cloned()
                .or_else(|| {
                    p.default_value
                        .as_ref()
                        .map(|v| AbsVal::Known(nu_value_to_jval(v)))
                })
                .unwrap_or(AbsVal::Known(JVal::Null));
            fn_scope.set(p.var_id, Some(&p.name), val);
        }
        for f in &sig.named {
            if f.long == "help" {
                continue;
            }
            let alt = f.long.replace('-', "_");
            let val = match named_vals
                .get(&f.long)
                .or_else(|| f.short.and_then(|c| named_vals.get(&c.to_string())))
            {
                Some(Some(v)) => v.clone(),
                Some(None) => AbsVal::Known(JVal::Bool(true)),
                None => f
                    .default_value
                    .as_ref()
                    .map(|v| AbsVal::Known(nu_value_to_jval(v)))
                    .unwrap_or_else(|| {
                        if f.arg.is_none() {
                            AbsVal::Known(JVal::Bool(false))
                        } else {
                            AbsVal::Known(JVal::Null)
                        }
                    }),
            };
            fn_scope.set(f.var_id, Some(&alt), val);
        }

        let is_pure = ctx.pure_decls.contains(&call.decl_id);
        let all_known = pos_vals.iter().all(|v| v.as_known().is_some())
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
        let calls_before = state.calls.len();
        let stmts_before = state.statements.len();
        ctx.inlining.insert(call.decl_id);
        let (res, _) = eval_def_body(ctx, bid, &mut fn_scope, pipe_in, guard, state, emit_stmt);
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
            return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_vals, &named_vals)));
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
        return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_vals, &named_vals)));
    }

    // 2c. Handle dynamic closure invocation (`do`).
    if name == "do" {
        if let Some(AbsVal::Closure { bid, .. }) = pos_vals.first() {
            let mut closure_scope = scope.clone();
            let _ = eval_def_body(ctx, *bid, &mut closure_scope, pipe_in, guard, state, false);
        }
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
        return AbsVal::Unknown(Some(format_builtin_call(&name, &pos_vals, &named_vals)));
    }

    // 3. Try folding pure Nushell builtins when inputs & args are concrete.
    if let Some(folded) = try_fold_builtin(&name, pipe_in, &pos_vals, &named_vals) {
        return AbsVal::Known(folded);
    }

    // 4. Builtin effect lookup (FS reads/writes, `http *`, `date now`, `random *`, etc.).
    let concrete_path = if matches!(name.as_str(), "mv" | "cp") {
        pos_vals.last().and_then(|v| v.as_string_val())
    } else {
        pos_vals.first().and_then(|v| v.as_string_val())
    };
    let eff = lookup_builtin_effect(&name, concrete_path.as_deref(), ctx.workspace_root);
    let residual_call = format_builtin_call(&name, &pos_vals, &named_vals);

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
        if emit_stmt {
            state.statements.push(residual_call.clone());
        }
    }

    AbsVal::Unknown(Some(residual_call))
}

fn eval_if(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let Some(cond_e) = call.positional_iter().next() else {
        return AbsVal::Known(JVal::Null);
    };
    let cond_val = eval_expr(ctx, cond_e, None, scope, guard, state, false);
    if let Some(b) = cond_val.as_bool() {
        state.pruned_branches += 1;
        return if b {
            call.positional_iter()
                .nth(1)
                .map(|t| eval_expr(ctx, t, None, scope, guard, state, emit_stmt))
                .unwrap_or(AbsVal::Known(JVal::Null))
        } else {
            call.positional_iter()
                .nth(2)
                .map(|e| eval_expr(ctx, e, None, scope, guard, state, emit_stmt))
                .unwrap_or(AbsVal::Known(JVal::Null))
        };
    }

    // Sound widening: condition is runtime-dependent -> evaluate BOTH branches conservatively.
    let cond_src = cond_val.to_nu_expr();
    let then_guard = join_guard(guard, &cond_src);
    let mut then_scope = scope.clone();
    let then_stmt_start = state.statements.len();
    let then_val = call
        .positional_iter()
        .nth(1)
        .map(|t| {
            eval_expr(
                ctx,
                t,
                None,
                &mut then_scope,
                Some(&then_guard),
                state,
                true,
            )
        })
        .unwrap_or(AbsVal::Known(JVal::Null));
    let mut then_stmts: Vec<String> = state.statements.drain(then_stmt_start..).collect();
    if then_stmts.is_empty()
        && let Some(expr_str) = residual_value_expr(&then_val)
    {
        then_stmts.push(expr_str);
    }

    let else_guard = join_guard(guard, &format!("not ({cond_src})"));
    let mut else_scope = scope.clone();
    let else_stmt_start = state.statements.len();
    let has_else = call.positional_iter().nth(2).is_some();
    let else_val = call
        .positional_iter()
        .nth(2)
        .map(|e| {
            eval_expr(
                ctx,
                e,
                None,
                &mut else_scope,
                Some(&else_guard),
                state,
                true,
            )
        })
        .unwrap_or(AbsVal::Known(JVal::Null));
    let mut else_stmts: Vec<String> = state.statements.drain(else_stmt_start..).collect();
    if else_stmts.is_empty()
        && has_else
        && let Some(expr_str) = residual_value_expr(&else_val)
    {
        else_stmts.push(expr_str);
    }

    if !then_stmts.is_empty() || !else_stmts.is_empty() {
        let cond_wrapped = if cond_src.starts_with('(') && cond_src.ends_with(')') {
            cond_src
        } else {
            format!("({cond_src})")
        };
        let mut s = format!("if {cond_wrapped} {{\n");
        for line in &then_stmts {
            s.push_str(&format!("  {line}\n"));
        }
        s.push('}');
        if !else_stmts.is_empty() {
            s.push_str(" else {\n");
            for line in &else_stmts {
                s.push_str(&format!("  {line}\n"));
            }
            s.push('}');
        }
        if emit_stmt {
            state.statements.push(s.clone());
        }
        return AbsVal::Unknown(Some(s));
    }

    AbsVal::Unknown(None)
}

fn residual_value_expr(val: &AbsVal) -> Option<String> {
    match val {
        AbsVal::Known(v) if !v.is_null() => Some(jval_to_nu_literal(v)),
        AbsVal::Unknown(Some(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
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
        return AbsVal::Known(JVal::Null);
    };
    let Some(arms_e) = call.positional_iter().nth(1) else {
        return AbsVal::Known(JVal::Null);
    };
    let Expr::MatchBlock(arms) = &arms_e.expr else {
        return AbsVal::Unknown(None);
    };

    let scrut_val = eval_expr(ctx, scrut_e, None, scope, guard, state, false);
    if let Some(k) = scrut_val.as_known() {
        for (pat, body) in arms {
            let mut bound = scope.clone();
            if pattern_matches(ctx, pat, k, &mut bound) {
                state.pruned_branches += arms.len().saturating_sub(1);
                return eval_expr(ctx, body, None, &mut bound, guard, state, emit_stmt);
            }
        }
        state.pruned_branches += arms.len();
        return AbsVal::Known(JVal::Null);
    }

    // Sound widening: scrutinee unknown -> visit every arm under `may` guard.
    for (pat, body) in arms {
        let pat_src = ctx.prog.span_text(pat.span);
        let arm_guard = join_guard(guard, &format!("match {pat_src}"));
        let mut arm_scope = scope.clone();
        eval_expr(
            ctx,
            body,
            None,
            &mut arm_scope,
            Some(&arm_guard),
            state,
            emit_stmt,
        );
    }
    AbsVal::Unknown(None)
}

fn pattern_matches(
    ctx: &PevalCtx<'_>,
    pat: &MatchPattern,
    val: &JVal,
    scope: &mut EnvScope,
) -> bool {
    if pat.guard.is_some() {
        return false;
    }
    match &pat.pattern {
        Pattern::IgnoreValue => true,
        Pattern::Variable(vid) => {
            let name = ctx.prog.span_text(pat.span);
            scope.set(Some(*vid), Some(&name), AbsVal::Known(val.clone()));
            true
        }
        Pattern::Value(v) => nu_value_to_jval(v) == *val,
        Pattern::Expression(e) => {
            static_literal_string(e).is_some_and(|s| jval_to_plain_string(val) == s)
        }
        Pattern::Or(alts) => alts.iter().any(|p| pattern_matches(ctx, p, val, scope)),
        _ => false,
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
        return AbsVal::Known(JVal::Null);
    };
    let Some(iter_e) = call.positional_iter().nth(1) else {
        return AbsVal::Known(JVal::Null);
    };
    let Some(body_e) = call.positional_iter().nth(2) else {
        return AbsVal::Known(JVal::Null);
    };
    let (vid, vname) = var_decl_info(ctx, var_e);
    let iter_val = eval_expr(ctx, iter_e, None, scope, guard, state, false);
    if let Some(JVal::Array(items)) = iter_val.as_known()
        && items.len() <= 16
    {
        for item in items {
            let mut iter_scope = scope.clone();
            iter_scope.set(vid, vname.as_deref(), AbsVal::Known(item.clone()));
            eval_expr(ctx, body_e, None, &mut iter_scope, guard, state, emit_stmt);
        }
        return AbsVal::Known(JVal::Null);
    }

    let loop_guard = join_guard(guard, &format!("for {}", iter_val.to_nu_expr()));
    let mut loop_scope = scope.clone();
    loop_scope.set(
        vid,
        vname.as_deref(),
        AbsVal::Unknown(vname.as_ref().map(|n| format!("${n}"))),
    );
    eval_expr(
        ctx,
        body_e,
        None,
        &mut loop_scope,
        Some(&loop_guard),
        state,
        emit_stmt,
    );
    AbsVal::Unknown(None)
}

fn eval_try(
    ctx: &mut PevalCtx<'_>,
    call: &Call,
    scope: &mut EnvScope,
    guard: Option<&str>,
    state: &mut PevalState,
    emit_stmt: bool,
) -> AbsVal {
    let try_guard = join_guard(guard, "try");
    let res = call
        .positional_iter()
        .next()
        .map(|b| eval_expr(ctx, b, None, scope, Some(&try_guard), state, emit_stmt))
        .unwrap_or(AbsVal::Known(JVal::Null));
    if let Some(catch_e) = call.positional_iter().nth(1) {
        let catch_guard = join_guard(guard, "catch");
        let mut catch_scope = scope.clone();
        eval_expr(
            ctx,
            catch_e,
            None,
            &mut catch_scope,
            Some(&catch_guard),
            state,
            false,
        );
    }
    res
}

fn try_fold_builtin(
    name: &str,
    pipe_in: Option<&AbsVal>,
    pos_vals: &[AbsVal],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
) -> Option<JVal> {
    // Short-circuit `default`: if pipeline input is already known non-null, keep it!
    if name == "default"
        && let Some(AbsVal::Known(v)) = pipe_in
        && !v.is_null()
    {
        return Some(v.clone());
    }

    let args: Option<Vec<&JVal>> = pos_vals.iter().map(|v| v.as_known()).collect();
    let args = args?;

    if name == "echo" {
        return match args.len() {
            1 => Some(args[0].clone()),
            n if n > 1 => Some(JVal::Array(args.into_iter().cloned().collect())),
            _ => None,
        };
    }

    let inp = pipe_in?.as_known()?;
    match name {
        "default" => Some(if inp.is_null() {
            (*args.first()?).clone()
        } else {
            inp.clone()
        }),
        "path join" => {
            let mut p = std::path::PathBuf::from(jval_to_plain_string(inp));
            for a in args {
                p.push(jval_to_plain_string(a));
            }
            Some(JVal::String(p.to_string_lossy().into_owned()))
        }
        "path dirname" => Some(JVal::String(
            std::path::Path::new(&jval_to_plain_string(inp))
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )),
        "path basename" => Some(JVal::String(
            std::path::Path::new(&jval_to_plain_string(inp))
                .file_name()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )),
        "str trim" => Some(JVal::String(jval_to_plain_string(inp).trim().to_string())),
        "str lowercase" | "str downcase" => {
            Some(JVal::String(jval_to_plain_string(inp).to_lowercase()))
        }
        "str uppercase" | "str upcase" => {
            Some(JVal::String(jval_to_plain_string(inp).to_uppercase()))
        }
        "str length" => Some(JVal::from(jval_to_plain_string(inp).len() as i64)),
        "str starts-with" => Some(JVal::Bool(
            jval_to_plain_string(inp).starts_with(&jval_to_plain_string(args.first()?)),
        )),
        "str ends-with" => Some(JVal::Bool(
            jval_to_plain_string(inp).ends_with(&jval_to_plain_string(args.first()?)),
        )),
        "str contains" => Some(JVal::Bool(
            jval_to_plain_string(inp).contains(&jval_to_plain_string(args.first()?)),
        )),
        "str join" => {
            let arr = inp.as_array()?;
            let sep = args
                .first()
                .map(|a| jval_to_plain_string(a))
                .unwrap_or_default();
            let joined = arr
                .iter()
                .map(jval_to_plain_string)
                .collect::<Vec<_>>()
                .join(&sep);
            Some(JVal::String(joined))
        }
        "str replace" => {
            let from = jval_to_plain_string(args.first()?);
            let to = jval_to_plain_string(args.get(1)?);
            let s = jval_to_plain_string(inp);
            let replaced = if named_vals.contains_key("all") || named_vals.contains_key("a") {
                s.replace(&from, &to)
            } else {
                s.replacen(&from, &to, 1)
            };
            Some(JVal::String(replaced))
        }
        "split row" => {
            let sep = jval_to_plain_string(args.first()?);
            let parts = jval_to_plain_string(inp)
                .split(&sep)
                .map(|s| JVal::String(s.to_string()))
                .collect();
            Some(JVal::Array(parts))
        }
        "length" => match inp {
            JVal::Array(a) => Some(JVal::from(a.len() as i64)),
            JVal::Object(m) => Some(JVal::from(m.len() as i64)),
            JVal::String(s) => Some(JVal::from(s.len() as i64)),
            _ => None,
        },
        "is-empty" => match inp {
            JVal::Array(a) => Some(JVal::Bool(a.is_empty())),
            JVal::Object(m) => Some(JVal::Bool(m.is_empty())),
            JVal::String(s) => Some(JVal::Bool(s.is_empty())),
            JVal::Null => Some(JVal::Bool(true)),
            _ => None,
        },
        "is-not-empty" => match inp {
            JVal::Array(a) => Some(JVal::Bool(!a.is_empty())),
            JVal::Object(m) => Some(JVal::Bool(!m.is_empty())),
            JVal::String(s) => Some(JVal::Bool(!s.is_empty())),
            JVal::Null => Some(JVal::Bool(false)),
            _ => None,
        },
        "first" => inp.as_array()?.first().cloned(),
        "last" => inp.as_array()?.last().cloned(),
        "into string" => Some(JVal::String(jval_to_plain_string(inp))),
        "into int" => match inp {
            JVal::Number(n) => n.as_i64().map(JVal::from),
            JVal::String(s) => s.trim().parse::<i64>().ok().map(JVal::from),
            JVal::Bool(b) => Some(JVal::from(if *b { 1i64 } else { 0i64 })),
            _ => None,
        },
        "into bool" => match inp {
            JVal::Bool(b) => Some(JVal::Bool(*b)),
            JVal::String(s) => match s.as_str() {
                "true" => Some(JVal::Bool(true)),
                "false" => Some(JVal::Bool(false)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn format_builtin_call(
    name: &str,
    pos_vals: &[AbsVal],
    named_vals: &BTreeMap<String, Option<AbsVal>>,
) -> String {
    let mut parts = vec![name.to_string()];
    for (k, v_opt) in named_vals {
        let flag = if k.len() == 1 {
            format!("-{k}")
        } else {
            format!("--{k}")
        };
        match v_opt {
            None => parts.push(flag),
            Some(v) => parts.push(format!("{flag}={}", v.to_nu_expr())),
        }
    }
    for v in pos_vals {
        parts.push(v.to_nu_expr());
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

fn nu_value_to_jval(val: &Value) -> JVal {
    match val {
        Value::Nothing { .. } => JVal::Null,
        Value::Bool { val, .. } => JVal::Bool(*val),
        Value::Int { val, .. } => JVal::from(*val),
        Value::Float { val, .. } => serde_json::Number::from_f64(*val)
            .map(JVal::Number)
            .unwrap_or(JVal::Null),
        Value::String { val, .. } => JVal::String(val.clone()),
        Value::List { vals, .. } => JVal::Array(vals.iter().map(nu_value_to_jval).collect()),
        Value::Record { val, .. } => {
            let mut m = serde_json::Map::new();
            for (k, v) in val.iter() {
                m.insert(k.clone(), nu_value_to_jval(v));
            }
            JVal::Object(m)
        }
        other => JVal::String(other.to_expanded_string(", ", &nu_protocol::Config::default())),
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

pub(crate) fn jval_to_nu_literal(v: &JVal) -> String {
    match v {
        JVal::Null => "null".into(),
        JVal::Bool(b) => b.to_string(),
        JVal::Number(n) => n.to_string(),
        JVal::String(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\"")),
        JVal::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(jval_to_nu_literal).collect();
            format!("[{}]", parts.join(", "))
        }
        JVal::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{k}: {}", jval_to_nu_literal(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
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
        pure_decls: &HashSet::new(),
        catalog: ctx.catalog,
        env_vars: ctx.env_vars,
        workspace_root: ctx.workspace_root,
        nu_lib_dirs: ctx.nu_lib_dirs,
        inlining: HashSet::new(),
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
    for mut req in child_state.missing_requirements {
        req.line = call_line;
        push_requirement(&mut state.missing_requirements, req);
    }
    for r in child_state.unsupported_reasons {
        state.push_unsupported(r);
    }
}

/// Verify the emitted canonical residual script parses cleanly in `nu_parser`.
fn verify_residual_parses(
    residual: &str,
    prog: &ParsedProgram<'_>,
    nu_lib_dirs: &[PathBuf],
) -> Result<(), String> {
    if residual.trim().is_empty() {
        return Ok(());
    }
    let engine = build_engine(prog.file.as_deref(), nu_lib_dirs);
    let mut working_set = StateWorkingSet::new(&engine);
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
        // Branch 1: --live=false, --mode="graph" -> prunes network & jj branches, refines observe -> pure!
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

        assert_eq!(report.static_audit.verdict, "observe");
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

        assert_eq!(report.partial_eval.verdict, "pure");
        assert_eq!(report.analysis.kind, AnalysisKind::Closed);
        assert_eq!(report.analysis.effect_status, EffectStatus::EffectFree);
        assert!(report.analysis.pure);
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
}
