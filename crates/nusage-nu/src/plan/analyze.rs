//! Phase A — Static Effect, Authority, Gate, Mise Tool-Graph, and `@const` Purity Analyzer
//! directly on `nu_protocol::ast`.

use std::collections::{BTreeSet, HashSet};

use nu_protocol::ast::{
    Argument, Block, Call, Expr, Expression, ExternalArgument, ListItem, PathMember, RecordItem,
};
use nu_protocol::{BlockId, DeclId, VarId};
use nusage_spec::EffectKind;

use super::catalog::{EffectCatalog, classify_effects, lookup_builtin_effect};
use super::{
    ConstFunction, EffectEntry, EnvRead, Gate, MiseTaskCall, ParsedProgram, PlanDiagnostic,
    StaticAudit, ToolAudit,
};

#[derive(Default)]
struct AuditState {
    must_effects: Vec<EffectEntry>,
    may_effects: Vec<EffectEntry>,
    gates: Vec<Gate>,
    declared_must: BTreeSet<String>,
    declared_may: BTreeSet<String>,
    undeclared: BTreeSet<String>,
    escaped: BTreeSet<String>,
    dynamic: BTreeSet<String>,
    env_reads: Vec<EnvRead>,
    mise_task_calls: Vec<MiseTaskCall>,
    diagnostics: Vec<PlanDiagnostic>,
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
}

struct AuditCtx<'a> {
    prog: &'a ParsedProgram<'a>,
    catalog: &'a EffectCatalog,
    declared_tools: &'a [String],
    workspace_root: &'a str,
    visiting: HashSet<DeclId>,
}

/// Run Phase A static audit on `prog`.
/// Returns `(StaticAudit, set of statically-proven pure DeclIds, diagnostics)`.
pub(crate) fn analyze_static(
    prog: &ParsedProgram<'_>,
    catalog: &EffectCatalog,
    declared_tools: &[String],
    workspace_root: &str,
) -> (StaticAudit, HashSet<DeclId>, Vec<PlanDiagnostic>) {
    let mut diagnostics = Vec::new();
    let mut const_functions = Vec::new();
    let mut pure_decls = HashSet::new();

    // 1. Analyze every local `def` for purity & verify `@const` assertions.
    for &decl_id in &prog.local_decls {
        let decl = prog.working_set.get_decl(decl_id);
        let name = decl.name().to_string();
        if name == "main" {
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
            visiting: HashSet::from([decl_id]),
        };
        walk_block(&mut ctx, bid, None, &mut fn_state);

        let mut violations = Vec::new();
        for eff in fn_state.must_effects.iter().chain(fn_state.may_effects.iter()) {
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
        visiting: HashSet::new(),
    };
    if let Some(main_id) = prog.entrypoint_decl {
        if let Some(bid) = prog.working_set.get_decl(main_id).block_id() {
            ctx.visiting.insert(main_id);
            walk_block(&mut ctx, bid, None, &mut state);
        }
    } else {
        walk_block_ref(&mut ctx, &prog.root_block, None, &mut state, true);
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

    (static_audit, pure_decls, diagnostics)
}

fn join_guard(outer: Option<&str>, inner: &str) -> String {
    match outer {
        Some(o) if !o.is_empty() => format!("{o} and {inner}"),
        _ => inner.to_string(),
    }
}

fn walk_block(ctx: &mut AuditCtx<'_>, bid: BlockId, guard: Option<&str>, state: &mut AuditState) {
    let block = ctx.prog.working_set.get_block(bid).clone();
    walk_block_ref(ctx, &block, guard, state, false);
}

fn walk_block_ref(
    ctx: &mut AuditCtx<'_>,
    block: &Block,
    guard: Option<&str>,
    state: &mut AuditState,
    skip_preamble: bool,
) {
    let preamble_end = ctx.prog.base_offset + ctx.prog.preamble_len;
    for pipeline in &block.pipelines {
        for elem in &pipeline.elements {
            if skip_preamble && elem.expr.span.start < preamble_end {
                continue;
            }
            walk_expr(ctx, &elem.expr, guard, state);
        }
    }
}

fn walk_expr(ctx: &mut AuditCtx<'_>, expr: &Expression, guard: Option<&str>, state: &mut AuditState) {
    match &expr.expr {
        Expr::AttributeBlock(ab) => {
            walk_expr(ctx, &ab.item, guard, state);
        }
        Expr::Block(bid) | Expr::Closure(bid) | Expr::Subexpression(bid) | Expr::RowCondition(bid) => {
            walk_block(ctx, *bid, guard, state);
        }
        Expr::Keyword(kw) => {
            walk_expr(ctx, &kw.expr, guard, state);
        }
        Expr::UnaryNot(inner) | Expr::Collect(_, inner) => {
            walk_expr(ctx, inner, guard, state);
        }
        Expr::BinaryOp(lhs, _op, rhs) => {
            walk_expr(ctx, lhs, guard, state);
            walk_expr(ctx, rhs, guard, state);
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
                state.env_reads.push(EnvRead {
                    name: key,
                    conditional: guard.is_some(),
                    guard: guard.map(str::to_string),
                    line: ctx.prog.line_of(expr.span),
                });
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
        Expr::Var(vid) => *vid == nu_protocol::ENV_VARIABLE_ID || ctx.prog.span_text(expr.span) == "$env",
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
    walk_expr(ctx, head, guard, state);
    let mut arg_strings = Vec::new();
    for arg in args {
        match arg {
            ExternalArgument::Regular(e) => {
                walk_expr(ctx, e, guard, state);
                arg_strings.push(static_literal_string(e).unwrap_or_else(|| "<unknown>".into()));
            }
            ExternalArgument::Spread(e) => {
                walk_expr(ctx, e, guard, state);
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
        || matches!(bin, "sh" | "env" | "mktemp" | "cp" | "rm" | "mkdir" | "cat" | "true" | "false");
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

    let resolved = ctx.catalog.resolve(bin, arg_strings);
    let command_label = resolved
        .matched_key
        .unwrap_or_else(|| bin.to_string());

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
            }
            return;
        }
        "if" => {
            let cond = call.positional_iter().nth(0);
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
            let scrut = call.positional_iter().nth(0);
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
            if let Some(body) = call.positional_iter().nth(0) {
                walk_expr(ctx, body, Some(&try_guard), state);
            }
            if let Some(catch_e) = call.positional_iter().nth(1) {
                let catch_guard = join_guard(guard, "catch");
                walk_expr(ctx, catch_e, Some(&catch_guard), state);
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
            let cond = call.positional_iter().nth(0);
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
            if let Some(body) = call.positional_iter().nth(0) {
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
                        arg_strings.push(static_literal_string(e).unwrap_or_else(|| "<unknown>".into()));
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
                            arg_strings.push(static_literal_string(v).unwrap_or_else(|| "<unknown>".into()));
                        }
                    }
                    Argument::Spread(_) => arg_strings.push("<unknown>".into()),
                }
            }
            record_cli_invocation(ctx, bin, &arg_strings, false, line, guard, state);
            return;
        }
    }

    // If custom user `def` (local or imported module helper), traverse its body transitively.
    if let Some(bid) = decl.block_id() {
        if ctx.visiting.insert(call.decl_id) {
            walk_block(ctx, bid, guard, state);
            ctx.visiting.remove(&call.decl_id);
        }
        return;
    }

    // Otherwise Nushell builtin: look up static builtin effect table.
    let concrete_path = call.positional_iter().nth(0).and_then(static_literal_string);
    let eff = lookup_builtin_effect(&name, concrete_path.as_deref(), ctx.workspace_root);
    if eff.kind != EffectKind::Pure {
        state.push_effect(
            EffectEntry {
                kind: eff.kind,
                authority: eff.authority,
                command: name,
                args_summary: concrete_path,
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

#[allow(dead_code)]
fn _unused(_: VarId, _: ListItem) {}
