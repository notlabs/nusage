//! Static exhaustiveness and propagation checker for typed `nusage-error` `Result` values over `nu_protocol::ast`.
//!
//! Solves Nushell's silent unmatched-`match` hazard (where matching only `Ok` against an `Err` value exits 0 and silently yields `nothing`) by emitting blocking `error` diagnostics whenever:
//!
//! 1. A `match` on a `Result` (or its `_tag` / `error` payload / `error._tag`) omits `Ok` or any declared `ErrorVariant` tag without an unconditional irrefutable arm or catch-all wildcard (`_`).
//! 2. An `if` checks `$r._tag` without an exhaustive `else` branch (unless it is an early-return/abort guard clause).
//! 3. A `Result`-producing call, inline field access, or `let`/`mut` binding is silently discarded or only read without handling.
//! 4. Expected failure variants escape an entrypoint or subcommand handler (via tail return or `return`) without being re-declared in that command's `#NUSAGE nusage-error` header.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Argument, Block, Call, Comparison, Expr, Expression, ExternalArgument, MatchArm, MatchPattern,
    Operator, PathMember, Pattern, PipelineRedirection, RecordItem, RedirectionSource,
    RedirectionTarget,
};
use nu_protocol::{DeclId, IN_VARIABLE_ID, Value, VarId};
use nusage_spec::CommandPath;
use nusage_spec::errors::{
    CommandErrors, effective_errors, parse_attr_tag, parse_catalog_kdl, parse_script_header_errors,
};

use super::analyze::static_literal_string;
use super::catalog::EffectCatalog;
use super::{ParsedProgram, PlanDiagnostic, build_engine, parse_program_with_header};

/// A `Result` value flowing through expressions or bound to a variable.
#[derive(Debug, Clone)]
struct ResultInfo {
    command: String,
    tags: BTreeSet<String>,
    line: usize,
    /// Tracked local variables whose `Result` ownership flows through this expression.
    /// Empty for unnamed inline expressions (e.g. `(tool check)`).
    source_vars: BTreeSet<VarId>,
}

/// Variable bound to a `Result` value (`let r = (tool check)`).
#[derive(Debug, Clone)]
struct ResultVar {
    info: ResultInfo,
    consumed: bool,
    /// Proven `Ok` on the current path (after a diverging `Err` guard).
    narrowed_ok: bool,
    /// Proven `Err` on the current path (after a diverging `Ok` guard).
    narrowed_err: bool,
}

/// Variable bound to the inner `error` record inside `{ _tag: "Err", error: $e }` or `let e = $r.error`.
#[derive(Debug, Clone)]
struct ErrPayloadVar {
    command: String,
    tags: BTreeSet<String>,
}

/// What a `match` scrutinee represents for exhaustiveness checking.
#[derive(Debug, Clone)]
enum Scrutinee {
    Result {
        info: ResultInfo,
        narrowed_err: bool,
    },
    ResultTag {
        info: ResultInfo,
        narrowed_err: bool,
    },
    ErrRecord(ErrPayloadVar),
    ErrTag(ErrPayloadVar),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnPolicy {
    /// Entrypoint (`main`, subcommand handler, or top-level script): escaping `Result`s must be declared in `#NUSAGE nusage-error`.
    Entrypoint,
    /// Private helper `def` or inline `do { ... }`: escaping `Result`s propagate to callers.
    LocalHelper,
    /// Detached closure (`each`, `filter`, `where`, `let f = { || ... }`): returning an unhandled `Result` is an error.
    DetachedClosure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagCheck {
    IsErr(VarId),
    IsOk(VarId),
    Other(VarId),
}

struct ErrorChecker<'a> {
    prog: &'a ParsedProgram<'a>,
    catalog: &'a EffectCatalog,
    has_synthetic_prelude: bool,
    /// Active declared error tags for the handler currently being checked.
    active_errors: BTreeSet<String>,
    local_fn_returns: HashMap<DeclId, ResultInfo>,
    /// Stack of accumulated explicit `return` results for active inline `do { ... }` closures.
    do_return_stack: Vec<Option<ResultInfo>>,
    /// Active helper `def`s being checked with a piped `Result` (cycle guard).
    checking_helpers: HashSet<DeclId>,
    diagnostics: Vec<PlanDiagnostic>,
}

pub(crate) fn check_program_errors_with_header(
    prog: &ParsedProgram<'_>,
    header_source: &str,
    catalog: &EffectCatalog,
    script_file: Option<&Path>,
) -> Vec<PlanDiagnostic> {
    let path = script_file.unwrap_or_else(|| Path::new("<script>"));
    let (root_errors, handler_errors) = load_header_command_errors(header_source, path);
    let has_synthetic_prelude = prog.has_synthetic_prelude || prog.orig_source != header_source;

    let mut checker = ErrorChecker {
        prog,
        catalog,
        has_synthetic_prelude,
        active_errors: root_errors.clone(),
        local_fn_returns: HashMap::new(),
        do_return_stack: Vec::new(),
        checking_helpers: HashSet::new(),
        diagnostics: Vec::new(),
    };

    // Pass 1: infer which local helper `def`s return a `Result` (fixed point across helper chains).
    let max_iters = prog.local_decls.len().clamp(3, 16);
    for _ in 0..max_iters {
        let mut changed = false;
        for &decl_id in &prog.local_decls {
            if checker.is_prelude_decl(decl_id) {
                continue;
            }
            let decl = prog.working_set.get_decl(decl_id);
            if decl.name() == "main" {
                continue;
            }
            let Some(bid) = decl.block_id() else {
                continue;
            };
            let mut scope = Scope::default();
            let block = prog.working_set.get_block(bid).clone();
            let mut returned = None;
            let tail = checker.infer_block_return(&block, &mut scope, &mut returned, false, None);
            let ret = merge_result_info(returned, tail);
            if let Some(mut info) = ret {
                info.source_vars.clear();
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

    // Pass 2: check every non-entrypoint local `def`.
    // Declared subcommand handlers (`#USAGE cmd "..."` or `def "main ..."`) enforce their own
    // per-subcommand `#NUSAGE nusage-error` propagation contract; private helpers may return
    // `Result` to callers without declaring `#NUSAGE`.
    for &decl_id in &prog.local_decls {
        if checker.is_prelude_decl(decl_id) || Some(decl_id) == prog.entrypoint_decl {
            continue;
        }
        let decl = prog.working_set.get_decl(decl_id);
        let decl_name = decl.name().to_string();
        if decl_name == "main" {
            continue;
        }
        let Some(bid) = decl.block_id() else {
            continue;
        };
        let subcmd_errors = subcommand_errors_for_decl(&decl_name, &handler_errors, &root_errors);
        let policy = if let Some(errs) = subcmd_errors {
            checker.active_errors = errs;
            ReturnPolicy::Entrypoint
        } else {
            checker.active_errors = root_errors.clone();
            ReturnPolicy::LocalHelper
        };
        let block = prog.working_set.get_block(bid).clone();
        let mut scope = Scope::default();
        let escaped = checker.check_block(&block, &mut scope, false, policy, None);
        if let Some(rv) = escaped {
            scope.mark_source_vars_consumed(&rv);
            if policy == ReturnPolicy::Entrypoint {
                checker.check_propagated(&rv);
            }
        }
        checker.report_unconsumed(&scope);
    }

    // Pass 3: check entrypoint (`main`, selected subcommand handler, or top-level script block),
    // enforcing `#NUSAGE nusage-error` propagation rules for any escaping `Result`.
    let mut entry_scope = Scope::default();
    if let Some(entry_id) = prog.entrypoint_decl {
        if !checker.is_prelude_decl(entry_id)
            && let Some(bid) = prog.working_set.get_decl(entry_id).block_id()
        {
            let entry_name = prog.working_set.get_decl(entry_id).name().to_string();
            checker.active_errors =
                subcommand_errors_for_decl(&entry_name, &handler_errors, &root_errors)
                    .unwrap_or_else(|| root_errors.clone());
            let block = prog.working_set.get_block(bid).clone();
            let escaped = checker.check_block(
                &block,
                &mut entry_scope,
                false,
                ReturnPolicy::Entrypoint,
                None,
            );
            if let Some(rv) = escaped {
                entry_scope.mark_source_vars_consumed(&rv);
                checker.check_propagated(&rv);
            }
        }
    } else {
        checker.active_errors = root_errors;
        let block = (*prog.root_block).clone();
        let escaped = checker.check_block(
            &block,
            &mut entry_scope,
            true,
            ReturnPolicy::Entrypoint,
            None,
        );
        if let Some(rv) = escaped {
            entry_scope.mark_source_vars_consumed(&rv);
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
    let program = parse_program_with_header(&engine, parse_source, header_source, file);
    check_program_errors_with_header(&program, header_source, catalog, file)
}

/// Extract root `#NUSAGE nusage-error` tags and per-subcommand handler error sets.
fn load_header_command_errors(
    header_source: &str,
    path: &Path,
) -> (BTreeSet<String>, BTreeMap<String, BTreeSet<String>>) {
    let mut texts = nusage_spec::Texts::new();
    texts.insert(path.to_path_buf(), header_source.to_string());
    if let Ok(sh) = nusage_spec::read_header_in(path, &texts) {
        let root_tags: BTreeSet<String> = effective_errors(&sh.errors, &CommandPath::root(), path)
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.tag)
            .collect();
        let mut handlers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut paths: BTreeSet<CommandPath> = BTreeSet::new();
        for p in sh.nested.keys().chain(sh.errors.keys()) {
            if !p.is_root() {
                paths.insert(p.clone());
            }
        }
        for cmd_path in paths {
            let tags: BTreeSet<String> = effective_errors(&sh.errors, &cmd_path, path)
                .unwrap_or_default()
                .into_iter()
                .map(|e| e.tag)
                .collect();
            let handler_name = cmd_path.words().join(" ");
            handlers.insert(handler_name.clone(), tags.clone());
            handlers.insert(format!("main {handler_name}"), tags);
        }
        return (root_tags, handlers);
    }

    // Fallback for scripts without `#!` or with unresolved `#MISE extends`: parse `#NUSAGE` directly.
    let root_tags: BTreeSet<String> = parse_script_header_errors(header_source, path)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.tag)
        .collect();
    let mut handlers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let nusage_kdl = extract_raw_nusage_kdl(header_source);
    if !nusage_kdl.is_empty()
        && let Ok(all_errors) = parse_catalog_kdl(&nusage_kdl, path)
    {
        populate_handler_errors_from_map(&all_errors, path, &mut handlers);
    }
    (root_tags, handlers)
}

fn populate_handler_errors_from_map(
    all_errors: &CommandErrors,
    path: &Path,
    handlers: &mut BTreeMap<String, BTreeSet<String>>,
) {
    for cmd_path in all_errors.keys() {
        if cmd_path.is_root() {
            continue;
        }
        let tags: BTreeSet<String> = effective_errors(all_errors, cmd_path, path)
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.tag)
            .collect();
        let handler_name = cmd_path.words().join(" ");
        handlers.insert(handler_name.clone(), tags.clone());
        handlers.insert(format!("main {handler_name}"), tags);
    }
}

fn extract_raw_nusage_kdl(source: &str) -> String {
    let mut out = String::new();
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed.starts_with("#!") {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("#NUSAGE")
            .or_else(|| line.strip_prefix("#[NUSAGE]"))
            .or_else(|| line.strip_prefix("# [NUSAGE]"))
        {
            out.push_str(rest.trim());
            out.push('\n');
        } else if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        } else {
            break;
        }
    }
    out
}

fn subcommand_errors_for_decl(
    decl_name: &str,
    handler_errors: &BTreeMap<String, BTreeSet<String>>,
    root_errors: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    if let Some(errs) = handler_errors.get(decl_name) {
        return Some(errs.clone());
    }
    if decl_name.starts_with("main ") {
        return Some(root_errors.clone());
    }
    None
}

#[derive(Default, Clone)]
struct Scope {
    results: BTreeMap<VarId, ResultVar>,
    err_payloads: BTreeMap<VarId, ErrPayloadVar>,
    err_tags: BTreeMap<VarId, ErrPayloadVar>,
    declared_in_scope: BTreeSet<VarId>,
}

impl Scope {
    fn child(&self) -> Self {
        Self {
            results: self.results.clone(),
            err_payloads: self.err_payloads.clone(),
            err_tags: self.err_tags.clone(),
            declared_in_scope: BTreeSet::new(),
        }
    }

    fn mark_consumed(&mut self, vid: VarId) -> Option<ResultInfo> {
        let binding = self.results.get_mut(&vid)?;
        binding.consumed = true;
        Some(binding.info.clone())
    }

    fn mark_source_vars_consumed(&mut self, info: &ResultInfo) {
        for &vid in &info.source_vars {
            if let Some(binding) = self.results.get_mut(&vid) {
                binding.consumed = true;
            }
        }
    }

    fn bind_result(&mut self, vid: VarId, mut info: ResultInfo, is_decl: bool) {
        info.source_vars.clear();
        if is_decl {
            self.declared_in_scope.insert(vid);
        }
        self.results.insert(
            vid,
            ResultVar {
                info,
                consumed: false,
                narrowed_ok: false,
                narrowed_err: false,
            },
        );
        self.err_payloads.remove(&vid);
        self.err_tags.remove(&vid);
    }

    fn bind_err_payload(&mut self, vid: VarId, ep: ErrPayloadVar, is_decl: bool) {
        if is_decl {
            self.declared_in_scope.insert(vid);
        }
        self.results.remove(&vid);
        self.err_payloads.insert(vid, ep);
        self.err_tags.remove(&vid);
    }

    fn bind_err_tag(&mut self, vid: VarId, ep: ErrPayloadVar, is_decl: bool) {
        if is_decl {
            self.declared_in_scope.insert(vid);
        }
        self.results.remove(&vid);
        self.err_payloads.remove(&vid);
        self.err_tags.insert(vid, ep);
    }

    fn clear_var(&mut self, vid: VarId, is_decl: bool) {
        if is_decl {
            self.declared_in_scope.insert(vid);
        }
        self.results.remove(&vid);
        self.err_payloads.remove(&vid);
        self.err_tags.remove(&vid);
    }
}

impl ErrorChecker<'_> {
    fn is_prelude_decl(&self, decl_id: DeclId) -> bool {
        if self.prog.is_prelude_decl(decl_id) {
            return true;
        }
        self.has_synthetic_prelude
            && self
                .prog
                .working_set
                .get_decl(decl_id)
                .block_id()
                .is_some_and(|bid| {
                    self.prog
                        .working_set
                        .get_block(bid)
                        .span
                        .is_some_and(|s| self.prog.line_of(s) == 1)
                })
    }

    fn is_helper_def(&self, decl_id: DeclId) -> bool {
        let decl = self.prog.working_set.get_decl(decl_id);
        if decl.block_id().is_none() || self.is_prelude_decl(decl_id) {
            return false;
        }
        if self.prog.local_decls.contains(&decl_id) {
            return true;
        }
        !decl.attributes().iter().any(|(k, _)| k == "usage")
    }

    fn infer_block_return(
        &self,
        block: &Block,
        scope: &mut Scope,
        returned: &mut Option<ResultInfo>,
        skip_preamble: bool,
        mut block_in: Option<ResultInfo>,
    ) -> Option<ResultInfo> {
        let preamble_end = self.prog.base_offset + self.prog.preamble_len;
        let after_preamble: Vec<_> = block
            .pipelines
            .iter()
            .filter(|p| {
                !skip_preamble
                    || p.elements
                        .first()
                        .is_none_or(|e| e.expr.span.end > preamble_end)
            })
            .collect();
        if skip_preamble
            && after_preamble.len() == 1
            && after_preamble[0].elements.len() == 1
            && let Expr::Collect(_, inner) = &after_preamble[0].elements[0].expr.expr
            && let Expr::Block(inner_bid) | Expr::Subexpression(inner_bid) = &inner.expr
        {
            let inner_block = self.prog.working_set.get_block(*inner_bid).clone();
            return self.infer_block_return(&inner_block, scope, returned, true, block_in);
        }

        let pipelines: Vec<_> = after_preamble
            .into_iter()
            .filter(|p| {
                !skip_preamble
                    || !self.has_synthetic_prelude
                    || p.elements
                        .first()
                        .is_none_or(|e| self.prog.line_of(e.expr.span) > 1)
            })
            .collect();
        let mut last = None;
        for (idx, pipeline) in pipelines.iter().enumerate() {
            let is_last = idx + 1 == pipelines.len();
            let mut piped: Option<ResultInfo> = if idx == 0 { block_in.take() } else { None };
            for elem in &pipeline.elements {
                piped = self.eval_expr_pure(&elem.expr, scope, returned, piped);
                if elem
                    .redirection
                    .as_ref()
                    .is_some_and(redirects_stdout_to_file)
                {
                    piped = None;
                }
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
        returned: &mut Option<ResultInfo>,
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
                match name.as_str() {
                    "let" | "mut" => {
                        let lhs_vid = call.positional_iter().next().and_then(extract_var_decl);
                        let rhs = call.positional_iter().nth(1);
                        let rhs_res =
                            rhs.and_then(|e| self.eval_expr_pure(e, scope, returned, None));
                        if let Some(vid) = lhs_vid {
                            if let Some(info) = rhs_res {
                                scope.bind_result(vid, info, true);
                            } else if let Some(ep) =
                                rhs.and_then(|e| self.extract_err_payload(e, scope))
                            {
                                scope.bind_err_payload(vid, ep, true);
                            } else if let Some(et) =
                                rhs.and_then(|e| self.extract_err_tag(e, scope))
                            {
                                scope.bind_err_tag(vid, et, true);
                            } else {
                                scope.clear_var(vid, true);
                            }
                        }
                        return None;
                    }
                    "return" => {
                        let ret = call
                            .positional_iter()
                            .next()
                            .and_then(|arg| self.eval_expr_pure(arg, scope, returned, None));
                        *returned = merge_result_info(returned.take(), ret);
                        return None;
                    }
                    "if" => {
                        let then_e = call.positional_iter().nth(1);
                        let else_e = call.positional_iter().nth(2);
                        let mut then_scope = scope.child();
                        let then_ret = then_e
                            .and_then(|e| self.eval_expr_pure(e, &mut then_scope, returned, None));
                        let mut else_scope = scope.child();
                        let else_ret = else_e
                            .and_then(|e| self.eval_expr_pure(e, &mut else_scope, returned, None));
                        merge_outer_mut_results_pure(scope, &then_scope);
                        merge_outer_mut_results_pure(scope, &else_scope);
                        return merge_result_info(then_ret, else_ret);
                    }
                    "match" => {
                        let scrut_expr = call.positional_iter().next();
                        let arms_expr = call.positional_iter().nth(1);
                        let scrutinee = scrut_expr
                            .and_then(|s| self.resolve_scrutinee_pure(s, scope, returned, piped));
                        let mut merged = None;
                        if let Some(arms) = arms_expr
                            && let Expr::MatchBlock(arm_list) = &arms.expr
                        {
                            for arm in arm_list {
                                let mut arm_scope = scope.child();
                                if let Some(Scrutinee::Result { info, .. }) = &scrutinee {
                                    let mut analysis = ResultPatAnalysis::default();
                                    analyze_result_pattern(&arm.pattern.pattern, &mut analysis);
                                    if let Some(err_var) = analysis.err_binding {
                                        let bound_tags = if analysis.err_tags.is_empty() {
                                            info.tags.clone()
                                        } else {
                                            analysis.err_tags.clone()
                                        };
                                        arm_scope.bind_err_payload(
                                            err_var,
                                            ErrPayloadVar {
                                                command: info.command.clone(),
                                                tags: bound_tags,
                                            },
                                            true,
                                        );
                                    }
                                }
                                let arm_ret =
                                    self.eval_expr_pure(&arm.body, &mut arm_scope, returned, None);
                                merge_outer_mut_results_pure(scope, &arm_scope);
                                merged = merge_result_info(merged, arm_ret);
                            }
                        }
                        return merged;
                    }
                    "try" => {
                        let body = call.positional_iter().next();
                        let catch_e = call.positional_iter().nth(1);
                        let mut body_scope = scope.child();
                        let body_ret = body
                            .and_then(|e| self.eval_expr_pure(e, &mut body_scope, returned, None));
                        let mut catch_scope = scope.child();
                        let catch_ret = catch_e
                            .and_then(|e| self.eval_catch_expr_pure(e, &mut catch_scope, returned));
                        merge_outer_mut_results_pure(scope, &body_scope);
                        merge_outer_mut_results_pure(scope, &catch_scope);
                        return merge_result_info(body_ret, catch_ret);
                    }
                    "for" => {
                        if let Some(body) = call.positional_iter().nth(2) {
                            let mut body_scope = scope.child();
                            self.eval_expr_pure(body, &mut body_scope, returned, None);
                            merge_outer_mut_results_pure(scope, &body_scope);
                        }
                        return None;
                    }
                    "while" => {
                        if let Some(body) = call.positional_iter().nth(1) {
                            let mut body_scope = scope.child();
                            self.eval_expr_pure(body, &mut body_scope, returned, None);
                            merge_outer_mut_results_pure(scope, &body_scope);
                        }
                        return None;
                    }
                    "loop" => {
                        if let Some(body) = call.positional_iter().next() {
                            let mut body_scope = scope.child();
                            self.eval_expr_pure(body, &mut body_scope, returned, None);
                            merge_outer_mut_results_pure(scope, &body_scope);
                        }
                        return None;
                    }
                    "do" => {
                        let mut pos = call.positional_iter();
                        if let Some(first) = pos.next()
                            && let Some(bid) = self.extract_closure_block_id(first)
                        {
                            let blk = self.prog.working_set.get_block(bid).clone();
                            let mut inner = scope.child();
                            let param_vids: Vec<Option<VarId>> = blk
                                .signature
                                .required_positional
                                .iter()
                                .chain(&blk.signature.optional_positional)
                                .map(|p| p.var_id)
                                .collect();
                            for (idx, arg_expr) in pos.enumerate() {
                                let arg_res = self.eval_expr_pure(arg_expr, scope, returned, None);
                                if let Some(Some(pvid)) = param_vids.get(idx)
                                    && let Some(info) = arg_res
                                {
                                    inner.bind_result(*pvid, info, true);
                                }
                            }
                            let mut do_ret = None;
                            let tail = self.infer_block_return(
                                &blk,
                                &mut inner,
                                &mut do_ret,
                                false,
                                piped,
                            );
                            merge_outer_mut_results_pure(scope, &inner);
                            return merge_result_info(do_ret, tail);
                        }
                        return None;
                    }
                    "tee" | "inspect" => {
                        return piped;
                    }
                    _ => {}
                }
                self.resolve_call_result(expr, call)
            }
            Expr::ExternalCall(head, args) => self.resolve_external_result(expr, head, args),
            Expr::BinaryOp(lhs, op, rhs) => {
                if matches!(op.expr, Expr::Operator(Operator::Assignment(_))) {
                    let rhs_res = self.eval_expr_pure(rhs, scope, returned, None);
                    if let Some(vid) = extract_assigned_var(lhs) {
                        if let Some(info) = rhs_res {
                            scope.bind_result(vid, info, false);
                        } else if let Some(ep) = self.extract_err_payload(rhs, scope) {
                            scope.bind_err_payload(vid, ep, false);
                        } else if let Some(et) = self.extract_err_tag(rhs, scope) {
                            scope.bind_err_tag(vid, et, false);
                        } else {
                            scope.clear_var(vid, false);
                        }
                    } else if let Expr::AssignmentPattern(pat) = &lhs.expr {
                        for vid in pat.variables() {
                            scope.clear_var(vid, false);
                        }
                    }
                }
                None
            }
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    piped
                } else {
                    scope
                        .results
                        .get(vid)
                        .filter(|r| !r.narrowed_ok)
                        .map(|r| r.info.clone())
                }
            }
            Expr::Collect(vid, inner) => {
                if let Some(rv) = piped {
                    let mut inner_scope = scope.child();
                    inner_scope.bind_result(*vid, rv, true);
                    let res = self.eval_expr_pure(inner, &mut inner_scope, returned, None);
                    merge_outer_mut_results_pure(scope, &inner_scope);
                    res
                } else {
                    self.eval_expr_pure(inner, scope, returned, None)
                }
            }
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.child();
                let res = self.infer_block_return(&block, &mut inner, returned, false, piped);
                merge_outer_mut_results_pure(scope, &inner);
                res
            }
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => {
                self.eval_expr_pure(&fcp.head, scope, returned, piped)
            }
            Expr::Keyword(kw) => self.eval_expr_pure(&kw.expr, scope, returned, piped),
            Expr::AttributeBlock(ab) => self.eval_expr_pure(&ab.item, scope, returned, piped),
            Expr::Record(items) => self.infer_err_record_literal(items, scope),
            _ => None,
        }
    }

    fn eval_catch_expr_pure(
        &self,
        expr: &Expression,
        scope: &mut Scope,
        returned: &mut Option<ResultInfo>,
    ) -> Option<ResultInfo> {
        if let Some(bid) = self.extract_closure_block_id(expr) {
            let block = self.prog.working_set.get_block(bid).clone();
            return self.infer_block_return(&block, scope, returned, false, None);
        }
        self.eval_expr_pure(expr, scope, returned, None)
    }

    fn resolve_scrutinee_pure(
        &self,
        expr: &Expression,
        scope: &mut Scope,
        returned: &mut Option<ResultInfo>,
        piped: Option<ResultInfo>,
    ) -> Option<Scrutinee> {
        let unwrapped = self.unwrap_single_expr(expr);
        match &unwrapped.expr {
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    return piped.map(|info| Scrutinee::Result {
                        info,
                        narrowed_err: false,
                    });
                }
                if let Some(r) = scope.results.get(vid).filter(|r| !r.narrowed_ok) {
                    return Some(Scrutinee::Result {
                        info: r.info.clone(),
                        narrowed_err: r.narrowed_err,
                    });
                }
                if let Some(ep) = scope.err_payloads.get(vid).cloned() {
                    return Some(Scrutinee::ErrRecord(ep));
                }
                if let Some(et) = scope.err_tags.get(vid).cloned() {
                    return Some(Scrutinee::ErrTag(et));
                }
                None
            }
            Expr::FullCellPath(fcp) if !fcp.tail.is_empty() => {
                let tail_names = cell_path_string_names(&fcp.tail);
                if let Some(ep) = self.extract_err_payload(unwrapped, scope) {
                    return Some(Scrutinee::ErrRecord(ep));
                }
                if let Some(et) = self.extract_err_tag(unwrapped, scope) {
                    return Some(Scrutinee::ErrTag(et));
                }
                if let Expr::Var(vid) = &fcp.head.expr
                    && let Some(r) = scope.results.get(vid).filter(|r| !r.narrowed_ok)
                    && tail_names == ["_tag"]
                {
                    return Some(Scrutinee::ResultTag {
                        info: r.info.clone(),
                        narrowed_err: r.narrowed_err,
                    });
                }
                None
            }
            _ => self
                .eval_expr_pure(unwrapped, scope, returned, piped)
                .map(|info| Scrutinee::Result {
                    info,
                    narrowed_err: false,
                }),
        }
    }

    fn check_block(
        &mut self,
        block: &Block,
        scope: &mut Scope,
        skip_preamble: bool,
        policy: ReturnPolicy,
        mut block_in: Option<ResultInfo>,
    ) -> Option<ResultInfo> {
        let preamble_end = self.prog.base_offset + self.prog.preamble_len;
        let after_preamble: Vec<_> = block
            .pipelines
            .iter()
            .filter(|p| {
                !skip_preamble
                    || p.elements
                        .first()
                        .is_none_or(|e| e.expr.span.end > preamble_end)
            })
            .collect();
        // Top-level scripts referencing `$in` get wrapped by `nu_parser` in a single
        // `Expr::Collect(in_vid, Expr::Block(inner_bid))` spanning from preamble/line-1 to EOF.
        if skip_preamble
            && after_preamble.len() == 1
            && after_preamble[0].elements.len() == 1
            && let Expr::Collect(_, inner) = &after_preamble[0].elements[0].expr.expr
            && let Expr::Block(inner_bid) | Expr::Subexpression(inner_bid) = &inner.expr
        {
            let inner_block = self.prog.working_set.get_block(*inner_bid).clone();
            return self.check_block(&inner_block, scope, true, policy, block_in);
        }

        let pipelines: Vec<_> = after_preamble
            .into_iter()
            .filter(|p| {
                !skip_preamble
                    || !self.has_synthetic_prelude
                    || p.elements
                        .first()
                        .is_none_or(|e| self.prog.line_of(e.expr.span) > 1)
            })
            .collect();

        let mut tail_result = None;
        for (idx, pipeline) in pipelines.iter().enumerate() {
            let is_tail = idx + 1 == pipelines.len();
            let mut piped: Option<ResultInfo> = if idx == 0 { block_in.take() } else { None };
            let num_elems = pipeline.elements.len();
            for (ei, elem) in pipeline.elements.iter().enumerate() {
                let next_is_stage = ei + 1 < num_elems;
                let expr = &elem.expr;
                let mut out = self.check_expr(expr, scope, piped.take(), policy);

                // Walk any file target expressions in pipeline redirections (`o>`, `e>`, `o>>`, `o+e>`).
                if let Some(redir) = &elem.redirection {
                    self.check_redirection_targets(redir, scope, policy);
                    if redirects_stdout_to_file(redir)
                        && let Some(rv) = out.take()
                    {
                        self.report_discarded_result(&rv, scope, "redirected to file");
                    }
                }

                if next_is_stage {
                    piped = out;
                } else if is_tail {
                    tail_result = out;
                } else if let Some(rv) = out {
                    self.report_discarded_result(&rv, scope, "discarded");
                }
            }
            if let Some(rv) = piped {
                let tags = format_tags(&rv.tags);
                scope.mark_source_vars_consumed(&rv);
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
        if let Some(rv) = block_in {
            self.report_discarded_result(&rv, scope, "discarded");
        }
        tail_result
    }

    fn check_redirection_targets(
        &mut self,
        redir: &PipelineRedirection,
        scope: &mut Scope,
        policy: ReturnPolicy,
    ) {
        let check_target = |this: &mut Self, target: &RedirectionTarget, scope: &mut Scope| {
            if let RedirectionTarget::File { expr, .. } = target
                && let Some(rv) = this.check_expr(expr, scope, None, policy)
            {
                this.report_inline_unhandled(&rv);
            }
        };
        match redir {
            PipelineRedirection::Single { target, .. } => check_target(self, target, scope),
            PipelineRedirection::Separate { out, err } => {
                check_target(self, out, scope);
                check_target(self, err, scope);
            }
        }
    }

    fn report_discarded_result(&mut self, rv: &ResultInfo, scope: &Scope, verb: &str) {
        // If `rv` comes solely from already-tracked local vars that are still unconsumed, let
        // `report_unconsumed` report them once (and if already consumed, e.g. narrowed Ok, skip).
        if !rv.source_vars.is_empty() {
            let any_unconsumed = rv
                .source_vars
                .iter()
                .any(|v| scope.results.get(v).is_some_and(|b| !b.consumed));
            if any_unconsumed {
                return;
            }
            // If all source vars are already consumed (e.g. from an `if`/`else`), don't re-flag a bare read.
            return;
        }
        let tags = format_tags(&rv.tags);
        self.diagnostics.push(PlanDiagnostic {
            level: "error".into(),
            code: "unhandled_expected_error".into(),
            message: format!(
                "{verb} Result from `{}`: declared error variants [{tags}] are neither handled nor propagated",
                rv.command
            ),
            line: rv.line,
        });
    }

    fn report_inline_unhandled(&mut self, rv: &ResultInfo) {
        if !rv.source_vars.is_empty() {
            return;
        }
        let tags = format_tags(&rv.tags);
        self.diagnostics.push(PlanDiagnostic {
            level: "error".into(),
            code: "unhandled_expected_error".into(),
            message: format!(
                "unhandled Result from `{}`: declared error variants [{tags}] are neither handled nor propagated",
                rv.command
            ),
            line: rv.line,
        });
    }

    fn reject_unhandled_piped(
        &mut self,
        piped: Option<ResultInfo>,
        line: usize,
        scope: &mut Scope,
    ) {
        if let Some(rv) = piped {
            let tags = format_tags(&rv.tags);
            scope.mark_source_vars_consumed(&rv);
            self.diagnostics.push(PlanDiagnostic {
                level: "error".into(),
                code: "unhandled_expected_error".into(),
                message: format!(
                    "unhandled Result from `{}` passed through pipeline without handling declared error variants [{tags}]",
                    rv.command
                ),
                line,
            });
        }
    }

    fn check_expr(
        &mut self,
        expr: &Expression,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        policy: ReturnPolicy,
    ) -> Option<ResultInfo> {
        let line = self.prog.line_of(expr.span);
        match &expr.expr {
            Expr::AttributeBlock(ab) => self.check_expr(&ab.item, scope, piped, policy),
            Expr::Keyword(kw) => self.check_expr(&kw.expr, scope, piped, policy),
            Expr::Collect(vid, inner) => {
                if let Some(rv) = piped {
                    let orig_sources = rv.source_vars.clone();
                    scope.mark_source_vars_consumed(&rv);
                    let mut inner_scope = scope.child();
                    inner_scope.bind_result(*vid, rv, true);
                    let mut res = self.check_expr(inner, &mut inner_scope, None, policy);
                    let returned_vid = res.as_ref().is_some_and(|r| r.source_vars.contains(vid));
                    if returned_vid {
                        inner_scope.mark_consumed(*vid);
                        if let Some(r) = res.as_mut() {
                            r.source_vars.remove(vid);
                            // Preserve empty source_vars so caller (`let`, `return`, tail, or non-tail)
                            // must handle the returned Result (since orig_sources were transferred).
                            let _ = orig_sources;
                        }
                    }
                    self.merge_straight_line_child(scope, &inner_scope, res.as_mut());
                    res
                } else {
                    self.check_expr(inner, scope, None, policy)
                }
            }
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.child();
                let mut res = self.check_block(&block, &mut inner, false, policy, piped);
                self.merge_straight_line_child(scope, &inner, res.as_mut());
                res
            }
            Expr::Closure(bid) => {
                self.reject_unhandled_piped(piped, line, scope);
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.child();
                let tail = self.check_block(
                    &block,
                    &mut inner,
                    false,
                    ReturnPolicy::DetachedClosure,
                    None,
                );
                if let Some(rv) = tail {
                    let tags = format_tags(&rv.tags);
                    inner.mark_source_vars_consumed(&rv);
                    self.diagnostics.push(PlanDiagnostic {
                        level: "error".into(),
                        code: "unhandled_expected_error".into(),
                        message: format!(
                            "Result from `{}` returned unhandled from closure: declared error variants [{tags}] are unchecked",
                            rv.command
                        ),
                        line: rv.line,
                    });
                }
                self.report_child_locals(&inner);
                None
            }
            Expr::RowCondition(bid) => {
                self.reject_unhandled_piped(piped, line, scope);
                let block = self.prog.working_set.get_block(*bid).clone();
                let mut inner = scope.child();
                let tail = self.check_block(
                    &block,
                    &mut inner,
                    false,
                    ReturnPolicy::DetachedClosure,
                    None,
                );
                if let Some(rv) = tail {
                    self.report_inline_unhandled(&rv);
                }
                self.report_child_locals(&inner);
                None
            }
            Expr::UnaryNot(inner) | Expr::UnaryMinus(inner) => {
                self.reject_unhandled_piped(piped, line, scope);
                if let Some(rv) = self.check_expr(inner, scope, None, policy) {
                    self.report_inline_unhandled(&rv);
                }
                None
            }
            Expr::Range(range) => {
                self.reject_unhandled_piped(piped, line, scope);
                for bound in [&range.from, &range.next, &range.to].into_iter().flatten() {
                    if let Some(rv) = self.check_expr(bound, scope, None, policy) {
                        self.report_inline_unhandled(&rv);
                    }
                }
                None
            }
            Expr::BinaryOp(lhs, op, rhs) => {
                self.reject_unhandled_piped(piped, line, scope);
                if matches!(op.expr, Expr::Operator(Operator::Assignment(_))) {
                    let rhs_res = self.check_expr(rhs, scope, None, policy);
                    let rhs_ep = self.extract_err_payload(rhs, scope);
                    let rhs_et = self.extract_err_tag(rhs, scope);
                    if let Some(vid) = extract_assigned_var(lhs) {
                        if let Some(ref info) = rhs_res {
                            for &src in &info.source_vars {
                                if src != vid
                                    && let Some(b) = scope.results.get_mut(&src)
                                {
                                    b.consumed = true;
                                }
                            }
                        }
                        let self_assign = rhs_res
                            .as_ref()
                            .is_some_and(|r| r.source_vars.contains(&vid));
                        if !self_assign
                            && let Some(prev) = scope.results.get(&vid)
                            && !prev.consumed
                        {
                            let prev_clone = prev.clone();
                            self.push_unconsumed(&prev_clone);
                        }
                        if let Some(info) = rhs_res {
                            scope.bind_result(vid, info, false);
                        } else if let Some(ep) = rhs_ep {
                            scope.bind_err_payload(vid, ep, false);
                        } else if let Some(et) = rhs_et {
                            scope.bind_err_tag(vid, et, false);
                        } else {
                            scope.clear_var(vid, false);
                        }
                    } else {
                        if let Expr::AssignmentPattern(pat) = &lhs.expr {
                            for vid in pat.variables() {
                                if let Some(prev) = scope.results.get(&vid)
                                    && !prev.consumed
                                {
                                    let prev_clone = prev.clone();
                                    self.push_unconsumed(&prev_clone);
                                }
                                scope.clear_var(vid, false);
                            }
                        } else {
                            let _ = self.check_expr(lhs, scope, None, policy);
                        }
                        if let Some(rv) = rhs_res {
                            self.report_inline_unhandled(&rv);
                        }
                    }
                    return None;
                }
                if let Some(rv) = self.check_expr(lhs, scope, None, policy) {
                    self.report_inline_unhandled(&rv);
                }
                if let Some(rv) = self.check_expr(rhs, scope, None, policy) {
                    self.report_inline_unhandled(&rv);
                }
                None
            }
            Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
                self.reject_unhandled_piped(piped, line, scope);
                for p in parts {
                    if let Some(rv) = self.check_expr(p, scope, None, policy) {
                        self.report_inline_unhandled(&rv);
                    }
                }
                None
            }
            Expr::List(items) => {
                self.reject_unhandled_piped(piped, line, scope);
                for item in items {
                    if let Some(rv) = self.check_expr(item.expr(), scope, None, policy) {
                        self.report_inline_unhandled(&rv);
                    }
                }
                None
            }
            Expr::Record(items) => {
                self.reject_unhandled_piped(piped, line, scope);
                let inferred = self.infer_err_record_literal(items, scope);
                for item in items {
                    match item {
                        RecordItem::Pair(k, v) => {
                            if let Some(rv) = self.check_expr(k, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                            if let Some(rv) = self.check_expr(v, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                        RecordItem::Spread(_, e) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                    }
                }
                inferred
            }
            Expr::Table(tbl) => {
                self.reject_unhandled_piped(piped, line, scope);
                for col in tbl.columns.iter() {
                    if let Some(rv) = self.check_expr(col, scope, None, policy) {
                        self.report_inline_unhandled(&rv);
                    }
                }
                for row in tbl.rows.iter() {
                    for cell in row.iter() {
                        if let Some(rv) = self.check_expr(cell, scope, None, policy) {
                            self.report_inline_unhandled(&rv);
                        }
                    }
                }
                None
            }
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    piped
                } else {
                    self.reject_unhandled_piped(piped, line, scope);
                    // Bare reads (`print $r`, `[$r]`, `{a: $r}`, `ignore $r`) do NOT mark `$r`
                    // handled; ownership flows via `source_vars` to handling/transfer/return sites.
                    scope.results.get(vid).and_then(|r| {
                        if r.narrowed_ok {
                            None
                        } else {
                            let mut info = r.info.clone();
                            info.source_vars.clear();
                            info.source_vars.insert(*vid);
                            Some(info)
                        }
                    })
                }
            }
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.check_expr(&fcp.head, scope, piped, policy);
                }
                let head_piped = if matches!(fcp.head.expr, Expr::Var(v) if v == IN_VARIABLE_ID) {
                    piped
                } else {
                    self.reject_unhandled_piped(piped, line, scope);
                    None
                };
                if let Some(rv) = self.check_expr(&fcp.head, scope, head_piped, policy) {
                    // Accessing `.value` / `.error` on an inline unchecked `Result` (e.g.
                    // `(tool check).value` or `tool check | $in.value`) discards unhandled errors.
                    self.report_inline_unhandled(&rv);
                }
                None
            }
            Expr::ExternalCall(head, args) => {
                self.reject_unhandled_piped(piped, line, scope);
                if let Some(rv) = self.check_expr(head, scope, None, policy) {
                    self.report_inline_unhandled(&rv);
                }
                for arg in args {
                    match arg {
                        ExternalArgument::Regular(e) | ExternalArgument::Spread(e) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                    }
                }
                self.resolve_external_result(expr, head, args)
            }
            Expr::Call(call) => self.check_call(expr, call, scope, piped, policy),
            _ => {
                self.reject_unhandled_piped(piped, line, scope);
                None
            }
        }
    }

    fn check_call(
        &mut self,
        expr: &Expression,
        call: &Call,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        policy: ReturnPolicy,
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
                self.reject_unhandled_piped(piped, line, scope);
                let lhs_vid = call.positional_iter().next().and_then(extract_var_decl);
                let rhs = call.positional_iter().nth(1);
                let rhs_res = rhs.and_then(|e| self.check_expr(e, scope, None, policy));
                let rhs_ep = rhs.and_then(|e| self.extract_err_payload(e, scope));
                let rhs_et = rhs.and_then(|e| self.extract_err_tag(e, scope));
                if let Some(vid) = lhs_vid {
                    if let Some(info) = rhs_res {
                        scope.mark_source_vars_consumed(&info);
                        scope.bind_result(vid, info, true);
                    } else if let Some(ep) = rhs_ep {
                        scope.bind_err_payload(vid, ep, true);
                    } else if let Some(et) = rhs_et {
                        scope.bind_err_tag(vid, et, true);
                    } else {
                        scope.clear_var(vid, true);
                    }
                } else if let Some(rv) = rhs_res {
                    self.report_inline_unhandled(&rv);
                }
                return None;
            }
            "return" => {
                self.reject_unhandled_piped(piped, line, scope);
                let ret = call
                    .positional_iter()
                    .next()
                    .and_then(|arg| self.check_expr(arg, scope, None, policy));
                if let Some(rv) = ret {
                    scope.mark_source_vars_consumed(&rv);
                    match policy {
                        ReturnPolicy::Entrypoint => {
                            self.check_propagated(&rv);
                        }
                        ReturnPolicy::LocalHelper => {
                            if let Some(top) = self.do_return_stack.last_mut() {
                                let mut clean = rv;
                                clean.source_vars.clear();
                                *top = merge_result_info(top.take(), Some(clean));
                            }
                        }
                        ReturnPolicy::DetachedClosure => {
                            let tags = format_tags(&rv.tags);
                            self.diagnostics.push(PlanDiagnostic {
                                level: "error".into(),
                                code: "unhandled_expected_error".into(),
                                message: format!(
                                    "Result from `{}` returned unhandled from closure: declared error variants [{tags}] are unchecked",
                                    rv.command
                                ),
                                line: rv.line,
                            });
                        }
                    }
                }
                return None;
            }
            "match" => {
                let scrut_expr = call.positional_iter().next();
                let arms_expr = call.positional_iter().nth(1);
                let scrutinee =
                    scrut_expr.and_then(|s| self.resolve_scrutinee(s, scope, piped, policy));
                if let Some(arms) = arms_expr {
                    if let (Some(scrut), Expr::MatchBlock(arm_list)) = (scrutinee, &arms.expr) {
                        return self.check_match_arms(&scrut, arm_list, line, scope, policy);
                    }
                    // Normal non-Result match: walk all arms in cloned scopes and intersect consumption.
                    if let Expr::MatchBlock(arm_list) = &arms.expr {
                        let exhaustive = arm_list.iter().any(MatchArm::is_wildcard);
                        let mut branch_outcomes: Vec<(Scope, Option<ResultInfo>)> = Vec::new();
                        for arm in arm_list {
                            let mut arm_scope = scope.child();
                            if let Some(g) = &arm.guard
                                && let Some(rv) = self.check_expr(g, &mut arm_scope, None, policy)
                            {
                                self.report_inline_unhandled(&rv);
                            }
                            let arm_ret = self.check_expr(&arm.body, &mut arm_scope, None, policy);
                            branch_outcomes.push((arm_scope, arm_ret));
                        }
                        return self.merge_branches(scope, branch_outcomes, exhaustive);
                    }
                }
                return None;
            }
            "if" => {
                self.reject_unhandled_piped(piped, line, scope);
                let cond = call.positional_iter().next();
                let then_e = call.positional_iter().nth(1);
                let else_e = call.positional_iter().nth(2);

                let tag_check = cond.and_then(|c| self.classify_tag_check(c, scope));
                if let Some(c) = cond
                    && let Some(rv) = self.check_expr(c, scope, None, policy)
                {
                    self.report_inline_unhandled(&rv);
                }

                let has_final_else = self.if_chain_has_final_else(else_e);
                let then_diverges = then_e.is_some_and(|e| self.expr_diverges(e));

                // Early-return / abort guard clauses:
                // 1) `if $r._tag == "Err" { return $r }` (or `error make` / `exit`):
                //    after the guard, `$r` is proven `Ok`.
                if let Some(TagCheck::IsErr(vid)) = tag_check
                    && else_e.is_none()
                    && then_diverges
                {
                    let mut then_scope = scope.child();
                    if let Some(rv) = then_scope.results.get_mut(&vid) {
                        rv.narrowed_err = true;
                    }
                    if let Some(te) = then_e {
                        let _ = self.check_expr(te, &mut then_scope, None, policy);
                    }
                    self.report_child_locals(&then_scope);
                    if let Some(outer) = scope.results.get_mut(&vid) {
                        outer.consumed = true;
                        outer.narrowed_ok = true;
                    }
                    return None;
                }

                // 2) `if $r._tag == "Ok" { return $r.value }`:
                //    after the guard, execution only continues for `Err`, so `$r` remains
                //    unconsumed in the outer scope (narrowed to `Err`) until handled/propagated.
                if let Some(TagCheck::IsOk(vid)) = tag_check
                    && else_e.is_none()
                    && then_diverges
                {
                    let mut then_scope = scope.child();
                    if let Some(rv) = then_scope.results.get_mut(&vid) {
                        rv.consumed = true;
                        rv.narrowed_ok = true;
                    }
                    if let Some(te) = then_e {
                        let _ = self.check_expr(te, &mut then_scope, None, policy);
                    }
                    self.report_child_locals(&then_scope);
                    if let Some(outer) = scope.results.get_mut(&vid) {
                        outer.narrowed_err = true;
                    }
                    return None;
                }

                if let Some(check) = tag_check {
                    let vid = match check {
                        TagCheck::IsErr(v) | TagCheck::IsOk(v) | TagCheck::Other(v) => v,
                    };
                    if has_final_else {
                        scope.mark_consumed(vid);
                    } else if let Some(rv) = scope.mark_consumed(vid) {
                        let tags = format_tags(&rv.tags);
                        let missing_desc = if else_e.is_some() {
                            "missing final `else` branch in `else if` chain"
                        } else {
                            "missing `else` branch"
                        };
                        self.diagnostics.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "non_exhaustive_result_match".into(),
                            message: format!(
                                "non-exhaustive `if` on Result from `{}`: {missing_desc} for declared error variants [{tags}]",
                                rv.command
                            ),
                            line,
                        });
                    }
                }

                let mut then_scope = scope.child();
                if let Some(TagCheck::IsOk(vid)) = tag_check
                    && let Some(rv) = then_scope.results.get_mut(&vid)
                {
                    rv.narrowed_ok = true;
                } else if let Some(TagCheck::IsErr(vid)) = tag_check
                    && let Some(rv) = then_scope.results.get_mut(&vid)
                {
                    rv.narrowed_err = true;
                }
                let then_ret =
                    then_e.and_then(|e| self.check_expr(e, &mut then_scope, None, policy));

                let mut branches = vec![(then_scope, then_ret)];
                if let Some(ee) = else_e {
                    let mut else_scope = scope.child();
                    if let Some(TagCheck::IsErr(vid)) = tag_check
                        && let Some(rv) = else_scope.results.get_mut(&vid)
                    {
                        rv.narrowed_ok = true;
                    } else if let Some(TagCheck::IsOk(vid)) = tag_check
                        && let Some(rv) = else_scope.results.get_mut(&vid)
                    {
                        rv.narrowed_err = true;
                    }
                    let else_ret = self.check_expr(ee, &mut else_scope, None, policy);
                    branches.push((else_scope, else_ret));
                }

                return self.merge_branches(scope, branches, has_final_else);
            }
            "try" => {
                self.reject_unhandled_piped(piped, line, scope);
                let body = call.positional_iter().next();
                let catch_e = call.positional_iter().nth(1);
                let mut body_scope = scope.child();
                let body_ret = body.and_then(|e| self.check_expr(e, &mut body_scope, None, policy));
                let mut branches = vec![(body_scope, body_ret)];
                let has_catch = catch_e.is_some();
                if let Some(ce) = catch_e {
                    let mut catch_scope = scope.child();
                    let catch_ret = self.check_catch_expr(ce, &mut catch_scope, policy);
                    branches.push((catch_scope, catch_ret));
                }
                return self.merge_branches(scope, branches, has_catch);
            }
            "for" => {
                self.reject_unhandled_piped(piped, line, scope);
                if let Some(iter_e) = call.positional_iter().nth(1)
                    && let Some(rv) = self.check_expr(iter_e, scope, None, policy)
                {
                    self.report_inline_unhandled(&rv);
                }
                if let Some(body) = call.positional_iter().nth(2) {
                    let mut body_scope = scope.child();
                    if let Some(rv) = self.check_expr(body, &mut body_scope, None, policy) {
                        self.report_discarded_result(&rv, &body_scope, "discarded");
                    }
                    self.merge_loop_child(scope, &body_scope);
                }
                return None;
            }
            "while" => {
                self.reject_unhandled_piped(piped, line, scope);
                if let Some(cond) = call.positional_iter().next()
                    && let Some(rv) = self.check_expr(cond, scope, None, policy)
                {
                    self.report_inline_unhandled(&rv);
                }
                if let Some(body) = call.positional_iter().nth(1) {
                    let mut body_scope = scope.child();
                    if let Some(rv) = self.check_expr(body, &mut body_scope, None, policy) {
                        self.report_discarded_result(&rv, &body_scope, "discarded");
                    }
                    self.merge_loop_child(scope, &body_scope);
                }
                return None;
            }
            "loop" => {
                self.reject_unhandled_piped(piped, line, scope);
                if let Some(body) = call.positional_iter().next() {
                    let mut body_scope = scope.child();
                    if let Some(rv) = self.check_expr(body, &mut body_scope, None, policy) {
                        self.report_discarded_result(&rv, &body_scope, "discarded");
                    }
                    self.merge_loop_child(scope, &body_scope);
                }
                return None;
            }
            "do" => {
                let mut pos_args: Vec<&Expression> = Vec::new();
                for arg in &call.arguments {
                    match arg {
                        Argument::Positional(e) | Argument::Unknown(e) => pos_args.push(e),
                        Argument::Spread(e) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                        Argument::Named((_, _, Some(e))) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                        Argument::Named((_, _, None)) => {}
                    }
                }
                if let Some(&first) = pos_args.first()
                    && let Some(bid) = self.extract_closure_block_id(first)
                {
                    let blk = self.prog.working_set.get_block(bid).clone();
                    let param_vids: Vec<Option<VarId>> = blk
                        .signature
                        .required_positional
                        .iter()
                        .chain(&blk.signature.optional_positional)
                        .map(|p| p.var_id)
                        .collect();
                    let mut closure_scope = scope.child();
                    for (idx, arg_expr) in pos_args[1..].iter().enumerate() {
                        let arg_res = self.check_expr(arg_expr, scope, None, policy);
                        if let Some(info) = arg_res {
                            if let Some(Some(pvid)) = param_vids.get(idx) {
                                scope.mark_source_vars_consumed(&info);
                                closure_scope.bind_result(*pvid, info, true);
                            } else {
                                self.report_inline_unhandled(&info);
                            }
                        }
                    }
                    let block_in = piped.map(|rv| {
                        scope.mark_source_vars_consumed(&rv);
                        let mut clean = rv;
                        clean.source_vars.clear();
                        clean
                    });
                    self.do_return_stack.push(None);
                    let tail = self.check_block(
                        &blk,
                        &mut closure_scope,
                        false,
                        ReturnPolicy::LocalHelper,
                        block_in,
                    );
                    let explicit_ret = self.do_return_stack.pop().flatten();
                    if let Some(ref rv) = tail {
                        closure_scope.mark_source_vars_consumed(rv);
                    }
                    let mut merged = merge_result_info(explicit_ret, tail);
                    self.merge_straight_line_child(scope, &closure_scope, merged.as_mut());
                    return merged;
                }
                // Dynamic `do $f`: check positional args and reject unhandled pipe.
                for arg_expr in pos_args {
                    if let Some(rv) = self.check_expr(arg_expr, scope, None, policy) {
                        self.report_inline_unhandled(&rv);
                    }
                }
                self.reject_unhandled_piped(piped, line, scope);
                return None;
            }
            "tee" | "inspect" => {
                // Pass-through combinators forward the pipeline Result untouched to the next stage
                // while observing a copy inside their closure.
                for arg in &call.arguments {
                    match arg {
                        Argument::Positional(e) | Argument::Unknown(e) | Argument::Spread(e) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                        Argument::Named((_, _, Some(e))) => {
                            if let Some(rv) = self.check_expr(e, scope, None, policy) {
                                self.report_inline_unhandled(&rv);
                            }
                        }
                        Argument::Named((_, _, None)) => {}
                    }
                }
                return piped;
            }
            _ => {}
        }

        let is_helper = self.is_helper_def(call.decl_id);

        // Walk all call arguments. Only user helper `def`s consume `Result` arguments;
        // builtins (`print`, `ignore`, `echo`, `to json`, ...) do NOT handle `Result`s.
        for arg in &call.arguments {
            match arg {
                Argument::Positional(e) | Argument::Unknown(e) | Argument::Spread(e) => {
                    if let Some(rv) = self.check_expr(e, scope, None, policy) {
                        if is_helper {
                            scope.mark_source_vars_consumed(&rv);
                        } else {
                            self.report_inline_unhandled(&rv);
                        }
                    }
                }
                Argument::Named((_, _, Some(e))) => {
                    if let Some(rv) = self.check_expr(e, scope, None, policy) {
                        if is_helper {
                            scope.mark_source_vars_consumed(&rv);
                        } else {
                            self.report_inline_unhandled(&rv);
                        }
                    }
                }
                Argument::Named((_, _, None)) => {}
            }
        }

        // Passing a Result via pipeline into another command handles it ONLY when the target is
        // a helper `def` that actually inspects/handles/forwards `$in` (or `match` / `do` / `tee` / `inspect` above).
        let mut helper_piped_ret = None;
        if let Some(rv) = piped {
            if is_helper {
                scope.mark_source_vars_consumed(&rv);
                if let Some(bid) = decl.block_id()
                    && self.checking_helpers.insert(call.decl_id)
                {
                    let blk = self.prog.working_set.get_block(bid).clone();
                    let mut clean_rv = rv;
                    clean_rv.source_vars.clear();
                    let mut helper_scope = Scope::default();
                    self.do_return_stack.push(None);
                    let tail = self.check_block(
                        &blk,
                        &mut helper_scope,
                        false,
                        ReturnPolicy::LocalHelper,
                        Some(clean_rv),
                    );
                    let explicit_ret = self.do_return_stack.pop().flatten();
                    if let Some(ref ret_rv) = tail {
                        helper_scope.mark_source_vars_consumed(ret_rv);
                    }
                    self.report_unconsumed(&helper_scope);
                    self.checking_helpers.remove(&call.decl_id);
                    helper_piped_ret = merge_result_info(explicit_ret, tail);
                }
            } else {
                let tags = format_tags(&rv.tags);
                scope.mark_source_vars_consumed(&rv);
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
        }

        merge_result_info(helper_piped_ret, self.resolve_call_result(expr, call))
    }

    fn check_catch_expr(
        &mut self,
        expr: &Expression,
        scope: &mut Scope,
        policy: ReturnPolicy,
    ) -> Option<ResultInfo> {
        if let Some(bid) = self.extract_closure_block_id(expr) {
            let block = self.prog.working_set.get_block(bid).clone();
            return self.check_block(&block, scope, false, policy, None);
        }
        self.check_expr(expr, scope, None, policy)
    }

    /// Merge a child scope that runs unconditionally in straight-line code (`Block`, `Subexpression`, `Collect`, `do`).
    fn merge_straight_line_child(
        &mut self,
        outer: &mut Scope,
        child: &Scope,
        ret: Option<&mut ResultInfo>,
    ) {
        let returned_locals: BTreeSet<VarId> = ret
            .as_ref()
            .map(|r| {
                r.source_vars
                    .iter()
                    .copied()
                    .filter(|v| child.declared_in_scope.contains(v))
                    .collect()
            })
            .unwrap_or_default();

        // Propagate consumption and reassignments of outer variables back to outer scope.
        for (vid, rv) in &child.results {
            if child.declared_in_scope.contains(vid) {
                if !rv.consumed && !returned_locals.contains(vid) {
                    self.push_unconsumed(rv);
                }
                continue;
            }
            if let Some(outer_rv) = outer.results.get_mut(vid) {
                outer_rv.consumed = rv.consumed;
                outer_rv.narrowed_ok = rv.narrowed_ok;
                outer_rv.narrowed_err = rv.narrowed_err;
                outer_rv.info = rv.info.clone();
            } else {
                // Outer `mut` variable was assigned a `Result` inside this block.
                outer.results.insert(*vid, rv.clone());
            }
        }
        // Outer `mut` variable cleared inside this block.
        let cleared: Vec<VarId> = outer
            .results
            .keys()
            .copied()
            .filter(|vid| !child.results.contains_key(vid))
            .collect();
        for vid in cleared {
            outer.results.remove(&vid);
        }
        for (vid, ep) in &child.err_payloads {
            if !child.declared_in_scope.contains(vid) {
                outer.err_payloads.insert(*vid, ep.clone());
            }
        }
        for (vid, et) in &child.err_tags {
            if !child.declared_in_scope.contains(vid) {
                outer.err_tags.insert(*vid, et.clone());
            }
        }
        if let Some(r) = ret {
            r.source_vars
                .retain(|v| !child.declared_in_scope.contains(v));
        }
    }

    /// Merge multiple conditional branches (`if`, `match`, `try`).
    /// Outer variables are only marked consumed when the construct is exhaustive and EVERY branch consumes them; outer `mut` variables assigned a `Result` in any branch bubble up to `outer`.
    fn merge_branches(
        &mut self,
        outer: &mut Scope,
        branches: Vec<(Scope, Option<ResultInfo>)>,
        exhaustive: bool,
    ) -> Option<ResultInfo> {
        // 1. Report any local bindings declared inside each branch that went unconsumed (unless returned).
        for (b_scope, b_ret) in &branches {
            for (vid, rv) in &b_scope.results {
                if b_scope.declared_in_scope.contains(vid) {
                    let returned = b_ret.as_ref().is_some_and(|r| r.source_vars.contains(vid));
                    if !rv.consumed && !returned {
                        self.push_unconsumed(rv);
                    }
                }
            }
        }

        // 2. Bubble up outer `mut` variables newly assigned an unconsumed `Result` inside any branch
        //    (including when `outer` already held a previously-consumed binding for that `mut` var).
        let mut newly_assigned: BTreeSet<VarId> = BTreeSet::new();
        for (b_scope, b_ret) in &branches {
            for (vid, rv) in &b_scope.results {
                if !b_scope.declared_in_scope.contains(vid) && !rv.consumed {
                    let returned = b_ret.as_ref().is_some_and(|r| r.source_vars.contains(vid));
                    if !returned {
                        match outer.results.get_mut(vid) {
                            None => {
                                outer.results.insert(*vid, rv.clone());
                                newly_assigned.insert(*vid);
                            }
                            Some(outer_rv) if outer_rv.consumed => {
                                *outer_rv = rv.clone();
                                newly_assigned.insert(*vid);
                            }
                            Some(outer_rv) => {
                                outer_rv.info.tags.extend(rv.info.tags.iter().cloned());
                            }
                        }
                    }
                }
            }
        }

        // 3. Intersect consumption of pre-existing outer variables across all branches.
        let mut transfer_vars: BTreeSet<VarId> = BTreeSet::new();
        if exhaustive && !branches.is_empty() {
            let outer_vids: Vec<VarId> = outer.results.keys().copied().collect();
            for vid in outer_vids {
                if newly_assigned.contains(&vid)
                    || outer.results.get(&vid).is_some_and(|r| r.consumed)
                {
                    continue;
                }
                let mut all_consumed = true;
                let mut all_consumed_or_returned = true;
                let mut any_returned = false;
                for (b_scope, b_ret) in &branches {
                    let consumed_here = b_scope
                        .results
                        .get(&vid)
                        .map(|r| r.consumed)
                        .unwrap_or(true); // overwritten/cleared in this branch (already checked on overwrite)
                    let returned_here =
                        b_ret.as_ref().is_some_and(|r| r.source_vars.contains(&vid));
                    if !consumed_here {
                        all_consumed = false;
                    }
                    if returned_here {
                        any_returned = true;
                    }
                    if !consumed_here && !returned_here {
                        all_consumed_or_returned = false;
                    }
                }
                if all_consumed {
                    if let Some(o) = outer.results.get_mut(&vid) {
                        o.consumed = true;
                    }
                } else if all_consumed_or_returned && any_returned {
                    transfer_vars.insert(vid);
                }
            }
        }

        // 4. Merge branch return ResultInfos; only keep `transfer_vars` in `source_vars`.
        let mut merged: Option<ResultInfo> = None;
        for (_, b_ret) in branches {
            if let Some(mut rv) = b_ret {
                rv.source_vars.retain(|v| transfer_vars.contains(v));
                merged = merge_result_info(merged, Some(rv));
            }
        }
        merged
    }

    /// Merge a loop body (`for`, `while`, `loop`): never propagates outer consumption out of a loop (which may execute 0 times), reports unconsumed loop-local bindings, and bubbles up outer `mut` variables newly assigned a `Result`.
    fn merge_loop_child(&mut self, outer: &mut Scope, child: &Scope) {
        for (vid, rv) in &child.results {
            if child.declared_in_scope.contains(vid) {
                if !rv.consumed {
                    self.push_unconsumed(rv);
                }
            } else if !rv.consumed {
                match outer.results.get_mut(vid) {
                    None => {
                        outer.results.insert(*vid, rv.clone());
                    }
                    Some(outer_rv) if outer_rv.consumed => {
                        *outer_rv = rv.clone();
                    }
                    Some(outer_rv) => {
                        outer_rv.info.tags.extend(rv.info.tags.iter().cloned());
                    }
                }
            }
        }
    }

    fn report_child_locals(&mut self, child: &Scope) {
        for (vid, rv) in &child.results {
            if child.declared_in_scope.contains(vid) && !rv.consumed {
                self.push_unconsumed(rv);
            }
        }
    }

    fn resolve_scrutinee(
        &mut self,
        expr: &Expression,
        scope: &mut Scope,
        piped: Option<ResultInfo>,
        policy: ReturnPolicy,
    ) -> Option<Scrutinee> {
        let unwrapped = self.unwrap_single_expr(expr).clone();
        match &unwrapped.expr {
            Expr::Var(vid) => {
                if *vid == IN_VARIABLE_ID {
                    if let Some(info) = piped {
                        scope.mark_source_vars_consumed(&info);
                        return Some(Scrutinee::Result {
                            info,
                            narrowed_err: false,
                        });
                    }
                    return None;
                }
                self.reject_unhandled_piped(piped, self.prog.line_of(unwrapped.span), scope);
                if let Some(r) = scope.results.get(vid).cloned() {
                    if r.narrowed_ok {
                        return None;
                    }
                    scope.mark_consumed(*vid);
                    return Some(Scrutinee::Result {
                        info: r.info,
                        narrowed_err: r.narrowed_err,
                    });
                }
                if let Some(ep) = scope.err_payloads.get(vid).cloned() {
                    return Some(Scrutinee::ErrRecord(ep));
                }
                if let Some(et) = scope.err_tags.get(vid).cloned() {
                    return Some(Scrutinee::ErrTag(et));
                }
                None
            }
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.resolve_scrutinee(&fcp.head, scope, piped, policy);
                }
                let tail_names = cell_path_string_names(&fcp.tail);
                if let Expr::Var(vid) = &fcp.head.expr {
                    if *vid != IN_VARIABLE_ID {
                        self.reject_unhandled_piped(
                            piped,
                            self.prog.line_of(unwrapped.span),
                            scope,
                        );
                        if let Some(ep) = scope.err_payloads.get(vid).cloned()
                            && tail_names == ["_tag"]
                        {
                            return Some(Scrutinee::ErrTag(ep));
                        }
                        if let Some(r) = scope.results.get(vid).cloned()
                            && !r.narrowed_ok
                        {
                            if tail_names == ["_tag"] {
                                scope.mark_consumed(*vid);
                                return Some(Scrutinee::ResultTag {
                                    info: r.info,
                                    narrowed_err: r.narrowed_err,
                                });
                            }
                            if tail_names == ["error"] {
                                scope.mark_consumed(*vid);
                                return Some(Scrutinee::ErrRecord(ErrPayloadVar {
                                    command: r.info.command,
                                    tags: r.info.tags,
                                }));
                            }
                            if tail_names == ["error", "_tag"] {
                                scope.mark_consumed(*vid);
                                return Some(Scrutinee::ErrTag(ErrPayloadVar {
                                    command: r.info.command,
                                    tags: r.info.tags,
                                }));
                            }
                        }
                        // Unrecognized cell path (e.g. `match $r.value`) does NOT consume `$r`.
                        return None;
                    }
                    // `match $in._tag` / `match $in.error` / `match $in.error._tag`
                    if let Some(info) = piped {
                        if tail_names == ["_tag"] {
                            scope.mark_source_vars_consumed(&info);
                            return Some(Scrutinee::ResultTag {
                                info,
                                narrowed_err: false,
                            });
                        }
                        if tail_names == ["error"] {
                            scope.mark_source_vars_consumed(&info);
                            return Some(Scrutinee::ErrRecord(ErrPayloadVar {
                                command: info.command,
                                tags: info.tags,
                            }));
                        }
                        if tail_names == ["error", "_tag"] {
                            scope.mark_source_vars_consumed(&info);
                            return Some(Scrutinee::ErrTag(ErrPayloadVar {
                                command: info.command,
                                tags: info.tags,
                            }));
                        }
                        self.reject_unhandled_piped(
                            Some(info),
                            self.prog.line_of(unwrapped.span),
                            scope,
                        );
                        return None;
                    }
                    return None;
                }

                // Inline expression head: e.g. `match (tool check)._tag { ... }` or `match (tool check).error { ... }`.
                self.reject_unhandled_piped(piped, self.prog.line_of(unwrapped.span), scope);
                if let Some(info) = self.check_expr(&fcp.head, scope, None, policy) {
                    if tail_names == ["_tag"] {
                        scope.mark_source_vars_consumed(&info);
                        return Some(Scrutinee::ResultTag {
                            info,
                            narrowed_err: false,
                        });
                    }
                    if tail_names == ["error"] {
                        scope.mark_source_vars_consumed(&info);
                        return Some(Scrutinee::ErrRecord(ErrPayloadVar {
                            command: info.command,
                            tags: info.tags,
                        }));
                    }
                    if tail_names == ["error", "_tag"] {
                        scope.mark_source_vars_consumed(&info);
                        return Some(Scrutinee::ErrTag(ErrPayloadVar {
                            command: info.command,
                            tags: info.tags,
                        }));
                    }
                    self.report_inline_unhandled(&info);
                }
                None
            }
            _ => self
                .check_expr(&unwrapped, scope, piped, policy)
                .map(|info| {
                    scope.mark_source_vars_consumed(&info);
                    Scrutinee::Result {
                        info,
                        narrowed_err: false,
                    }
                }),
        }
    }

    fn check_match_arms(
        &mut self,
        scrutinee: &Scrutinee,
        arms: &[MatchArm],
        match_line: usize,
        scope: &mut Scope,
        policy: ReturnPolicy,
    ) -> Option<ResultInfo> {
        let mut has_wildcard = false;
        let mut covers_ok = false;
        let mut covers_all_err = false;
        let mut covered_tags: BTreeSet<String> = BTreeSet::new();
        let mut unknown_tags: Vec<(String, usize)> = Vec::new();
        let mut branch_outcomes: Vec<(Scope, Option<ResultInfo>)> = Vec::new();

        let (cmd_name, declared_tags) = match scrutinee {
            Scrutinee::Result { info, .. } | Scrutinee::ResultTag { info, .. } => {
                (&info.command, &info.tags)
            }
            Scrutinee::ErrRecord(ep) | Scrutinee::ErrTag(ep) => (&ep.command, &ep.tags),
        };

        for arm in arms {
            let pat = &arm.pattern;
            let arm_line = self.prog.line_of(pat.span);
            let mut arm_scope = scope.child();

            // Guarded arms are NOT unconditional and never prove exhaustiveness.
            let unconditional = arm.guard.is_none();

            match scrutinee {
                Scrutinee::Result { info, .. } => {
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
                    for tag in &analysis.mentioned_err_tags {
                        if !declared_tags.contains(tag) {
                            unknown_tags.push((tag.clone(), arm_line));
                        }
                    }
                    // Bind inner `$e` error payload variable for guards and nested `match $e { ... }`.
                    if let Some(err_var) = analysis.err_binding {
                        let bound_tags = if analysis.err_tags.is_empty() {
                            info.tags.clone()
                        } else {
                            analysis.err_tags.clone()
                        };
                        arm_scope.bind_err_payload(
                            err_var,
                            ErrPayloadVar {
                                command: info.command.clone(),
                                tags: bound_tags,
                            },
                            true,
                        );
                    }
                }
                Scrutinee::ResultTag { .. } => {
                    let mut analysis = TagStringPatAnalysis::default();
                    analyze_tag_string_pattern(&pat.pattern, &mut analysis);
                    if unconditional {
                        if analysis.wildcard {
                            has_wildcard = true;
                        }
                        for tag in &analysis.tags {
                            match tag.as_str() {
                                "Ok" => covers_ok = true,
                                "Err" => covers_all_err = true,
                                _ => unknown_tags.push((tag.clone(), arm_line)),
                            }
                        }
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
                    for tag in &analysis.mentioned_tags {
                        if !declared_tags.contains(tag) {
                            unknown_tags.push((tag.clone(), arm_line));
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

            if let Some(g) = &arm.guard
                && let Some(rv) = self.check_expr(g, &mut arm_scope, None, policy)
            {
                self.report_inline_unhandled(&rv);
            }

            let arm_ret = self.check_expr(&arm.body, &mut arm_scope, None, policy);
            branch_outcomes.push((arm_scope, arm_ret));
        }

        for (tag, line) in unknown_tags {
            let known = match scrutinee {
                Scrutinee::ResultTag { .. } => "Ok, Err".to_string(),
                _ => format_tags(declared_tags),
            };
            self.diagnostics.push(PlanDiagnostic {
                level: "warn".into(),
                code: "unknown_error_variant".into(),
                message: format!(
                    "match arm references undeclared error variant `{tag}` for `{cmd_name}` (declared: [{known}])"
                ),
                line,
            });
        }

        let mut is_exhaustive = has_wildcard;
        if !has_wildcard {
            match scrutinee {
                Scrutinee::Result { narrowed_err, .. } => {
                    let mut missing_parts = Vec::new();
                    if !covers_ok && !*narrowed_err {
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
                    if missing_parts.is_empty() {
                        is_exhaustive = true;
                    } else {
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
                Scrutinee::ResultTag { narrowed_err, .. } => {
                    let mut missing_parts = Vec::new();
                    if !covers_ok && !*narrowed_err {
                        missing_parts.push("Ok".to_string());
                    }
                    if !covers_all_err {
                        let tags = format_tags(declared_tags);
                        missing_parts.push(format!("Err (error variants [{tags}])"));
                    }
                    if missing_parts.is_empty() {
                        is_exhaustive = true;
                    } else {
                        self.diagnostics.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "non_exhaustive_result_match".into(),
                            message: format!(
                                "non-exhaustive match on Result `_tag` from `{cmd_name}`: missing {} (Nushell silently returns nothing with exit code 0 when no arm matches)",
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
                    if missing_err.is_empty() {
                        is_exhaustive = true;
                    } else {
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

        self.merge_branches(scope, branch_outcomes, is_exhaustive)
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
                source_vars: BTreeSet::new(),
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
                source_vars: BTreeSet::new(),
            });
        }

        // A non-prelude local `def` shadowing a catalog binary name MUST NOT fall through to the
        // shadowed binary's error contract.
        if self.prog.local_decls.contains(&call.decl_id) && !self.is_prelude_decl(call.decl_id) {
            return None;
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
                            source_vars: BTreeSet::new(),
                        });
                    }
                    return None;
                }
                None => {
                    if self.is_prelude_decl(call.decl_id)
                        && let Some((cmd_label, script_tags)) =
                            self.resolve_sibling_script_errors(bin, &arg_strings)
                    {
                        return Some(ResultInfo {
                            command: cmd_label,
                            tags: script_tags,
                            line,
                            source_vars: BTreeSet::new(),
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
                ExternalArgument::Spread(_) => "<unknown>".into(),
            })
            .collect();
        let line = self.prog.line_of(expr.span);
        if let Some(cat_tags) = self.catalog.lookup_errors(&bin, &arg_strings) {
            if cat_tags.is_empty() {
                return None;
            }
            let sub_label: Vec<&str> = arg_strings
                .iter()
                .take_while(|a| !a.starts_with('-') && !a.starts_with('$') && *a != "<unknown>")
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
                source_vars: BTreeSet::new(),
            });
        }
        let (command, tags) = self.resolve_sibling_script_errors(&bin, &arg_strings)?;
        Some(ResultInfo {
            command,
            tags,
            line,
            source_vars: BTreeSet::new(),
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
                if word.starts_with('-') || word.starts_with('$') || word == "<unknown>" {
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
                && let Ok(parsed) = parse_catalog_kdl(&kdl, &sidecar_path)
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

    fn extract_err_payload(&self, expr: &Expression, scope: &Scope) -> Option<ErrPayloadVar> {
        let unwrapped = self.unwrap_single_expr(expr);
        match &unwrapped.expr {
            Expr::Var(vid) => scope.err_payloads.get(vid).cloned(),
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.extract_err_payload(&fcp.head, scope);
                }
                let tail_names = cell_path_string_names(&fcp.tail);
                if tail_names == ["error"]
                    && let Expr::Var(vid) = &fcp.head.expr
                    && let Some(r) = scope.results.get(vid)
                {
                    return Some(ErrPayloadVar {
                        command: r.info.command.clone(),
                        tags: r.info.tags.clone(),
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn extract_err_tag(&self, expr: &Expression, scope: &Scope) -> Option<ErrPayloadVar> {
        let unwrapped = self.unwrap_single_expr(expr);
        match &unwrapped.expr {
            Expr::Var(vid) => scope.err_tags.get(vid).cloned(),
            Expr::FullCellPath(fcp) => {
                if fcp.tail.is_empty() {
                    return self.extract_err_tag(&fcp.head, scope);
                }
                let tail_names = cell_path_string_names(&fcp.tail);
                if let Expr::Var(vid) = &fcp.head.expr {
                    if tail_names == ["_tag"]
                        && let Some(ep) = scope.err_payloads.get(vid)
                    {
                        return Some(ep.clone());
                    }
                    if tail_names == ["error", "_tag"]
                        && let Some(r) = scope.results.get(vid)
                    {
                        return Some(ErrPayloadVar {
                            command: r.info.command.clone(),
                            tags: r.info.tags.clone(),
                        });
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Detect `{ _tag: "Err", error: $e }`, `{ _tag: "Err", error: $r.error }`, or `{ _tag: "Err", error: { _tag: "Tag", ... } }` so propagation is checked against `#NUSAGE nusage-error`.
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
        if let Some(ep) = self.extract_err_payload(ev, scope) {
            return Some(ResultInfo {
                command: ep.command,
                tags: ep.tags,
                line,
                source_vars: BTreeSet::new(),
            });
        }
        if let Expr::Record(inner) = &self.unwrap_single_expr(ev).expr {
            for item in inner {
                if let RecordItem::Pair(k, v) = item
                    && static_literal_string(k).as_deref() == Some("_tag")
                    && let Some(tag) = static_literal_string(v)
                {
                    return Some(ResultInfo {
                        command: "Err literal".into(),
                        tags: BTreeSet::from([tag]),
                        line,
                        source_vars: BTreeSet::new(),
                    });
                }
            }
        }
        None
    }

    fn classify_tag_check(&self, expr: &Expression, scope: &Scope) -> Option<TagCheck> {
        let unwrapped = self.unwrap_single_expr(expr);
        match &unwrapped.expr {
            Expr::UnaryNot(inner) => match self.classify_tag_check(inner, scope)? {
                TagCheck::IsErr(v) => Some(TagCheck::IsOk(v)),
                TagCheck::IsOk(v) => Some(TagCheck::IsErr(v)),
                TagCheck::Other(v) => Some(TagCheck::Other(v)),
            },
            Expr::BinaryOp(lhs, op, rhs) => {
                let cmp = match &op.expr {
                    Expr::Operator(Operator::Comparison(c)) => Some(*c),
                    _ => None,
                };
                if let Some(c @ (Comparison::Equal | Comparison::NotEqual)) = cmp {
                    let pair = self
                        .result_tag_var(lhs, scope)
                        .and_then(|vid| static_literal_string(rhs).map(|s| (vid, s)))
                        .or_else(|| {
                            self.result_tag_var(rhs, scope)
                                .and_then(|vid| static_literal_string(lhs).map(|s| (vid, s)))
                        });
                    if let Some((vid, tag)) = pair {
                        return Some(match (c, tag.as_str()) {
                            (Comparison::Equal, "Err") | (Comparison::NotEqual, "Ok") => {
                                TagCheck::IsErr(vid)
                            }
                            (Comparison::Equal, "Ok") | (Comparison::NotEqual, "Err") => {
                                TagCheck::IsOk(vid)
                            }
                            _ => TagCheck::Other(vid),
                        });
                    }
                }
                self.classify_tag_check(lhs, scope)
                    .or_else(|| self.classify_tag_check(rhs, scope))
                    .map(|c| match c {
                        TagCheck::IsErr(v) | TagCheck::IsOk(v) | TagCheck::Other(v) => {
                            // Compound boolean expression (e.g. `and`/`or`): not a pure guard.
                            TagCheck::Other(v)
                        }
                    })
            }
            _ => self.result_tag_var(unwrapped, scope).map(TagCheck::Other),
        }
    }

    fn result_tag_var(&self, expr: &Expression, scope: &Scope) -> Option<VarId> {
        let unwrapped = self.unwrap_single_expr(expr);
        if let Expr::FullCellPath(fcp) = &unwrapped.expr
            && let Expr::Var(vid) = &fcp.head.expr
            && scope.results.contains_key(vid)
            && cell_path_string_names(&fcp.tail) == ["_tag"]
        {
            return Some(*vid);
        }
        None
    }

    fn if_chain_has_final_else(&self, else_e: Option<&Expression>) -> bool {
        let Some(mut cur) = else_e else {
            return false;
        };
        loop {
            cur = match &cur.expr {
                Expr::Keyword(kw) => &kw.expr,
                Expr::AttributeBlock(ab) => &ab.item,
                _ => cur,
            };
            if let Expr::Call(call) = &cur.expr
                && self.prog.working_set.get_decl(call.decl_id).name() == "if"
            {
                match call.positional_iter().nth(2) {
                    Some(next_else) => cur = next_else,
                    None => return false,
                }
            } else {
                return true;
            }
        }
    }

    fn expr_diverges(&self, expr: &Expression) -> bool {
        match &expr.expr {
            Expr::AttributeBlock(ab) => self.expr_diverges(&ab.item),
            Expr::Keyword(kw) => self.expr_diverges(&kw.expr),
            Expr::Collect(_, inner) => self.expr_diverges(inner),
            Expr::Block(bid) | Expr::Subexpression(bid) => {
                let blk = self.prog.working_set.get_block(*bid);
                blk.pipelines
                    .iter()
                    .any(|p| p.elements.iter().any(|e| self.expr_diverges(&e.expr)))
            }
            Expr::Call(call) => {
                let name = self.prog.working_set.get_decl(call.decl_id).name();
                match name {
                    "return" | "error make" | "exit" => true,
                    "if" => {
                        let then_e = call.positional_iter().nth(1);
                        let else_e = call.positional_iter().nth(2);
                        then_e.is_some_and(|e| self.expr_diverges(e))
                            && else_e.is_some_and(|e| self.expr_diverges(e))
                    }
                    "match" => {
                        if let Some(arms) = call.positional_iter().nth(1)
                            && let Expr::MatchBlock(arm_list) = &arms.expr
                        {
                            !arm_list.is_empty()
                                && arm_list.iter().any(MatchArm::is_wildcard)
                                && arm_list.iter().all(|arm| self.expr_diverges(&arm.body))
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn extract_closure_block_id(&self, expr: &Expression) -> Option<nu_protocol::BlockId> {
        let unwrapped = self.unwrap_single_expr(expr);
        match &unwrapped.expr {
            Expr::Closure(bid) => Some(*bid),
            _ => None,
        }
    }

    fn unwrap_single_expr<'b>(&'b self, mut expr: &'b Expression) -> &'b Expression {
        loop {
            match &expr.expr {
                Expr::AttributeBlock(ab) => expr = &ab.item,
                Expr::Keyword(kw) => expr = &kw.expr,
                Expr::FullCellPath(fcp) if fcp.tail.is_empty() => expr = &fcp.head,
                Expr::Subexpression(bid) | Expr::Block(bid) => {
                    let blk = self.prog.working_set.get_block(*bid);
                    if blk.pipelines.len() == 1 && blk.pipelines[0].elements.len() == 1 {
                        expr = &blk.pipelines[0].elements[0].expr;
                    } else {
                        return expr;
                    }
                }
                _ => return expr,
            }
        }
    }

    fn check_propagated(&mut self, rv: &ResultInfo) {
        let missing: Vec<&str> = rv
            .tags
            .iter()
            .filter(|t| !self.active_errors.contains(*t))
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

fn merge_outer_mut_results_pure(outer: &mut Scope, child: &Scope) {
    for (vid, rv) in &child.results {
        if !child.declared_in_scope.contains(vid) {
            if let Some(existing) = outer.results.get_mut(vid) {
                existing.info.tags.extend(rv.info.tags.iter().cloned());
                if !rv.consumed {
                    existing.consumed = false;
                }
            } else {
                outer.results.insert(*vid, rv.clone());
            }
        }
    }
    for (vid, ep) in &child.err_payloads {
        if !child.declared_in_scope.contains(vid) {
            outer.err_payloads.insert(*vid, ep.clone());
        }
    }
    for (vid, et) in &child.err_tags {
        if !child.declared_in_scope.contains(vid) {
            outer.err_tags.insert(*vid, et.clone());
        }
    }
}

fn redirects_stdout_to_file(redir: &PipelineRedirection) -> bool {
    match redir {
        PipelineRedirection::Single { source, target } => {
            matches!(
                source,
                RedirectionSource::Stdout | RedirectionSource::StdoutAndStderr
            ) && matches!(target, RedirectionTarget::File { .. })
        }
        PipelineRedirection::Separate { out, .. } => matches!(out, RedirectionTarget::File { .. }),
    }
}

fn cell_path_string_names(tail: &[PathMember]) -> Vec<&str> {
    tail.iter()
        .filter_map(|m| match m {
            PathMember::String { val, .. } => Some(val.as_str()),
            _ => None,
        })
        .collect()
}

fn extract_assigned_var(expr: &Expression) -> Option<VarId> {
    match &expr.expr {
        Expr::Var(vid) | Expr::VarDecl(vid) => Some(*vid),
        Expr::FullCellPath(fcp) if fcp.tail.is_empty() => extract_assigned_var(&fcp.head),
        _ => None,
    }
}

/// Whether a record pattern's `field` always matches: a `..$rest`, or an optional field that takes any value.
fn is_unconstrained_field(field: &MatchPattern) -> bool {
    match &field.pattern {
        Pattern::Rest(_) | Pattern::IgnoreRest => true,
        Pattern::Optional { pattern, .. } => pattern.is_wildcard(),
        _ => false,
    }
}

/// The pattern a present field is matched against: `$x?` and `$x = default` test only what they wrap.
fn present_pattern(pat: &MatchPattern) -> &Pattern {
    match &pat.pattern {
        Pattern::Optional { pattern, .. } => present_pattern(pattern),
        pattern => pattern,
    }
}

#[derive(Default)]
struct ResultPatAnalysis {
    wildcard: bool,
    ok: bool,
    all_err: bool,
    err_tags: BTreeSet<String>,
    mentioned_err_tags: BTreeSet<String>,
    err_binding: Option<VarId>,
}

fn analyze_result_pattern(pat: &Pattern, out: &mut ResultPatAnalysis) {
    match pat {
        Pattern::IgnoreValue | Pattern::Variable(_) => {
            out.wildcard = true;
        }
        Pattern::Or(subpats) => {
            for sub in subpats {
                analyze_result_pattern(&sub.pattern, out);
            }
        }
        Pattern::Record(fields) => {
            if fields.iter().all(|(_, p)| is_unconstrained_field(p)) {
                out.wildcard = true;
                return;
            }
            let tag_pat = fields.iter().find(|(k, _)| k == "_tag").map(|(_, p)| p);
            let value_pat = fields.iter().find(|(k, _)| k == "value").map(|(_, p)| p);
            let err_pat = fields.iter().find(|(k, _)| k == "error").map(|(_, p)| p);
            let has_unknown_fields = fields.iter().any(|(k, p)| {
                !matches!(k.as_str(), "_tag" | "value" | "error") && !is_unconstrained_field(p)
            });

            let Some(tag_pat) = tag_pat else {
                return;
            };
            let mut tags = TagStringPatAnalysis::default();
            analyze_tag_string_pattern(present_pattern(tag_pat), &mut tags);
            if tags.wildcard {
                if value_pat.is_none() && err_pat.is_none() && !has_unknown_fields {
                    out.wildcard = true;
                }
                return;
            }
            if tags.tags.contains("Ok")
                && err_pat.is_none()
                && !has_unknown_fields
                && value_pat.is_none_or(MatchPattern::is_wildcard)
            {
                out.ok = true;
            }
            if tags.tags.contains("Err") && value_pat.is_none() && !has_unknown_fields {
                match err_pat {
                    None => out.all_err = true,
                    Some(ep) => match present_pattern(ep) {
                        Pattern::IgnoreValue => out.all_err = true,
                        Pattern::Variable(vid) => {
                            out.all_err = true;
                            out.err_binding = Some(*vid);
                        }
                        pattern @ (Pattern::Record(_) | Pattern::Or(_)) => {
                            let mut inner = ErrRecordPatAnalysis::default();
                            analyze_err_record_pattern(pattern, &mut inner);
                            if inner.wildcard {
                                out.all_err = true;
                            }
                            out.err_tags.extend(inner.tags);
                            out.mentioned_err_tags.extend(inner.mentioned_tags);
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
    mentioned_tags: BTreeSet<String>,
}

fn analyze_err_record_pattern(pat: &Pattern, out: &mut ErrRecordPatAnalysis) {
    match pat {
        Pattern::IgnoreValue | Pattern::Variable(_) => {
            out.wildcard = true;
        }
        Pattern::Or(subpats) => {
            for sub in subpats {
                analyze_err_record_pattern(&sub.pattern, out);
            }
        }
        Pattern::Record(fields) => {
            if fields.iter().all(|(_, p)| is_unconstrained_field(p)) {
                out.wildcard = true;
                return;
            }
            let tag_pat = fields.iter().find(|(k, _)| k == "_tag").map(|(_, p)| p);
            let data_pat = fields.iter().find(|(k, _)| k == "data").map(|(_, p)| p);
            let has_unknown_fields = fields
                .iter()
                .any(|(k, p)| !matches!(k.as_str(), "_tag" | "data") && !is_unconstrained_field(p));
            let subfields_irrefutable =
                !has_unknown_fields && data_pat.is_none_or(MatchPattern::is_wildcard);

            match tag_pat {
                None => {
                    // Without `_tag`, only `{}` (handled above) or `{ data: <irrefutable> }`
                    // matches all error records unconditionally.
                    if subfields_irrefutable {
                        out.wildcard = true;
                    }
                }
                Some(tp) => {
                    let mut inner = TagStringPatAnalysis::default();
                    analyze_tag_string_pattern(present_pattern(tp), &mut inner);
                    out.mentioned_tags.extend(inner.tags.iter().cloned());
                    if subfields_irrefutable {
                        if inner.wildcard {
                            out.wildcard = true;
                        }
                        out.tags.extend(inner.tags);
                    }
                }
            }
        }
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
        Pattern::Or(subpats) => {
            for sub in subpats {
                analyze_tag_string_pattern(&sub.pattern, out);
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
            x.source_vars.extend(y.source_vars);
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
    fn catches_ok_only_match_hazard() {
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
    fn record_rest_optional_and_destructuring_patterns_are_understood() {
        let cat = catalog_with_tool();
        for src in [
            "match (tool check) {\n    {_tag: \"Ok\", ..$rest} => $rest\n    {_tag: \"Err\", ..$rest} => $rest\n}\n",
            "match (tool check) {\n    {_tag: \"Ok\", $value = 1} => $value\n    {_tag: \"Err\", $error = 1} => $error\n}\n",
        ] {
            let diags = check_script_errors(src, None, &[], &cat);
            assert!(diags.is_empty(), "{src}: {diags:?}");
        }

        let ok_only = "match (tool check) {\n    {_tag: \"Ok\", ..$rest} => $rest\n}\n";
        let diags = check_script_errors(ok_only, None, &[], &cat);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, "non_exhaustive_result_match");

        // Overwriting an unhandled Result by destructuring discards it, as `$r = 1` does.
        let overwritten = "mut r = (tool check)\n{$r} = {r: 1}\n$r\n";
        let diags = check_script_errors(overwritten, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );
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

    #[test]
    fn fixes_error_checker_false_negatives() {
        let cat = catalog_with_tool();

        // 1. Top-level `$in` (`Expr::Collect` root wrapper) must still check Result errors.
        let in_script = r#"#!/usr/bin/env nus
let _x = $in
let r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
}
"#;
        let diags = check_script_errors(in_script, None, &[], &cat);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"),
            "root Expr::Collect must not hide non-exhaustive match: {diags:?}"
        );

        // 2. Bare `$r` reads (`print`, list, record, `ignore`) must NOT mark `$r` handled.
        for bad_read in [
            "let r = (tool check)\nprint $r\n\"done\"\n",
            "let r = (tool check)\nlet xs = [$r]\n\"done\"\n",
            "let r = (tool check)\nlet rec = {a: $r}\n\"done\"\n",
            "let r = (tool check)\nignore $r\n\"done\"\n",
        ] {
            let diags = check_script_errors(bad_read, None, &[], &cat);
            assert!(
                diags.iter().any(|d| d.code == "unhandled_expected_error"),
                "expected unhandled_expected_error for `{bad_read}`, got {diags:?}"
            );
        }

        // 3. Inline `(tool check).value` must be caught.
        let inline_field = "let v = (tool check).value\n$v\n";
        let diags = check_script_errors(inline_field, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        // 4. `else if` chain without a final `else` must be rejected.
        let else_if_no_else = r#"
let r = (tool check)
if $r._tag == "Ok" {
    $r.value
} else if $r._tag == "Err" {
    "err"
}
"#;
        let diags = check_script_errors(else_if_no_else, None, &[], &cat);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"),
            "{diags:?}"
        );

        // 5. Non-`main` subcommand handlers enforce per-subcommand `#NUSAGE nusage-error`.
        let subcmd_script = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "deploy"
#USAGE cmd "verify"
#NUSAGE cmd "verify" {
#NUSAGE   nusage-error "ValidationFailed"
#NUSAGE   nusage-error "NotFound"
#NUSAGE }

export def deploy [usage] {
    tool check
}

export def verify [usage] {
    tool check
}
"#;
        let diags = check_script_errors(subcmd_script, None, &[], &cat);
        assert_eq!(diags.len(), 1, "only `deploy` should fail: {diags:?}");
        assert_eq!(diags[0].code, "undeclared_propagated_error");

        let nu_main_sub = "def \"main sub\" [] {\n    tool check\n}\n";
        let diags = check_script_errors(nu_main_sub, None, &[], &cat);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "undeclared_propagated_error"),
            "{diags:?}"
        );

        // 6. Pass-1 helper inference across `if`, `match`, `try`, and early `return`.
        for helper_src in [
            "def h [c] { if $c { tool check } else { { _tag: \"Ok\", value: 1 } } }\nh true\n\"done\"\n",
            "def h [x] { match $x { 1 => (tool check), _ => { _tag: \"Ok\", value: 1 } } }\nh 1\n\"done\"\n",
            "def h [] { try { tool check } catch { { _tag: \"Ok\", value: 1 } } }\nh\n\"done\"\n",
            "def h [c] { if $c { return (tool check) }; { _tag: \"Ok\", value: 1 } }\nh true\n\"done\"\n",
        ] {
            let diags = check_script_errors(helper_src, None, &[], &cat);
            assert!(
                diags.iter().any(|d| d.code == "unhandled_expected_error"),
                "helper return not inferred for `{helper_src}`: {diags:?}"
            );
        }

        // 7. Refutable sub-patterns in `match` must NOT count as exhaustive.
        let refutable_ok = r#"
match (tool check) {
    { _tag: "Ok", value: 42 } => 42
    { _tag: "Err", error: $_ } => 0
}
"#;
        let diags = check_script_errors(refutable_ok, None, &[], &cat);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"),
            "{diags:?}"
        );

        let refutable_err_data = r#"
match (tool check) {
    { _tag: "Ok", value: $v } => $v
    { _tag: "Err", error: { _tag: "ValidationFailed", data: "only-one" } } => 1
    { _tag: "Err", error: { _tag: "NotFound", data: $_ } } => 2
}
"#;
        let diags = check_script_errors(refutable_err_data, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "non_exhaustive_result_match"
                && d.message.contains("ValidationFailed")),
            "{diags:?}"
        );

        // 8. Branch-sensitive consumption and loop non-propagation.
        let one_branch_only = r#"
let r = (tool check)
if true {
    match $r { { _tag: "Ok", value: $v } => $v, _ => null }
} else {
    "forgot"
}
"#;
        let diags = check_script_errors(one_branch_only, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        let loop_only = r#"
let r = (tool check)
for _ in [1] {
    match $r { { _tag: "Ok", value: $v } => $v, _ => null }
}
"#;
        let diags = check_script_errors(loop_only, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        // 9. Closure tails returning unhandled Results.
        let closure_tail = "[1 2] | each { |x| tool check }\n";
        let diags = check_script_errors(closure_tail, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        let closure_return = "[1 2] | each { |x| return (tool check) }\n";
        let diags = check_script_errors(closure_return, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        // 10. `let e = $r.error` tracking and `mut r` reassignments.
        let let_e_err = r#"
let r = (tool check)
if $r._tag == "Err" {
    let e = $r.error
    match $e {
        { _tag: "ValidationFailed" } => "bad"
    }
} else {
    $r.value
}
"#;
        let diags = check_script_errors(let_e_err, None, &[], &cat);
        assert!(
            diags
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match" && d.message.contains("NotFound")),
            "{diags:?}"
        );

        let mut_overwrite = "mut r = (tool check)\n$r = \"ok\"\n$r\n";
        let diags = check_script_errors(mut_overwrite, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        let mut_assign_unhandled = "mut r = null\n$r = (tool check)\n\"done\"\n";
        let diags = check_script_errors(mut_assign_unhandled, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        // 11. Redirecting a Result to a file discards its errors.
        let redir_discard = "tool check o> out.txt\n\"done\"\n";
        let diags = check_script_errors(redir_discard, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );
    }

    #[test]
    fn fixes_error_checker_false_positives() {
        let cat = catalog_with_tool();

        // 1. Piping into a local helper `def` or pass-through combinator (`tee`, `do`).
        let helper_pipe = r#"
def handle-result [] {
    match $in {
        { _tag: "Ok", value: $v } => $v
        _ => null
    }
}
tool check | handle-result
"#;
        let diags = check_script_errors(helper_pipe, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        let tee_pipe = r#"
tool check | tee { print "logged" } | match $in {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
"#;
        let diags = check_script_errors(tee_pipe, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        let do_pipe = r#"
tool check | do {
    match $in {
        { _tag: "Ok", value: $v } => $v
        _ => null
    }
}
"#;
        let diags = check_script_errors(do_pipe, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        // 2. Early-return guard clauses.
        let err_guard_return = r#"#!/usr/bin/env nus
#NUSAGE nusage-error "ValidationFailed"
#NUSAGE nusage-error "NotFound"
let r = (tool check)
if $r._tag == "Err" { return $r }
$r.value
"#;
        let diags = check_script_errors(err_guard_return, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        let err_guard_abort = r#"
let r = (tool check)
if $r._tag != "Ok" { error make { msg: "failed" } }
$r.value
"#;
        let diags = check_script_errors(err_guard_abort, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        let ok_guard_fallthrough = r#"
let r = (tool check)
if $r._tag == "Ok" { return $r.value }
match $r.error {
    { _tag: "ValidationFailed" } => "bad"
    { _tag: "NotFound" } => "missing"
}
"#;
        let diags = check_script_errors(ok_guard_fallthrough, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        // 3. `match $r._tag { "Ok" => ..., "Err" => ... }` and `match (tool check)._tag`.
        let match_tag = r#"
let r = (tool check)
match $r._tag {
    "Ok" => $r.value
    "Err" => null
}
"#;
        let diags = check_script_errors(match_tag, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        let match_inline_tag = r#"
match (tool check)._tag {
    "Ok" => "good"
    "Err" => "bad"
}
"#;
        let diags = check_script_errors(match_inline_tag, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");

        // 4. Local `def` shadowing a catalog binary does NOT inherit the binary's error contract.
        let shadowed = r#"
def "tool check" [] {
    "local plain value"
}
tool check
"done"
"#;
        let diags = check_script_errors(shadowed, None, &[], &cat);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn helper_ignoring_in_and_branch_reassigned_mut_result_are_caught() {
        let cat = catalog_with_tool();

        // 1. Helper that ignores `$in` must NOT silently consume a piped Result.
        let discard_helper = r#"
def discard [] { "done" }
tool check | discard
"#;
        let diags = check_script_errors(discard_helper, None, &[], &cat);
        assert!(
            diags.iter().any(|d| d.code == "unhandled_expected_error"),
            "{diags:?}"
        );

        // Forwarding helper (`$in`) must still require the caller to handle the Result.
        let forward_discard = r#"
def forward [] { $in }
tool check | forward
"done"
"#;
        let diags_fwd = check_script_errors(forward_discard, None, &[], &cat);
        assert!(
            diags_fwd
                .iter()
                .any(|d| d.code == "unhandled_expected_error"),
            "{diags_fwd:?}"
        );
        let forward_handled = r#"
def forward [] { $in }
tool check | forward | match $in {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
"#;
        assert!(check_script_errors(forward_handled, None, &[], &cat).is_empty());

        // 2. Branch join must preserve a newly-assigned `mut` Result even when the outer `mut`
        //    binding was already consumed before the `if`.
        let mut_branch_reassign = r#"
mut r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
if ($env.FLAG? == "1") {
    $r = (tool check)
}
"done"
"#;
        let diags_mut = check_script_errors(mut_branch_reassign, None, &[], &cat);
        assert!(
            diags_mut
                .iter()
                .any(|d| d.code == "unhandled_expected_error"),
            "{diags_mut:?}"
        );

        // Handling `$r` again after the branch satisfies the checker.
        let mut_branch_rehandled = r#"
mut r = (tool check)
match $r {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
if ($env.FLAG? == "1") {
    $r = (tool check)
}
match $r {
    { _tag: "Ok", value: $v } => $v
    _ => null
}
"#;
        assert!(check_script_errors(mut_branch_rehandled, None, &[], &cat).is_empty());
    }
}
