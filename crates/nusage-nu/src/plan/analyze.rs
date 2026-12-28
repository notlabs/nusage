//! Reads effects, authorities, gates, tools and `@const` purity from a script's `nu_protocol::ast`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Argument, Assignment, Block, Call, Expr, Expression, ExternalArgument, Operator, PathMember,
    PipelineRedirection, RecordItem, RedirectionSource, RedirectionTarget,
};
use nu_protocol::{BlockId, DeclId, Signature, SyntaxShape};
use nusage_spec::EffectKind;

use super::catalog::{
    EffectCatalog, classify_effects, is_external_fs_path, lookup_builtin_effect_paths,
};
use super::{
    CalleeSource, ConstFunction, EffectEntry, EnvRead, Gate, MiseTaskCall, ParsedProgram,
    PlanDiagnostic, RequirementEntry, StaticAudit, ToolAudit, build_engine,
    called_script_requirements, lookup_callee_source, parse_program_with_header, push_requirement,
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

/// What becomes of the input of the entrypoint where a walk is.
/// Nushell gives it to the first pipeline of a block, and `$in` still reads it in a later one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Input {
    /// Another pipeline's output is the input, or there is none.
    Other,
    /// `$in` reads it.
    Readable,
    /// What is called gets it too.
    Passed,
}

struct AuditCtx<'a> {
    prog: &'a ParsedProgram<'a>,
    catalog: &'a EffectCatalog,
    declared_tools: &'a [String],
    workspace_root: &'a str,
    nu_lib_dirs: &'a [PathBuf],
    callee_sources: &'a BTreeMap<PathBuf, CalleeSource>,
    visiting: HashSet<DeclId>,
    visited_files: HashSet<(PathBuf, Input)>,
    input: Input,
}

impl AuditCtx<'_> {
    /// The input that something called here gets.
    fn passed(&self) -> Input {
        match self.input {
            Input::Passed => Input::Passed,
            Input::Readable | Input::Other => Input::Other,
        }
    }
}

/// `by_nus` says that `nus` runs the script and not `nu`.
/// Returns `(StaticAudit, diagnostics, unsupported_reasons, reads_top_level_in)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_static(
    prog: &ParsedProgram<'_>,
    catalog: &EffectCatalog,
    declared_tools: &[String],
    workspace_root: &str,
    nu_lib_dirs: &[PathBuf],
    callee_sources: &BTreeMap<PathBuf, CalleeSource>,
    by_nus: bool,
) -> (StaticAudit, Vec<PlanDiagnostic>, Vec<String>, bool) {
    let mut diagnostics = Vec::new();
    let mut const_functions = Vec::new();
    let mut initial_files = HashSet::new();
    if let Some(f) = &prog.file {
        let file = std::path::absolute(f).unwrap_or_else(|_| f.clone());
        initial_files.extend([(file.clone(), Input::Other), (file, Input::Passed)]);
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
            callee_sources,
            visiting: HashSet::from([decl_id]),
            visited_files: initial_files.clone(),
            input: Input::Other,
        };
        walk_block(&mut ctx, bid, Input::Other, None, &mut fn_state);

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
        for req in &fn_state.requirements {
            if req.source.as_deref() == Some("env_read") {
                continue;
            }
            violations.push(format!(
                "requirement `{}` at line {}",
                req.capability, req.line
            ));
        }
        for reason in &fn_state.unsupported_reasons {
            violations.push(format!("unsupported construct: {reason}"));
        }

        let inferred_pure = violations.is_empty();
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
                fix: None,
            });
        }

        const_functions.push(ConstFunction {
            name,
            declared_const,
            inferred_pure,
            violations,
        });
    }

    // 2. Walk what a run executes.
    let mut state = AuditState::default();
    let mut ctx = AuditCtx {
        prog,
        catalog,
        declared_tools,
        workspace_root,
        nu_lib_dirs,
        callee_sources,
        visiting: HashSet::new(),
        visited_files: initial_files,
        input: Input::Other,
    };
    match prog.entrypoint_decl {
        // `nus` runs a script with `run`, which calls a `main` that it finds alone.
        Some(_) if by_nus && prog.entrypoint_name == "main" => {}
        // It imports any other handler, and an import runs the `export-env` of the script.
        Some(_) if by_nus => walk_own_export_env(&mut ctx, &mut state),
        // `nu` runs the top level before `main`, and both run only that without a `main`.
        _ => walk_block_ref(
            &mut ctx,
            &prog.root_block,
            None,
            &mut state,
            true,
            Input::Passed,
        ),
    }
    if let Some(main_id) = prog.entrypoint_decl
        && let Some(bid) = prog.working_set.get_decl(main_id).block_id()
    {
        ctx.visiting.insert(main_id);
        walk_block(&mut ctx, bid, Input::Passed, None, &mut state);
        // `nu script.nu show` calls `main show` in place of `main`.
        if !by_nus {
            walk_subcommands(&mut ctx, &mut state);
        }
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
                fix: None,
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
        diagnostics,
        state.unsupported_reasons,
        state.reads_top_level_in,
    )
}

fn walk_own_export_env(ctx: &mut AuditCtx<'_>, state: &mut AuditState) {
    let block = ctx.prog.root_block.clone();
    for element in block.pipelines.iter().flat_map(|line| &line.elements) {
        if let Expr::Call(call) = &element.expr.expr
            && ctx.prog.working_set.get_decl(call.decl_id).name() == "export-env"
            && let Some(body) = call.positional_iter().next()
        {
            walk_run_closure(ctx, body, None, state);
        }
    }
}

/// `nu script.nu show` calls `main show` in place of `main`, wherever the script has it from.
fn walk_subcommands(ctx: &mut AuditCtx<'_>, state: &mut AuditState) {
    let working_set = &ctx.prog.working_set;
    let in_scope = working_set.find_commands_by_predicate(|name| name.starts_with(b"main "), false);
    let names: BTreeSet<Vec<u8>> = in_scope.into_iter().map(|(_, name, ..)| name).collect();
    for name in names {
        let Some(decl_id) = working_set.find_decl(&name) else {
            continue;
        };
        let name = String::from_utf8_lossy(&name);
        if let Some(bid) = working_set.get_decl(decl_id).block_id() {
            ctx.visiting.insert(decl_id);
            walk_block(ctx, bid, Input::Passed, Some(&name), state);
            ctx.visiting.remove(&decl_id);
            continue;
        }
        state.push_unsupported(format!(
            "`{name}` is a command of the script that isn't a `def`, so a plan can't bound it"
        ));
        state.push_effect(
            EffectEntry {
                kind: EffectKind::Unknown,
                authority: "nu:dynamic".into(),
                command: name.to_string(),
                args_summary: None,
                escaped: false,
                guard: None,
                reads: Vec::new(),
                writes: Vec::new(),
                line: 1,
            },
            Some(&name),
        );
    }
}

fn join_guard(outer: Option<&str>, inner: &str) -> String {
    match outer {
        Some(o) if !o.is_empty() => format!("{o} and {inner}"),
        _ => inner.to_string(),
    }
}

/// Walk an argument that runs exactly once if it is a closure. It doesn't get the input.
fn walk_run_closure(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    match &expr.expr {
        Expr::Closure(bid) => walk_block(ctx, *bid, Input::Other, guard, state),
        _ => walk_expr(ctx, expr, guard, state),
    }
}

/// Whether and how often a closure runs is up to what gets it: `each` doesn't run it for an empty list.
fn walk_closure(
    ctx: &mut AuditCtx<'_>,
    bid: BlockId,
    input: Input,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let guard = join_guard(guard, "closure");
    walk_block(ctx, bid, input, Some(&guard), state);
}

/// A closure that isn't written where `command` runs it could do anything.
fn push_unknown_closure(
    ctx: &AuditCtx<'_>,
    command: &str,
    closure: &Expression,
    line: usize,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let source = ctx.prog.span_text(closure.span);
    state.push_unsupported(format!(
        "closure `{source}` passed to `{command}` cannot be statically bounded"
    ));
    state.push_effect(
        EffectEntry {
            kind: EffectKind::Unknown,
            authority: "nu:dynamic".into(),
            command: command.into(),
            args_summary: Some(source),
            escaped: false,
            guard: None,
            reads: Vec::new(),
            writes: Vec::new(),
            line,
        },
        guard,
    );
}

fn walk_block(
    ctx: &mut AuditCtx<'_>,
    bid: BlockId,
    input: Input,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let block = ctx.prog.working_set.get_block(bid).clone();
    walk_block_ref(ctx, &block, guard, state, false, input);
}

fn walk_block_ref(
    ctx: &mut AuditCtx<'_>,
    block: &Block,
    guard: Option<&str>,
    state: &mut AuditState,
    skip_preamble: bool,
    input: Input,
) {
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    let prev_input = ctx.input;
    let mut input = input;
    for pipeline in &block.pipelines {
        let mut elements = pipeline.elements.iter().peekable();
        ctx.input = input;
        // `$in | run x.nu`, which the wrapper of a script does, reads nothing itself.
        if input != Input::Other
            && elements.peek().is_some_and(|first| is_in(ctx, &first.expr))
            && let Some(next) = pipeline.elements.get(1)
            && let Expr::Call(call) = &next.expr.expr
            && ctx.prog.working_set.get_decl(call.decl_id).name() == "run"
        {
            elements.next();
            ctx.input = Input::Passed;
        }
        for elem in elements {
            if skip_preamble && elem.expr.span.end <= preamble_end {
                continue;
            }
            input = input.min(Input::Readable);
            if skip_preamble
                && let Expr::Collect(_, inner) = &elem.expr.expr
                && let Expr::Block(bid) | Expr::Subexpression(bid) = inner.expr
            {
                let inner_blk = ctx.prog.working_set.get_block(bid).clone();
                walk_block_ref(ctx, &inner_blk, guard, state, true, ctx.input);
                continue;
            }
            walk_expr(ctx, &elem.expr, guard, state);
            if let Some(redir) = &elem.redirection {
                walk_redirection(ctx, redir, guard, state);
            }
            ctx.input = Input::Other;
        }
    }
    ctx.input = prev_input;
}

/// Whether an expression is `$in` alone.
fn is_in(ctx: &AuditCtx<'_>, expr: &Expression) -> bool {
    match &expr.expr {
        Expr::Collect(_, inner) => is_in(ctx, inner),
        Expr::FullCellPath(path) => path.tail.is_empty() && is_in(ctx, &path.head),
        Expr::Var(vid) => {
            *vid == nu_protocol::IN_VARIABLE_ID || ctx.prog.span_text(expr.span) == "$in"
        }
        _ => false,
    }
}

fn walk_redirection(
    ctx: &mut AuditCtx<'_>,
    redir: &PipelineRedirection,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    match redir {
        PipelineRedirection::Single { source, target } => {
            walk_redirection_target(ctx, *source, target, guard, state);
        }
        PipelineRedirection::Separate { out, err } => {
            walk_redirection_target(ctx, RedirectionSource::Stdout, out, guard, state);
            walk_redirection_target(ctx, RedirectionSource::Stderr, err, guard, state);
        }
    }
}

fn walk_redirection_target(
    ctx: &mut AuditCtx<'_>,
    source: RedirectionSource,
    target: &RedirectionTarget,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let RedirectionTarget::File { expr, append, span } = target else {
        return;
    };
    walk_expr(ctx, expr, guard, state);
    let op = redirection_op(source, *append);
    let path_opt = static_literal_string(expr);
    let external = path_opt
        .as_deref()
        .is_none_or(|p| is_external_fs_path(p, ctx.workspace_root));
    let (kind, authority) = if external {
        (EffectKind::Mutate, "external-fs")
    } else {
        (EffectKind::Write, "workspace")
    };
    let writes = path_opt.clone().into_iter().collect();
    state.push_effect(
        EffectEntry {
            kind,
            authority: authority.into(),
            command: op.into(),
            args_summary: path_opt,
            escaped: false,
            guard: None,
            reads: Vec::new(),
            writes,
            line: ctx.prog.line_of(*span),
        },
        guard,
    );
}

fn redirection_op(source: RedirectionSource, append: bool) -> &'static str {
    match (source, append) {
        (RedirectionSource::Stdout, false) => "o>",
        (RedirectionSource::Stdout, true) => "o>>",
        (RedirectionSource::Stderr, false) => "e>",
        (RedirectionSource::Stderr, true) => "e>>",
        (RedirectionSource::StdoutAndStderr, false) => "o+e>",
        (RedirectionSource::StdoutAndStderr, true) => "o+e>>",
    }
}

/// Walk a part of an expression: `$in` reads the input there, but what is called gets none.
fn walk_part(
    ctx: &mut AuditCtx<'_>,
    expr: &Expression,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let input = ctx.input;
    ctx.input = input.min(Input::Readable);
    walk_expr(ctx, expr, guard, state);
    ctx.input = input;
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
            if ctx.prog.is_mise_var(*vid) {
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
            if *vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(expr.span) == "$env" {
                let line = ctx.prog.line_of(expr.span);
                state.env_reads.push(EnvRead {
                    name: "*".into(),
                    conditional: guard.is_some(),
                    guard: guard.map(str::to_string),
                    line,
                });
                push_requirement(
                    &mut state.requirements,
                    RequirementEntry {
                        capability: "env:*".into(),
                        env: None,
                        source: Some("env_read".into()),
                        detail: Some("script accesses `$env` dynamically or indirectly".into()),
                        line,
                    },
                );
            }
            if ctx.input != Input::Other && is_in(ctx, expr) {
                state.reads_top_level_in = true;
            }
        }
        Expr::Block(bid) | Expr::Subexpression(bid) => {
            walk_block(ctx, *bid, ctx.input, guard, state);
        }
        Expr::Closure(bid) | Expr::RowCondition(bid) => {
            walk_closure(ctx, *bid, Input::Other, guard, state);
        }
        Expr::Keyword(kw) => {
            walk_expr(ctx, &kw.expr, guard, state);
        }
        Expr::UnaryNot(inner) | Expr::UnaryMinus(inner) => {
            walk_part(ctx, inner, guard, state);
        }
        Expr::Collect(_, inner) => {
            walk_expr(ctx, inner, guard, state);
        }
        Expr::BinaryOp(lhs, op_expr, rhs) => {
            if let Expr::Operator(Operator::Assignment(assign)) = &op_expr.expr
                && let Expr::FullCellPath(fcp) = &lhs.expr
                && is_env_var(ctx, &fcp.head)
            {
                if *assign != Assignment::Assign {
                    walk_part(ctx, lhs, guard, state);
                }
                walk_part(ctx, rhs, guard, state);
                let key = fcp.tail.first().map(|m| match m {
                    PathMember::String { val, .. } => val.clone(),
                    PathMember::Int { val, .. } => val.to_string(),
                });
                state.push_effect(
                    EffectEntry {
                        kind: EffectKind::Mutate,
                        authority: "env".into(),
                        command: "$env=".into(),
                        args_summary: key,
                        escaped: false,
                        guard: None,
                        reads: Vec::new(),
                        writes: Vec::new(),
                        line: ctx.prog.line_of(expr.span),
                    },
                    guard,
                );
                return;
            }
            walk_part(ctx, lhs, guard, state);
            walk_part(ctx, rhs, guard, state);
        }
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
            for p in parts {
                walk_part(ctx, p, guard, state);
            }
        }
        Expr::List(items) => {
            for item in items {
                walk_part(ctx, item.expr(), guard, state);
            }
        }
        Expr::Record(items) => {
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        walk_part(ctx, k, guard, state);
                        walk_part(ctx, v, guard, state);
                    }
                    RecordItem::Spread(_, e) => walk_part(ctx, e, guard, state),
                }
            }
        }
        Expr::Table(tbl) => {
            for col in tbl.columns.iter() {
                walk_part(ctx, col, guard, state);
            }
            for row in tbl.rows.iter() {
                for cell in row.iter() {
                    walk_part(ctx, cell, guard, state);
                }
            }
        }
        Expr::Range(r) => {
            if let Some(f) = &r.from {
                walk_part(ctx, f, guard, state);
            }
            if let Some(n) = &r.next {
                walk_part(ctx, n, guard, state);
            }
            if let Some(t) = &r.to {
                walk_part(ctx, t, guard, state);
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
            for arm in arms {
                let pat_src = ctx.prog.span_text(arm.pattern.span);
                let arm_guard = join_guard(guard, &format!("match {pat_src}"));
                if let Some(g) = &arm.guard {
                    walk_expr(ctx, g, Some(&arm_guard), state);
                }
                walk_expr(ctx, &arm.body, Some(&arm_guard), state);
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
    walk_part(ctx, head, guard, state);
    let mut arg_strings = Vec::new();
    for arg in args {
        match arg {
            ExternalArgument::Regular(e) => {
                walk_part(ctx, e, guard, state);
                arg_strings.push(static_literal_string(e).unwrap_or_else(|| "<unknown>".into()));
            }
            ExternalArgument::Spread(e) => {
                walk_part(ctx, e, guard, state);
                arg_strings.push("<unknown>".into());
            }
        }
    }

    let Some(bin) = static_literal_string(head) else {
        let head_src = ctx.prog.span_text(head.span);
        state.dynamic.insert(head_src.clone());
        state.push_effect(
            EffectEntry {
                kind: EffectKind::Unknown,
                authority: "external:dynamic".into(),
                command: head_src,
                args_summary: (!arg_strings.is_empty()).then(|| arg_strings.join(" ")),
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
            fix: None,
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
            args_summary: (!arg_strings.is_empty()).then(|| arg_strings.join(" ")),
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

    // An import runs the `export-env` of its module.
    let imported = match name.as_str() {
        "use" | "export use" => Some("import_pattern"),
        "overlay use" => Some("overlay_expr"),
        _ => None,
    };
    if let Some(info) = imported {
        let module = match call.get_parser_info(info).map(|info| &info.expr) {
            Some(Expr::ImportPattern(pattern)) => pattern.head.id,
            Some(Expr::Overlay(module)) => *module,
            _ => None,
        };
        if let Some(id) = module {
            // Only the first of them gets the input.
            let mut input = ctx.passed();
            for &bid in &ctx.prog.working_set.get_module(id).env_blocks {
                walk_block(ctx, bid, input, guard, state);
                input = Input::Other;
            }
            return;
        }
    }

    // Skip declaration-only statements.
    if matches!(
        name.as_str(),
        "def"
            | "export def"
            | "alias"
            | "export alias"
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
            }
            return;
        }
        "if" => {
            let cond = call.positional_iter().next();
            let cond_src = cond
                .map(|c| ctx.prog.span_text(c.span))
                .unwrap_or_else(|| "cond".into());
            if let Some(c) = cond {
                walk_part(ctx, c, guard, state);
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
                walk_part(ctx, s, guard, state);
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
            for handler in call.positional_iter().skip(1) {
                let Expr::Keyword(kw) = &handler.expr else {
                    walk_expr(ctx, handler, guard, state);
                    continue;
                };
                let catch_guard = join_guard(guard, "catch");
                let (keyword, guard) = match *kw.keyword == *b"finally" {
                    true => ("finally", guard),
                    false => ("catch", Some(catch_guard.as_str())),
                };
                walk_run_closure(ctx, &kw.expr, guard, state);
                if !matches!(kw.expr.expr, Expr::Closure(_) | Expr::Block(_)) {
                    push_unknown_closure(ctx, keyword, &kw.expr, line, guard, state);
                }
            }
            return;
        }
        "for" => {
            let iter_expr = call.positional_iter().nth(1);
            let iter_src = iter_expr
                .map(|i| ctx.prog.span_text(i.span))
                .unwrap_or_else(|| "iter".into());
            if let Some(it) = iter_expr {
                walk_part(ctx, it, guard, state);
            }
            state.gates.push(Gate {
                guard: iter_src.clone(),
                kind: "loop".into(),
                line,
            });
            let loop_guard = join_guard(guard, &format!("for {iter_src}"));
            if let Some(body) = call.positional_iter().nth(2) {
                walk_part(ctx, body, Some(&loop_guard), state);
            }
            return;
        }
        "while" => {
            let cond = call.positional_iter().next();
            let cond_src = cond
                .map(|c| ctx.prog.span_text(c.span))
                .unwrap_or_else(|| "while".into());
            if let Some(c) = cond {
                walk_part(ctx, c, guard, state);
            }
            state.gates.push(Gate {
                guard: cond_src.clone(),
                kind: "loop".into(),
                line,
            });
            let loop_guard = join_guard(guard, &format!("while {cond_src}"));
            if let Some(body) = call.positional_iter().nth(1) {
                walk_part(ctx, body, Some(&loop_guard), state);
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
                walk_part(ctx, body, Some(&loop_guard), state);
            }
            return;
        }
        _ => {}
    }

    let passed = ctx.passed();

    // Walk all call argument expressions.
    let runs_closure = name == "do" || ctx.prog.runs_its_closure(call.decl_id);
    let is_builtin = decl.block_id().is_none();
    for arg in &call.arguments {
        let (Argument::Positional(e)
        | Argument::Unknown(e)
        | Argument::Spread(e)
        | Argument::Named((_, _, Some(e)))) = arg
        else {
            continue;
        };
        match &e.expr {
            Expr::Closure(bid) if runs_closure => {
                walk_block(ctx, *bid, passed, guard, state);
            }
            // A builtin passes its input on to the closure, whole or in parts.
            Expr::Closure(bid) | Expr::RowCondition(bid) if is_builtin => {
                walk_closure(ctx, *bid, passed, guard, state);
            }
            // The body of `export-env` gets it too.
            Expr::Block(_) => walk_expr(ctx, e, guard, state),
            _ => walk_part(ctx, e, guard, state),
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
                .is_none_or(|s| s.start < ctx.prog.first_offset)
        });
        if has_usage_attr || is_imported {
            let mut arg_strings: Vec<String> = subwords.iter().map(|s| (*s).to_string()).collect();
            for arg in &call.arguments {
                match arg {
                    Argument::Positional(e) | Argument::Unknown(e) => {
                        arg_strings
                            .push(static_literal_string(e).unwrap_or_else(|| "<unknown>".into()));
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
                            arg_strings.push(
                                static_literal_string(v).unwrap_or_else(|| "<unknown>".into()),
                            );
                        }
                    }
                    Argument::Spread(_) => arg_strings.push("<unknown>".into()),
                }
            }
            record_cli_invocation(ctx, bin, &arg_strings, false, line, guard, state);
            return;
        }
    }

    for req in called_script_requirements(ctx.prog, ctx.catalog, call.decl_id, line) {
        push_requirement(&mut state.requirements, req);
    }

    // A closure written in the call was walked with the arguments. One from elsewhere is as unknown as for `do`.
    if ctx.prog.runs_its_closure(call.decl_id)
        && let Some(step) = call.positional_iter().nth(1)
        && matches!(step.expr, Expr::Closure(_))
    {
        return;
    }

    // If custom user `def` (local or imported module helper), traverse its body transitively.
    if let Some(bid) = decl.block_id() {
        if ctx.visiting.insert(call.decl_id) {
            walk_block(ctx, bid, passed, guard, state);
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
            let first = (resolved_path.clone(), passed);
            if ctx.visited_files.insert(first) {
                if let Some(callee) = lookup_callee_source(ctx.callee_sources, &resolved_path) {
                    audit_run_child(
                        ctx,
                        &resolved_path,
                        &callee.source,
                        &callee.header_source,
                        line,
                        guard,
                        state,
                    );
                } else if let Ok(child_src) = std::fs::read_to_string(&resolved_path) {
                    audit_run_child(
                        ctx,
                        &resolved_path,
                        &child_src,
                        &child_src,
                        line,
                        guard,
                        state,
                    );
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

    // Handle `do <closure>` — literal closures were already walked via arguments; dynamic closure
    // values cannot be bounded statically.
    if name == "do" {
        let is_literal_closure = call
            .positional_iter()
            .next()
            .is_some_and(|e| matches!(e.expr, Expr::Closure(_) | Expr::Block(_)));
        if !is_literal_closure {
            let target_src = call
                .positional_iter()
                .next()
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

    let signature = decl.signature();
    if let Some(value) = foreign_closure(&signature, call) {
        push_unknown_closure(ctx, &name, value, line, guard, state);
        return;
    }

    // Otherwise Nushell builtin: look up static builtin effect table.
    let mut pos_paths: Vec<Option<String>> =
        call.positional_iter().map(static_literal_string).collect();
    if name == "save" {
        for arg in &call.arguments {
            if let Argument::Named((long, short, val)) = arg
                && (long.item == "stderr" || short.as_ref().is_some_and(|s| s.item == "e"))
            {
                pos_paths.push(val.as_ref().and_then(static_literal_string));
            }
        }
    }
    let path_refs: Vec<Option<&str>> = pos_paths.iter().map(|p| p.as_deref()).collect();
    let eff = lookup_builtin_effect_paths(&name, &path_refs, ctx.workspace_root);
    let args_summary = if matches!(name.as_str(), "mv" | "cp") {
        pos_paths.last().and_then(|p| p.clone())
    } else {
        pos_paths.first().and_then(|p| p.clone())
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

/// The argument of a builtin that is a closure from elsewhere, which can't be bounded.
/// One written in the call is walked with the arguments.
fn foreign_closure<'c>(signature: &Signature, call: &'c Call) -> Option<&'c Expression> {
    fn is_written_here(value: &Expression) -> bool {
        match &value.expr {
            Expr::Closure(_) | Expr::Block(_) | Expr::RowCondition(_) => true,
            Expr::FullCellPath(path) if path.tail.is_empty() => is_written_here(&path.head),
            Expr::List(items) => items.iter().all(|item| is_written_here(item.expr())),
            _ => false,
        }
    }
    let mut positional = 0;
    call.arguments.iter().find_map(|arg| {
        let (value, shape) = match arg {
            Argument::Positional(value) => {
                let param = signature.get_positional(positional);
                positional += 1;
                (value, param.map(|param| &param.shape))
            }
            Argument::Spread(value) => {
                let param = signature.rest_positional.as_ref();
                (value, param.map(|param| &param.shape))
            }
            Argument::Named((long, short, Some(value))) => {
                let mut flags = signature.named.iter();
                let flag = flags.find(|flag| match long.item.as_str() {
                    "" => flag.short.map(String::from) == short.as_ref().map(|s| s.item.clone()),
                    long => flag.long == long,
                });
                (value, flag.and_then(|flag| flag.arg.as_ref()))
            }
            Argument::Named(_) | Argument::Unknown(_) => return None,
        };
        let runs = matches!(
            shape,
            Some(SyntaxShape::Closure(_) | SyntaxShape::RowCondition)
        );
        (runs && !is_written_here(value)).then_some(value)
    })
}

#[allow(clippy::too_many_arguments)]
fn audit_run_child(
    ctx: &AuditCtx<'_>,
    child_path: &Path,
    child_src: &str,
    child_header_src: &str,
    call_line: usize,
    guard: Option<&str>,
    state: &mut AuditState,
) {
    let child_engine = build_engine(Some(child_path), ctx.nu_lib_dirs);
    let child_prog =
        parse_program_with_header(&child_engine, child_src, child_header_src, Some(child_path));
    let mut child_state = AuditState::default();
    if !child_prog.working_set.parse_errors.is_empty() {
        let name = child_path.file_name().unwrap_or_default();
        child_state.push_unsupported(format!(
            "`{}` does not parse in a plan, which has no values of `$nu`",
            name.to_string_lossy()
        ));
    }
    let mut child_ctx = AuditCtx {
        prog: &child_prog,
        catalog: ctx.catalog,
        declared_tools: ctx.declared_tools,
        workspace_root: ctx.workspace_root,
        nu_lib_dirs: ctx.nu_lib_dirs,
        callee_sources: ctx.callee_sources,
        visiting: HashSet::new(),
        visited_files: ctx.visited_files.clone(),
        input: Input::Other,
    };
    // `run` calls `main` alone, and runs the top level of a script without one.
    if let Some(main_id) = child_prog.entrypoint_decl
        && let Some(bid) = child_prog.working_set.get_decl(main_id).block_id()
    {
        child_ctx.visiting.insert(main_id);
        walk_block(&mut child_ctx, bid, ctx.passed(), guard, &mut child_state);
    } else {
        let top_level = &child_prog.root_block;
        walk_block_ref(
            &mut child_ctx,
            top_level,
            guard,
            &mut child_state,
            true,
            ctx.passed(),
        );
    }
    state.reads_top_level_in |= child_state.reads_top_level_in;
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

#[cfg(test)]
mod tests {
    use super::super::{AnalysisKind, EffectStatus, PlanInput, PlanReport, plan_script};
    use super::*;

    fn report(source: &str) -> PlanReport {
        plan_script(&PlanInput {
            source: source.into(),
            workspace_root: Some("/repo".into()),
            catalog: EffectCatalog::with_defaults(),
            ..PlanInput::default()
        })
    }

    /// `must` or `may`, the command and the authority of each effect.
    fn effects(report: &PlanReport) -> Vec<String> {
        let audit = &report.static_audit;
        let phases = [("must", &audit.must_effects), ("may", &audit.may_effects)];
        phases
            .into_iter()
            .flat_map(|(phase, effects)| {
                effects
                    .iter()
                    .map(move |effect| format!("{phase} {} {}", effect.command, effect.authority))
            })
            .collect()
    }

    #[test]
    fn effects_count_wherever_the_script_can_run_them() {
        for (source, verdict, expected) in [
            ("rm x", "workspace", vec!["must rm workspace"]),
            (
                "if $env.LIVE? == '1' { rm x } else { touch y }",
                "workspace",
                vec!["may rm workspace", "may touch workspace"],
            ),
            // The values aren't worked out, so a branch that never runs counts too.
            ("if false { rm x }", "workspace", vec!["may rm workspace"]),
            (
                "match $env.MODE { a => { rm x }, _ => { ls } }",
                "workspace",
                vec!["may rm workspace", "may ls workspace"],
            ),
            (
                "for f in [a b] { rm $f }",
                "mutate",
                vec!["may rm external-fs"],
            ),
            (
                "try { rm x } catch { touch y } finally { mkdir z }",
                "workspace",
                vec![
                    "must mkdir workspace",
                    "may rm workspace",
                    "may touch workspace",
                ],
            ),
            (
                "[1 2] | each {|n| http get https://example.com }",
                "observe",
                vec!["may http get network"],
            ),
            (
                "let clean = {|| rm x }\n{a: 1} | update a $clean",
                "workspace",
                vec!["may rm workspace"],
            ),
            (
                "'boom' o>> /etc/hosts",
                "mutate",
                vec!["must o>> external-fs"],
            ),
            (
                "'ok' | save -r local --stderr /tmp/errors",
                "mutate",
                vec!["must save external-fs"],
            ),
            (
                "nus generate input.kdl -o /tmp/out.nu",
                "mutate",
                vec!["must nus generate fs:external"],
            ),
            ("$env.FOO = 'bar'", "mutate", vec!["must $env= env"]),
            (
                "module tidy { export-env { rm x }; export def hi [] { 1 } }\nuse tidy",
                "workspace",
                vec!["must rm workspace"],
            ),
            (
                "module tidy { export-env { rm x }; export def hi [] { 1 } }\noverlay use tidy",
                "workspace",
                vec!["must rm workspace"],
            ),
            // `nu` runs the top level before `main`.
            (
                "rm x\ndef main [] { touch y }",
                "workspace",
                vec!["must rm workspace", "must touch workspace"],
            ),
            (
                "def pick [] { if $env.A? == '1' { return 1 } else { return 2 } }\npick\nrm x",
                "workspace",
                vec!["must rm workspace"],
            ),
        ] {
            let report = report(source);
            assert_eq!(effects(&report), expected, "{source}");
            assert_eq!(report.static_audit.verdict, verdict, "{source}");
            assert_eq!(
                report.analysis.effect_status,
                EffectStatus::Effectful,
                "{source}"
            );
            assert!(!report.analysis.pure, "{source}");
        }
    }

    #[test]
    fn a_script_without_effects_or_needs_is_pure() {
        for source in [
            "[1 2] | each {|n| $n + 1 }",
            "mut n = 1\n$n += 2\n$n",
            "def countdown [n] { if $n <= 0 { 0 } else { countdown ($n - 1) } }\ncountdown 3",
            "const PREFIX = 'v2'\ndef join-all [...rest] { $rest | str join '-' }\ndef main [] { do { join-all $PREFIX a } }",
            "def double [] { $in * 2 }\n[1 2] | each {|| $in | double } | where $it > 2",
            "[1 2] | interleave ...[{|| [3] } {|| [4] }] | any {|n| $n > 3 }",
            "def read [] { $in }\nlet n = 1\nread",
            "def read [] { $in }\ndef main [] { print (read) }",
            "let r = {_tag: Ok, value: hi}\nmatch $r { {_tag: Ok, value: $v} => $v, _ => 'no' }",
        ] {
            let report = report(source);
            assert_eq!(report.analysis.kind, AnalysisKind::Closed, "{source}");
            assert_eq!(effects(&report), [""; 0], "{source}");
            assert_eq!(report.static_audit.verdict, "pure", "{source}");
            assert!(report.analysis.pure, "{source}");
        }
    }

    #[test]
    fn what_a_script_or_a_part_of_it_needs_keeps_it_open() {
        for (source, capability) in [
            ("$env.TOKEN", "env:TOKEN"),
            (
                "[1 2] | where {|n| $env.TOKEN == ($n | into string) }",
                "env:TOKEN",
            ),
            ("let e = $env\n$e | get PATH", "env:*"),
            ("'HOME' in $env", "env:*"),
            (
                "if $env.LIVE? == '1' { $mise.task.name } else { 'ok' }",
                "task-context",
            ),
            ("if false { $in } else { 'ok' }", "stdin:undeclared"),
            ("let data = (read)\ndef read [] { $in }", "stdin:undeclared"),
            (
                "if true { read }\ndef read [] { do { $in } }",
                "stdin:undeclared",
            ),
            ("with-env {A: 1} { $in }", "stdin:undeclared"),
            (
                "export-env { read }\ndef read [] { $in }",
                "stdin:undeclared",
            ),
            ("let n = 1\n$in", "stdin:undeclared"),
            (
                "def main [] { 1 }\ndef \"main show\" [] { $in }",
                "stdin:undeclared",
            ),
        ] {
            let report = report(source);
            assert_eq!(report.analysis.kind, AnalysisKind::Open, "{source}");
            let mut needs = report.analysis.still_requires.iter();
            assert!(needs.any(|need| need.capability == capability), "{source}");
            assert!(!report.analysis.pure, "{source}");
        }
    }

    #[test]
    fn mise_is_a_requirement_only_where_it_is_the_binding_of_the_host() {
        for source in [
            "# $mise.task.name\n'local'",
            "'$mise.task.name'",
            "let mise = {task: {name: 'local'}}\n$mise.task.name",
            "def read [mise: string] { $mise }\nread 'local'",
        ] {
            let report = report(source);
            assert!(report.static_audit.requirements.is_empty(), "{source}");
            assert_eq!(report.analysis.kind, AnalysisKind::Closed, "{source}");
        }
        for (source, kind) in [
            ("$mise.task.name", AnalysisKind::Open),
            ("def read [] { $mise.task.name }\nread", AnalysisKind::Open),
            ("do { $mise.task.name }", AnalysisKind::Open),
            ("do ($mise.fn)", AnalysisKind::Unsupported),
        ] {
            let report = plan_script(&PlanInput {
                source: format!("#!/usr/bin/env nus\n{source}"),
                capabilities: vec!["task-context".into()],
                ..PlanInput::default()
            });
            assert_eq!(report.analysis.kind, kind, "{source}");
            let mut found = report.static_audit.requirements.iter();
            assert!(
                found.any(|need| need.capability == "task-context" && need.line == 2),
                "{source}"
            );
            let mut needs = report.analysis.still_requires.iter();
            assert!(
                needs.any(|need| need.capability == "task-context"),
                "{source}"
            );
        }
    }

    /// Without this, a script would count as closed while a command in it could do anything.
    #[test]
    fn what_cannot_be_bounded_is_unsupported() {
        for (source, reason) in [
            ("^mystery --flag", "the effects of `mystery` are unknown"),
            (
                "if $env.LIVE? == '1' { ^mystery }",
                "the effects of `mystery` are unknown",
            ),
            (
                "[1 2] | each $env.FN",
                "closure `$env.FN` passed to `each` cannot be statically bounded",
            ),
            (
                "let f = $env.FN\n[1 2] | any $f",
                "closure `$f` passed to `any` cannot be statically bounded",
            ),
            (
                "{a: 1} | rename --block $env.FN",
                "closure `$env.FN` passed to `rename` cannot be statically bounded",
            ),
            (
                "[1 2] | interleave ...$env.FNS",
                "closure `$env.FNS` passed to `interleave` cannot be statically bounded",
            ),
            (
                "def main [] { 1 }\nalias \"main del\" = rm x",
                "`main del` is a command of the script that isn't a `def`",
            ),
            (
                "try { 1 } catch $env.FN",
                "closure `$env.FN` passed to `catch` cannot be statically bounded",
            ),
            (
                "try { 1 } finally $env.FN",
                "closure `$env.FN` passed to `finally` cannot be statically bounded",
            ),
            (
                "def run-it [f] { do $f }\nrun-it x",
                "dynamic closure invocation `do $f` cannot be statically bounded",
            ),
        ] {
            let report = report(source);
            assert_eq!(report.analysis.kind, AnalysisKind::Unsupported, "{source}");
            assert_eq!(
                report.analysis.effect_status,
                EffectStatus::Unknown,
                "{source}"
            );
            assert_eq!(report.static_audit.verdict, "unknown", "{source}");
            let mut reasons = report.analysis.unsupported_reasons.iter();
            assert!(
                reasons.any(|given| given.contains(reason)),
                "{source}: {:?}",
                report.analysis.unsupported_reasons
            );
        }
    }

    #[test]
    fn a_const_function_with_an_effect_or_a_need_is_a_violation() {
        for body in ["[] { date now }", "[] { $mise.task.name }", "[f] { do $f }"] {
            let report = report(&format!("@const\ndef bad {body}\n'ok'"));
            let mut found = report.diagnostics.iter();
            assert!(found.any(|d| d.code == "const_purity_violation"), "{body}");
        }
        let report = report("@const\ndef url [path: string] { $'https://x/($path)' }\nurl a");
        let [function] = &report.static_audit.const_functions[..] else {
            panic!("{:?}", report.static_audit.const_functions);
        };
        assert!(function.declared_const && function.inferred_pure);
    }

    #[test]
    fn what_nus_runs_of_a_script_depends_on_the_handler() {
        let script = "#!/usr/bin/env nus\nexport-env { rm x }\nexport def main [usage] { touch y }\nexport def show [usage] { mkdir z }\n";
        let plan = |source: &str, handler: Option<&str>| {
            effects(&plan_script(&PlanInput {
                source: source.into(),
                invocation: handler.map(|name| super::super::Invocation {
                    handler: Some(name.into()),
                    input: None,
                    requirements: Vec::new(),
                }),
                workspace_root: Some("/repo".into()),
                ..PlanInput::default()
            }))
        };
        assert_eq!(plan(script, None), ["must touch workspace"]);
        assert_eq!(plan(script, Some("main")), ["must touch workspace"]);
        let shown = ["must rm workspace", "must mkdir workspace"];
        assert_eq!(plan(script, Some("show")), shown);
        // The `main` of a module in the script isn't the script's.
        let inline =
            "#!/usr/bin/env nus\nmodule tool { export def main [] { touch y } }\nuse tool\nrm x\n";
        assert_eq!(plan(inline, None), ["must rm workspace"]);
        // `run` finds no `main` in a script that reads `$in` at its top level, and finds a hidden one.
        let reads_in = "#!/usr/bin/env nus\nlet data = $in\nrm x\ndef main [] { touch y }\n";
        assert_eq!(plan(reads_in, None), ["must rm workspace"]);
        let hidden = "#!/usr/bin/env nus\ndef main [] { touch y }\nhide main\nrm x\n";
        assert_eq!(plan(hidden, None), ["must touch workspace"]);
    }

    #[test]
    fn a_plan_covers_all_that_nu_can_run_of_a_script() {
        let script =
            "#!/usr/bin/env nu\nrm x\ndef main [] { touch y }\ndef \"main show\" [] { mkdir z }\n";
        let expected = [
            "must rm workspace",
            "must touch workspace",
            "may mkdir workspace",
        ];
        assert_eq!(effects(&report(script)), expected);
        // A command tree can hold a script that `nu` runs.
        let in_tree = plan_script(&PlanInput {
            source: script.into(),
            invocation: Some(super::super::Invocation {
                handler: None,
                input: None,
                requirements: Vec::new(),
            }),
            workspace_root: Some("/repo".into()),
            ..PlanInput::default()
        });
        assert_eq!(effects(&in_tree), expected);
        for source in [
            "module tool { export def \"main show\" [] { rm x } }\nuse tool *\ndef main [] { 1 }",
            "module main { export def show [] { rm x } }\nuse main\ndef main [] { 1 }",
            "module tool { export def \"main show\" [] { rm x } }\noverlay use tool\ndef main [] { 1 }",
        ] {
            assert_eq!(effects(&report(source)), ["may rm workspace"], "{source}");
        }
        let hidden = report("rm x\ndef main [] { touch y }\nhide main");
        assert_eq!(effects(&hidden), ["must rm workspace"]);
        let alias = report("def main [] { rm x }\nalias main = ls");
        assert_eq!(alias.analysis.kind, AnalysisKind::Unsupported);
    }

    #[test]
    fn a_tool_that_the_workspace_does_not_declare_is_reported() {
        let report = report("def main [] { ^mystery-tool --flag }");
        assert_eq!(report.static_audit.tools.undeclared, ["mystery-tool"]);
        let mut found = report.diagnostics.iter();
        assert!(found.any(|d| d.code == "undeclared_tool"));
    }

    #[test]
    fn a_called_script_counts_with_what_run_calls() {
        let dir = std::env::temp_dir().join(format!("nusage-audit-child-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let plan = |child: &str| {
            std::fs::write(dir.join("child.nu"), child).unwrap();
            let file = dir.join("script.nu");
            std::fs::write(&file, "run child.nu\n").unwrap();
            plan_script(&PlanInput {
                source: "run child.nu\n".into(),
                file: Some(file),
                workspace_root: Some(dir.clone()),
                ..PlanInput::default()
            })
        };
        let main = plan("rm x\ndef main [] { touch y }\n");
        assert_eq!(effects(&main), ["must touch workspace"], "{main:?}");
        let top_level = plan("export-env { touch y }\nrm x\n");
        let expected = [
            "must touch workspace",
            "must export-env env",
            "must rm workspace",
        ];
        assert_eq!(effects(&top_level), expected, "{top_level:?}");
        for child in [
            "$in",
            "def main [] { $in }",
            "def main [] { read }\ndef read [] { $in }",
        ] {
            let reads = plan(child);
            assert_eq!(reads.analysis.kind, AnalysisKind::Open, "{child}");
            let mut needs = reads.analysis.still_requires.iter();
            assert!(needs.any(|need| need.capability == "stdin:undeclared"));
        }
        // What can be read of a broken script isn't all that it does.
        let broken = plan("const pid = $nu.pid\nif $pid == 1 { rm x }\n");
        assert_eq!(broken.analysis.kind, AnalysisKind::Unsupported);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
