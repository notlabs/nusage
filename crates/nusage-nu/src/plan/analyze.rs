//! Phase A — Static Effect, Authority, Gate, Mise Tool-Graph, and `@const` Purity Analyzer directly on `nu_protocol::ast`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Argument, Assignment, Block, Call, Expr, Expression, ExternalArgument, ListItem, Operator,
    PathMember, PipelineRedirection, RecordItem, RedirectionTarget,
};
use nu_protocol::engine::StateWorkingSet;
use nu_protocol::{BlockId, DeclId, Type, VarId};
use nusage_spec::EffectKind;

use super::catalog::{
    BuiltinPath, EffectCatalog, FsNamedFlag, OwnedBuiltinPath, UNKNOWN_SPREAD_ARG,
    accepts_optional_closure_callback, classify_effects, classify_fs_named_flag,
    decode_encoded_arg, encode_glob_arg, encode_tilde_arg, has_nu_glob_wildcards,
    has_nu_multidot_segment, is_nu_tilde_path, lookup_builtin_effect_typed,
};
use super::{
    ConstFunction, EffectEntry, EnvRead, Gate, MiseTaskCall, ParsedProgram, PlanDiagnostic,
    RequirementEntry, StaticAudit, ToolAudit, build_engine, parse_program, push_requirement,
    resolve_run_script,
};

#[derive(Default)]
struct AuditState {
    must_effects: Vec<EffectEntry>,
    may_effects: Vec<EffectEntry>,
    requirements: Vec<RequirementEntry>,
    gates: Vec<Gate>,
    declared_must: BTreeSet<String>,
    declared_may: BTreeSet<String>,
    undeclared: BTreeSet<String>,
    escaped: BTreeSet<String>,
    dynamic: BTreeSet<String>,
    env_reads: Vec<EnvRead>,
    mise_task_calls: Vec<MiseTaskCall>,
    diagnostics: Vec<PlanDiagnostic>,
    unsupported_reasons: Vec<String>,
    reads_top_level_in: bool,
}

impl AuditState {
    fn push_effect(&mut self, mut entry: EffectEntry, guard: Option<&str>) {
        entry.guard = guard.map(str::to_string);
        if guard.is_none() {
            self.must_effects.push(entry);
        } else {
            self.may_effects.push(entry);
        }
    }

    fn push_unsupported(&mut self, reason: String) {
        if !reason.is_empty() && !self.unsupported_reasons.contains(&reason) {
            self.unsupported_reasons.push(reason);
        }
    }
}

struct AuditCtx<'a> {
    prog: &'a ParsedProgram<'a>,
    catalog: &'a EffectCatalog,
    declared_tools: &'a [String],
    workspace_root: &'a str,
    nu_lib_dirs: &'a [PathBuf],
    visiting: HashSet<DeclId>,
    visiting_blocks: HashSet<BlockId>,
    visited_files: HashSet<PathBuf>,
    closure_vars: HashMap<VarId, Vec<BlockId>>,
    at_entrypoint_pipeline_head: bool,
}

/// Run Phase A static audit on `prog`.
/// Returns `(StaticAudit, statically-proven pure DeclIds, diagnostics, unsupported_reasons, reads_top_level_in)`.
pub(crate) fn analyze_static(
    prog: &ParsedProgram<'_>,
    catalog: &EffectCatalog,
    declared_tools: &[String],
    workspace_root: &str,
    nu_lib_dirs: &[PathBuf],
    _has_declared_input: bool,
) -> (
    StaticAudit,
    HashSet<DeclId>,
    Vec<PlanDiagnostic>,
    Vec<String>,
    bool,
) {
    let mut diagnostics = Vec::new();
    let mut const_functions = Vec::new();
    let mut pure_decls = HashSet::new();
    let mut initial_files = HashSet::new();
    if let Some(f) = &prog.file {
        initial_files.insert(std::path::absolute(f).unwrap_or_else(|_| f.clone()));
    }

    // 1. Analyze every local `def` for purity & verify `@const` assertions.
    for &decl_id in &prog.local_decls {
        let decl = prog.working_set.get_decl(decl_id);
        let name = decl.name().to_string();
        if Some(decl_id) == prog.entrypoint_decl {
            continue;
        }
        let declared_const = decl.attributes().iter().any(|(k, _)| k == "const");
        let Some(bid) = decl.block_id() else {
            continue;
        };

        let mut fn_state = AuditState::default();
        let mut ctx = AuditCtx {
            prog,
            catalog,
            declared_tools,
            workspace_root,
            nu_lib_dirs,
            visiting: HashSet::from([decl_id]),
            visiting_blocks: HashSet::new(),
            visited_files: initial_files.clone(),
            closure_vars: HashMap::new(),
            at_entrypoint_pipeline_head: false,
        };
        walk_block(&mut ctx, bid, None, &mut fn_state);
        if declared_const {
            let block = prog.working_set.get_block(bid).clone();
            if let Some(last_elem) = block.pipelines.last().and_then(|p| p.elements.last()) {
                for cb_bid in collect_expr_closures(&ctx, &last_elem.expr) {
                    walk_block(&mut ctx, cb_bid, Some("returned closure"), &mut fn_state);
                }
            }
        }

        let mut violations = Vec::new();
        for eff in fn_state
            .must_effects
            .iter()
            .chain(fn_state.may_effects.iter())
        {
            if eff.kind != EffectKind::Pure {
                violations.push(format!(
                    "{} ({}) via `{}` at line {}",
                    eff.kind.as_str(),
                    eff.authority,
                    eff.command,
                    eff.line
                ));
            }
        }
        for env_r in &fn_state.env_reads {
            violations.push(format!(
                "ambient $env.{} read at line {}",
                env_r.name, env_r.line
            ));
        }

        let inferred_pure = violations.is_empty();
        if inferred_pure {
            pure_decls.insert(decl_id);
        }
        if declared_const && !inferred_pure {
            let line = prog
                .working_set
                .get_block(bid)
                .span
                .map(|s| prog.line_of(s))
                .unwrap_or(1);
            diagnostics.push(PlanDiagnostic {
                level: "error".into(),
                code: "const_purity_violation".into(),
                message: format!(
                    "@const function `{name}` is not pure: {}",
                    violations.join("; ")
                ),
                line,
            });
        }

        const_functions.push(ConstFunction {
            name,
            declared_const,
            inferred_pure,
            violations,
        });
    }

    // 2. Walk reachable execution from entrypoint (`main` if defined, else top-level statements).
    let mut state = AuditState::default();
    let mut ctx = AuditCtx {
        prog,
        catalog,
        declared_tools,
        workspace_root,
        nu_lib_dirs,
        visiting: HashSet::new(),
        visiting_blocks: HashSet::new(),
        visited_files: initial_files,
        closure_vars: HashMap::new(),
        at_entrypoint_pipeline_head: false,
    };
    if let Some(main_id) = prog.entrypoint_decl {
        if let Some(bid) = prog.working_set.get_decl(main_id).block_id() {
            ctx.visiting.insert(main_id);
            walk_entrypoint_block(&mut ctx, bid, None, &mut state);
        }
    } else {
        walk_block_ref(&mut ctx, &prog.root_block, None, &mut state, true, true);
    }

    let all_effects: Vec<(EffectKind, &str)> = state
        .must_effects
        .iter()
        .chain(state.may_effects.iter())
        .map(|e| (e.kind, e.authority.as_str()))
        .collect();
    let cls = classify_effects(all_effects);

    diagnostics.extend(state.diagnostics);

    // 3. Check `#MISE tags=["observation"]` consistency against static verdict.
    let tagged_obs = prog.mise_header.tags.iter().any(|t| t == "observation");
    if !tagged_obs && matches!(cls.verdict.as_str(), "observe" | "mutate") {
        let has_must_impure = state
            .must_effects
            .iter()
            .any(|e| matches!(e.kind, EffectKind::Observe | EffectKind::Mutate));
        if has_must_impure {
            diagnostics.push(PlanDiagnostic {
                level: "info".into(),
                code: "inferred_external_authority".into(),
                message: format!(
                    "Script unconditionally reaches external authority (`{}`) without #MISE tags=[\"observation\"]",
                    cls.verdict
                ),
                line: 1,
            });
        }
    }

    let static_audit = StaticAudit {
        verdict: cls.verdict,
        must_effects: state.must_effects,
        may_effects: state.may_effects,
        requirements: state.requirements,
        gates: state.gates,
        tools: ToolAudit {
            declared_must: state.declared_must.into_iter().collect(),
            declared_may: state.declared_may.into_iter().collect(),
            undeclared: state.undeclared.into_iter().collect(),
            escaped: state.escaped.into_iter().collect(),
            dynamic: state.dynamic.into_iter().collect(),
        },
        env_reads: state.env_reads,
        mise_task_calls: state.mise_task_calls,
        const_functions,
    };

    (
        static_audit,
        pure_decls,
        diagnostics,
        state.unsupported_reasons,
        state.reads_top_level_in,
    )
}

fn walk_entrypoint_block(
    ctx: &mut AuditCtx<'_>,
    bid: BlockId,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let block = ctx.prog.working_set.get_block(bid).clone();
    walk_block_ref(ctx, &block, guard, state, false, true);
}

fn join_guard(outer: Option<&str>, inner: &str) -> String {
    match outer {
        Some(o) if !o.is_empty() => format!("{o} and {inner}"),
        _ => inner.to_string(),
    }
}

fn walk_block(ctx: &mut AuditCtx<'_>, bid: BlockId, guard: Option<&str>, state: &mut AuditState) {
    let block = ctx.prog.working_set.get_block(bid).clone();
    walk_block_ref(ctx, &block, guard, state, false, false);
}

fn walk_block_ref(
    ctx: &mut AuditCtx<'_>,
    block: &Block,
    guard: Option<&str>,
    state: &mut AuditState,
    skip_preamble: bool,
    is_entrypoint: bool,
) {
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    let prev_head = ctx.at_entrypoint_pipeline_head;
    for pipeline in &block.pipelines {
        for (idx, elem) in pipeline.elements.iter().enumerate() {
            if skip_preamble && elem.expr.span.end <= preamble_end {
                continue;
            }
            if skip_preamble
                && elem.expr.span.start < preamble_end
                && let Expr::Collect(_, inner) = &elem.expr.expr
                && let Expr::Block(bid) = inner.expr
            {
                let inner_blk = ctx.prog.working_set.get_block(bid).clone();
                walk_block_ref(ctx, &inner_blk, guard, state, true, is_entrypoint);
                continue;
            }
            ctx.at_entrypoint_pipeline_head = is_entrypoint && idx == 0;
            walk_expr(ctx, &elem.expr, guard, state);
            if let Some(redir) = &elem.redirection {
                walk_redirection(ctx, redir, guard, state);
            }
        }
    }
    ctx.at_entrypoint_pipeline_head = prev_head;
}

fn walk_redirection(
    ctx: &mut AuditCtx<'_>,
    redir: &PipelineRedirection,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let targets: [&RedirectionTarget; 2] = match redir {
        PipelineRedirection::Single { target, .. } => [target, target],
        PipelineRedirection::Separate { out, err } => [out, err],
    };
    let count = match redir {
        PipelineRedirection::Single { .. } => 1,
        PipelineRedirection::Separate { .. } => 2,
    };
    for target in &targets[..count] {
        if let RedirectionTarget::File { expr, span, .. } = target {
            walk_expr(ctx, expr, guard, state);
            let typed_path = static_builtin_path(&ctx.prog.working_set, expr);
            let ext = typed_path
                .as_ref()
                .is_external("redirection", ctx.workspace_root);
            let path = typed_path.as_str().map(str::to_string);
            let writes = path.clone().into_iter().collect();
            state.push_effect(
                EffectEntry {
                    kind: if ext {
                        EffectKind::Mutate
                    } else {
                        EffectKind::Write
                    },
                    authority: if ext { "external-fs" } else { "workspace" }.into(),
                    command: "redirection".into(),
                    args_summary: path,
                    escaped: false,
                    guard: None,
                    reads: Vec::new(),
                    writes,
                    line: ctx.prog.line_of(*span),
                },
                guard,
            );
        }
    }
}

fn walk_expr(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    match &expr.expr {
        Expr::AttributeBlock(ab) => {
            walk_expr(ctx, &ab.item, guard, state);
        }
        Expr::Var(vid) => {
            if *vid == ctx.prog.mise_id {
                push_requirement(
                    &mut state.requirements,
                    RequirementEntry {
                        capability: "task-context".into(),
                        env: None,
                        source: Some("mise_binding".into()),
                        detail: Some("the script reads the host's $mise binding".into()),
                        line: ctx.prog.line_of(expr.span),
                    },
                );
            }
            if ctx.at_entrypoint_pipeline_head
                && (*vid == nu_protocol::IN_VARIABLE_ID || ctx.prog.span_text(expr.span) == "$in")
            {
                state.reads_top_level_in = true;
            }
        }
        Expr::Block(bid) | Expr::Subexpression(bid) => {
            let block = ctx.prog.working_set.get_block(*bid).clone();
            walk_block_ref(
                ctx,
                &block,
                guard,
                state,
                false,
                ctx.at_entrypoint_pipeline_head,
            );
        }
        Expr::RowCondition(bid) => {
            walk_block(ctx, *bid, guard, state);
        }
        Expr::Closure(_) => {
            // Constructing a closure literal does not execute its body; closure bodies are
            // audited at invocation sites (`do`, `try`/`catch`/`finally`, higher-order builtins,
            // and indirect callback calls) via `collect_expr_closures` and `ctx.closure_vars`.
        }
        Expr::Keyword(kw) => {
            walk_expr(ctx, &kw.expr, guard, state);
        }
        Expr::UnaryNot(inner) | Expr::Collect(_, inner) => {
            walk_expr(ctx, inner, guard, state);
        }
        Expr::BinaryOp(lhs, op, rhs) => {
            if let Expr::Operator(Operator::Assignment(assign_op)) = &op.expr {
                let env_assign = match &lhs.expr {
                    Expr::FullCellPath(fcp) if is_env_var(ctx, &fcp.head) => {
                        let key = fcp.tail.first().map(|m| match m {
                            PathMember::String { val, .. } => val.clone(),
                            PathMember::Int { val, .. } => val.to_string(),
                        });
                        Some(key)
                    }
                    Expr::Var(_) if is_env_var(ctx, lhs) => Some(None),
                    _ => None,
                };
                if let Some(env_key) = env_assign {
                    if *assign_op != Assignment::Assign {
                        walk_expr(ctx, lhs, guard, state);
                    }
                    walk_expr(ctx, rhs, guard, state);
                    state.push_effect(
                        EffectEntry {
                            kind: EffectKind::Mutate,
                            authority: "env".into(),
                            command: "$env".into(),
                            args_summary: env_key,
                            escaped: false,
                            guard: None,
                            reads: Vec::new(),
                            writes: Vec::new(),
                            line: ctx.prog.line_of(expr.span),
                        },
                        guard,
                    );
                } else {
                    walk_expr(ctx, lhs, guard, state);
                    walk_expr(ctx, rhs, guard, state);
                    if let Expr::Var(vid) | Expr::VarDecl(vid) = lhs.expr {
                        let closures = collect_expr_closures(ctx, rhs);
                        if !closures.is_empty() {
                            let entry = ctx.closure_vars.entry(vid).or_default();
                            for bid in closures {
                                if !entry.contains(&bid) {
                                    entry.push(bid);
                                }
                            }
                        }
                    }
                }
            } else {
                walk_expr(ctx, lhs, guard, state);
                walk_expr(ctx, rhs, guard, state);
            }
        }
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
            for p in parts {
                walk_expr(ctx, p, guard, state);
            }
        }
        Expr::List(items) => {
            for item in items {
                walk_expr(ctx, item.expr(), guard, state);
            }
        }
        Expr::Record(items) => {
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        walk_expr(ctx, k, guard, state);
                        walk_expr(ctx, v, guard, state);
                    }
                    RecordItem::Spread(_, e) => walk_expr(ctx, e, guard, state),
                }
            }
        }
        Expr::Table(tbl) => {
            for col in tbl.columns.iter() {
                walk_expr(ctx, col, guard, state);
            }
            for row in tbl.rows.iter() {
                for cell in row.iter() {
                    walk_expr(ctx, cell, guard, state);
                }
            }
        }
        Expr::Range(r) => {
            if let Some(f) = &r.from {
                walk_expr(ctx, f, guard, state);
            }
            if let Some(n) = &r.next {
                walk_expr(ctx, n, guard, state);
            }
            if let Some(t) = &r.to {
                walk_expr(ctx, t, guard, state);
            }
        }
        Expr::FullCellPath(fcp) => {
            if is_env_var(ctx, &fcp.head)
                && let Some(first) = fcp.tail.first()
            {
                let key = match first {
                    PathMember::String { val, .. } => val.clone(),
                    PathMember::Int { val, .. } => val.to_string(),
                };
                let line = ctx.prog.line_of(expr.span);
                state.env_reads.push(EnvRead {
                    name: key.clone(),
                    conditional: guard.is_some(),
                    guard: guard.map(str::to_string),
                    line,
                });
                push_requirement(
                    &mut state.requirements,
                    RequirementEntry {
                        capability: format!("env:{key}"),
                        env: Some(key),
                        source: Some("env_read".into()),
                        detail: None,
                        line,
                    },
                );
            } else {
                walk_expr(ctx, &fcp.head, guard, state);
            }
        }
        Expr::ExternalCall(head, args) => {
            walk_external_call(ctx, expr, head, args, guard, state);
        }
        Expr::Call(call) => {
            walk_call(ctx, expr, call, guard, state);
        }
        Expr::MatchBlock(arms) => {
            for (pat, body) in arms {
                let pat_src = ctx.prog.span_text(pat.span);
                let arm_guard = join_guard(guard, &format!("match {pat_src}"));
                if let Some(g) = &pat.guard {
                    walk_expr(ctx, g, Some(&arm_guard), state);
                }
                walk_expr(ctx, body, Some(&arm_guard), state);
            }
        }
        _ => {}
    }
}

fn is_env_var(ctx: &AuditCtx<'_>, expr: &Expression) -> bool {
    match &expr.expr {
        Expr::Var(vid) => {
            *vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(expr.span) == "$env"
        }
        _ => false,
    }
}

pub(crate) fn static_literal_string(expr: &Expression) -> Option<String> {
    match &expr.expr {
        Expr::String(s)
        | Expr::RawString(s)
        | Expr::GlobPattern(s, _)
        | Expr::Filepath(s, _)
        | Expr::Directory(s, _) => Some(s.clone()),
        Expr::Int(i) => Some(i.to_string()),
        Expr::Float(f) => Some(f.to_string()),
        Expr::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn expr_var_id(expr: &Expression) -> Option<VarId> {
    match &expr.expr {
        Expr::Var(vid) => Some(*vid),
        Expr::FullCellPath(fcp) if fcp.tail.is_empty() => expr_var_id(&fcp.head),
        Expr::Collect(_, inner) => expr_var_id(inner),
        _ => None,
    }
}

fn static_subexpr_glob_path(
    working_set: &StateWorkingSet<'_>,
    bid: BlockId,
) -> Option<OwnedBuiltinPath> {
    let block = working_set.get_block(bid);
    match block.pipelines.as_slice() {
        // Single-stage parenthesized literal or glob expression: `(<expr>)`.
        [p] if p.elements.len() == 1 => {
            let inner = static_builtin_path(working_set, &p.elements[0].expr);
            (!matches!(inner, OwnedBuiltinPath::Dynamic)).then_some(inner)
        }
        // Expanding glob cast: `("..." | into glob)`.
        [p] if p.elements.len() == 2 => {
            let Expr::Call(call) = &p.elements[1].expr.expr else {
                return None;
            };
            if working_set.get_decl(call.decl_id).name() != "into glob"
                || !call.arguments.is_empty()
            {
                return None;
            }
            let s = static_literal_string(&p.elements[0].expr)?;
            Some(OwnedBuiltinPath::Glob(s))
        }
        // Synthetic non-expanding glob helper `(def <fn> [x: glob] { $x }; <fn> "...")` or
        // `let` glob binding `(let <v>: glob = "..."; $<v>)`.
        [setup, ret] if setup.elements.len() == 1 && ret.elements.len() == 1 => {
            let setup_expr = match &setup.elements[0].expr.expr {
                Expr::Keyword(kw) => &kw.expr,
                _ => &setup.elements[0].expr,
            };
            let Expr::Call(setup_call) = &setup_expr.expr else {
                return None;
            };
            let setup_name = working_set.get_decl(setup_call.decl_id).name();
            if setup_name == "def" {
                let Expr::Call(ret_call) = &ret.elements[0].expr.expr else {
                    return None;
                };
                let decl = working_set.get_decl(ret_call.decl_id);
                let helper_bid = decl.block_id()?;
                let helper_blk = working_set.get_block(helper_bid);
                let sig = &helper_blk.signature;
                if sig.required_positional.len() != 1
                    || !sig.optional_positional.is_empty()
                    || sig.rest_positional.is_some()
                    || ret_call.arguments.len() != 1
                {
                    return None;
                }
                let param_var_id = sig.required_positional[0].var_id?;
                let [hp] = helper_blk.pipelines.as_slice() else {
                    return None;
                };
                let [he] = hp.elements.as_slice() else {
                    return None;
                };
                if expr_var_id(&he.expr) != Some(param_var_id) {
                    return None;
                }
                let Argument::Positional(arg_e) = &ret_call.arguments[0] else {
                    return None;
                };
                return Some(static_builtin_path(working_set, arg_e));
            }
            if setup_name == "let" {
                let lhs = setup_call.positional_iter().next()?;
                let rhs = setup_call.positional_iter().nth(1)?;
                let Expr::VarDecl(vid) = lhs.expr else {
                    return None;
                };
                if expr_var_id(&ret.elements[0].expr) != Some(vid) {
                    return None;
                }
                let var_ty = &working_set.get_variable(vid).ty;
                if *var_ty == Type::Glob {
                    // In Nu 0.117 `let x: glob = <expr>` preserves an existing `Value::Glob`'s
                    // `no_expand` flag and coerces `Value::String` to expanding (`no_expand: false`).
                    return match &rhs.expr {
                        Expr::GlobPattern(s, true) => Some(OwnedBuiltinPath::Literal(s.clone())),
                        Expr::GlobPattern(s, false) => Some(OwnedBuiltinPath::Glob(s.clone())),
                        _ => {
                            let s = static_literal_string(rhs)?;
                            Some(OwnedBuiltinPath::Glob(s))
                        }
                    };
                }
                return Some(static_builtin_path(working_set, rhs));
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn static_builtin_path(
    working_set: &StateWorkingSet<'_>,
    expr: &Expression,
) -> OwnedBuiltinPath {
    match &expr.expr {
        Expr::Keyword(kw) => static_builtin_path(working_set, &kw.expr),
        Expr::AttributeBlock(ab) => static_builtin_path(working_set, &ab.item),
        Expr::Collect(_, inner) => static_builtin_path(working_set, inner),
        Expr::FullCellPath(fcp) if fcp.tail.is_empty() => {
            static_builtin_path(working_set, &fcp.head)
        }
        Expr::GlobPattern(s, false) if has_nu_glob_wildcards(s) => {
            OwnedBuiltinPath::Glob(s.clone())
        }
        Expr::GlobInterpolation(_, false) => OwnedBuiltinPath::Dynamic,
        Expr::Subexpression(bid) => {
            static_subexpr_glob_path(working_set, *bid).unwrap_or(OwnedBuiltinPath::Dynamic)
        }
        _ => {
            static_literal_string(expr).map_or(OwnedBuiltinPath::Dynamic, OwnedBuiltinPath::Literal)
        }
    }
}

/// Render a Nushell [`Type`] into valid `let`/`mut` type-annotation syntax, returning `None` for types that cannot be faithfully emitted as a Nu binding annotation (such as `Type::Block`, `Type::Custom`, or records/tables with non-identifier column names).
pub(crate) fn try_format_nu_type(ty: &Type) -> Option<String> {
    let format_cols = |kind: &str, cols: &nu_protocol::CollectionColumns<Type>| -> Option<String> {
        if cols.is_empty() {
            return Some(kind.to_string());
        }
        let mut rendered = Vec::with_capacity(cols.len());
        for (col_name, col_ty) in cols.iter() {
            let valid_ident = !col_name.is_empty()
                && !col_name.starts_with('-')
                && col_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !valid_ident {
                return None;
            }
            let ty_str = try_format_nu_type(col_ty)?;
            rendered.push(format!("{col_name}: {ty_str}"));
        }
        Some(format!("{kind}<{}>", rendered.join(", ")))
    };

    match ty {
        Type::Any => Some("any".into()),
        Type::Binary => Some("binary".into()),
        Type::Bool => Some("bool".into()),
        Type::CellPath => Some("cell-path".into()),
        Type::Closure => Some("closure".into()),
        Type::Date => Some("datetime".into()),
        Type::Duration => Some("duration".into()),
        Type::Error => Some("error".into()),
        Type::Filesize => Some("filesize".into()),
        Type::Float => Some("float".into()),
        Type::Glob => Some("glob".into()),
        Type::Int => Some("int".into()),
        Type::Nothing => Some("nothing".into()),
        Type::Number => Some("number".into()),
        Type::Range => Some("range".into()),
        Type::String => Some("string".into()),
        Type::List(inner) => Some(format!("list<{}>", try_format_nu_type(inner)?)),
        Type::OneOf(variants) => {
            let mut parts = Vec::new();
            for v in variants.iter() {
                parts.push(try_format_nu_type(v)?);
            }
            if parts.is_empty() {
                None
            } else {
                Some(format!("oneof<{}>", parts.join(", ")))
            }
        }
        Type::Record(cols) => format_cols("record", cols),
        Type::Table(cols) => format_cols("table", cols),
        Type::Block | Type::Custom(_) => None,
    }
}

/// Return `true` only when a static Nushell `Type` is guaranteed to pass as a single non-glob scalar token to external commands (never `Type::Any`, `Type::Glob`, lists, etc., which can expand to 0..N argv tokens or enumerate the filesystem inside Nu).
pub(crate) fn type_is_single_non_glob(ty: &Type) -> bool {
    match ty {
        Type::String
        | Type::Int
        | Type::Float
        | Type::Number
        | Type::Bool
        | Type::Duration
        | Type::Filesize
        | Type::Date => true,
        Type::OneOf(variants) => {
            !variants.is_empty() && variants.iter().all(type_is_single_non_glob)
        }
        _ => false,
    }
}

/// Return `true` only when an AST expression is statically proven to evaluate to a single non-expanding argv token when passed to an external command (excluding `Type::Any`, `Type::Glob`, expanding globs, spreads, user `def` return types that Nu does not enforce at runtime, and variables whose runtime type annotation cannot be preserved in residuals).
///
/// Cell-path projections of the host-injected immutable `$usage` and `$mise` records (`prog.usage_id` / `prog.mise_id`) are also strictly non-glob (Usage/Mise bindings never construct `Value::Glob`, and a shadowed `let usage = ...` receives a distinct `VarId`).
pub(crate) fn expr_is_single_non_glob_token(prog: &ParsedProgram<'_>, expr: &Expression) -> bool {
    match &expr.expr {
        Expr::Keyword(kw) => expr_is_single_non_glob_token(prog, &kw.expr),
        Expr::AttributeBlock(ab) => expr_is_single_non_glob_token(prog, &ab.item),
        Expr::Collect(_, inner) => expr_is_single_non_glob_token(prog, inner),
        Expr::String(_)
        | Expr::RawString(_)
        | Expr::StringInterpolation(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::DateTime(_)
        | Expr::ValueWithUnit(_)
        | Expr::Filepath(_, _)
        | Expr::Directory(_, _)
        | Expr::GlobPattern(_, true)
        | Expr::GlobInterpolation(_, true) => true,
        Expr::GlobPattern(s, false) => !has_nu_glob_wildcards(s),
        Expr::GlobInterpolation(_, false) => false,
        Expr::Var(vid) => {
            let var_ty = &prog.working_set.get_variable(*vid).ty;
            type_is_single_non_glob(&expr.ty) && try_format_nu_type(var_ty).is_some()
        }
        Expr::FullCellPath(fcp) => {
            if !fcp.tail.is_empty()
                && matches!(
                    fcp.head.expr,
                    Expr::Var(vid) if vid == prog.usage_id || vid == prog.mise_id
                )
            {
                return true;
            }
            if fcp.tail.is_empty() {
                return expr_is_single_non_glob_token(prog, &fcp.head);
            }
            match fcp.head.expr {
                Expr::Var(vid) => {
                    let var_ty = &prog.working_set.get_variable(vid).ty;
                    type_is_single_non_glob(&expr.ty) && try_format_nu_type(var_ty).is_some()
                }
                _ => {
                    type_is_single_non_glob(&expr.ty)
                        && expr_is_single_non_glob_token(prog, &fcp.head)
                }
            }
        }
        Expr::Call(call) => {
            prog.working_set.get_decl(call.decl_id).block_id().is_none()
                && type_is_single_non_glob(&expr.ty)
        }
        Expr::Subexpression(bid) | Expr::Block(bid) => prog
            .working_set
            .get_block(*bid)
            .pipelines
            .last()
            .and_then(|p| p.elements.last())
            .is_some_and(|e| expr_is_single_non_glob_token(prog, &e.expr)),
        Expr::BinaryOp(..) | Expr::UnaryNot(..) | Expr::UnaryMinus(..) => {
            type_is_single_non_glob(&expr.ty)
        }
        _ => false,
    }
}

fn static_external_arg(prog: &ParsedProgram<'_>, expr: &Expression) -> String {
    match &expr.expr {
        Expr::GlobPattern(s, false) if has_nu_glob_wildcards(s) => encode_glob_arg(s),
        Expr::GlobPattern(s, false) if is_nu_tilde_path(s) => encode_tilde_arg(s),
        Expr::GlobInterpolation(_, false) => UNKNOWN_SPREAD_ARG.into(),
        _ => static_literal_string(expr).unwrap_or_else(|| {
            if expr_is_single_non_glob_token(prog, expr) {
                "<unknown>".into()
            } else {
                UNKNOWN_SPREAD_ARG.into()
            }
        }),
    }
}

fn display_arg_summary(args: &[String]) -> Option<String> {
    (!args.is_empty()).then(|| {
        args.iter()
            .map(|a| decode_encoded_arg(a))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

fn walk_external_call(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    head: &Expression,
    args: &[ExternalArgument],
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let line = ctx.prog.line_of(expr.span);
    let escaped = ctx.prog.has_caret_prefix(head.span);

    // Walk subexpressions inside head and arguments first.
    walk_expr(ctx, head, guard, state);
    let mut arg_strings = Vec::new();
    let mut arg_closures = Vec::new();
    for arg in args {
        match arg {
            ExternalArgument::Regular(e) => {
                walk_expr(ctx, e, guard, state);
                for bid in collect_expr_closures(ctx, e) {
                    if !arg_closures.contains(&bid) {
                        arg_closures.push(bid);
                    }
                }
                arg_strings.push(static_external_arg(ctx.prog, e));
            }
            ExternalArgument::Spread(e) => {
                walk_expr(ctx, e, guard, state);
                for bid in collect_expr_closures(ctx, e) {
                    if !arg_closures.contains(&bid) {
                        arg_closures.push(bid);
                    }
                }
                arg_strings.push(UNKNOWN_SPREAD_ARG.into());
            }
        }
    }
    let static_head = match &head.expr {
        Expr::GlobPattern(s, false)
            if has_nu_glob_wildcards(s) || is_nu_tilde_path(s) || has_nu_multidot_segment(s) =>
        {
            None
        }
        Expr::GlobInterpolation(_, false) => None,
        _ => static_literal_string(head),
    };
    if !arg_closures.is_empty() {
        let cb_guard = join_guard(guard, static_head.as_deref().unwrap_or("external"));
        for bid in arg_closures {
            walk_block(ctx, bid, Some(&cb_guard), state);
        }
    }

    let Some(bin) = static_head else {
        let head_src = ctx.prog.span_text(head.span);
        state.dynamic.insert(head_src.clone());
        state.push_effect(
            EffectEntry {
                kind: EffectKind::Unknown,
                authority: "external:dynamic".into(),
                command: head_src,
                args_summary: display_arg_summary(&arg_strings),
                escaped,
                guard: None,
                reads: Vec::new(),
                writes: Vec::new(),
                line,
            },
            guard,
        );
        return;
    };

    // Nushell CLI builtins (such as `print`) live in `nu_cli`, not `nu_command`, so bare `print`
    // parses as an unescaped ExternalCall in the library parser; treat it as pure stdout formatting.
    if !escaped && matches!(bin.as_str(), "print" | "eprint") {
        return;
    }

    record_cli_invocation(ctx, &bin, &arg_strings, escaped, line, guard, state);
}

fn record_cli_invocation(
    ctx: &AuditCtx<'_>,
    bin: &str,
    arg_strings: &[String],
    escaped: bool,
    line: usize,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    if escaped {
        state.escaped.insert(bin.to_string());
    }

    // Track `mise run <task>` delegation edges.
    if bin == "mise" && arg_strings.first().is_some_and(|a| a == "run") {
        let task = arg_strings
            .iter()
            .skip(1)
            .find(|a| !a.starts_with('-'))
            .cloned()
            .unwrap_or_else(|| "<unknown>".into());
        let is_dyn = task == "<unknown>" || task.contains('$');
        state.mise_task_calls.push(MiseTaskCall {
            task,
            conditional: guard.is_some(),
            guard: guard.map(str::to_string),
            dynamic: is_dyn,
            line,
        });
    }

    // Validate binary against workspace `mise` tool graph.
    let declared = ctx.declared_tools.iter().any(|t| t == bin)
        || matches!(
            bin,
            "sh" | "env" | "mktemp" | "cp" | "rm" | "mkdir" | "cat" | "true" | "false"
        );
    if declared {
        if guard.is_none() {
            state.declared_must.insert(bin.to_string());
        } else {
            state.declared_may.insert(bin.to_string());
        }
    } else {
        state.undeclared.insert(bin.to_string());
        state.diagnostics.push(PlanDiagnostic {
            level: "warn".into(),
            code: "undeclared_tool".into(),
            message: format!("External command `{bin}` is not declared in workspace mise [tools]"),
            line,
        });
    }

    let resolved = ctx.catalog.resolve_in(bin, arg_strings, ctx.workspace_root);
    let command_label = resolved.matched_key.unwrap_or_else(|| bin.to_string());

    for req in ctx.catalog.resolve_requirements(bin, arg_strings) {
        push_requirement(
            &mut state.requirements,
            RequirementEntry {
                capability: req.capability,
                env: req.env,
                source: Some(format!("command:{command_label}")),
                detail: req.help,
                line,
            },
        );
    }

    state.push_effect(
        EffectEntry {
            kind: resolved.kind,
            authority: resolved.authority,
            command: command_label,
            args_summary: display_arg_summary(arg_strings),
            escaped,
            guard: None,
            reads: resolved.reads,
            writes: resolved.writes,
            line,
        },
        guard,
    );
}

fn walk_call(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    call: &Call,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let decl = ctx.prog.working_set.get_decl(call.decl_id);
    let name = decl.name().to_string();
    let line = ctx.prog.line_of(expr.span);

    // Skip declaration-only statements.
    if matches!(
        name.as_str(),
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
            | "const"
            | "export const"
    ) {
        return;
    }

    match name.as_str() {
        "let" | "mut" => {
            if let Some(rhs) = call.positional_iter().nth(1) {
                walk_expr(ctx, rhs, guard, state);
                if let Some(lhs) = call.positional_iter().next()
                    && let Expr::VarDecl(vid) | Expr::Var(vid) = lhs.expr
                {
                    let closures = collect_expr_closures(ctx, rhs);
                    if closures.is_empty() {
                        ctx.closure_vars.remove(&vid);
                    } else {
                        ctx.closure_vars.insert(vid, closures);
                    }
                }
            }
            return;
        }
        "if" => {
            let cond = call.positional_iter().next();
            let cond_src = cond
                .map(|c| ctx.prog.span_text(c.span))
                .unwrap_or_else(|| "cond".into());
            if let Some(c) = cond {
                walk_expr(ctx, c, guard, state);
            }
            state.gates.push(Gate {
                guard: cond_src.clone(),
                kind: "if".into(),
                line,
            });
            let then_guard = join_guard(guard, &cond_src);
            if let Some(then_e) = call.positional_iter().nth(1) {
                walk_expr(ctx, then_e, Some(&then_guard), state);
            }
            if let Some(else_e) = call.positional_iter().nth(2) {
                let else_guard = join_guard(guard, &format!("not ({cond_src})"));
                walk_expr(ctx, else_e, Some(&else_guard), state);
            }
            return;
        }
        "match" => {
            let scrut = call.positional_iter().next();
            let scrut_src = scrut
                .map(|s| ctx.prog.span_text(s.span))
                .unwrap_or_else(|| "value".into());
            if let Some(s) = scrut {
                walk_expr(ctx, s, guard, state);
            }
            state.gates.push(Gate {
                guard: scrut_src,
                kind: "match".into(),
                line,
            });
            if let Some(arms) = call.positional_iter().nth(1) {
                walk_expr(ctx, arms, guard, state);
            }
            return;
        }
        "try" => {
            state.gates.push(Gate {
                guard: "try".into(),
                kind: "try".into(),
                line,
            });
            let try_guard = join_guard(guard, "try");
            if let Some(body) = call.positional_iter().next() {
                walk_expr(ctx, body, Some(&try_guard), state);
            }
            if let Some(catch_e) = call.positional_iter().nth(1) {
                let catch_guard = join_guard(guard, "catch");
                walk_try_clause(ctx, catch_e, line, Some(&catch_guard), state);
            }
            if let Some(finally_e) = call.positional_iter().nth(2) {
                let finally_guard = join_guard(guard, "finally");
                walk_try_clause(ctx, finally_e, line, Some(&finally_guard), state);
            }
            return;
        }
        "for" => {
            let iter_expr = call.positional_iter().nth(1);
            let iter_src = iter_expr
                .map(|i| ctx.prog.span_text(i.span))
                .unwrap_or_else(|| "iter".into());
            if let Some(it) = iter_expr {
                walk_expr(ctx, it, guard, state);
            }
            state.gates.push(Gate {
                guard: iter_src.clone(),
                kind: "loop".into(),
                line,
            });
            let loop_guard = join_guard(guard, &format!("for {iter_src}"));
            if let Some(body) = call.positional_iter().nth(2) {
                walk_expr(ctx, body, Some(&loop_guard), state);
            }
            return;
        }
        "while" => {
            let cond = call.positional_iter().next();
            let cond_src = cond
                .map(|c| ctx.prog.span_text(c.span))
                .unwrap_or_else(|| "while".into());
            if let Some(c) = cond {
                walk_expr(ctx, c, guard, state);
            }
            state.gates.push(Gate {
                guard: cond_src.clone(),
                kind: "loop".into(),
                line,
            });
            let loop_guard = join_guard(guard, &format!("while {cond_src}"));
            if let Some(body) = call.positional_iter().nth(1) {
                walk_expr(ctx, body, Some(&loop_guard), state);
            }
            return;
        }
        "loop" => {
            state.gates.push(Gate {
                guard: "loop".into(),
                kind: "loop".into(),
                line,
            });
            let loop_guard = join_guard(guard, "loop");
            if let Some(body) = call.positional_iter().next() {
                walk_expr(ctx, body, Some(&loop_guard), state);
            }
            return;
        }
        _ => {}
    }

    // Walk all call argument expressions.
    for arg in &call.arguments {
        match arg {
            Argument::Positional(e) | Argument::Unknown(e) | Argument::Spread(e) => {
                walk_expr(ctx, e, guard, state);
            }
            Argument::Named((_, _, Some(e))) => walk_expr(ctx, e, guard, state),
            Argument::Named((_, _, None)) => {}
        }
    }

    // Check if this call targets a `nusage`-generated CLI wrapper command (matching catalog directly!)
    // so calling `logseq graph export` records the wrapped CLI effect cleanly with `escaped: false`
    // rather than flagging the wrapper's internal `^logseq` as an escape.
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
            let mut arg_strings: Vec<String> = subwords.iter().map(|s| (*s).to_string()).collect();
            for arg in &call.arguments {
                match arg {
                    Argument::Positional(e) | Argument::Unknown(e) => {
                        arg_strings.push(static_external_arg(ctx.prog, e));
                    }
                    Argument::Named((long, short, val)) => {
                        let flag = if !long.item.is_empty() {
                            format!("--{}", long.item)
                        } else if let Some(s) = short {
                            format!("-{}", s.item)
                        } else {
                            continue;
                        };
                        arg_strings.push(flag);
                        if let Some(v) = val {
                            arg_strings.push(static_external_arg(ctx.prog, v));
                        }
                    }
                    Argument::Spread(_) => arg_strings.push(UNKNOWN_SPREAD_ARG.into()),
                }
            }
            record_cli_invocation(ctx, bin, &arg_strings, false, line, guard, state);
            return;
        }
    }

    // If custom user `def` (local or imported module helper), traverse its body transitively.
    if let Some(bid) = decl.block_id() {
        if ctx.visiting.insert(call.decl_id) {
            let sig = decl.signature();
            let saved_closures = ctx.closure_vars.clone();
            let mut pos_idx = 0usize;
            let mut unbound_closures: Vec<BlockId> = Vec::new();
            for arg in &call.arguments {
                match arg {
                    Argument::Positional(e) | Argument::Unknown(e) => {
                        let closures = collect_expr_closures(ctx, e);
                        if !closures.is_empty() {
                            if let Some(var_id) = sig
                                .required_positional
                                .iter()
                                .chain(sig.optional_positional.iter())
                                .nth(pos_idx)
                                .and_then(|p| p.var_id)
                            {
                                ctx.closure_vars.insert(var_id, closures);
                            } else {
                                unbound_closures.extend(closures);
                            }
                        }
                        pos_idx += 1;
                    }
                    Argument::Spread(e) => {
                        unbound_closures.extend(collect_expr_closures(ctx, e));
                    }
                    Argument::Named((long, short, Some(e))) => {
                        let closures = collect_expr_closures(ctx, e);
                        if !closures.is_empty() {
                            if let Some(var_id) = sig
                                .named
                                .iter()
                                .find(|f| {
                                    (!long.item.is_empty() && f.long == long.item)
                                        || short
                                            .as_ref()
                                            .and_then(|s| s.item.chars().next())
                                            .is_some_and(|c| f.short == Some(c))
                                })
                                .and_then(|f| f.var_id)
                            {
                                ctx.closure_vars.insert(var_id, closures);
                            } else {
                                unbound_closures.extend(closures);
                            }
                        }
                    }
                    Argument::Named((_, _, None)) => {}
                }
            }
            walk_block(ctx, bid, guard, state);
            if !unbound_closures.is_empty() {
                let cb_guard = join_guard(guard, &name);
                for cb_bid in unbound_closures {
                    walk_block(ctx, cb_bid, Some(&cb_guard), state);
                }
            }
            ctx.closure_vars = saved_closures;
            ctx.visiting.remove(&call.decl_id);
        }
        return;
    }

    // Handle `run <script>` by transitively auditing the target script when resolvable.
    if name == "run" {
        if let Some(target_e) = call.positional_iter().next()
            && let Some(raw_path) = static_literal_string(target_e)
            && let Some(resolved_path) = resolve_run_script(
                &raw_path,
                ctx.prog.file.as_deref(),
                ctx.workspace_root,
                ctx.nu_lib_dirs,
            )
        {
            if ctx.visited_files.insert(resolved_path.clone()) {
                if let Ok(child_src) = std::fs::read_to_string(&resolved_path) {
                    audit_run_child(ctx, &resolved_path, &child_src, line, guard, state);
                } else {
                    state.push_unsupported(format!(
                        "cannot read `run {raw_path}` target `{}`",
                        resolved_path.display()
                    ));
                    state.push_effect(
                        EffectEntry {
                            kind: EffectKind::Unknown,
                            authority: "nu:run".into(),
                            command: "run".into(),
                            args_summary: Some(raw_path),
                            escaped: false,
                            guard: None,
                            reads: Vec::new(),
                            writes: Vec::new(),
                            line,
                        },
                        guard,
                    );
                }
            }
            return;
        }
        let target_src = call
            .positional_iter()
            .next()
            .map(|e| ctx.prog.span_text(e.span))
            .unwrap_or_else(|| "<unknown>".into());
        state.push_unsupported(format!(
            "`run {target_src}` target could not be statically resolved for analysis"
        ));
        state.push_effect(
            EffectEntry {
                kind: EffectKind::Unknown,
                authority: "nu:run".into(),
                command: "run".into(),
                args_summary: Some(target_src),
                escaped: false,
                guard: None,
                reads: Vec::new(),
                writes: Vec::new(),
                line,
            },
            guard,
        );
        return;
    }

    // Handle `do <closure>` — bind closure arguments to the target's parameters and walk any
    // statically bound closure target (literal or tracked via `closure_vars`); dynamic closure
    // values cannot be bounded statically.
    if name == "do" {
        let mut target_expr: Option<&Expression> = None;
        let mut extra_pos_args: Vec<&Expression> = Vec::new();
        let mut extra_spread_args: Vec<&Expression> = Vec::new();
        for arg in &call.arguments {
            match arg {
                Argument::Positional(e) | Argument::Unknown(e) => {
                    if target_expr.is_none() {
                        target_expr = Some(e);
                    } else {
                        extra_pos_args.push(e);
                    }
                }
                Argument::Spread(e) => {
                    if target_expr.is_none() {
                        target_expr = Some(e);
                    } else {
                        extra_spread_args.push(e);
                    }
                }
                Argument::Named(_) => {}
            }
        }
        if let Some(e) = target_expr {
            for cb_bid in collect_expr_closures(ctx, e) {
                if ctx.visiting_blocks.insert(cb_bid) {
                    let sig = ctx.prog.working_set.get_block(cb_bid).signature.clone();
                    let saved_closures = ctx.closure_vars.clone();
                    let mut rest_closures: Vec<BlockId> = Vec::new();
                    for (p_idx, arg_expr) in extra_pos_args.iter().enumerate() {
                        let closures = collect_expr_closures(ctx, arg_expr);
                        if closures.is_empty() {
                            continue;
                        }
                        if let Some(var_id) = sig
                            .required_positional
                            .iter()
                            .chain(sig.optional_positional.iter())
                            .nth(p_idx)
                            .and_then(|p| p.var_id)
                        {
                            ctx.closure_vars.insert(var_id, closures);
                        } else {
                            for bid in closures {
                                if !rest_closures.contains(&bid) {
                                    rest_closures.push(bid);
                                }
                            }
                        }
                    }
                    for spread_expr in &extra_spread_args {
                        for bid in collect_expr_closures(ctx, spread_expr) {
                            if !rest_closures.contains(&bid) {
                                rest_closures.push(bid);
                            }
                        }
                    }
                    if !rest_closures.is_empty()
                        && let Some(rest_var) = sig.rest_positional.as_ref().and_then(|p| p.var_id)
                    {
                        ctx.closure_vars.insert(rest_var, rest_closures);
                    }
                    walk_block(ctx, cb_bid, guard, state);
                    ctx.closure_vars = saved_closures;
                    ctx.visiting_blocks.remove(&cb_bid);
                }
            }
        }
        let is_literal_closure =
            target_expr.is_some_and(|e| matches!(e.expr, Expr::Closure(_) | Expr::Block(_)));
        if !is_literal_closure {
            let target_src = target_expr
                .map(|e| ctx.prog.span_text(e.span))
                .unwrap_or_else(|| "<unknown>".into());
            state.push_unsupported(format!(
                "dynamic closure invocation `do {target_src}` cannot be statically bounded"
            ));
            state.push_effect(
                EffectEntry {
                    kind: EffectKind::Unknown,
                    authority: "nu:dynamic".into(),
                    command: "do".into(),
                    args_summary: Some(target_src),
                    escaped: false,
                    guard: None,
                    reads: Vec::new(),
                    writes: Vec::new(),
                    line,
                },
                guard,
            );
        }
        return;
    }

    // Otherwise Nushell builtin: look up static builtin effect table including positional spreads and named path flags (such as `save --stderr` or `touch --reference`).
    let sig = decl.signature();
    let mut pos_paths: Vec<OwnedBuiltinPath> = Vec::new();
    let mut extra_reads: Vec<OwnedBuiltinPath> = Vec::new();
    let mut extra_writes: Vec<OwnedBuiltinPath> = Vec::new();
    let mut arg_closures: Vec<BlockId> = Vec::new();
    let mut has_callable_arg = false;
    let mut may_have_callable_arg = false;
    for arg in &call.arguments {
        match arg {
            Argument::Positional(e) | Argument::Unknown(e) => {
                pos_paths.push(static_builtin_path(&ctx.prog.working_set, e));
                for bid in collect_expr_closures(ctx, e) {
                    if !arg_closures.contains(&bid) {
                        arg_closures.push(bid);
                    }
                }
                if expr_contains_callable(e) {
                    has_callable_arg = true;
                }
                if expr_may_be_callable(e) {
                    may_have_callable_arg = true;
                }
            }
            Argument::Spread(e) => {
                pos_paths.push(OwnedBuiltinPath::Dynamic);
                for bid in collect_expr_closures(ctx, e) {
                    if !arg_closures.contains(&bid) {
                        arg_closures.push(bid);
                    }
                }
                if expr_contains_callable(e) {
                    has_callable_arg = true;
                }
                may_have_callable_arg = true;
            }
            Argument::Named((long, short, val)) => {
                if let Some(e) = val {
                    for bid in collect_expr_closures(ctx, e) {
                        if !arg_closures.contains(&bid) {
                            arg_closures.push(bid);
                        }
                    }
                    if expr_contains_callable(e) {
                        has_callable_arg = true;
                    }
                    if expr_may_be_callable(e) {
                        may_have_callable_arg = true;
                    }
                }
                if let Some(flag_kind) = classify_fs_named_flag(
                    &name,
                    &sig,
                    &long.item,
                    short.as_ref().map(|s| s.item.as_str()),
                ) {
                    let path = val.as_ref().map_or(OwnedBuiltinPath::Dynamic, |e| {
                        static_builtin_path(&ctx.prog.working_set, e)
                    });
                    match flag_kind {
                        FsNamedFlag::Read => extra_reads.push(path),
                        FsNamedFlag::Write => extra_writes.push(path),
                    }
                }
            }
        }
    }
    if !arg_closures.is_empty() {
        has_callable_arg = true;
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
    let may_invoke_callbacks =
        eff.kind != EffectKind::Pure || accepts_optional_closure_callback(&name);
    if may_invoke_callbacks && !arg_closures.is_empty() {
        let cb_guard = join_guard(guard, &name);
        for cb_bid in arg_closures {
            walk_block(ctx, cb_bid, Some(&cb_guard), state);
        }
    }
    if accepts_optional_closure_callback(&name)
        && (has_callable_arg || may_have_callable_arg)
        && eff.kind == EffectKind::Pure
    {
        eff.kind = EffectKind::Unknown;
        eff.authority = format!("nu:higher-order:{name}");
    }
    let args_summary = if matches!(name.as_str(), "mv" | "cp") {
        pos_paths
            .last()
            .and_then(|p| p.as_str().map(str::to_string))
    } else {
        pos_paths
            .first()
            .and_then(|p| p.as_str().map(str::to_string))
    };
    if eff.kind == EffectKind::Unknown && eff.authority == "nu:dynamic" {
        state.push_unsupported(format!(
            "dynamic Nushell construct `{name}` cannot be statically analyzed"
        ));
    }
    if eff.kind != EffectKind::Pure {
        state.push_effect(
            EffectEntry {
                kind: eff.kind,
                authority: eff.authority,
                command: name,
                args_summary,
                escaped: false,
                guard: None,
                reads: eff.reads,
                writes: eff.writes,
                line,
            },
            guard,
        );
    }
}

fn walk_try_clause(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    line: usize,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let inner = match &expr.expr {
        Expr::Keyword(kw) => &kw.expr,
        _ => expr,
    };
    walk_expr(ctx, inner, guard, state);
    for cb_bid in collect_expr_closures(ctx, inner) {
        walk_block(ctx, cb_bid, guard, state);
    }
    if !matches!(inner.expr, Expr::Block(_) | Expr::Closure(_)) {
        state.push_effect(
            EffectEntry {
                kind: EffectKind::Unknown,
                authority: "nu:dynamic".into(),
                command: "try".into(),
                args_summary: Some(ctx.prog.span_text(inner.span)),
                escaped: false,
                guard: None,
                reads: Vec::new(),
                writes: Vec::new(),
                line,
            },
            guard,
        );
    }
}

fn collect_expr_closures(ctx: &AuditCtx<'_>, expr: &Expression) -> Vec<BlockId> {
    let mut out = Vec::new();
    collect_expr_closures_into(ctx, expr, &mut out);
    out
}

fn collect_expr_closures_into(ctx: &AuditCtx<'_>, expr: &Expression, out: &mut Vec<BlockId>) {
    match &expr.expr {
        Expr::Closure(bid) => {
            if !out.contains(bid) {
                out.push(*bid);
            }
        }
        Expr::Var(vid) => {
            if let Some(bids) = ctx.closure_vars.get(vid) {
                for &bid in bids {
                    if !out.contains(&bid) {
                        out.push(bid);
                    }
                }
            }
        }
        Expr::FullCellPath(fcp) => collect_expr_closures_into(ctx, &fcp.head, out),
        Expr::Keyword(kw) => collect_expr_closures_into(ctx, &kw.expr, out),
        Expr::AttributeBlock(ab) => collect_expr_closures_into(ctx, &ab.item, out),
        Expr::Collect(_, inner) => collect_expr_closures_into(ctx, inner, out),
        Expr::List(items) => {
            for item in items {
                collect_expr_closures_into(ctx, item.expr(), out);
            }
        }
        Expr::Record(items) => {
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        collect_expr_closures_into(ctx, k, out);
                        collect_expr_closures_into(ctx, v, out);
                    }
                    RecordItem::Spread(_, e) => collect_expr_closures_into(ctx, e, out),
                }
            }
        }
        Expr::Subexpression(bid) | Expr::Block(bid) => {
            let block = ctx.prog.working_set.get_block(*bid);
            if let Some(last_elem) = block.pipelines.last().and_then(|p| p.elements.last()) {
                collect_expr_closures_into(ctx, &last_elem.expr, out);
            }
        }
        Expr::Call(call) => {
            let name = ctx.prog.working_set.get_decl(call.decl_id).name();
            if name == "echo" {
                for arg in &call.arguments {
                    match arg {
                        Argument::Positional(e) | Argument::Unknown(e) | Argument::Spread(e) => {
                            collect_expr_closures_into(ctx, e, out);
                        }
                        Argument::Named((_, _, Some(e))) => collect_expr_closures_into(ctx, e, out),
                        Argument::Named((_, _, None)) => {}
                    }
                }
            }
        }
        _ => {}
    }
}

fn expr_contains_callable(expr: &Expression) -> bool {
    match &expr.expr {
        Expr::Closure(_) | Expr::Block(_) | Expr::RowCondition(_) => true,
        Expr::Keyword(kw) => expr_contains_callable(&kw.expr),
        Expr::AttributeBlock(ab) => expr_contains_callable(&ab.item),
        Expr::List(items) => items.iter().any(|i| expr_contains_callable(i.expr())),
        Expr::Record(items) => items.iter().any(|item| match item {
            RecordItem::Pair(k, v) => expr_contains_callable(k) || expr_contains_callable(v),
            RecordItem::Spread(_, e) => expr_contains_callable(e),
        }),
        _ => matches!(expr.ty, Type::Closure | Type::Block),
    }
}

fn expr_may_be_callable(expr: &Expression) -> bool {
    if expr_contains_callable(expr) {
        return true;
    }
    if matches!(
        expr.expr,
        Expr::String(_)
            | Expr::RawString(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::Bool(_)
            | Expr::Nothing
            | Expr::CellPath(_)
            | Expr::DateTime(_)
            | Expr::Binary(_)
            | Expr::ValueWithUnit(_)
            | Expr::Filepath(..)
            | Expr::Directory(..)
            | Expr::GlobPattern(..)
    ) {
        return false;
    }
    !matches!(
        expr.ty,
        Type::String
            | Type::Int
            | Type::Float
            | Type::Bool
            | Type::CellPath
            | Type::Number
            | Type::Filesize
            | Type::Duration
            | Type::Date
            | Type::Binary
            | Type::Nothing
    )
}

fn audit_run_child(
    ctx: &AuditCtx<'_>,
    child_path: &Path,
    child_src: &str,
    call_line: usize,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let child_engine = build_engine(Some(child_path), ctx.nu_lib_dirs);
    let child_prog = parse_program(&child_engine, child_src, Some(child_path));
    let mut child_state = AuditState::default();
    let mut child_ctx = AuditCtx {
        prog: &child_prog,
        catalog: ctx.catalog,
        declared_tools: ctx.declared_tools,
        workspace_root: ctx.workspace_root,
        nu_lib_dirs: ctx.nu_lib_dirs,
        visiting: HashSet::new(),
        visiting_blocks: HashSet::new(),
        visited_files: ctx.visited_files.clone(),
        closure_vars: HashMap::new(),
        at_entrypoint_pipeline_head: false,
    };
    if let Some(main_id) = child_prog.entrypoint_decl {
        if let Some(bid) = child_prog.working_set.get_decl(main_id).block_id() {
            child_ctx.visiting.insert(main_id);
            walk_block(&mut child_ctx, bid, guard, &mut child_state);
        }
    } else {
        walk_block_ref(
            &mut child_ctx,
            &child_prog.root_block,
            guard,
            &mut child_state,
            true,
            false,
        );
    }
    for mut eff in child_state.must_effects {
        eff.line = call_line;
        state.push_effect(eff, guard);
    }
    for mut eff in child_state.may_effects {
        eff.line = call_line;
        state.may_effects.push(eff);
    }
    for mut req in child_state.requirements {
        req.line = call_line;
        push_requirement(&mut state.requirements, req);
    }
    for mut er in child_state.env_reads {
        er.line = call_line;
        state.env_reads.push(er);
    }
    for mut mt in child_state.mise_task_calls {
        mt.line = call_line;
        state.mise_task_calls.push(mt);
    }
    state.declared_must.extend(child_state.declared_must);
    state.declared_may.extend(child_state.declared_may);
    state.undeclared.extend(child_state.undeclared);
    state.escaped.extend(child_state.escaped);
    state.dynamic.extend(child_state.dynamic);
    for r in child_state.unsupported_reasons {
        state.push_unsupported(r);
    }
}

#[allow(dead_code)]
fn _unused(_: VarId, _: ListItem) {}
