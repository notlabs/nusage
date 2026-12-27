//! Static exit-expression extraction over `nu_protocol::ast` for typed script output checking.
//!
//! Walks a script's entrypoint (`handler`, `main`, or top-level block) to collect every statically reachable return expression (tail expressions, `if`/`match`/`try` branches, and explicit `return` statements), along with `nu_parser`'s inferred [`Type`], constant literal [`Value`] when pure, and parsed `Ok`/`Err` `Result` record literal structure when present.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use nu_protocol::ast::{
    Block, Expr, Expression, ListItem, MatchArm, Operator, RecordItem, Traverse,
};
use nu_protocol::engine::StateWorkingSet;
use nu_protocol::{Record, Span, Type, Unit, Value, VarId};

use super::analyze::static_literal_string;
use super::{ParsedProgram, build_engine, parse_program_with_header};

/// One statically reachable exit expression from a script's entrypoint.
#[derive(Debug, Clone)]
pub struct ExitReturn {
    /// 1-based line number in the original script source.
    pub line: usize,
    /// Static Nushell type inferred by `nu_parser` (refined for record literals).
    pub ty: Type,
    /// Concrete constant value when the expression is a pure literal or `let`-bound constant.
    pub literal: Option<Value>,
    /// Extracted `Ok`/`Err` structure when the expression is a `Result` record literal.
    pub result_literal: Option<ResultLiteral>,
}

/// Structure of a literal `Result` record (`{_tag: "Ok", value: ...}` or `{_tag: "Err", error: ...}`).
#[derive(Debug, Clone)]
pub enum ResultLiteral {
    Ok {
        value_line: usize,
        value_ty: Type,
        value_literal: Option<Value>,
    },
    Err {
        tag: Option<String>,
        data_line: usize,
        data_ty: Type,
        data_literal: Option<Value>,
    },
    Malformed {
        reason: String,
    },
}

/// Parse `parse_source` (typically with line 0 replaced by the `$usage` prelude) and collect statically reachable exit returns of the script's entrypoint.
///
/// Returns an empty list if the script has Nushell parse errors so editors and checkers do not emit spurious output-type diagnostics on syntactically incomplete code.
pub fn collect_exit_returns(
    parse_source: &str,
    header_source: &str,
    file: Option<&Path>,
    handler: Option<&str>,
    nu_lib_dirs: &[PathBuf],
) -> Vec<ExitReturn> {
    let engine = build_engine(file, nu_lib_dirs);
    let prog = parse_program_with_header(&engine, parse_source, header_source, file);
    if !prog.working_set.parse_errors.is_empty() {
        return Vec::new();
    }
    let has_prelude = parse_source != header_source;
    collect_from_program(&prog, handler, has_prelude)
}

pub(crate) fn collect_from_program(
    prog: &ParsedProgram<'_>,
    handler: Option<&str>,
    has_prelude: bool,
) -> Vec<ExitReturn> {
    let is_prelude_decl = |decl_id: nu_protocol::DeclId| -> bool {
        has_prelude
            && prog
                .working_set
                .get_decl(decl_id)
                .block_id()
                .and_then(|bid| prog.working_set.get_block(bid).span)
                .is_some_and(|s| prog.line_of(s) == 1)
    };

    let target_block: Option<Block> = if let Some(name) = handler.filter(|h| *h != "main") {
        prog.working_set
            .find_decl(name.as_bytes())
            .filter(|id| prog.local_decls.contains(id) && !is_prelude_decl(*id))
            .and_then(|id| prog.working_set.get_decl(id).block_id())
            .map(|bid| (**prog.working_set.get_block(bid)).clone())
    } else if let Some(main_id) = prog.entrypoint_decl.filter(|id| !is_prelude_decl(*id)) {
        prog.working_set
            .get_decl(main_id)
            .block_id()
            .map(|bid| (**prog.working_set.get_block(bid)).clone())
    } else {
        None
    };

    let mut collector = Collector {
        prog,
        consts: HashMap::new(),
        loosened: HashMap::new(),
        loop_break: false,
        exits: Vec::new(),
    };

    if let Some(block) = target_block {
        collector.loosen_assigned(&block);
        collector.walk_block(&block, false, false, true);
    } else {
        let root = (*prog.root_block).clone();
        collector.loosen_assigned(&root);
        collector.walk_block(&root, true, has_prelude, true);
    }

    collector.exits
}

struct Collector<'a> {
    prog: &'a ParsedProgram<'a>,
    consts: HashMap<VarId, Value>,
    /// Variables whose columns can differ from the ones in their parsed type.
    /// The flag is set when the variable may not even hold a record or table any more.
    loosened: HashMap<VarId, bool>,
    loop_break: bool,
    exits: Vec<ExitReturn>,
}

impl Collector<'_> {
    /// Find every variable whose columns an assignment in `block` can change, directly or through another variable.
    /// This runs before any exit is typed, because a loop can reach a `return` after an assignment that stands below it.
    fn loosen_assigned(&mut self, block: &Block) {
        let working_set = &self.prog.working_set;
        let mut writes = Vec::new();
        block.flat_map(
            working_set,
            &|expr| write_of(working_set, expr).into_iter().collect(),
            &mut writes,
        );
        // A write can depend on a variable that a later write loosens.
        let mut changed = true;
        while changed {
            changed = false;
            for write in &writes {
                let Some(anything) = self.loosened_by(write) else {
                    continue;
                };
                let known = self.loosened.get(&write.var).copied();
                if known.is_none_or(|known| anything && !known) {
                    self.loosened.insert(write.var, anything);
                    changed = true;
                }
            }
        }
    }

    fn loosened_by(&self, write: &Write<'_>) -> Option<bool> {
        let Some(before) = write.before else {
            return Some(false);
        };
        if !has_columns(before) || (write.declares && self.loosened_in(write.value).is_none()) {
            return None;
        }
        let after = self.expr_type(write.value);
        (after != *before).then_some(write.whole && after == Type::Any)
    }

    /// Whether `expr` reads a loosened variable, and if so, whether one of them may hold anything.
    fn loosened_in(&self, expr: &Expression) -> Option<bool> {
        if self.loosened.is_empty() {
            return None;
        }
        let mut found = Vec::new();
        expr.flat_map(
            &self.prog.working_set,
            &|e| match &e.expr {
                Expr::Var(vid) => self.loosened.get(vid).copied().into_iter().collect(),
                _ => Vec::new(),
            },
            &mut found,
        );
        found.into_iter().reduce(|a, b| a || b)
    }

    fn walk_block(
        &mut self,
        block: &Block,
        skip_preamble: bool,
        skip_line_one: bool,
        is_tail: bool,
    ) -> bool {
        let preamble_end = self.prog.base_offset + self.prog.preamble_len;
        let after_preamble: Vec<_> = block
            .pipelines
            .iter()
            .filter(|p| {
                let Some(first) = p.elements.first() else {
                    return false;
                };
                !(skip_preamble && first.expr.span.end <= preamble_end)
            })
            .collect();
        if skip_preamble
            && after_preamble.len() == 1
            && after_preamble[0].elements.len() == 1
            && let Expr::Collect(_, inner) = &after_preamble[0].elements[0].expr.expr
            && let Expr::Block(bid) | Expr::Subexpression(bid) = inner.expr
        {
            let inner_blk = self.prog.working_set.get_block(bid).clone();
            return self.walk_block(&inner_blk, true, skip_line_one, is_tail);
        }
        let pipelines: Vec<_> = after_preamble
            .into_iter()
            .filter(|p| {
                let Some(first) = p.elements.first() else {
                    return false;
                };
                !(skip_line_one && self.prog.line_of(first.expr.span) == 1)
            })
            .collect();

        if pipelines.is_empty() {
            if is_tail {
                let line = block.span.map(|s| self.prog.line_of(s)).unwrap_or(1);
                self.exits.push(ExitReturn {
                    line,
                    ty: Type::Nothing,
                    literal: Some(Value::nothing(Span::unknown())),
                    result_literal: None,
                });
            }
            return false;
        }

        for (idx, pipeline) in pipelines.iter().enumerate() {
            let stmt_is_tail = is_tail && idx + 1 == pipelines.len();
            if self.walk_pipeline(pipeline, stmt_is_tail) {
                return true;
            }
        }
        false
    }

    fn walk_pipeline(&mut self, pipeline: &nu_protocol::ast::Pipeline, is_tail: bool) -> bool {
        if pipeline.elements.is_empty() {
            return false;
        }
        if pipeline.elements.len() == 1 {
            return self.walk_expr(&pipeline.elements[0].expr, is_tail);
        }
        // Multi-stage pipeline: scan earlier stages for `return`, then evaluate tail stage type.
        for elem in &pipeline.elements[..pipeline.elements.len() - 1] {
            if self.walk_expr(&elem.expr, false) {
                return true;
            }
        }
        let last = &pipeline.elements[pipeline.elements.len() - 1].expr;
        self.scan_returns_in_expr(last);
        if self.is_diverging(last) {
            return true;
        }
        if !is_tail {
            return false;
        }
        let ty = self.expr_type(last);
        self.exits.push(ExitReturn {
            line: self.prog.line_of(last.span),
            ty,
            literal: None,
            result_literal: None,
        });
        false
    }

    fn walk_expr(&mut self, expr: &Expression, is_tail: bool) -> bool {
        match &expr.expr {
            Expr::Call(call) => {
                let name = self
                    .prog
                    .working_set
                    .get_decl(call.decl_id)
                    .name()
                    .to_string();
                match name.as_str() {
                    "def" | "export def" | "alias" | "export alias" | "use" | "export use"
                    | "module" | "export module" | "extern" | "export extern" | "overlay use" => {
                        if is_tail {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        return false;
                    }
                    "let" | "const" => {
                        let lhs = call.positional_iter().next().and_then(extract_var_decl);
                        if let Some(rhs) = call.positional_iter().nth(1) {
                            self.scan_returns_in_expr(rhs);
                            if let (Some(vid), Some(val)) = (lhs, self.eval_const(rhs)) {
                                self.consts.insert(vid, val);
                            } else if let Some(vid) = lhs {
                                self.consts.remove(&vid);
                            }
                        }
                        if is_tail {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        return false;
                    }
                    "mut" => {
                        if let Some(vid) = call.positional_iter().next().and_then(extract_var_decl)
                        {
                            self.consts.remove(&vid);
                        }
                        if let Some(rhs) = call.positional_iter().nth(1) {
                            self.scan_returns_in_expr(rhs);
                        }
                        if is_tail {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        return false;
                    }
                    "return" => {
                        if let Some(arg) = call.positional_iter().next() {
                            self.walk_expr(arg, true);
                        } else {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        return true;
                    }
                    "error make" | "exit" => {
                        // Diverging statement: never produces a normal return value.
                        return true;
                    }
                    "if" => {
                        let pos: Vec<&Expression> = call.positional_iter().collect();
                        if let Some(cond) = pos.first() {
                            self.scan_returns_in_expr(cond);
                        }
                        let saved = self.consts.clone();
                        let then_term = pos
                            .get(1)
                            .is_some_and(|then_expr| self.walk_branch_expr(then_expr, is_tail));
                        self.consts = saved.clone();
                        let else_term = if let Some(else_expr) = pos.get(2) {
                            self.walk_branch_expr(else_expr, is_tail)
                        } else {
                            if is_tail {
                                // `if cond { ... }` with no `else` yields `nothing` when condition is false.
                                self.exits.push(ExitReturn {
                                    line: self.prog.line_of(expr.span),
                                    ty: Type::Nothing,
                                    literal: Some(Value::nothing(Span::unknown())),
                                    result_literal: None,
                                });
                            }
                            false
                        };
                        self.consts = saved;
                        return then_term && else_term;
                    }
                    "match" => {
                        let pos: Vec<&Expression> = call.positional_iter().collect();
                        if let Some(scrut) = pos.first() {
                            self.scan_returns_in_expr(scrut);
                        }
                        let saved = self.consts.clone();
                        let mut terminates = false;
                        if let Some(arms_expr) = pos.get(1)
                            && let Expr::MatchBlock(arms) = &arms_expr.expr
                        {
                            let has_catchall = arms.iter().any(MatchArm::is_wildcard);
                            let mut all_term = !arms.is_empty();
                            for arm in arms {
                                self.consts = saved.clone();
                                all_term &= self.walk_branch_expr(&arm.body, is_tail);
                            }
                            terminates = has_catchall && all_term;
                        }
                        self.consts = saved;
                        return terminates;
                    }
                    "try" => {
                        let pos: Vec<&Expression> = call.positional_iter().collect();
                        let saved = self.consts.clone();
                        let exits_before = self.exits.len();
                        let try_term = pos
                            .first()
                            .is_some_and(|try_expr| self.walk_branch_expr(try_expr, is_tail));
                        // Without a `catch`, a body that only an error can end yields `nothing`.
                        if is_tail
                            && try_term
                            && pos.len() == 1
                            && self.exits.len() == exits_before
                            && !self.calls_exit(pos[0])
                        {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        self.consts = saved.clone();
                        let catch_term = if let Some(catch_expr) = pos.get(1) {
                            self.walk_branch_expr(catch_expr, is_tail)
                        } else {
                            false
                        };
                        self.consts = saved;
                        return try_term && catch_term;
                    }
                    "do" => {
                        // A `return` inside `do { ... }` exits only the closure, not the enclosing script.
                        // Collect the closure's exits only when `do` itself is in tail position.
                        let mut pos = call.positional_iter();
                        let first = pos.next();
                        for extra in pos {
                            self.scan_returns_in_expr(extra);
                        }
                        if is_tail
                            && let Some(first) = first
                            && let Expr::Closure(bid) = &first.expr
                        {
                            let blk = self.prog.working_set.get_block(*bid).clone();
                            if blk.signature.required_positional.is_empty()
                                && blk.signature.optional_positional.is_empty()
                            {
                                let saved = self.consts.clone();
                                self.walk_block(&blk, false, false, true);
                                self.consts = saved;
                                return false;
                            }
                        }
                        if !is_tail {
                            return false;
                        }
                    }
                    "break" => {
                        self.loop_break = true;
                        return true;
                    }
                    "for" | "while" | "loop" => {
                        // Only a break in this loop can reach the statement after it.
                        let outer_break = std::mem::take(&mut self.loop_break);
                        for arg in &call.arguments {
                            if let Some(e) = arg.expr() {
                                self.scan_returns_in_expr(e);
                            }
                        }
                        let can_break = std::mem::replace(&mut self.loop_break, outer_break);
                        let unconditional = name == "loop"
                            || (name == "while"
                                && call
                                    .positional_iter()
                                    .next()
                                    .is_some_and(|e| matches!(e.expr, Expr::Bool(true))));
                        if unconditional && !can_break {
                            return true;
                        }
                        if is_tail {
                            self.exits.push(ExitReturn {
                                line: self.prog.line_of(expr.span),
                                ty: Type::Nothing,
                                literal: Some(Value::nothing(Span::unknown())),
                                result_literal: None,
                            });
                        }
                        return false;
                    }
                    _ => {}
                }
                for arg in &call.arguments {
                    if let Some(e) = arg.expr() {
                        self.scan_returns_in_expr(e);
                    }
                }
                if is_tail {
                    self.record_value_exit(expr);
                }
                false
            }
            Expr::Keyword(kw) => self.walk_expr(&kw.expr, is_tail),
            Expr::AttributeBlock(ab) => self.walk_expr(&ab.item, is_tail),
            Expr::Collect(_, inner) => self.walk_expr(inner, is_tail),
            Expr::Subexpression(bid) | Expr::Block(bid) | Expr::RowCondition(bid) => {
                let blk = self.prog.working_set.get_block(*bid).clone();
                let saved = self.consts.clone();
                let term = self.walk_block(&blk, false, false, is_tail);
                self.consts = saved;
                term
            }
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => self.walk_expr(&fcp.head, is_tail),
            Expr::BinaryOp(lhs, op, rhs) => {
                if let Expr::Operator(Operator::Assignment(_)) = &op.expr {
                    if let Some(vid) = lhs.as_bare_var() {
                        self.consts.remove(&vid);
                    }
                    self.scan_returns_in_expr(rhs);
                    if is_tail {
                        self.exits.push(ExitReturn {
                            line: self.prog.line_of(expr.span),
                            ty: Type::Nothing,
                            literal: Some(Value::nothing(Span::unknown())),
                            result_literal: None,
                        });
                    }
                    return false;
                }
                self.scan_returns_in_expr(lhs);
                self.scan_returns_in_expr(rhs);
                if is_tail {
                    self.record_value_exit(expr);
                }
                false
            }
            _ => {
                self.scan_returns_in_expr(expr);
                if is_tail {
                    self.record_value_exit(expr);
                }
                false
            }
        }
    }

    fn walk_branch_expr(&mut self, expr: &Expression, is_tail: bool) -> bool {
        match &expr.expr {
            Expr::Keyword(kw) => self.walk_branch_expr(&kw.expr, is_tail),
            Expr::Collect(_, inner) => self.walk_branch_expr(inner, is_tail),
            Expr::Block(bid) | Expr::Subexpression(bid) => {
                let blk = self.prog.working_set.get_block(*bid).clone();
                self.walk_block(&blk, false, false, is_tail)
            }
            Expr::Closure(bid) => {
                let blk = self.prog.working_set.get_block(*bid).clone();
                self.walk_block(&blk, false, false, is_tail)
            }
            _ => self.walk_expr(expr, is_tail),
        }
    }

    /// Scan an expression in non-tail position solely for explicit `return` statements (stopping at nested `def` and closure boundaries).
    fn scan_returns_in_expr(&mut self, expr: &Expression) {
        match &expr.expr {
            Expr::Call(call) => {
                let name = self.prog.working_set.get_decl(call.decl_id).name();
                if matches!(
                    name,
                    "def" | "export def" | "alias" | "export alias" | "use" | "export use"
                ) {
                    return;
                }
                if name == "return" {
                    self.walk_expr(expr, true);
                    return;
                }
                if matches!(
                    name,
                    "if" | "match" | "try" | "break" | "loop" | "for" | "while"
                ) {
                    self.walk_expr(expr, false);
                    return;
                }
                for arg in &call.arguments {
                    if let Some(e) = arg.expr() {
                        if matches!(e.expr, Expr::Block(_) | Expr::Subexpression(_)) {
                            self.walk_branch_expr(e, false);
                        } else {
                            self.scan_returns_in_expr(e);
                        }
                    }
                }
            }
            Expr::Keyword(kw) => self.scan_returns_in_expr(&kw.expr),
            Expr::Block(bid) | Expr::Subexpression(bid) | Expr::RowCondition(bid) => {
                let blk = self.prog.working_set.get_block(*bid).clone();
                let saved = self.consts.clone();
                self.walk_block(&blk, false, false, false);
                self.consts = saved;
            }
            Expr::Closure(_) => {
                // `return` inside a closure returns from the closure, not the enclosing script.
            }
            Expr::FullCellPath(fcp) => self.scan_returns_in_expr(&fcp.head),
            Expr::List(items) => {
                for item in items {
                    self.scan_returns_in_expr(item.expr());
                }
            }
            Expr::Record(items) => {
                for item in items {
                    match item {
                        RecordItem::Pair(k, v) => {
                            self.scan_returns_in_expr(k);
                            self.scan_returns_in_expr(v);
                        }
                        RecordItem::Spread(_, e) => self.scan_returns_in_expr(e),
                    }
                }
            }
            Expr::Table(tbl) => {
                for col in tbl.columns.iter() {
                    self.scan_returns_in_expr(col);
                }
                for row in tbl.rows.iter() {
                    for cell in row.iter() {
                        self.scan_returns_in_expr(cell);
                    }
                }
            }
            Expr::BinaryOp(l, _, r) => {
                self.scan_returns_in_expr(l);
                self.scan_returns_in_expr(r);
            }
            Expr::UnaryNot(inner) | Expr::UnaryMinus(inner) | Expr::Collect(_, inner) => {
                self.scan_returns_in_expr(inner)
            }
            Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => {
                for p in parts {
                    self.scan_returns_in_expr(p);
                }
            }
            _ => {}
        }
    }

    fn calls_exit(&self, expr: &Expression) -> bool {
        let working_set = &self.prog.working_set;
        expr.find_map(working_set, &|e| match &e.expr {
            Expr::Call(call) if working_set.get_decl(call.decl_id).name() == "exit" => {
                ControlFlow::Break(Some(()))
            }
            _ => ControlFlow::Continue(()),
        })
        .is_some()
    }

    fn is_diverging(&self, expr: &Expression) -> bool {
        if let Expr::Call(call) = &expr.expr {
            let name = self.prog.working_set.get_decl(call.decl_id).name();
            return matches!(name, "error make" | "exit");
        }
        false
    }

    fn record_value_exit(&mut self, expr: &Expression) {
        let line = self.prog.line_of(expr.span);
        let ty = self.expr_type(expr);
        let literal = self.eval_const(expr);
        let result_literal = self.extract_result_literal(expr);
        self.exits.push(ExitReturn {
            line,
            ty,
            literal,
            result_literal,
        });
    }

    fn expr_type(&self, expr: &Expression) -> Type {
        // Nu keeps the initial columns on a variable even when an assignment adds fields.
        let ty = match self.loosened_in(expr) {
            None => expr.ty.clone(),
            Some(anything) => {
                let inner = peel(&self.prog.working_set, expr);
                if !std::ptr::eq(inner, expr) {
                    return self.expr_type(inner);
                }
                // A record literal stays a record, whatever it spreads.
                if anything && has_columns(&expr.ty) && !matches!(expr.expr, Expr::Record(_)) {
                    Type::Any
                } else {
                    without_columns(&expr.ty)
                }
            }
        };
        match &expr.expr {
            Expr::Record(items) => {
                let mut cols = Vec::new();
                for item in items {
                    match item {
                        RecordItem::Pair(k, v) => {
                            if let Some(key) = static_literal_string(k) {
                                cols.push((key, self.expr_type(v)));
                            } else {
                                return ty;
                            }
                        }
                        RecordItem::Spread(_, _) => return ty,
                    }
                }
                Type::Record(cols.into())
            }
            Expr::List(items) if !items.is_empty() => {
                if ty != Type::Any {
                    ty
                } else {
                    Type::List(Box::new(Type::Any))
                }
            }
            Expr::Nothing => Type::Nothing,
            Expr::Int(_) => Type::Int,
            Expr::Float(_) => Type::Float,
            Expr::Bool(_) => Type::Bool,
            Expr::String(_) | Expr::RawString(_) | Expr::StringInterpolation(_) => Type::String,
            Expr::DateTime(_) => Type::Date,
            Expr::Binary(_) => Type::Binary,
            _ => ty,
        }
    }

    fn eval_const(&self, expr: &Expression) -> Option<Value> {
        let span = Span::unknown();
        match &expr.expr {
            Expr::Nothing => Some(Value::nothing(span)),
            Expr::Bool(b) => Some(Value::bool(*b, span)),
            Expr::Int(i) => Some(Value::int(*i, span)),
            Expr::Float(f) => Some(Value::float(*f, span)),
            Expr::String(s) | Expr::RawString(s) => Some(Value::string(s.clone(), span)),
            Expr::DateTime(dt) => Some(Value::date(*dt, span)),
            Expr::Binary(bytes) => Some(Value::binary(bytes.clone(), span)),
            Expr::ValueWithUnit(vwu) => {
                let unit: Unit = vwu.unit.item;
                match &vwu.expr.expr {
                    Expr::Int(n) => unit.build_value(*n, span).ok(),
                    Expr::Float(f) => {
                        let base = unit.build_value(1, span).ok()?;
                        base.mul(span, &Value::float(*f, span), span).ok()
                    }
                    _ => None,
                }
            }
            Expr::Var(vid) => self.consts.get(vid).cloned().or_else(|| {
                (*vid != nu_protocol::NU_VARIABLE_ID)
                    .then(|| self.prog.working_set.get_constant(*vid).ok().cloned())
                    .flatten()
            }),
            Expr::Collect(_, inner) => self.eval_const(inner),
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => self.eval_const(&fcp.head),
            Expr::Subexpression(bid) | Expr::Block(bid) => {
                let blk = self.prog.working_set.get_block(*bid);
                if blk.pipelines.len() == 1 && blk.pipelines[0].elements.len() == 1 {
                    self.eval_const(&blk.pipelines[0].elements[0].expr)
                } else {
                    None
                }
            }
            Expr::List(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        ListItem::Item(e) => vals.push(self.eval_const(e)?),
                        ListItem::Spread(_, _) => return None,
                    }
                }
                Some(Value::list(vals, span))
            }
            Expr::Record(items) => {
                let mut rec = Record::new();
                for item in items {
                    match item {
                        RecordItem::Pair(k, v) => {
                            let key = static_literal_string(k)?;
                            let val = self.eval_const(v)?;
                            rec.push(key, val);
                        }
                        RecordItem::Spread(_, _) => return None,
                    }
                }
                Some(Value::record(rec, span))
            }
            Expr::Table(tbl) => {
                let mut cols = Vec::with_capacity(tbl.columns.len());
                for col in tbl.columns.iter() {
                    cols.push(static_literal_string(col)?);
                }
                let mut rows = Vec::with_capacity(tbl.rows.len());
                for row in tbl.rows.iter() {
                    let mut rec = Record::new();
                    for (col, cell) in cols.iter().zip(row.iter()) {
                        rec.push(col.clone(), self.eval_const(cell)?);
                    }
                    rows.push(Value::record(rec, span));
                }
                Some(Value::list(rows, span))
            }
            _ => None,
        }
    }

    fn extract_result_literal(&self, expr: &Expression) -> Option<ResultLiteral> {
        let items = match &expr.expr {
            Expr::Record(items) => items,
            Expr::Collect(_, inner) => return self.extract_result_literal(inner),
            Expr::FullCellPath(fcp) if fcp.tail.is_empty() => {
                return self.extract_result_literal(&fcp.head);
            }
            _ => return None,
        };
        let mut tag: Option<String> = None;
        let mut has_tag_field = false;
        let mut has_spread = false;
        let mut value_expr: Option<&Expression> = None;
        let mut error_expr: Option<&Expression> = None;
        for item in items {
            match item {
                RecordItem::Pair(k, v) => match static_literal_string(k).as_deref() {
                    Some("_tag") => {
                        has_tag_field = true;
                        tag = static_literal_string(v);
                    }
                    Some("value") => value_expr = Some(v),
                    Some("error") => error_expr = Some(v),
                    _ => {}
                },
                RecordItem::Spread(_, _) => has_spread = true,
            }
        }
        if has_spread {
            return None;
        }
        if !has_tag_field {
            return Some(ResultLiteral::Malformed {
                reason: "record literal is missing `_tag` (`\"Ok\"` or `\"Err\"`)".into(),
            });
        }
        match tag.as_deref() {
            Some("Ok") => {
                let Some(v) = value_expr else {
                    return Some(ResultLiteral::Malformed {
                        reason: "`Ok` record literal is missing `value` field".into(),
                    });
                };
                Some(ResultLiteral::Ok {
                    value_line: self.prog.line_of(v.span),
                    value_ty: self.expr_type(v),
                    value_literal: self.eval_const(v),
                })
            }
            Some("Err") => {
                let Some(e) = error_expr else {
                    return Some(ResultLiteral::Malformed {
                        reason: "`Err` record literal is missing `error` field".into(),
                    });
                };
                if let Expr::Record(err_items) = &e.expr {
                    let mut err_tag = None;
                    let mut has_err_tag = false;
                    let mut data_expr = None;
                    for item in err_items {
                        if let RecordItem::Pair(k, v) = item {
                            match static_literal_string(k).as_deref() {
                                Some("_tag") => {
                                    has_err_tag = true;
                                    err_tag = static_literal_string(v);
                                }
                                Some("data") => data_expr = Some(v),
                                _ => {}
                            }
                        } else {
                            return None;
                        }
                    }
                    if !has_err_tag {
                        return Some(ResultLiteral::Malformed {
                            reason: "`Err.error` record literal is missing `_tag` field".into(),
                        });
                    }
                    let Some(d) = data_expr else {
                        return Some(ResultLiteral::Malformed {
                            reason: "`Err.error` record literal is missing `data` field".into(),
                        });
                    };
                    Some(ResultLiteral::Err {
                        tag: err_tag,
                        data_line: self.prog.line_of(d.span),
                        data_ty: self.expr_type(d),
                        data_literal: self.eval_const(d),
                    })
                } else {
                    None
                }
            }
            Some(other) => Some(ResultLiteral::Malformed {
                reason: format!(
                    "unexpected Result `_tag` `{other}` (expected `\"Ok\"` or `\"Err\"`)"
                ),
            }),
            None => None,
        }
    }
}

/// A value given to a variable by a declaration, a `for` loop or an assignment.
struct Write<'a> {
    var: VarId,
    /// The parsed type of the written place, or `None` for a field that this write adds.
    before: Option<&'a Type>,
    value: &'a Expression,
    whole: bool,
    declares: bool,
}

fn write_of<'a>(working_set: &'a StateWorkingSet, expr: &'a Expression) -> Option<Write<'a>> {
    match &expr.expr {
        Expr::Call(call) => {
            let mut args = call.positional_iter();
            let var = args.next().and_then(extract_var_decl)?;
            let value = peel(working_set, args.next()?);
            Some(Write {
                var,
                before: Some(&value.ty),
                value,
                whole: true,
                declares: true,
            })
        }
        Expr::BinaryOp(lhs, op, value)
            if matches!(op.expr, Expr::Operator(Operator::Assignment(_))) =>
        {
            let (var, whole, exists) = match (lhs.as_bare_var(), &lhs.expr) {
                (Some(var), _) => (var, true, true),
                (None, Expr::FullCellPath(path)) => (
                    path.head.as_bare_var()?,
                    false,
                    path.head.ty.follow_cell_path(&path.tail).is_some(),
                ),
                _ => return None,
            };
            Some(Write {
                var,
                before: exists.then_some(&lhs.ty),
                value,
                whole,
                declares: false,
            })
        }
        _ => None,
    }
}

/// The expression inside keywords, parentheses and blocks that hold nothing else.
fn peel<'a>(working_set: &'a StateWorkingSet, expr: &'a Expression) -> &'a Expression {
    match &expr.expr {
        Expr::Keyword(kw) => peel(working_set, &kw.expr),
        Expr::FullCellPath(path) if path.tail.is_empty() => peel(working_set, &path.head),
        Expr::Subexpression(bid) | Expr::Block(bid) => {
            match working_set.get_block(*bid).pipelines.as_slice() {
                [pipeline] if pipeline.elements.len() == 1 => {
                    peel(working_set, &pipeline.elements[0].expr)
                }
                _ => expr,
            }
        }
        _ => expr,
    }
}

fn has_columns(ty: &Type) -> bool {
    match ty {
        Type::Record(_) | Type::Table(_) => true,
        Type::List(item) => has_columns(item),
        Type::OneOf(members) => members.iter().any(has_columns),
        _ => false,
    }
}

/// The type with its columns unknown, which Nu writes as a `record` or `table` that names none.
fn without_columns(ty: &Type) -> Type {
    match ty {
        Type::Record(_) => Type::record(),
        Type::Table(_) => Type::table(),
        Type::List(item) => Type::list(without_columns(item)),
        Type::OneOf(members) => Type::one_of(members.iter().map(without_columns)),
        _ => ty.clone(),
    }
}

fn extract_var_decl(expr: &Expression) -> Option<VarId> {
    match &expr.expr {
        Expr::VarDecl(vid) => Some(*vid),
        Expr::FullCellPath(fcp) if fcp.tail.is_empty() => extract_var_decl(&fcp.head),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutable_columns_are_unknown_only_after_a_possible_shape_change() {
        // Still a record or table, so that a declared `int` is reported.
        for (src, ty) in [
            ("mut r = {a: 1}; $r.b = 2; $r", Type::record()),
            ("mut r = {a: {b: 1}}; $r.a.c = 2; $r", Type::record()),
            ("mut r = {a: 1}; $r = ($r | insert b 2); $r", Type::record()),
            (
                "mut t = [{name: a}]; $t = ($t | insert n 1); $t",
                Type::list(Type::record()),
            ),
            (
                "mut r = {u: {x: 1}}; $r.u = ($r.u | insert y 2); $r",
                Type::record(),
            ),
            ("mut r = {u: {x: 1}}; $r.u.y = 2; $r.u", Type::record()),
            ("mut r = {a: 1}; $r.b = 2; let o = $r; $o", Type::record()),
            ("mut r = {a: 1}; $r.b = 2; {...$r, c: 3}", Type::record()),
            ("mut r = {a: 1}; $r.b = 2; $r.a", Type::Int),
            // The new value can be anything.
            ("mut r = {a: 1}; $r = (\"5\" | from json); $r", Type::Any),
        ] {
            let exits = collect_exit_returns(src, src, None, None, &[]);
            assert_eq!(exits.len(), 1, "{src}: {exits:?}");
            assert_eq!(exits[0].ty, ty, "{src}");
        }
        for src in [
            "mut r = {a: 1}; $r.a = 5; $r",
            "mut r = {a: 1}; $r = {a: 5}; $r",
            "mut r = {b: 1}; $r.c = 2; let o = {a: ($r | columns | length)}; $o",
        ] {
            let exits = collect_exit_returns(src, src, None, None, &[]);
            let ty = Type::Record(vec![("a".to_string(), Type::Int)].into());
            assert_eq!(exits[0].ty, ty, "{src}");
        }
        let src = "mut n = 1; $n = 2; $n";
        assert_eq!(
            collect_exit_returns(src, src, None, None, &[])[0].ty,
            Type::Int
        );
    }

    #[test]
    fn a_return_above_the_assignment_in_a_loop_has_unknown_columns() {
        for src in [
            "mut r = {a: 1}; loop { if ($r | columns | length) > 1 { return $r }; $r = ($r | insert b 2) }",
            "mut r = {a: 1}; for x in [{n: 1} {n: 2}] { if $x.n > 1 { return $r }; $r.b = $x.n }; {}",
            "mut r = {a: 1}; mut o = {a: 1}; loop { if ($o | columns | length) > 1 { return $o }; $o = $r; $r.b = 2 }",
        ] {
            let exits = collect_exit_returns(src, src, None, None, &[]);
            assert_eq!(exits[0].ty, Type::record(), "{src}: {exits:?}");
        }
    }

    #[test]
    fn a_try_without_catch_that_only_an_error_ends_yields_nothing() {
        let src = "try { loop { error make {msg: x} } }";
        let exits = collect_exit_returns(src, src, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0].ty, Type::Nothing);
        for src in [
            "try { loop { return 3 } }",
            "try { loop { error make {msg: x} } } catch { 3 }",
        ] {
            let exits = collect_exit_returns(src, src, None, None, &[]);
            assert_eq!(exits.len(), 1, "{src}: {exits:?}");
            assert_eq!(exits[0].ty, Type::Int, "{src}");
        }
        let src = "try { loop { exit 1 } }";
        let exits = collect_exit_returns(src, src, None, None, &[]);
        assert!(exits.is_empty(), "{exits:?}");
    }

    #[test]
    fn only_a_break_in_the_unconditional_loop_allows_fallthrough() {
        for head in ["loop", "while true"] {
            for suffix in ["", "\n'unreachable'"] {
                let src = format!("{head} {{ loop {{ break }}; if true {{ return 3 }} }}{suffix}");
                let exits = collect_exit_returns(&src, &src, None, None, &[]);
                assert_eq!(exits.len(), 1, "{src}: {exits:?}");
                assert_eq!(exits[0].ty, Type::Int);
            }
            let src = format!("{head} {{ if true {{ break }}; return 3 }}");
            let exits = collect_exit_returns(&src, &src, None, None, &[]);
            assert!(
                exits.iter().any(|e| e.ty == Type::Nothing),
                "{src}: {exits:?}"
            );
        }
        let src = "while false { return 3 }";
        let exits = collect_exit_returns(src, src, None, None, &[]);
        assert!(exits.iter().any(|e| e.ty == Type::Nothing), "{exits:?}");
    }

    #[test]
    fn stops_after_unconditional_return_and_ignores_non_tail_do_returns() {
        let unreachable_src = "def main [] {\n  return 42\n  \"unreachable\"\n}\n";
        let exits = collect_exit_returns(unreachable_src, unreachable_src, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0].ty, Type::Int);
        assert_eq!(exits[0].literal, Some(Value::int(42, Span::unknown())));

        let branched_term =
            "def main [c: bool] {\n  if $c { return 1 } else { return 2 }\n  \"unreachable\"\n}\n";
        let exits = collect_exit_returns(branched_term, branched_term, None, None, &[]);
        assert_eq!(exits.len(), 2, "{exits:?}");
        assert!(exits.iter().all(|e| e.ty == Type::Int), "{exits:?}");

        let try_term =
            "def main [] {\n  try { return 1 } catch { return 2 }\n  \"unreachable\"\n}\n";
        let exits = collect_exit_returns(try_term, try_term, None, None, &[]);
        assert_eq!(exits.len(), 2, "{exits:?}");
        assert!(exits.iter().all(|e| e.ty == Type::Int), "{exits:?}");

        let non_tail_do = "do { return \"ignored\" } | ignore\n42\n";
        let exits = collect_exit_returns(non_tail_do, non_tail_do, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0].ty, Type::Int);
        assert_eq!(exits[0].literal, Some(Value::int(42, Span::unknown())));

        let tail_do = "do { return 7; \"unreachable\" }\n";
        let exits = collect_exit_returns(tail_do, tail_do, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0].ty, Type::Int);
        assert_eq!(exits[0].literal, Some(Value::int(7, Span::unknown())));
    }

    #[test]
    fn unwraps_root_collect_for_top_level_in_scripts() {
        let src = "#!/usr/bin/env nus\nlet _x = $in\n42\n";
        let exits = collect_exit_returns(src, src, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert_eq!(exits[0].ty, Type::Int);
        assert_eq!(exits[0].literal, Some(Value::int(42, Span::unknown())));

        let with_prelude = "let __p = 1\nlet _x = $in\n{_tag: \"Ok\", value: \"hi\"}\n";
        let header_src = "#!/usr/bin/env nus\nlet _x = $in\n{_tag: \"Ok\", value: \"hi\"}\n";
        let exits = collect_exit_returns(with_prelude, header_src, None, None, &[]);
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert!(
            matches!(
                exits[0].result_literal,
                Some(ResultLiteral::Ok {
                    value_ty: Type::String,
                    ..
                })
            ),
            "{exits:?}"
        );
    }
}
