//! Static exhaustiveness and propagation checker for typed `nusage-error` `Result` values over `nu_protocol::ast`.
//!
//! Solves the `nu 0.117.0` silent unmatched-`match` hazard (where matching only `Ok` against an `Err` value exits 0 and silently yields `nothing`) by emitting blocking `error` diagnostics whenever:
//!
//! 1. A `match` on a `Result` (or its `error` payload / `_tag`) omits `Ok` or any declared `ErrorVariant` tag without an unconditional catch-all wildcard (`_`).
//! 2. An `if` checks `$r._tag` without an `else` branch.
//! 3. A `Result`-producing call or `let` binding is silently discarded without handling.
//! 4. Expected failure variants escape the script (via tail return or `return`) without being re-declared in the script's `#USAGE nusage-error` header.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Argument, Block, Call, Expr, Expression, ExternalArgument, MatchPattern, Pattern, RecordItem,
};
use nu_protocol::{DeclId, IN_VARIABLE_ID, Value, VarId};
use nusage_spec::errors::{parse_attr_tag, parse_script_header_errors};

use super::analyze::static_literal_string;
use super::catalog::EffectCatalog;
use super::{ParsedProgram, PlanDiagnostic, build_engine, parse_program};

/// A `Result` value flowing through expressions or bound to a variable.
#[derive(Debug, Clone)]
struct ResultInfo {
    command: String,
    tags: BTreeSet<String>,
    line: usize,
}

/// Variable bound to a `Result` value (`let r = (tool check)`).
#[derive(Debug, Clone)]
struct ResultVar {
    info: ResultInfo,
    consumed: bool,
}

/// Variable bound to the inner `error` record inside `{ _tag: "Err", error: $e }`.
#[derive(Debug, Clone)]
struct ErrPayloadVar {
    command: String,
    tags: BTreeSet<String>,
}

/// What a `match` scrutinee represents for exhaustiveness checking.
#[derive(Debug, Clone)]
enum Scrutinee {
    Result(ResultInfo),
    ErrRecord(ErrPayloadVar),
    ErrTag(ErrPayloadVar),
}

struct ErrorChecker<'a> {
    prog: &'a ParsedProgram<'a>,
    catalog: &'a EffectCatalog,
    has_synthetic_prelude: bool,
    script_errors: BTreeSet<String>,
    local_fn_returns: HashMap<DeclId, ResultInfo>,
    diagnostics: Vec<PlanDiagnostic>,
}

/// Run static typed-error exhaustiveness and propagation checks on an already-parsed program.
pub(crate) fn check_program_errors(
    prog: &ParsedProgram<'_>,
    catalog: &EffectCatalog,
    script_file: Option<&Path>,
) -> Vec<PlanDiagnostic> {
    check_program_errors_with_header(prog, &prog.orig_source, catalog, script_file)
}

fn check_program_errors_with_header(
    prog: &ParsedProgram<'_>,
    header_source: &str,
    catalog: &EffectCatalog,
    script_file: Option<&Path>,
) -> Vec<PlanDiagnostic> {
    let path = script_file.unwrap_or_else(|| Path::new("<script>"));
    let script_errors: BTreeSet<String> = parse_script_header_errors(header_source, path)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.tag)
        .collect();
    let has_synthetic_prelude = prog.orig_source != header_source;
    let is_prelude_def = |bid: nu_protocol::BlockId| -> bool {
        has_synthetic_prelude
            && prog
                .working_set
                .get_block(bid)
                .span
                .is_some_and(|s| prog.line_of(s) == 1)
    };

    let mut checker = ErrorChecker {
        prog,
        catalog,
        has_synthetic_prelude,
        script_errors,
        local_fn_returns: HashMap::new(),
        diagnostics: Vec::new(),
    };

    // Pass 1: infer which local helper `def`s return a `Result` (fixed point up to 3 passes for
    // helper-calls-helper chains).
    for _ in 0..3 {
        let mut changed = false;
        for &decl_id in &prog.local_decls {
            let decl = prog.working_set.get_decl(decl_id);
            if decl.name() == "main" {
                continue;
            }
            let Some(bid) = decl.block_id() else {
                continue;
            };
            if is_prelude_def(bid) {
                continue;
            }
            let mut scope = Scope::default();
            let block = prog.working_set.get_block(bid).clone();
            let mut dummy = Vec::new();
            let ret = checker.infer_block_return(&block, &mut scope, &mut dummy, false);
            if let Some(info) = ret {
                let replace = checker
                    .local_fn_returns
                    .get(&decl_id)
                    .is_none_or(|prev| prev.tags != info.tags);
                if replace {
                    checker.local_fn_returns.insert(decl_id, info);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Pass 2: check every non-main local helper `def` for internal non-exhaustive matches and
    // discarded results (local helpers may return `Result` to callers without `#USAGE`).
    for &decl_id in &prog.local_decls {
        let decl = prog.working_set.get_decl(decl_id);
        if decl.name() == "main" {
            continue;
        }
        let Some(bid) = decl.block_id() else {
            continue;
        };
        if is_prelude_def(bid) {
            continue;
        }
        let block = prog.working_set.get_block(bid).clone();
        let mut scope = Scope::default();
        checker.check_block(&block, &mut scope, false, false);
        checker.report_unconsumed(&scope);
    }

    // Pass 3: check entrypoint (`main` if defined, else top-level script block), enforcing
    // `#USAGE nusage-error` propagation rules for any escaping `Result`.
    let mut entry_scope = Scope::default();
    if let Some(main_id) = prog.entrypoint_decl {
        if let Some(bid) = prog.working_set.get_decl(main_id).block_id()
            && !is_prelude_def(bid)
        {
            let block = prog.working_set.get_block(bid).clone();
            let escaped = checker.check_block(&block, &mut entry_scope, false, true);
            if let Some(rv) = escaped {
                checker.check_propagated(&rv);
            }
        }
    } else {
        let block = (*prog.root_block).clone();
        let escaped = checker.check_block(&block, &mut entry_scope, true, true);
        if let Some(rv) = escaped {
            checker.check_propagated(&rv);
        }
    }
    checker.report_unconsumed(&entry_scope);

    // Deduplicate identical diagnostics (e.g. same code + line + message).
    let mut seen = HashSet::new();
    checker
        .diagnostics
        .into_iter()
        .filter(|d| seen.insert((d.code.clone(), d.line, d.message.clone())))
        .collect()
}

/// Standalone entry point for `nus check <script>` and `nus lsp` to run static typed-error exhaustiveness and propagation diagnostics directly on a Nushell script.
pub fn check_script_errors(
    source: &str,
    file: Option<&Path>,
    nu_lib_dirs: &[PathBuf],
    catalog: &EffectCatalog,
) -> Vec<PlanDiagnostic> {
    check_script_errors_with_header(source, source, file, nu_lib_dirs, catalog)
}

/// Like [`check_script_errors`], reading `#NUSAGE` header declarations from `header_source` while parsing Nushell AST from `parse_source` (used when line 0 was replaced with a type prelude).
pub fn check_script_errors_with_header(
    parse_source: &str,
    header_source: &str,
    file: Option<&Path>,
    nu_lib_dirs: &[PathBuf],
    catalog: &EffectCatalog,
) -> Vec<PlanDiagnostic> {
    let engine = build_engine(file, nu_lib_dirs);
    let program = parse_program(&engine, parse_source, file);
    check_program_errors_with_header(&program, header_source, catalog, file)
}

#[derive(Default, Clone)]
struct Scope {
    results: BTreeMap<VarId, ResultVar>,
    err_payloads: BTreeMap<VarId, ErrPayloadVar>,
}

impl Scope {
    fn mark_consumed(&mut self, vid: VarId) -> Option<ResultInfo> {
        let binding = self.results.get_mut(&vid)?;
        binding.consumed = true;
        Some(binding.info.clone())
    }
}

impl ErrorChecker<'_> {
    fn infer_block_return(
        &self,
        block: &Block,
        scope: &mut Scope,
        _diags: &mut Vec<PlanDiagnostic>,
        skip_preamble: bool,
    ) -> Option<ResultInfo> {
        let preamble_end = self.prog.base_offset + self.prog.preamble_len;
        let pipelines: Vec<_> = block
            .pipelines
            .iter()
            .filter(|p| {
                !skip_preamble
                    || p.elements.first().is_none_or(|e| {
                        e.expr.span.start >= preamble_end
                            && (!self.has_synthetic_prelude || self.prog.line_of(e.expr.span) > 1)
                    })
            })
            .collect();
        let mut last = None;
        for (idx, pipeline) in pipelines.iter().enumerate() {
            let is_last = idx + 1 == pipelines.len();
            let mut piped: Option<ResultInfo> = None;
            for elem in &pipeline.elements {
                piped = self.eval_expr_pure(&elem.expr, scope, piped);
            }
            if is_last {
                last = piped;
            }
        }
        last
    }

    fn eval_expr_pure(
        &self,
        expr: &Expression,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
    ) -> Option<ResultInfo> {
        match &expr.expr {
            Expr::Call(call) => {
                let name = self
                    .prog
                    .working_set
                    .get_decl(call.decl_id)
                    .name()
                    .to_string();
                if matches!(name.as_str(), "let" | "mut") {
                    let lhs_vid = call.positional_iter().next().and_then(extract_var_decl);
                    let rhs_res = call
                        .positional_iter()
                        .nth(1)
                        .and_then(|rhs| self.eval_expr_pure(rhs, scope, None));
                    if let (Some(vid), Some(info)) = (lhs_vid, rhs_res) {
                        scope.results.insert(
                            vid,
                            ResultVar {
                                info,
                                consumed: false,
                            },
                        );
                    }
                    return None;
                }
                if name == "return" {
                    return call
                        .positional_iter()
                        .next()
                        .and_then(|arg| self.eval_expr_pure(arg, scope, None));
                }
                self.resolve_call_result(expr, call)
            }
            Expr::ExternalCall(head, args) => self.resolve_external_result(expr, head, args),
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    piped
                } else {
                    scope.results.get(vid).map(|r| r.info.clone())
                }
            }
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.clone();
                self.infer_block_return(&block, &mut inner, &mut Vec::new(), false)
            }
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => {
                self.eval_expr_pure(&fcp.head, scope, piped)
            }
            Expr::Keyword(kw) => self.eval_expr_pure(&kw.expr, scope, piped),
            Expr::AttributeBlock(ab) => self.eval_expr_pure(&ab.item, scope, piped),
            Expr::Record(items) => self.infer_err_record_literal(items, scope),
            _ => None,
        }
    }

    fn check_block(
        &mut self,
        block: &Block,
        scope: &mut Scope,
        skip_preamble: bool,
        enforce_propagation: bool,
    ) -> Option<ResultInfo> {
        let preamble_end = self.prog.base_offset + self.prog.preamble_len;
        let pipelines: Vec<_> = block
            .pipelines
            .iter()
            .filter(|p| {
                !skip_preamble
                    || p.elements.first().is_none_or(|e| {
                        e.expr.span.start >= preamble_end
                            && (!self.has_synthetic_prelude || self.prog.line_of(e.expr.span) > 1)
                    })
            })
            .collect();

        let mut tail_result = None;
        for (idx, pipeline) in pipelines.iter().enumerate() {
            let is_tail = idx + 1 == pipelines.len();
            let mut piped: Option<ResultInfo> = None;
            let num_elems = pipeline.elements.len();
            for (ei, elem) in pipeline.elements.iter().enumerate() {
                let next_is_stage = ei + 1 < num_elems;
                let expr = &elem.expr;
                let out = self.check_expr(expr, scope, piped.take(), enforce_propagation);
                if next_is_stage {
                    piped = out;
                } else if is_tail {
                    tail_result = out;
                } else if let Some(rv) = out {
                    // Non-tail statement produced a Result and neither bound nor matched it.
                    let tags = format_tags(&rv.tags);
                    self.diagnostics.push(PlanDiagnostic {
                        level: "error".into(),
                        code: "unhandled_expected_error".into(),
                        message: format!(
                            "discarded Result from `{}`: declared error variants [{tags}] are neither handled nor propagated",
                            rv.command
                        ),
                        line: rv.line,
                    });
                }
            }
            // If an intermediate stage produced a Result that wasn't consumed by a subsequent
            // stage (piped into an arbitrary command rather than `match`), flag it if unhandled.
            if let Some(rv) = piped {
                let tags = format_tags(&rv.tags);
                self.diagnostics.push(PlanDiagnostic {
                    level: "error".into(),
                    code: "unhandled_expected_error".into(),
                    message: format!(
                        "unhandled Result from `{}` passed through pipeline without matching declared error variants [{tags}]",
                        rv.command
                    ),
                    line: rv.line,
                });
            }
        }
        tail_result
    }

    fn check_expr(
        &mut self,
        expr: &Expression,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        enforce_propagation: bool,
    ) -> Option<ResultInfo> {
        match &expr.expr {
            Expr::AttributeBlock(ab) => {
                self.check_expr(&ab.item, scope, piped, enforce_propagation)
            }
            Expr::Keyword(kw) => self.check_expr(&kw.expr, scope, piped, enforce_propagation),
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.clone();
                let res = self.check_block(&block, &mut inner, false, enforce_propagation);
                // Propagate consumption of outer variables back to outer scope.
                for (vid, rv) in &inner.results {
                    if rv.consumed
                        && let Some(outer) = scope.results.get_mut(vid)
                    {
                        outer.consumed = true;
                    }
                }
                // Report any bindings introduced inside the block that went unconsumed.
                for (vid, rv) in &inner.results {
                    if !scope.results.contains_key(vid) && !rv.consumed {
                        self.push_unconsumed(rv);
                    }
                }
                res
            }
            Expr::Closure(bid) | Expr::RowCondition(bid) => {
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.clone();
                let _ = self.check_block(&block, &mut inner, false, false);
                for (vid, rv) in &inner.results {
                    if !scope.results.contains_key(vid) && !rv.consumed {
                        self.push_unconsumed(rv);
                    }
                }
                None
            }
            Expr::UnaryNot(inner) | Expr::Collect(_, inner) => {
                self.check_expr(inner, scope, None, enforce_propagation);
                None
            }
            Expr::BinaryOp(lhs, _op, rhs) => {
                self.check_expr(lhs, scope, None, enforce_propagation);
                self.check_expr(rhs, scope, None, enforce_propagation);
                None
            }
            Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
                for p in parts {
                    self.check_expr(p, scope, None, enforce_propagation);
                }
                None
            }
            Expr::List(items) => {
                for item in items {
                    self.check_expr(item.expr(), scope, None, enforce_propagation);
                }
                None
            }
            Expr::Record(items) => {
                let inferred = self.infer_err_record_literal(items, scope);
                for item in items {
                    match item {
                        RecordItem::Pair(k, v) => {
                            self.check_expr(k, scope, None, enforce_propagation);
                            self.check_expr(v, scope, None, enforce_propagation);
                        }
                        RecordItem::Spread(_, e) => {
                            self.check_expr(e, scope, None, enforce_propagation);
                        }
                    }
                }
                inferred
            }
            Expr::Table(tbl) => {
                for col in tbl.columns.iter() {
                    self.check_expr(col, scope, None, enforce_propagation);
                }
                for row in tbl.rows.iter() {
                    for cell in row.iter() {
                        self.check_expr(cell, scope, None, enforce_propagation);
                    }
                }
                None
            }
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    piped
                } else {
                    scope.mark_consumed(*vid)
                }
            }
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.check_expr(&fcp.head, scope, piped, enforce_propagation);
                }
                // Accessing `$r._tag`, `$r.value`, or `$r.error` does not silently discard `$r`
                // only when checked exhaustively (handled in `match`/`if`); walk head for nested calls.
                if !matches!(fcp.head.expr, Expr::Var(_)) {
                    self.check_expr(&fcp.head, scope, None, enforce_propagation);
                }
                None
            }
            Expr::ExternalCall(head, args) => {
                self.check_expr(head, scope, None, enforce_propagation);
                for arg in args {
                    match arg {
                        ExternalArgument::Regular(e) | ExternalArgument::Spread(e) => {
                            self.check_expr(e, scope, None, enforce_propagation);
                        }
                    }
                }
                self.resolve_external_result(expr, head, args)
            }
            Expr::Call(call) => self.check_call(expr, call, scope, piped, enforce_propagation),
            _ => None,
        }
    }

    fn check_call(
        &mut self,
        expr: &Expression,
        call: &Call,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        enforce_propagation: bool,
    ) -> Option<ResultInfo> {
        let decl = self.prog.working_set.get_decl(call.decl_id);
        let name = decl.name().to_string();
        let line = self.prog.line_of(expr.span);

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
            return None;
        }

        match name.as_str() {
            "let" | "mut" => {
                let lhs_vid = call.positional_iter().next().and_then(extract_var_decl);
                let rhs = call.positional_iter().nth(1);
                let rhs_res =
                    rhs.and_then(|e| self.check_expr(e, scope, None, enforce_propagation));
                if let (Some(vid), Some(info)) = (lhs_vid, rhs_res) {
                    scope.results.insert(
                        vid,
                        ResultVar {
                            info,
                            consumed: false,
                        },
                    );
                }
                return None;
            }
            "return" => {
                let ret = call
                    .positional_iter()
                    .next()
                    .and_then(|arg| self.check_expr(arg, scope, None, enforce_propagation));
                if enforce_propagation && let Some(rv) = ret {
                    self.check_propagated(&rv);
                }
                return None;
            }
            "match" => {
                let scrut_expr = call.positional_iter().next();
                let arms_expr = call.positional_iter().nth(1);
                let scrutinee = scrut_expr
                    .and_then(|s| self.resolve_scrutinee(s, scope, piped, enforce_propagation));
                if let Some(arms) = arms_expr {
                    if let (Some(scrut), Expr::MatchBlock(arm_list)) = (scrutinee, &arms.expr) {
                        return self.check_match_arms(
                            &scrut,
                            arm_list,
                            line,
                            scope,
                            enforce_propagation,
                        );
                    }
                    // Normal non-Result match: still walk all arms for nested Results.
                    if let Expr::MatchBlock(arm_list) = &arms.expr {
                        let mut merged_ret: Option<ResultInfo> = None;
                        for (pat, body) in arm_list {
                            if let Some(g) = &pat.guard {
                                self.check_expr(g, scope, None, enforce_propagation);
                            }
                            let arm_ret = self.check_expr(body, scope, None, enforce_propagation);
                            merged_ret = merge_result_info(merged_ret, arm_ret);
                        }
                        return merged_ret;
                    }
                }
                return None;
            }
            "if" => {
                let cond = call.positional_iter().next();
                let then_e = call.positional_iter().nth(1);
                let else_e = call.positional_iter().nth(2);

                let checked_var = cond.and_then(|c| self.find_tag_checked_var(c, scope));
                if let Some(c) = cond {
                    self.check_expr(c, scope, None, enforce_propagation);
                }
                if let Some(vid) = checked_var {
                    if else_e.is_some() {
                        scope.mark_consumed(vid);
                    } else if let Some(rv) = scope.mark_consumed(vid) {
                        let tags = format_tags(&rv.tags);
                        self.diagnostics.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "non_exhaustive_result_match".into(),
                            message: format!(
                                "non-exhaustive `if` on Result from `{}`: missing `else` branch for declared error variants [{tags}]",
                                rv.command
                            ),
                            line,
                        });
                    }
                }
                let then_ret =
                    then_e.and_then(|e| self.check_expr(e, scope, None, enforce_propagation));
                let else_ret =
                    else_e.and_then(|e| self.check_expr(e, scope, None, enforce_propagation));
                return merge_result_info(then_ret, else_ret);
            }
            "try" => {
                let body = call.positional_iter().next();
                let catch_e = call.positional_iter().nth(1);
                let body_ret =
                    body.and_then(|e| self.check_expr(e, scope, None, enforce_propagation));
                let catch_ret =
                    catch_e.and_then(|e| self.check_expr(e, scope, None, enforce_propagation));
                return merge_result_info(body_ret, catch_ret);
            }
            "for" => {
                if let Some(iter_e) = call.positional_iter().nth(1) {
                    self.check_expr(iter_e, scope, None, enforce_propagation);
                }
                if let Some(body) = call.positional_iter().nth(2) {
                    self.check_expr(body, scope, None, enforce_propagation);
                }
                return None;
            }
            "while" => {
                if let Some(cond) = call.positional_iter().next() {
                    self.check_expr(cond, scope, None, enforce_propagation);
                }
                if let Some(body) = call.positional_iter().nth(1) {
                    self.check_expr(body, scope, None, enforce_propagation);
                }
                return None;
            }
            "loop" => {
                if let Some(body) = call.positional_iter().next() {
                    self.check_expr(body, scope, None, enforce_propagation);
                }
                return None;
            }
            _ => {}
        }

        // Walk all call arguments.
        for arg in &call.arguments {
            match arg {
                Argument::Positional(e) | Argument::Unknown(e) | Argument::Spread(e) => {
                    self.check_expr(e, scope, None, enforce_propagation);
                }
                Argument::Named((_, _, Some(e))) => {
                    self.check_expr(e, scope, None, enforce_propagation);
                }
                Argument::Named((_, _, None)) => {}
            }
        }

        // Passing a Result via pipeline into another command (not `match`) leaves it unhandled
        // unless the consumer is a local helper or known combinator; warn on unhandled piped Result.
        if let Some(rv) = piped {
            let tags = format_tags(&rv.tags);
            self.diagnostics.push(PlanDiagnostic {
                level: "error".into(),
                code: "unhandled_expected_error".into(),
                message: format!(
                    "Result from `{}` piped into `{name}` without handling declared error variants [{tags}]",
                    rv.command
                ),
                line,
            });
        }

        self.resolve_call_result(expr, call)
    }

    fn resolve_scrutinee(
        &mut self,
        expr: &Expression,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        enforce_propagation: bool,
    ) -> Option<Scrutinee> {
        match &expr.expr {
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    return piped.map(Scrutinee::Result);
                }
                if let Some(info) = scope.mark_consumed(*vid) {
                    return Some(Scrutinee::Result(info));
                }
                if let Some(ep) = scope.err_payloads.get(vid).cloned() {
                    return Some(Scrutinee::ErrRecord(ep));
                }
                None
            }
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.resolve_scrutinee(&fcp.head, scope, piped, enforce_propagation);
                }
                let tail_names: Vec<&str> = fcp
                    .tail
                    .iter()
                    .filter_map(|m| match m {
                        nu_protocol::ast::PathMember::String { val, .. } => Some(val.as_str()),
                        _ => None,
                    })
                    .collect();
                if let Expr::Var(vid) = &fcp.head.expr {
                    if let Some(ep) = scope.err_payloads.get(vid).cloned()
                        && tail_names == ["_tag"]
                    {
                        return Some(Scrutinee::ErrTag(ep));
                    }
                    if let Some(rv) = scope.results.get(vid).map(|r| r.info.clone()) {
                        if tail_names == ["error"] {
                            scope.mark_consumed(*vid);
                            return Some(Scrutinee::ErrRecord(ErrPayloadVar {
                                command: rv.command,
                                tags: rv.tags,
                            }));
                        }
                        if tail_names == ["error", "_tag"] {
                            scope.mark_consumed(*vid);
                            return Some(Scrutinee::ErrTag(ErrPayloadVar {
                                command: rv.command,
                                tags: rv.tags,
                            }));
                        }
                    }
                }
                self.check_expr(expr, scope, None, enforce_propagation);
                None
            }
            _ => self
                .check_expr(expr, scope, piped, enforce_propagation)
                .map(Scrutinee::Result),
        }
    }

    fn check_match_arms(
        &mut self,
        scrutinee: &Scrutinee,
        arms: &[(MatchPattern, Expression)],
        match_line: usize,
        scope: &mut Scope,
        enforce_propagation: bool,
    ) -> Option<ResultInfo> {
        let mut has_wildcard = false;
        let mut covers_ok = false;
        let mut covers_all_err = false;
        let mut covered_tags: BTreeSet<String> = BTreeSet::new();
        let mut unknown_tags: Vec<(String, usize)> = Vec::new();
        let mut returned_result: Option<ResultInfo> = None;

        let (cmd_name, declared_tags) = match scrutinee {
            Scrutinee::Result(info) => (&info.command, &info.tags),
            Scrutinee::ErrRecord(ep) | Scrutinee::ErrTag(ep) => (&ep.command, &ep.tags),
        };

        for (pat, body) in arms {
            let arm_line = self.prog.line_of(pat.span);
            let mut arm_scope = scope.clone();

            if let Some(g) = &pat.guard {
                self.check_expr(g, &mut arm_scope, None, enforce_propagation);
            }

            // Guarded arms are NOT unconditional and never prove exhaustiveness.
            let unconditional = pat.guard.is_none();

            match scrutinee {
                Scrutinee::Result(info) => {
                    let mut analysis = ResultPatAnalysis::default();
                    analyze_result_pattern(&pat.pattern, &mut analysis);

                    if unconditional {
                        if analysis.wildcard {
                            has_wildcard = true;
                        }
                        if analysis.ok {
                            covers_ok = true;
                        }
                        if analysis.all_err {
                            covers_all_err = true;
                        }
                        for tag in &analysis.err_tags {
                            if declared_tags.contains(tag) {
                                covered_tags.insert(tag.clone());
                            } else {
                                unknown_tags.push((tag.clone(), arm_line));
                            }
                        }
                    }
                    // Bind inner `$e` error payload variable for nested `match $e { ... }`.
                    if let Some(err_var) = analysis.err_binding {
                        let bound_tags = if analysis.err_tags.is_empty() {
                            info.tags.clone()
                        } else {
                            analysis.err_tags.clone()
                        };
                        arm_scope.err_payloads.insert(
                            err_var,
                            ErrPayloadVar {
                                command: info.command.clone(),
                                tags: bound_tags,
                            },
                        );
                    }
                }
                Scrutinee::ErrRecord(_) => {
                    let mut analysis = ErrRecordPatAnalysis::default();
                    analyze_err_record_pattern(&pat.pattern, &mut analysis);
                    if unconditional {
                        if analysis.wildcard {
                            has_wildcard = true;
                        }
                        for tag in &analysis.tags {
                            if declared_tags.contains(tag) {
                                covered_tags.insert(tag.clone());
                            } else {
                                unknown_tags.push((tag.clone(), arm_line));
                            }
                        }
                    }
                }
                Scrutinee::ErrTag(_) => {
                    let mut analysis = TagStringPatAnalysis::default();
                    analyze_tag_string_pattern(&pat.pattern, &mut analysis);
                    if unconditional {
                        if analysis.wildcard {
                            has_wildcard = true;
                        }
                        for tag in &analysis.tags {
                            if declared_tags.contains(tag) {
                                covered_tags.insert(tag.clone());
                            } else {
                                unknown_tags.push((tag.clone(), arm_line));
                            }
                        }
                    }
                }
            }

            let arm_ret = self.check_expr(body, &mut arm_scope, None, enforce_propagation);
            returned_result = merge_result_info(returned_result, arm_ret);

            for (vid, rv) in &arm_scope.results {
                if rv.consumed
                    && let Some(outer) = scope.results.get_mut(vid)
                {
                    outer.consumed = true;
                }
                if !scope.results.contains_key(vid) && !rv.consumed {
                    self.push_unconsumed(rv);
                }
            }
        }

        for (tag, line) in unknown_tags {
            let known = format_tags(declared_tags);
            self.diagnostics.push(PlanDiagnostic {
                level: "warn".into(),
                code: "unknown_error_variant".into(),
                message: format!(
                    "match arm references undeclared error variant `{tag}` for `{cmd_name}` (declared: [{known}])"
                ),
                line,
            });
        }

        if !has_wildcard {
            match scrutinee {
                Scrutinee::Result(_) => {
                    let mut missing_parts = Vec::new();
                    if !covers_ok {
                        missing_parts.push("Ok".to_string());
                    }
                    if !covers_all_err {
                        let missing_err: Vec<&str> = declared_tags
                            .iter()
                            .filter(|t| !covered_tags.contains(*t))
                            .map(String::as_str)
                            .collect();
                        if !missing_err.is_empty() {
                            missing_parts
                                .push(format!("error variants [{}]", missing_err.join(", ")));
                        }
                    }
                    if !missing_parts.is_empty() {
                        self.diagnostics.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "non_exhaustive_result_match".into(),
                            message: format!(
                                "non-exhaustive match on Result from `{cmd_name}`: missing {} (Nushell silently returns nothing with exit code 0 when no arm matches)",
                                missing_parts.join(" and ")
                            ),
                            line: match_line,
                        });
                    }
                }
                Scrutinee::ErrRecord(_) | Scrutinee::ErrTag(_) => {
                    let missing_err: Vec<&str> = declared_tags
                        .iter()
                        .filter(|t| !covered_tags.contains(*t))
                        .map(String::as_str)
                        .collect();
                    if !missing_err.is_empty() {
                        self.diagnostics.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "non_exhaustive_result_match".into(),
                            message: format!(
                                "non-exhaustive match on error from `{cmd_name}`: missing error variants [{}] (Nushell silently returns nothing with exit code 0 when no arm matches)",
                                missing_err.join(", ")
                            ),
                            line: match_line,
                        });
                    }
                }
            }
        }

        returned_result
    }

    fn resolve_call_result(&self, expr: &Expression, call: &Call) -> Option<ResultInfo> {
        let decl = self.prog.working_set.get_decl(call.decl_id);
        let name = decl.name().to_string();
        let line = self.prog.line_of(expr.span);

        // 1. Local helper `def` inferred to return a `Result`.
        if let Some(info) = self.local_fn_returns.get(&call.decl_id) {
            return Some(ResultInfo {
                command: info.command.clone(),
                tags: info.tags.clone(),
                line,
            });
        }

        // 2. `@usage 'nusage-error "<Tag>" ...'` attributes on imported generated wrappers/shims.
        let mut tags = BTreeSet::new();
        for (attr_name, val) in decl.attributes() {
            if attr_name != "usage" {
                continue;
            }
            extract_usage_error_tags(&val, &mut tags);
        }
        if !tags.is_empty() {
            return Some(ResultInfo {
                command: name,
                tags,
                line,
            });
        }

        // 3. Fallback to `EffectCatalog` `.usage.kdl` / shadow error declarations for wrapper calls.
        let words: Vec<&str> = name.split_whitespace().collect();
        if let Some((&bin, subwords)) = words.split_first() {
            let mut arg_strings: Vec<String> = subwords.iter().map(|s| (*s).to_string()).collect();
            for arg in &call.arguments {
                if let Argument::Positional(e) | Argument::Unknown(e) = arg {
                    arg_strings
                        .push(static_literal_string(e).unwrap_or_else(|| "<unknown>".into()));
                }
            }
            match self.catalog.lookup_errors(bin, &arg_strings) {
                Some(cat_tags) => {
                    if !cat_tags.is_empty() {
                        return Some(ResultInfo {
                            command: name,
                            tags: cat_tags.into_iter().collect(),
                            line,
                        });
                    }
                    return None;
                }
                None => {
                    if let Some((cmd_label, script_tags)) =
                        self.resolve_sibling_script_errors(bin, &arg_strings)
                    {
                        return Some(ResultInfo {
                            command: cmd_label,
                            tags: script_tags,
                            line,
                        });
                    }
                }
            }
        }

        None
    }

    fn resolve_external_result(
        &self,
        expr: &Expression,
        head: &Expression,
        args: &[ExternalArgument],
    ) -> Option<ResultInfo> {
        // Explicit `^bin` bypasses typed wrappers and returns raw process text/exit status.
        if self.prog.has_caret_prefix(head.span) {
            return None;
        }
        let bin = static_literal_string(head)?;
        let arg_strings: Vec<String> = args
            .iter()
            .map(|a| match a {
                ExternalArgument::Regular(e) => {
                    static_literal_string(e).unwrap_or_else(|| "<unknown>".into())
                }
                ExternalArgument::Spread(_) => super::catalog::UNKNOWN_SPREAD_ARG.into(),
            })
            .collect();
        let line = self.prog.line_of(expr.span);
        if let Some(cat_tags) = self.catalog.lookup_errors(&bin, &arg_strings) {
            if cat_tags.is_empty() {
                return None;
            }
            let sub_label: Vec<&str> = arg_strings
                .iter()
                .take_while(|a| {
                    !a.starts_with('-')
                        && !a.starts_with('$')
                        && *a != "<unknown>"
                        && *a != super::catalog::UNKNOWN_SPREAD_ARG
                })
                .take(3)
                .map(String::as_str)
                .collect();
            let command = if sub_label.is_empty() {
                bin
            } else {
                format!("{bin} {}", sub_label.join(" "))
            };
            return Some(ResultInfo {
                command,
                tags: cat_tags.into_iter().collect(),
                line,
            });
        }
        let (command, tags) = self.resolve_sibling_script_errors(&bin, &arg_strings)?;
        Some(ResultInfo {
            command,
            tags,
            line,
        })
    }

    /// Resolve declared `#NUSAGE nusage-error` tags from a sibling `#!/usr/bin/env nus` script called as `./callee.nu`, `../callee.nu`, `nus callee.nu`, `nu callee.nu`, or a `mod.nu` tree.
    fn resolve_sibling_script_errors(
        &self,
        bin: &str,
        arg_strings: &[String],
    ) -> Option<(String, BTreeSet<String>)> {
        let base_dir = self.prog.file.as_deref().and_then(Path::parent)?;
        let (script_word, rest_args, label_prefix) = if matches!(bin, "nus" | "nu")
            && let Some(first) = arg_strings.first()
            && !first.starts_with('-')
            && first.ends_with(".nu")
        {
            (first.as_str(), &arg_strings[1..], format!("{bin} {first}"))
        } else if bin.starts_with("./")
            || bin.starts_with("../")
            || bin.starts_with('/')
            || bin.starts_with("~/")
            || (bin.ends_with(".nu") && bin.contains('/'))
        {
            (bin, arg_strings, bin.to_string())
        } else {
            return None;
        };

        let resolved = if let Some(rest) = script_word.strip_prefix("~/") {
            PathBuf::from(std::env::var_os("HOME")?).join(rest)
        } else if Path::new(script_word).is_absolute() {
            PathBuf::from(script_word)
        } else {
            base_dir.join(script_word)
        };
        if !resolved.is_file() {
            return None;
        }

        // Collect files along the command path: for a `mod.nu` tree, descend into subcommand files.
        let mut chain: Vec<PathBuf> = vec![resolved.clone()];
        let mut label_parts: Vec<String> = vec![label_prefix];
        if resolved.file_name().and_then(|n| n.to_str()) == Some("mod.nu")
            && let Some(mut dir) = resolved.parent().map(Path::to_path_buf)
        {
            for word in rest_args {
                if word.starts_with('-')
                    || word.starts_with('$')
                    || word == "<unknown>"
                    || word == super::catalog::UNKNOWN_SPREAD_ARG
                {
                    break;
                }
                let leaf = dir.join(format!("{word}.nu"));
                let sub_mod = dir.join(word).join("mod.nu");
                if leaf.is_file() {
                    chain.push(leaf);
                    label_parts.push(word.clone());
                    break;
                } else if sub_mod.is_file() {
                    dir = dir.join(word);
                    chain.push(sub_mod);
                    label_parts.push(word.clone());
                } else {
                    break;
                }
            }
        }

        let mut tags = BTreeSet::new();
        for file in &chain {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let is_nus = text.lines().next().is_some_and(|first| {
                first.starts_with("#!") && (first.contains("nus") || first.contains("nusage"))
            });
            let sidecar = file
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| file.with_file_name(format!(".{n}.usage.kdl")))
                .filter(|p| p.is_file());
            if !is_nus && sidecar.is_none() {
                continue;
            }
            if let Ok(specs) = parse_script_header_errors(&text, file) {
                for spec in specs {
                    if spec.hide {
                        tags.remove(&spec.tag);
                    } else {
                        tags.insert(spec.tag);
                    }
                }
            }
            if let Some(sidecar_path) = sidecar
                && let Ok(kdl) = std::fs::read_to_string(&sidecar_path)
                && let Ok(parsed) = nusage_spec::errors::parse_catalog_kdl(&kdl, &sidecar_path)
            {
                for specs in parsed.values() {
                    for spec in specs {
                        if spec.hide {
                            tags.remove(&spec.tag);
                        } else {
                            tags.insert(spec.tag.clone());
                        }
                    }
                }
            }
        }

        if tags.is_empty() {
            return None;
        }
        Some((label_parts.join(" "), tags))
    }

    /// Detect `{ _tag: "Err", error: $e }` or `{ _tag: "Err", error: { _tag: "Tag", ... } }` returned from a match arm or script tail so propagation is checked against `#USAGE nusage-error`.
    fn infer_err_record_literal(&self, items: &[RecordItem], scope: &Scope) -> Option<ResultInfo> {
        let mut is_err_tag = false;
        let mut err_val: Option<&Expression> = None;
        for item in items {
            if let RecordItem::Pair(k, v) = item {
                match static_literal_string(k).as_deref() {
                    Some("_tag") => {
                        if static_literal_string(v).as_deref() == Some("Err") {
                            is_err_tag = true;
                        }
                    }
                    Some("error") => {
                        err_val = Some(v);
                    }
                    _ => {}
                }
            }
        }
        if !is_err_tag {
            return None;
        }
        let ev = err_val?;
        let line = self.prog.line_of(ev.span);
        match &ev.expr {
            Expr::Var(vid) => {
                let ep = scope.err_payloads.get(vid)?;
                Some(ResultInfo {
                    command: ep.command.clone(),
                    tags: ep.tags.clone(),
                    line,
                })
            }
            Expr::Record(inner) => {
                for item in inner {
                    if let RecordItem::Pair(k, v) = item
                        && static_literal_string(k).as_deref() == Some("_tag")
                        && let Some(tag) = static_literal_string(v)
                    {
                        return Some(ResultInfo {
                            command: "Err literal".into(),
                            tags: BTreeSet::from([tag]),
                            line,
                        });
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn find_tag_checked_var(&self, expr: &Expression, scope: &Scope) -> Option<VarId> {
        match &expr.expr {
            Expr::BinaryOp(lhs, _, rhs) => self
                .find_tag_checked_var(lhs, scope)
                .or_else(|| self.find_tag_checked_var(rhs, scope)),
            Expr::FullCellPath(fcp) => {
                if let Expr::Var(vid) = &fcp.head.expr
                    && scope.results.contains_key(vid)
                    && fcp.tail.first().is_some_and(|m| {
                        matches!(m, nu_protocol::ast::PathMember::String { val, .. } if val == "_tag")
                    })
                {
                    return Some(*vid);
                }
                None
            }
            Expr::UnaryNot(inner) => self.find_tag_checked_var(inner, scope),
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let blk = self.prog.working_set.get_block(*bid);
                for p in &blk.pipelines {
                    for e in &p.elements {
                        if let Some(v) = self.find_tag_checked_var(&e.expr, scope) {
                            return Some(v);
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn check_propagated(&mut self, rv: &ResultInfo) {
        let missing: Vec<&str> = rv
            .tags
            .iter()
            .filter(|t| !self.script_errors.contains(*t))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            self.diagnostics.push(PlanDiagnostic {
                level: "error".into(),
                code: "undeclared_propagated_error".into(),
                message: format!(
                    "Result from `{}` escapes without declaring error variants [{}] in `#NUSAGE nusage-error`",
                    rv.command,
                    missing.join(", ")
                ),
                line: rv.line,
            });
        }
    }

    fn report_unconsumed(&mut self, scope: &Scope) {
        for rv in scope.results.values() {
            if !rv.consumed {
                self.push_unconsumed(rv);
            }
        }
    }

    fn push_unconsumed(&mut self, rv: &ResultVar) {
        let tags = format_tags(&rv.info.tags);
        self.diagnostics.push(PlanDiagnostic {
            level: "error".into(),
            code: "unhandled_expected_error".into(),
            message: format!(
                "Result from `{}` is never handled or propagated: declared error variants [{tags}] are unchecked",
                rv.info.command
            ),
            line: rv.info.line,
        });
    }
}

#[derive(Default)]
struct ResultPatAnalysis {
    wildcard: bool,
    ok: bool,
    all_err: bool,
    err_tags: BTreeSet<String>,
    err_binding: Option<VarId>,
}

fn analyze_result_pattern(pat: &Pattern, out: &mut ResultPatAnalysis) {
    match pat {
        Pattern::IgnoreValue | Pattern::Variable(_) => {
            out.wildcard = true;
        }
        Pattern::Or(subpats) => {
            for sub in subpats {
                if sub.guard.is_none() {
                    analyze_result_pattern(&sub.pattern, out);
                }
            }
        }
        Pattern::Record(fields) => {
            let tag_pat = fields.iter().find(|(k, _)| k == "_tag").map(|(_, p)| p);
            let err_pat = fields.iter().find(|(k, _)| k == "error").map(|(_, p)| p);
            let Some(tag_pat) = tag_pat else {
                return;
            };
            let mut tags = TagStringPatAnalysis::default();
            analyze_tag_string_pattern(&tag_pat.pattern, &mut tags);
            if tags.wildcard {
                out.wildcard = true;
                return;
            }
            if tags.tags.contains("Ok") {
                out.ok = true;
            }
            if tags.tags.contains("Err") {
                match err_pat {
                    None => out.all_err = true,
                    Some(ep) => match &ep.pattern {
                        Pattern::IgnoreValue => out.all_err = true,
                        Pattern::Variable(vid) => {
                            out.all_err = true;
                            out.err_binding = Some(*vid);
                        }
                        Pattern::Record(_) | Pattern::Or(_) => {
                            let mut inner = ErrRecordPatAnalysis::default();
                            analyze_err_record_pattern(&ep.pattern, &mut inner);
                            if inner.wildcard {
                                out.all_err = true;
                            }
                            out.err_tags.extend(inner.tags);
                        }
                        _ => {}
                    },
                }
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct ErrRecordPatAnalysis {
    wildcard: bool,
    tags: BTreeSet<String>,
}

fn analyze_err_record_pattern(pat: &Pattern, out: &mut ErrRecordPatAnalysis) {
    match pat {
        Pattern::IgnoreValue | Pattern::Variable(_) => {
            out.wildcard = true;
        }
        Pattern::Or(subpats) => {
            for sub in subpats {
                if sub.guard.is_none() {
                    analyze_err_record_pattern(&sub.pattern, out);
                }
            }
        }
        Pattern::Record(fields) => match fields.iter().find(|(k, _)| k == "_tag").map(|(_, p)| p) {
            None => out.wildcard = true,
            Some(tp) => {
                let mut inner = TagStringPatAnalysis::default();
                analyze_tag_string_pattern(&tp.pattern, &mut inner);
                if inner.wildcard {
                    out.wildcard = true;
                }
                out.tags.extend(inner.tags);
            }
        },
        _ => {}
    }
}

#[derive(Default)]
struct TagStringPatAnalysis {
    wildcard: bool,
    tags: BTreeSet<String>,
}

fn analyze_tag_string_pattern(pat: &Pattern, out: &mut TagStringPatAnalysis) {
    match pat {
        Pattern::IgnoreValue | Pattern::Variable(_) => {
            out.wildcard = true;
        }
        Pattern::Value(Value::String { val, .. }) => {
            out.tags.insert(val.clone());
        }
        Pattern::Expression(expr) => {
            if let Some(s) = static_literal_string(expr) {
                out.tags.insert(s);
            }
        }
        Pattern::Or(subpats) => {
            for sub in subpats {
                if sub.guard.is_none() {
                    analyze_tag_string_pattern(&sub.pattern, out);
                }
            }
        }
        _ => {}
    }
}

fn extract_var_decl(expr: &Expression) -> Option<VarId> {
    match &expr.expr {
        Expr::VarDecl(vid) | Expr::Var(vid) => Some(*vid),
        _ => None,
    }
}

fn extract_usage_error_tags(val: &Value, tags: &mut BTreeSet<String>) {
    match val {
        Value::String { val: s, .. } => {
            if let Some(tag) = parse_attr_tag(s) {
                tags.insert(tag);
            }
        }
        Value::List { vals, .. } => {
            for item in vals {
                extract_usage_error_tags(item, tags);
            }
        }
        _ => {}
    }
}

fn merge_result_info(a: Option<ResultInfo>, b: Option<ResultInfo>) -> Option<ResultInfo> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(mut x), Some(y)) => {
            x.tags.extend(y.tags);
            Some(x)
        }
    }
}

fn format_tags(tags: &BTreeSet<String>) -> String {
    tags.iter().cloned().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_with_tool() -> EffectCatalog {
        let mut cat = EffectCatalog::with_defaults();
        cat.insert_errors(&["tool", "check"], &["ValidationFailed", "NotFound"]);
        cat
    }

    #[test]
    fn catches_nu_0117_ok_only_match_hazard() {
        let src = r#"
let r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
}
"#;
        let diags = check_script_errors(src, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].level, "error");
        assert_eq!(diags[0].code, "non_exhaustive_result_match");
        assert!(diags[0].message.contains("ValidationFailed"), "{diags:?}");
        assert!(diags[0].message.contains("NotFound"), "{diags:?}");
    }

    #[test]
    fn catches_partial_error_match_and_nested_non_exhaustive_match() {
        let partial = r#"
match (tool check) {
    { _tag: "Ok", value: $v } => $v
    { _tag: "Err", error: { _tag: "ValidationFailed", data: $d } } => $d
}
"#;
        let diags = check_script_errors(partial, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "non_exhaustive_result_match");
        assert!(diags[0].message.contains("NotFound"), "{diags:?}");
        assert!(!diags[0].message.contains("ValidationFailed"), "{diags:?}");

        let nested = r#"
let r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
    { _tag: "Err", error: $e } => {
        match $e._tag {
            "ValidationFailed" => "bad"
        }
    }
}
"#;
        let diags = check_script_errors(nested, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "non_exhaustive_result_match");
        assert!(diags[0].message.contains("NotFound"), "{diags:?}");
    }

    #[test]
    fn accepts_exhaustive_match_and_wildcard_and_declared_propagation() {
        let exhaustive = r#"
let r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
    { _tag: "Err", error: { _tag: "ValidationFailed", data: $d } } => $d
    { _tag: "Err", error: { _tag: "NotFound", data: $_ } } => null
}
"#;
        let diags = check_script_errors(exhaustive, None, &[], &catalog_with_tool());
        assert!(diags.is_empty(), "{diags:?}");

        let wildcard = r#"
match (tool check) {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
"#;
        let diags = check_script_errors(wildcard, None, &[], &catalog_with_tool());
        assert!(diags.is_empty(), "{diags:?}");

        let propagated = "#!/usr/bin/env nus\n#NUSAGE nusage-error \"ValidationFailed\"\n#NUSAGE nusage-error \"NotFound\"\ntool check\n";
        let diags = check_script_errors(propagated, None, &[], &catalog_with_tool());
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn rejects_undeclared_escaping_result_and_discarded_result_and_guarded_arm() {
        let escaping = "#!/usr/bin/env nus\n#NUSAGE nusage-error \"NotFound\"\ntool check\n";
        let diags = check_script_errors(escaping, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "undeclared_propagated_error");
        assert!(diags[0].message.contains("ValidationFailed"), "{diags:?}");

        let discarded = "tool check\n\"done\"\n";
        let diags = check_script_errors(discarded, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "unhandled_expected_error");

        let guarded = r#"
match (tool check) {
    { _tag: "Ok", value: $v } => $v
    { _tag: "Err", error: $e } if $e._tag == "NotFound" => null
}
"#;
        let diags = check_script_errors(guarded, None, &[], &catalog_with_tool());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "non_exhaustive_result_match");
    }

    #[test]
    fn ignores_escaped_caret_calls() {
        let src = "^tool check\n\"done\"\n";
        let diags = check_script_errors(src, None, &[], &catalog_with_tool());
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn resolves_sibling_script_and_wrapper_calls_and_ignores_caret_script_calls() {
        let dir =
            std::env::temp_dir().join(format!("nusage-nu-sibling-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let callee = dir.join("callee.nu");
        std::fs::write(
            &callee,
            "#!/usr/bin/env nus\n#NUSAGE nusage-error \"NoVertexShards\"\n#NUSAGE nusage-error \"Empty\"\n{_tag: \"Ok\", value: 1}\n",
        )
        .unwrap();
        let caller = dir.join("caller.nu");
        let cat = EffectCatalog::with_defaults();

        for bad_src in [
            "match (./callee.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
            "match (nus callee.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
            "match (nu callee.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n",
        ] {
            let diags = check_script_errors(bad_src, Some(&caller), &[], &cat);
            assert_eq!(diags.len(), 1, "{bad_src}: {diags:?}");
            assert_eq!(diags[0].code, "non_exhaustive_result_match");
            assert!(diags[0].message.contains("NoVertexShards"), "{diags:?}");
            assert!(diags[0].message.contains("Empty"), "{diags:?}");
        }

        let caret_diags = check_script_errors("^./callee.nu\n\"done\"\n", Some(&caller), &[], &cat);
        assert!(caret_diags.is_empty(), "{caret_diags:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
