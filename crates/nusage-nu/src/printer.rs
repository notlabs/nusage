//! The printer: one genco template per shape of output.
//!
//! Layout lives in the templates, where it reads as the Nushell it produces.
//! The only rules outside them are a record's breaking ([`expr_tokens`]), the alignment of parameter comments, and that documentation is commented line by line: a description's lines each get a `#`, and a parameter's lines are joined, since Nushell reads only the comment on the parameter's own line.

use genco::quote;

use crate::literal::{Value, nuon};
use crate::syntax::*;

genco::impl_lang! {
    /// Nushell for genco: the default four-space indentation and nothing else.
    /// Quoting is not genco's; words go through [`word`] and values through [`nuon`].
    pub Nu {
        type Config = ();
        type Format = ();
        type Item = Any;
    }
}

type Tokens = genco::Tokens<Nu>;

/// Write a module as Nushell source.
pub fn print(module: &Module) -> String {
    let tokens: Tokens = quote! {
        $(for stmt in &module.preamble => $(stmt_tokens(stmt))$['\r'])
        $(if !module.preamble.is_empty() => $['\n'])
        $(for item in &module.items join ($['\n']) => $(match item {
            Item::Def(def) => $(def_tokens(def)),
            Item::Verbatim(source) => $(verbatim_tokens(source)),
        }))
    };
    tokens
        .to_file_string()
        .expect("formatting into a String cannot fail")
}

/// A definition on one line, for Nushell that must fit where one line stood: no comments, no attributes, the parameters separated by commas, the statements by semicolons, and what the printer would break over lines, such as a long record, on one with spaces between.
pub fn print_line(def: &Def) -> String {
    let params: Vec<String> = def.params.iter().map(param_text).collect();
    let io = match &def.io {
        Some((input, output)) => format!(": {} -> {}", input.as_str(), output.as_str()),
        None => String::new(),
    };
    let body: Vec<String> = def.body.iter().map(stmt_line).collect();
    format!(
        "{}def {} [{}]{io} {{ {} }}",
        if def.export { "export " } else { "" },
        def.name.printed(),
        params.join(", "),
        body.join("; ")
    )
}

fn stmt_line(stmt: &Stmt) -> String {
    match stmt {
        Stmt::Use { path, member } => {
            let import = member
                .as_ref()
                .map(CommandName::printed)
                .unwrap_or_else(|| "*".into());
            format!("use {} {import}", crate::word(path))
        }
        Stmt::Alias { name, target } => {
            format!("alias {} = {}", name.printed(), target.printed())
        }
        Stmt::Let { name, value } => {
            format!("let {} = {}", name.as_str(), expr_line(value, true))
        }
        Stmt::Const { name, value } => {
            format!("const {} = {}", name.as_str(), expr_line(value, true))
        }
        // A definition inside is written the same way: its parameters' comments would
        // otherwise run to the end of the line.
        Stmt::Def(inner) => print_line(inner),
        Stmt::Pipeline(stages) => stages
            .iter()
            .map(|stage| expr_line(stage, false))
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

fn expr_line(expr: &Expr, statement_value: bool) -> String {
    match expr {
        Expr::Var(name) => format!("${}", name.as_str()),
        Expr::Cell { var, path } => {
            let mut text = format!("${}", var.as_str());
            for part in path {
                text.push('.');
                text.push_str(&word(part));
            }
            text
        }
        Expr::Literal(value) => nuon(value),
        Expr::Raw(text) => flatten_raw(text),
        Expr::Str(text) => word(text),
        Expr::List(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| expr_line(item, false))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Expr::Record(fields)
            if statement_value
                || fields.len() > 3
                || fields.iter().any(|(_, v)| matches!(v, Expr::Closure(_))) =>
        {
            if fields.is_empty() {
                "{}".to_string()
            } else {
                let inner = fields
                    .iter()
                    .map(|(k, v)| format!("{}: {}", word(k), expr_line(v, false)))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{{ {inner} }}")
            }
        }
        Expr::Record(fields) => {
            let inner = fields
                .iter()
                .map(|(k, v)| format!("{}: {}", word(k), expr_line(v, false)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
        Expr::Call { name, args } => {
            let mut out = name.as_str().to_string();
            for arg in args {
                out.push(' ');
                out.push_str(&expr_line(arg, false));
            }
            out
        }
        Expr::External { name, args } => {
            let mut out = format!("^{}", word(name));
            for arg in args {
                out.push(' ');
                out.push_str(&expr_line(arg, false));
            }
            out
        }
        Expr::Group(inner) => format!("({})", expr_line(inner, false)),
        Expr::Infix { lhs, op, rhs } => {
            format!(
                "{} {} {}",
                expr_line(lhs, false),
                op.as_str(),
                expr_line(rhs, false)
            )
        }
        Expr::Pipeline(stages) => stages
            .iter()
            .map(|stage| expr_line(stage, false))
            .collect::<Vec<_>>()
            .join(" | "),
        Expr::If {
            cond,
            then,
            otherwise,
        } => format!(
            "if {} {{ {} }} else {{ {} }}",
            expr_line(cond, false),
            block_body_line(then),
            block_body_line(otherwise)
        ),
        Expr::Match { scrutinee, arms } => {
            let rendered_arms: Vec<String> = arms
                .iter()
                .map(|(pat, body)| {
                    format!("{} => {{ {} }}", flatten_raw(pat), block_body_line(body))
                })
                .collect();
            format!(
                "match {} {{ {} }}",
                expr_line(scrutinee, false),
                rendered_arms.join(", ")
            )
        }
        Expr::Block(stmts) => {
            if stmts.is_empty() {
                "{}".to_string()
            } else {
                let inner = stmts.iter().map(stmt_line).collect::<Vec<_>>().join("; ");
                format!("{{ {inner} }}")
            }
        }
        Expr::Closure(body) => format!("{{ {} }}", expr_line(body, false)),
        Expr::ClosureWith { param, body } => {
            format!("{{|{}| {} }}", param.as_str(), expr_line(body, false))
        }
        Expr::Spread(inner) => match inner.as_ref() {
            Expr::Var(_) => format!("...{}", expr_line(inner, false)),
            _ => format!("...({})", expr_line(inner, false)),
        },
    }
}

fn block_body_line(expr: &Expr) -> String {
    match expr {
        Expr::Block(stmts) => stmts.iter().map(stmt_line).collect::<Vec<_>>().join("; "),
        other => expr_line(other, false),
    }
}

/// Flatten arbitrary raw Nushell source onto one safe line for [`print_line`]: strips `#` line comments outside strings (so they cannot swallow the rest of the single-line `def`), preserves `match` arm commas using the full `nu_parser::parse` AST, joins statement-separating newlines with `;` using parsed pipeline spans, and escapes literal newlines inside string literals.
fn flatten_raw(text: &str) -> String {
    flatten_nu_source(text, true)
}

struct MatchArmSpan {
    pattern: (usize, usize),
    guard: Option<(usize, usize)>,
    body: (usize, usize),
}

#[derive(Default)]
struct AstFlattenCtx {
    match_blocks: std::collections::BTreeMap<(usize, usize), Vec<MatchArmSpan>>,
    block_pipelines: std::collections::BTreeMap<(usize, usize), Vec<(usize, usize)>>,
    records: std::collections::BTreeSet<(usize, usize)>,
}

fn local_span(span: nu_protocol::Span, base: usize, len: usize) -> Option<(usize, usize)> {
    if span.start >= base && span.end >= span.start && span.end <= base + len {
        Some((span.start - base, span.end - base))
    } else {
        None
    }
}

fn collect_ast_flatten_ctx(text: &str) -> (AstFlattenCtx, Vec<(usize, usize)>) {
    let mut ws = nu_protocol::engine::StateWorkingSet::new(&crate::check::ENGINE);
    let base = ws.next_span_start();
    let block = nu_parser::parse(&mut ws, None, text.as_bytes(), false);
    let top_pipelines = extract_block_pipeline_spans(&ws, &block, base);
    let mut ctx = AstFlattenCtx::default();
    walk_block_for_flatten(&ws, &block, base, text.len(), &mut ctx);
    (ctx, top_pipelines)
}

fn walk_block_for_flatten(
    ws: &nu_protocol::engine::StateWorkingSet<'_>,
    block: &nu_protocol::ast::Block,
    base: usize,
    len: usize,
    ctx: &mut AstFlattenCtx,
) {
    for pipe in &block.pipelines {
        for elem in &pipe.elements {
            walk_expr_for_flatten(ws, &elem.expr, base, len, ctx);
            if let Some(redir) = &elem.redirection {
                match redir {
                    nu_protocol::ast::PipelineRedirection::Single { target, .. } => {
                        if let nu_protocol::ast::RedirectionTarget::File { expr, .. } = target {
                            walk_expr_for_flatten(ws, expr, base, len, ctx);
                        }
                    }
                    nu_protocol::ast::PipelineRedirection::Separate { out, err } => {
                        for target in [out, err] {
                            if let nu_protocol::ast::RedirectionTarget::File { expr, .. } = target {
                                walk_expr_for_flatten(ws, expr, base, len, ctx);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn walk_pattern_for_flatten(
    ws: &nu_protocol::engine::StateWorkingSet<'_>,
    pat: &nu_protocol::ast::MatchPattern,
    base: usize,
    len: usize,
    ctx: &mut AstFlattenCtx,
) {
    use nu_protocol::ast::Pattern;
    match &pat.pattern {
        Pattern::Record(fields) => {
            if let Some(range) = local_span(pat.span, base, len) {
                ctx.records.insert(range);
            }
            for (_, sub) in fields {
                walk_pattern_for_flatten(ws, sub, base, len, ctx);
            }
        }
        Pattern::List(items) | Pattern::Or(items) => {
            for sub in items {
                walk_pattern_for_flatten(ws, sub, base, len, ctx);
            }
        }
        Pattern::Expression(e) => walk_expr_for_flatten(ws, e, base, len, ctx),
        _ => {}
    }
    if let Some(g) = &pat.guard {
        walk_expr_for_flatten(ws, g, base, len, ctx);
    }
}

fn walk_expr_for_flatten(
    ws: &nu_protocol::engine::StateWorkingSet<'_>,
    expr: &nu_protocol::ast::Expression,
    base: usize,
    len: usize,
    ctx: &mut AstFlattenCtx,
) {
    use nu_protocol::ast::{Argument, Expr as NuExpr, ExternalArgument, RecordItem};
    match &expr.expr {
        NuExpr::MatchBlock(arms) => {
            if let Some(mb_range) = local_span(expr.span, base, len) {
                let mut arm_spans = Vec::with_capacity(arms.len());
                let mut valid = true;
                for (pat, body) in arms {
                    let Some(p_range) = local_span(pat.span, base, len) else {
                        valid = false;
                        break;
                    };
                    let g_range = match &pat.guard {
                        Some(g) => match local_span(g.span, base, len) {
                            Some(r) => Some(r),
                            None => {
                                valid = false;
                                break;
                            }
                        },
                        None => None,
                    };
                    let Some(b_range) = local_span(body.span, base, len) else {
                        valid = false;
                        break;
                    };
                    arm_spans.push(MatchArmSpan {
                        pattern: p_range,
                        guard: g_range,
                        body: b_range,
                    });
                    walk_pattern_for_flatten(ws, pat, base, len, ctx);
                    walk_expr_for_flatten(ws, body, base, len, ctx);
                }
                if valid {
                    ctx.match_blocks.insert(mb_range, arm_spans);
                }
            }
        }
        NuExpr::Block(bid) | NuExpr::Closure(bid) | NuExpr::Subexpression(bid) => {
            let inner_block = ws.get_block(*bid);
            if let Some(range) = local_span(expr.span, base, len) {
                let pipes = extract_block_pipeline_spans(ws, inner_block, base);
                ctx.block_pipelines.insert(range, pipes);
            }
            walk_block_for_flatten(ws, inner_block, base, len, ctx);
        }
        NuExpr::RowCondition(bid) => {
            walk_block_for_flatten(ws, ws.get_block(*bid), base, len, ctx);
        }
        NuExpr::Record(items) => {
            if let Some(range) = local_span(expr.span, base, len) {
                ctx.records.insert(range);
            }
            for item in items {
                match item {
                    RecordItem::Pair(k, v) => {
                        walk_expr_for_flatten(ws, k, base, len, ctx);
                        walk_expr_for_flatten(ws, v, base, len, ctx);
                    }
                    RecordItem::Spread(_, e) => walk_expr_for_flatten(ws, e, base, len, ctx),
                }
            }
        }
        NuExpr::List(items) => {
            for item in items {
                walk_expr_for_flatten(ws, item.expr(), base, len, ctx);
            }
        }
        NuExpr::Table(tbl) => {
            for col in tbl.columns.iter() {
                walk_expr_for_flatten(ws, col, base, len, ctx);
            }
            for row in tbl.rows.iter() {
                for cell in row.iter() {
                    walk_expr_for_flatten(ws, cell, base, len, ctx);
                }
            }
        }
        NuExpr::Range(r) => {
            if let Some(f) = &r.from {
                walk_expr_for_flatten(ws, f, base, len, ctx);
            }
            if let Some(n) = &r.next {
                walk_expr_for_flatten(ws, n, base, len, ctx);
            }
            if let Some(t) = &r.to {
                walk_expr_for_flatten(ws, t, base, len, ctx);
            }
        }
        NuExpr::FullCellPath(fcp) => walk_expr_for_flatten(ws, &fcp.head, base, len, ctx),
        NuExpr::BinaryOp(l, _, r) => {
            walk_expr_for_flatten(ws, l, base, len, ctx);
            walk_expr_for_flatten(ws, r, base, len, ctx);
        }
        NuExpr::UnaryNot(inner) | NuExpr::Collect(_, inner) => {
            walk_expr_for_flatten(ws, inner, base, len, ctx);
        }
        NuExpr::Keyword(kw) => walk_expr_for_flatten(ws, &kw.expr, base, len, ctx),
        NuExpr::AttributeBlock(ab) => walk_expr_for_flatten(ws, &ab.item, base, len, ctx),
        NuExpr::StringInterpolation(parts) | NuExpr::GlobInterpolation(parts, _) => {
            for p in parts {
                walk_expr_for_flatten(ws, p, base, len, ctx);
            }
        }
        NuExpr::ExternalCall(head, args) => {
            walk_expr_for_flatten(ws, head, base, len, ctx);
            for arg in args {
                match arg {
                    ExternalArgument::Regular(e) | ExternalArgument::Spread(e) => {
                        walk_expr_for_flatten(ws, e, base, len, ctx);
                    }
                }
            }
        }
        NuExpr::Call(call) => {
            for arg in &call.arguments {
                match arg {
                    Argument::Positional(e)
                    | Argument::Unknown(e)
                    | Argument::Spread(e)
                    | Argument::Named((_, _, Some(e))) => {
                        walk_expr_for_flatten(ws, e, base, len, ctx);
                    }
                    Argument::Named((_, _, None)) => {}
                }
            }
        }
        _ => {}
    }
}

fn flatten_nu_source(text: &str, eol_as_semicolon: bool) -> String {
    if !text.contains(['\n', '\r', '#']) {
        return text.trim().to_string();
    }
    let (ast, top_pipelines) = collect_ast_flatten_ctx(text);
    let pipelines = eol_as_semicolon.then_some(top_pipelines.as_slice());
    flatten_slice(text, 0, text.len(), &ast, pipelines)
}

fn flatten_slice(
    full: &str,
    start: usize,
    end: usize,
    ast: &AstFlattenCtx,
    pipelines: Option<&[(usize, usize)]>,
) -> String {
    let text = &full[start..end];
    if !text.contains(['\n', '\r', '#']) {
        return text.trim().to_string();
    }
    let (tokens, err) = nu_parser::lex(text.as_bytes(), start, &[], &[], false);
    if err.is_some() {
        return fallback_flatten_raw(text);
    }

    let mut out = String::new();
    let mut prev_kind: Option<nu_parser::TokenContents> = None;
    let mut prev_span_start = 0usize;
    let mut pending_eol = false;

    for tok in tokens {
        if tok.contents == nu_parser::TokenContents::Comment {
            continue;
        }
        if tok.contents == nu_parser::TokenContents::Eol {
            if prev_kind.is_some() {
                pending_eol = true;
            }
            continue;
        }
        let piece = flatten_token_in_ast(full, tok.span.start, tok.span.end, ast);
        if let Some(prev) = prev_kind {
            if pending_eol {
                let needs_semi = if let Some(ranges) = pipelines {
                    needs_semicolon_between(
                        prev,
                        prev_span_start,
                        tok.contents,
                        tok.span.start,
                        ranges,
                    )
                } else {
                    false
                };
                if needs_semi {
                    out.push_str("; ");
                } else {
                    out.push(' ');
                }
            } else if tok.contents != nu_parser::TokenContents::Semicolon {
                out.push(' ');
            }
        }
        out.push_str(&piece);
        prev_kind = Some(tok.contents);
        prev_span_start = tok.span.start;
        pending_eol = false;
    }
    out
}

fn is_pipe_or_semi(kind: nu_parser::TokenContents) -> bool {
    use nu_parser::TokenContents;
    matches!(
        kind,
        TokenContents::Pipe
            | TokenContents::PipePipe
            | TokenContents::ErrGreaterPipe
            | TokenContents::OutErrGreaterPipe
            | TokenContents::Semicolon
    )
}

fn needs_semicolon_between(
    prev_kind: nu_parser::TokenContents,
    prev_start: usize,
    next_kind: nu_parser::TokenContents,
    next_start: usize,
    ranges: &[(usize, usize)],
) -> bool {
    if is_pipe_or_semi(prev_kind) || is_pipe_or_semi(next_kind) {
        return false;
    }
    if ranges.is_empty() {
        return true;
    }
    match (
        pipeline_index_at(ranges, prev_start),
        pipeline_index_at(ranges, next_start),
    ) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

fn pipeline_index_at(ranges: &[(usize, usize)], pos: usize) -> Option<usize> {
    if let Some(idx) = ranges.iter().position(|&(s, e)| pos >= s && pos < e) {
        return Some(idx);
    }
    ranges.iter().rposition(|&(s, _)| s <= pos)
}

fn extract_block_pipeline_spans(
    ws: &nu_protocol::engine::StateWorkingSet<'_>,
    block: &nu_protocol::ast::Block,
    offset: usize,
) -> Vec<(usize, usize)> {
    // Unwrap top-level `$in` collector wrapper (`Expr::Collect(_, Expr::Block(bid))`).
    let effective = if let [pipe] = block.pipelines.as_slice()
        && let [elem] = pipe.elements.as_slice()
        && let nu_protocol::ast::Expr::Collect(_, inner) = &elem.expr.expr
        && let nu_protocol::ast::Expr::Block(bid) = inner.expr
    {
        ws.get_block(bid)
    } else {
        block
    };
    let mut ranges = Vec::new();
    for pipe in &effective.pipelines {
        let mut start = usize::MAX;
        let mut end = 0usize;
        for elem in &pipe.elements {
            if let Some(p) = elem.pipe {
                start = start.min(p.start);
                end = end.max(p.end);
            }
            start = start.min(elem.expr.span.start);
            end = end.max(elem.expr.span.end);
            if let Some(redir) = &elem.redirection {
                match redir {
                    nu_protocol::ast::PipelineRedirection::Single { target, .. } => {
                        let s = target.span();
                        start = start.min(s.start);
                        end = end.max(s.end);
                    }
                    nu_protocol::ast::PipelineRedirection::Separate { out, err } => {
                        for s in [out.span(), err.span()] {
                            start = start.min(s.start);
                            end = end.max(s.end);
                        }
                    }
                }
            }
        }
        if start <= end && end > offset {
            ranges.push((start.saturating_sub(offset), end - offset));
        }
    }
    ranges
}

fn parse_top_level_pipeline_spans(text: &str) -> Vec<(usize, usize)> {
    let mut ws = nu_protocol::engine::StateWorkingSet::new(&crate::check::ENGINE);
    let base = ws.next_span_start();
    let block = nu_parser::parse(&mut ws, None, text.as_bytes(), false);
    extract_block_pipeline_spans(&ws, &block, base)
}

fn parse_wrapped_pipeline_spans(wrapped: &str, inner_offset: usize) -> Option<Vec<(usize, usize)>> {
    let mut ws = nu_protocol::engine::StateWorkingSet::new(&crate::check::ENGINE);
    let base = ws.next_span_start();
    let block = nu_parser::parse(&mut ws, None, wrapped.as_bytes(), false);
    let mut first_expr = block
        .pipelines
        .first()
        .and_then(|p| p.elements.first())
        .map(|e| &e.expr.expr)?;
    if let nu_protocol::ast::Expr::FullCellPath(fcp) = first_expr
        && fcp.tail.is_empty()
    {
        first_expr = &fcp.head.expr;
    }
    match first_expr {
        nu_protocol::ast::Expr::Record(_) => None,
        nu_protocol::ast::Expr::Block(bid)
        | nu_protocol::ast::Expr::Closure(bid)
        | nu_protocol::ast::Expr::Subexpression(bid) => Some(extract_block_pipeline_spans(
            &ws,
            ws.get_block(*bid),
            base + inner_offset,
        )),
        _ => Some(extract_block_pipeline_spans(
            &ws,
            &block,
            base + inner_offset,
        )),
    }
}

fn escape_single_line_double_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len() + 2);
    out.push('"');
    for ch in inner.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn flatten_token_in_ast(full: &str, start: usize, end: usize, ast: &AstFlattenCtx) -> String {
    let raw = &full[start..end];
    if !raw.contains(['\n', '\r', '#']) {
        return raw.to_string();
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return if inner.contains(['\n', '\r']) {
            escape_single_line_double_quoted(inner)
        } else {
            raw.to_string()
        };
    }
    if let Some(inner) = strip_raw_string(raw) {
        return if inner.contains(['\n', '\r']) {
            escape_single_line_double_quoted(inner)
        } else {
            raw.to_string()
        };
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        return if raw.contains(['\n', '\r']) {
            raw.replace("\r\n", "\\n")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
        } else {
            raw.to_string()
        };
    }
    if let Some(inner) = raw.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        return if inner.contains(['\n', '\r']) {
            escape_single_line_double_quoted(inner)
        } else {
            raw.to_string()
        };
    }
    if raw.starts_with("$\"") && raw.ends_with('"') && raw.len() >= 3 {
        return format!(
            "$\"{}\"",
            flatten_interpolated_in_ast(full, start + 2, end - 1, true, ast)
        );
    }
    if raw.starts_with("$'") && raw.ends_with('\'') && raw.len() >= 3 {
        return if raw.contains(['\n', '\r']) {
            format!(
                "$\"{}\"",
                flatten_interpolated_in_ast(full, start + 2, end - 1, false, ast)
            )
        } else {
            raw.to_string()
        };
    }
    if let Some((open, inner, suffix)) = split_delimited_token(raw) {
        let inner_start = start + 1;
        let inner_end = inner_start + inner.len();
        let delim_end = inner_end + 1;
        let delim_span = (start, delim_end);

        let flattened = match open {
            '{' => {
                if let Some(arms) = ast.match_blocks.get(&delim_span) {
                    if arms.is_empty() {
                        "{}".to_string()
                    } else {
                        let rendered: Vec<String> = arms
                            .iter()
                            .map(|arm| {
                                let pat =
                                    flatten_slice(full, arm.pattern.0, arm.pattern.1, ast, None);
                                let body = flatten_slice(full, arm.body.0, arm.body.1, ast, None);
                                match arm.guard {
                                    Some((gs, ge)) => {
                                        let guard = flatten_slice(full, gs, ge, ast, None);
                                        format!("{pat} if {guard} => {body}")
                                    }
                                    None => format!("{pat} => {body}"),
                                }
                            })
                            .collect();
                        format!("{{ {} }}", rendered.join(", "))
                    }
                } else if ast.records.contains(&delim_span) {
                    let body = flatten_slice(full, inner_start, inner_end, ast, None);
                    if body.is_empty() {
                        "{}".to_string()
                    } else {
                        format!("{{ {body} }}")
                    }
                } else if let Some((params, rest)) = split_closure_params(inner) {
                    let rest_start = inner_end - rest.len();
                    let body = if let Some(ranges) = ast.block_pipelines.get(&delim_span) {
                        flatten_slice(full, rest_start, inner_end, ast, Some(ranges))
                    } else {
                        let wrapped = format!("{{|{params}|{rest}}}");
                        let shifted: Vec<(usize, usize)> =
                            parse_wrapped_pipeline_spans(&wrapped, params.len() + 3)
                                .unwrap_or_else(|| parse_top_level_pipeline_spans(rest))
                                .into_iter()
                                .map(|(s, e)| (s + rest_start, e + rest_start))
                                .collect();
                        flatten_slice(full, rest_start, inner_end, ast, Some(&shifted))
                    };
                    if body.is_empty() {
                        format!("{{|{params}|}}")
                    } else {
                        format!("{{|{params}| {body} }}")
                    }
                } else {
                    let body = if let Some(ranges) = ast.block_pipelines.get(&delim_span) {
                        flatten_slice(full, inner_start, inner_end, ast, Some(ranges))
                    } else {
                        let braced = format!("{{{inner}}}");
                        let shifted = parse_wrapped_pipeline_spans(&braced, 1).map(|v| {
                            v.into_iter()
                                .map(|(s, e)| (s + inner_start, e + inner_start))
                                .collect::<Vec<_>>()
                        });
                        flatten_slice(full, inner_start, inner_end, ast, shifted.as_deref())
                    };
                    if body.is_empty() {
                        "{}".to_string()
                    } else {
                        format!("{{ {body} }}")
                    }
                }
            }
            '(' => {
                let body = if let Some(ranges) = ast.block_pipelines.get(&delim_span) {
                    flatten_slice(full, inner_start, inner_end, ast, Some(ranges))
                } else {
                    let wrapped = format!("({inner})");
                    let shifted: Vec<(usize, usize)> = parse_wrapped_pipeline_spans(&wrapped, 1)
                        .unwrap_or_else(|| parse_top_level_pipeline_spans(inner))
                        .into_iter()
                        .map(|(s, e)| (s + inner_start, e + inner_start))
                        .collect();
                    flatten_slice(full, inner_start, inner_end, ast, Some(&shifted))
                };
                format!("({body})")
            }
            '[' => format!(
                "[{}]",
                flatten_slice(full, inner_start, inner_end, ast, None)
            ),
            _ => unreachable!(),
        };
        let suffix_flat = if suffix.contains(['\n', '\r', '#']) {
            flatten_slice(full, delim_end, end, ast, None)
        } else {
            suffix.to_string()
        };
        return format!("{flattened}{suffix_flat}");
    }
    fallback_flatten_raw(raw)
}

fn strip_raw_string(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix('r')?;
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 {
        return None;
    }
    let after_open = rest[hashes..].strip_prefix('\'')?;
    let suffix = format!("'{}", "#".repeat(hashes));
    after_open.strip_suffix(&suffix)
}

fn split_closure_params(inner: &str) -> Option<(&str, &str)> {
    let trimmed = inner.trim_start();
    let after_first = trimmed.strip_prefix('|')?;
    let close = after_first.find('|')?;
    let params = &after_first[..close];
    if params.contains('\n') {
        return None;
    }
    Some((params, &after_first[close + 1..]))
}

/// Return the exclusive byte offset after a Nushell raw string (`r#*'...'#*`) starting at `start`, when it begins at a valid token boundary.
fn scan_raw_string_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'r') {
        return None;
    }
    if start > 0 {
        let prev = bytes[start - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    let mut hashes = 0usize;
    while bytes.get(start + 1 + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if hashes == 0 || bytes.get(start + 1 + hashes) != Some(&b'\'') {
        return None;
    }
    let mut j = start + 1 + hashes + 1;
    while j < bytes.len() {
        if bytes[j] == b'\''
            && j + 1 + hashes <= bytes.len()
            && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    None
}

/// Return whether `#` at `idx` starts a Nushell line comment outside string literals.
fn is_comment_hash(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    matches!(
        bytes[idx - 1],
        b' ' | b'\t' | b'\n' | b'\r' | b'(' | b'[' | b'{' | b';' | b',' | b'|'
    )
}

/// Split a delimited token (`{...}`, `(...)`, `[...]`) plus any trailing cell-path suffix (e.g. `({...}).a`), honoring Nushell raw strings (`r#*'...'#*`), backtick strings, interpolated strings, and comments.
fn split_delimited_token(raw: &str) -> Option<(char, &str, &str)> {
    let open = raw.chars().next()?;
    let close = match open {
        '{' => '}',
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    // First ask `nu_parser::lex` on the interior `&raw[1..]`: Nushell's own lexer handles nested
    // raw strings, interpolated strings, backticks, comments, and balanced delimiters natively,
    // stopping with an `ExtraClosingDelimiter` or a bare closing token at the matching `close`.
    let inner_bytes = &raw.as_bytes()[1..];
    let (tokens, err) = nu_parser::lex(inner_bytes, 1, &[], &[close as u8], false);
    if let Some(tok) = tokens
        .iter()
        .find(|t| raw.as_bytes().get(t.span.start..t.span.end) == Some(&[close as u8]))
    {
        return Some((open, &raw[1..tok.span.start], &raw[tok.span.end..]));
    }
    if let Some(err) = err {
        let span = err.span();
        if span.start >= 1
            && span.end <= raw.len()
            && raw.as_bytes().get(span.start..span.end) == Some(&[close as u8])
        {
            return Some((open, &raw[1..span.start], &raw[span.end..]));
        }
    }

    // Fallback scanner for incomplete/unusual fragments that `nu_parser::lex` could not delimit.
    let bytes = raw.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if in_backtick {
            if b == b'`' {
                in_backtick = false;
            }
        } else if let Some(end) = scan_raw_string_end(bytes, i) {
            i = end;
            continue;
        } else {
            match b {
                b'#' if is_comment_hash(bytes, i) => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'`' => in_backtick = true,
                _ if b == open as u8 => depth += 1,
                _ if b == close as u8 => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((open, &raw[1..i], &raw[i + 1..]));
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn flatten_interpolated_in_ast(
    full: &str,
    start: usize,
    end: usize,
    was_double_quoted: bool,
    ast: &AstFlattenCtx,
) -> String {
    let inner = &full[start..end];
    let mut out = String::new();
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if was_double_quoted && bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push('\\');
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if bytes[i] == b'('
            && let Some((_, expr_inner, _)) = split_delimited_token(&inner[i..])
        {
            let sub_start = start + i;
            let sub_end = sub_start + expr_inner.len() + 2;
            out.push('(');
            if let Some(ranges) = ast.block_pipelines.get(&(sub_start, sub_end)) {
                out.push_str(&flatten_slice(
                    full,
                    sub_start + 1,
                    sub_end - 1,
                    ast,
                    Some(ranges),
                ));
            } else {
                out.push_str(&flatten_nu_source(expr_inner, true));
            }
            out.push(')');
            i += expr_inner.len() + 2;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap();
        match ch {
            '\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\\' if !was_double_quoted => out.push_str("\\\\"),
            '"' if !was_double_quoted => out.push_str("\\\""),
            c => out.push(c),
        }
        i += ch.len_utf8();
    }
    out
}

fn fallback_flatten_raw(text: &str) -> String {
    text.lines()
        .map(|line| {
            let bytes = line.as_bytes();
            let mut in_single = false;
            let mut in_double = false;
            let mut in_backtick = false;
            let mut escaped = false;
            let mut cut = line.len();
            let mut i = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if in_double {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_double = false;
                    }
                } else if in_single {
                    if b == b'\'' {
                        in_single = false;
                    }
                } else if in_backtick {
                    if b == b'`' {
                        in_backtick = false;
                    }
                } else if let Some(end) = scan_raw_string_end(bytes, i) {
                    i = end;
                    continue;
                } else {
                    match b {
                        b'"' => in_double = true,
                        b'\'' => in_single = true,
                        b'`' => in_backtick = true,
                        b'#' if is_comment_hash(bytes, i) => {
                            cut = i;
                            break;
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
            line[..cut].trim()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The comment paragraphs and attribute lines above a definition.
fn head(doc: &[Vec<String>], attrs: &[Attr]) -> Tokens {
    quote! {
        $(for paragraph in doc join (#$['\r']) =>
            $(for line in paragraph.iter().flat_map(|line| line.split('\n')) => $(comment(line))$['\r'])
        )
        $(for attr in attrs =>
            @$(attr.name.as_str())$(for arg in &attr.args => $[' ']$(attr_arg(arg)))$['\r']
        )
    }
}

fn comment(line: &str) -> String {
    if line.is_empty() {
        "#".to_string()
    } else {
        format!("# {line}")
    }
}

fn def_tokens(def: &Def) -> Tokens {
    quote! {
        $(head(&def.doc, &def.attrs))
        $(if def.export => export$[' '])def $(def.name.printed()) $(signature(&def.params, &def.io)) {
            $(for stmt in &def.body join ($['\r']) => $(stmt_tokens(stmt)))
        }
    }
}

/// A verbatim block, line by line, so genco's indentation cannot touch it; a blank line in it stays one blank line.
fn verbatim_tokens(source: &str) -> Tokens {
    quote!($(for line in source.trim_end().lines() => $(if line.is_empty() { $['\n'] } else { $(line.to_string())$['\r'] })))
}

/// `[` one parameter per line `]`, trailing comments aligned two columns past the longest parameter, then `: input -> output` when declared.
fn signature(params: &Params, io: &Option<(Type, Type)>) -> Tokens {
    let texts: Vec<String> = params.iter().map(|param| param_text(param) + ",").collect();
    let width = texts.iter().map(String::len).max().unwrap_or(0);
    let lines: Vec<String> = texts
        .iter()
        .zip(params.iter())
        .map(|(text, param)| match param_doc(param) {
            Some(doc) => format!("{text}{}# {doc}", " ".repeat(width + 2 - text.len())),
            None => text.clone(),
        })
        .collect();
    let io =
        quote!($(if let Some((input, output)) = io => : $(input.as_str()) -> $(output.as_str())));
    if params.is_empty() {
        return quote!([]$io);
    }
    quote! {
        [
            $(for line in lines join ($['\r']) => $line)
        ]$io
    }
}

/// An attribute argument: single-quoted so it reads as written, or a raw string when it contains `'`.
fn attr_arg(text: &str) -> String {
    if !text.contains('\'') {
        return format!("'{text}'");
    }
    let mut hashes = String::from("#");
    while text.contains(&format!("'{hashes}")) {
        hashes.push('#');
    }
    format!("r{hashes}'{text}'{hashes}")
}

/// A parameter as written in a signature, without its comment.
fn param_text(param: &Param) -> String {
    let completer_text = |completer: &Option<Completer>| match completer {
        Some(Completer::List(items)) => {
            format!(
                "@[{}]",
                items
                    .iter()
                    .map(|item| word(item))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        }
        Some(Completer::Command(name)) => format!("@{}", name.printed()),
        None => String::new(),
    };
    let default_text = |default: &Option<Value>| match default {
        Some(value) => format!(" = {}", crate::default_text(value)),
        None => String::new(),
    };
    match param {
        Param::Positional {
            name,
            ty,
            optional,
            default,
            completer,
            ..
        } => {
            let mark = if *optional && default.is_none() {
                "?"
            } else {
                ""
            };
            format!(
                "{}{mark}: {}{}{}",
                name.as_str(),
                ty.as_str(),
                completer_text(completer),
                default_text(default)
            )
        }
        Param::Rest {
            name,
            ty,
            completer,
            ..
        } => format!(
            "...{}: {}{}",
            name.as_str(),
            ty.as_str(),
            completer_text(completer)
        ),
        Param::Flag {
            long,
            short,
            ty,
            default,
            completer,
            ..
        } => {
            let short = short.map(|c| format!(" (-{c})")).unwrap_or_default();
            let typed = match ty {
                Some(ty) => format!(": {}{}", ty.as_str(), completer_text(completer)),
                None => String::new(),
            };
            format!("--{}{short}{typed}{}", long.as_str(), default_text(default))
        }
    }
}

/// A parameter's documentation on one line: Nushell reads only the comment beside it.
fn param_doc(param: &Param) -> Option<String> {
    let doc = match param {
        Param::Positional { doc, .. } | Param::Rest { doc, .. } | Param::Flag { doc, .. } => {
            doc.as_deref()?
        }
    };
    Some(
        doc.split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn stmt_tokens(stmt: &Stmt) -> Tokens {
    match stmt {
        Stmt::Use { path, member } => {
            let import = member
                .as_ref()
                .map(CommandName::printed)
                .unwrap_or_else(|| "*".into());
            quote!(use $(crate::word(path)) $import)
        }
        Stmt::Alias { name, target } => quote!(alias $(name.printed()) = $(target.printed())),
        Stmt::Let { name, value } => quote!(let $(name.as_str()) = $(expr_tokens(value, true))),
        Stmt::Const { name, value } => {
            quote!(const $(name.as_str()) = $(expr_tokens(value, true)))
        }
        Stmt::Def(def) => def_tokens(def),
        Stmt::Pipeline(stages) => {
            quote!($(for stage in stages join ( | ) => $(expr_tokens(stage, false))))
        }
    }
}

/// An expression; `statement_value` is a record that is the whole right side of a `let`.
/// A record goes one field per line when it is that, has more than three fields, or holds a closure.
fn expr_tokens(expr: &Expr, statement_value: bool) -> Tokens {
    match expr {
        Expr::Var(name) => quote!($(format!("${}", name.as_str()))),
        Expr::Cell { var, path } => {
            let mut text = format!("${}", var.as_str());
            for part in path {
                text.push('.');
                text.push_str(&word(part));
            }
            quote!($text)
        }
        Expr::Literal(value) => quote!($(nuon(value))),
        Expr::Raw(text) => quote!($text),
        Expr::Str(text) => quote!($(word(text))),
        Expr::List(items) => {
            quote!([$(for item in items join ($[' ']) => $(expr_tokens(item, false)))])
        }
        Expr::Record(fields)
            if statement_value
                || fields.len() > 3
                || fields.iter().any(|(_, v)| matches!(v, Expr::Closure(_))) =>
        {
            quote! {
                {
                    $(for (key, value) in fields join ($['\r']) => $(word(key)): $(expr_tokens(value, false)))
                }
            }
        }
        Expr::Record(fields) => {
            quote!({$(for (key, value) in fields join (, ) => $(word(key)): $(expr_tokens(value, false)))})
        }
        // A call writes a many-word name bare; only a definition, an alias or a completer
        // reference quotes one.
        Expr::Call { name, args } => {
            quote!($(name.as_str())$(for arg in args => $[' ']$(expr_tokens(arg, false))))
        }
        Expr::External { name, args } => {
            quote!(^$(word(name))$(for arg in args => $[' ']$(expr_tokens(arg, false))))
        }
        Expr::Group(inner) => quote!(($(expr_tokens(inner, false)))),
        Expr::Infix { lhs, op, rhs } => {
            quote!($(expr_tokens(lhs, false)) $(op.as_str()) $(expr_tokens(rhs, false)))
        }
        Expr::Pipeline(stages) => {
            quote!($(for stage in stages join ( | ) => $(expr_tokens(stage, false))))
        }
        Expr::If {
            cond,
            then,
            otherwise,
        } => quote! {
            if $(expr_tokens(cond, false)) { $(block_body_tokens(then)) } else { $(block_body_tokens(otherwise)) }
        },
        Expr::Match { scrutinee, arms } => quote! {
            match $(expr_tokens(scrutinee, false)) {
                $(for (pat, body) in arms join (,$['\r']) => $pat => { $(block_body_tokens(body)) })
            }
        },
        Expr::Block(stmts) => quote! {
            {
                $(for stmt in stmts join ($['\r']) => $(stmt_tokens(stmt)))
            }
        },
        Expr::Closure(body) => quote!({ $(expr_tokens(body, false)) }),
        Expr::ClosureWith { param, body } => {
            quote!({$(format!("|{}|", param.as_str())) $(expr_tokens(body, false)) })
        }
        Expr::Spread(inner) => match inner.as_ref() {
            Expr::Var(_) => quote!(...$(expr_tokens(inner, false))),
            _ => quote!(...($(expr_tokens(inner, false)))),
        },
    }
}

fn block_body_tokens(expr: &Expr) -> Tokens {
    match expr {
        Expr::Block(stmts) => quote! {
            $(for stmt in stmts join ($['\r']) => $(stmt_tokens(stmt)))
        },
        other => expr_tokens(other, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(s: &str) -> Ident {
        Ident::new(s).unwrap()
    }

    #[test]
    fn prints_a_def() {
        let def = Def {
            export: true,
            doc: vec![
                vec!["Greet someone".into()],
                vec!["Loudly, if asked.\nOr not.".into()],
            ],
            attrs: vec![Attr {
                name: FlagName::new("usage").unwrap(),
                args: vec!["arg \"<name>\" help=\"Who\"".into()],
            }],
            name: CommandName::new("main").unwrap(),
            params: Params::new(vec![
                Param::Positional {
                    name: ident("name"),
                    ty: Type::new("string").unwrap(),
                    optional: false,
                    default: None,
                    completer: None,
                    doc: Some("Who\nby name".into()),
                },
                Param::Flag {
                    long: FlagName::new("loud").unwrap(),
                    short: Some('l'),
                    ty: None,
                    default: None,
                    completer: None,
                    doc: Some("Shout".into()),
                },
            ])
            .unwrap(),
            io: None,
            body: vec![
                Stmt::Let {
                    name: ident("usage"),
                    value: Expr::Record(vec![
                        ("cmd".into(), Expr::List(vec![])),
                        (
                            "args".into(),
                            Expr::Record(vec![("name".into(), Expr::Var(ident("name")))]),
                        ),
                        (
                            "flags".into(),
                            Expr::Record(vec![(
                                "loud".into(),
                                Expr::Group(Box::new(Expr::Call {
                                    name: CommandName::new("not").unwrap(),
                                    args: vec![Expr::Var(ident("loud"))],
                                })),
                            )]),
                        ),
                    ]),
                },
                Stmt::Pipeline(vec![
                    Expr::Var(ident("in")),
                    Expr::Call {
                        name: CommandName::new("run").unwrap(),
                        args: vec![Expr::Str("../script.nu".into())],
                    },
                ]),
            ],
        };
        let module = Module {
            preamble: vec![Stmt::Alias {
                name: CommandName::new("attr usage").unwrap(),
                target: CommandName::new("echo").unwrap(),
            }],
            items: vec![Item::Def(def)],
        };
        let expected = r#"alias "attr usage" = echo

# Greet someone
#
# Loudly, if asked.
# Or not.
@usage 'arg "<name>" help="Who"'
export def main [
    name: string,  # Who by name
    --loud (-l),   # Shout
] {
    let usage = {
        cmd: []
        args: {name: $name}
        flags: {loud: (not $loud)}
    }
    $in | run "../script.nu"
}
"#;
        assert_eq!(print(&module), expected);
    }

    #[test]
    fn prints_a_def_on_one_line() {
        let def = Def {
            export: false,
            doc: vec![vec!["Dropped".into()]],
            attrs: vec![],
            name: CommandName::new("./x.nu sub").unwrap(),
            params: Params::new(vec![
                Param::Positional {
                    name: ident("name"),
                    ty: Type::new("string").unwrap(),
                    optional: false,
                    default: None,
                    completer: Some(Completer::List(vec!["a".into(), "b c".into()])),
                    doc: Some("Dropped too".into()),
                },
                Param::Flag {
                    long: FlagName::new("count").unwrap(),
                    short: Some('c'),
                    ty: Some(Type::new("int").unwrap()),
                    default: None,
                    completer: None,
                    doc: None,
                },
            ])
            .unwrap(),
            io: Some((
                Type::new("nothing").unwrap(),
                Type::new("list<int>").unwrap(),
            )),
            body: vec![
                Stmt::Const {
                    name: ident("target"),
                    value: Expr::Raw("path self x.nu".into()),
                },
                Stmt::Pipeline(vec![Expr::Call {
                    name: CommandName::new("run").unwrap(),
                    args: vec![
                        Expr::Var(ident("target")),
                        Expr::Record(
                            ["a", "b", "c", "d"]
                                .map(|key| (key.to_string(), Expr::Var(ident("count"))))
                                .to_vec(),
                        ),
                    ],
                }]),
            ],
        };
        // A record of more than three fields is broken over lines elsewhere.
        assert_eq!(
            print_line(&def),
            r#"def "./x.nu sub" [name: string@[a "b c"], --count (-c): int]: nothing -> list<int> { const target = path self x.nu; run $target { a: $count b: $count c: $count d: $count } }"#
        );
    }

    #[test]
    fn prints_a_wrapper_with_verbatim_helpers() {
        let wrapper = Def {
            export: true,
            doc: vec![vec!["Show status".into()]],
            attrs: vec![],
            name: CommandName::new("demo status").unwrap(),
            params: Params::new(vec![Param::Flag {
                long: FlagName::new("format").unwrap(),
                short: None,
                ty: Some(Type::new("string").unwrap()),
                default: None,
                completer: Some(Completer::List(vec!["human".into(), "json".into()])),
                doc: Some("Output format".into()),
            }])
            .unwrap(),
            io: Some((
                Type::new("nothing").unwrap(),
                Type::new("oneof<string, record<ok: bool>>").unwrap(),
            )),
            body: vec![
                Stmt::Let {
                    name: ident("output"),
                    value: Expr::If {
                        cond: Box::new(Expr::Var(ident("json"))),
                        then: Box::new(Expr::Literal(Value::test_string("json"))),
                        otherwise: Box::new(Expr::Pipeline(vec![
                            Expr::Var(ident("format")),
                            Expr::Call {
                                name: CommandName::new("default").unwrap(),
                                args: vec![Expr::Literal(Value::test_string("human"))],
                            },
                        ])),
                    },
                },
                Stmt::Pipeline(vec![
                    Expr::External {
                        name: "demo".into(),
                        args: vec![
                            Expr::Str("status".into()),
                            Expr::Spread(Box::new(Expr::Call {
                                name: CommandName::new("nus argv").unwrap(),
                                args: vec![
                                    Expr::List(vec![Expr::Spread(Box::new(Expr::Var(ident(
                                        "args",
                                    ))))]),
                                    Expr::Record(vec![(
                                        "--format".into(),
                                        Expr::Var(ident("format")),
                                    )]),
                                ],
                            })),
                        ],
                    },
                    Expr::Call {
                        name: CommandName::new("nus decode").unwrap(),
                        args: vec![
                            Expr::Var(ident("output")),
                            Expr::Record(vec![(
                                "json".into(),
                                Expr::Closure(Box::new(Expr::Pipeline(vec![Expr::Call {
                                    name: CommandName::new("from json").unwrap(),
                                    args: vec![],
                                }]))),
                            )]),
                        ],
                    },
                ]),
            ],
        };
        let module = Module {
            preamble: vec![],
            items: vec![
                Item::Verbatim("def helper [] {\n    1\n}\n".into()),
                Item::Def(wrapper),
            ],
        };
        let expected = r#"def helper [] {
    1
}

# Show status
export def "demo status" [
    --format: string@[human json],  # Output format
]: nothing -> oneof<string, record<ok: bool>> {
    let output = if $json { "json" } else { $format | default "human" }
    ^demo status ...(nus argv [...$args] {--format: $format}) | nus decode $output {
        json: { from json }
    }
}
"#;
        assert_eq!(print(&module), expected);
    }

    #[test]
    fn params_must_be_ordered() {
        let flag = Param::Flag {
            long: FlagName::new("x").unwrap(),
            short: None,
            ty: None,
            default: None,
            completer: None,
            doc: None,
        };
        let positional = Param::Positional {
            name: ident("a"),
            ty: Type::new("string").unwrap(),
            optional: false,
            default: None,
            completer: None,
            doc: None,
        };
        assert!(Params::new(vec![flag, positional]).is_err());
    }

    #[test]
    fn print_line_handles_blocks_comments_multiline_strings_and_external_quoting() {
        let def = Def {
            export: true,
            doc: vec![],
            attrs: vec![],
            name: CommandName::new("sample").unwrap(),
            params: Params::new(vec![Param::Positional {
                name: ident("flag"),
                ty: Type::new("bool").unwrap(),
                optional: false,
                default: None,
                completer: None,
                doc: None,
            }])
            .unwrap(),
            io: None,
            body: vec![
                Stmt::Let {
                    name: ident("res"),
                    value: Expr::If {
                        cond: Box::new(Expr::Var(ident("flag"))),
                        then: Box::new(Expr::Block(vec![
                            Stmt::Let {
                                name: ident("a"),
                                value: Expr::Literal(Value::test_int(1)),
                            },
                            Stmt::Let {
                                name: ident("b"),
                                value: Expr::Literal(Value::test_int(2)),
                            },
                            Stmt::Pipeline(vec![Expr::Infix {
                                lhs: Box::new(Expr::Var(ident("a"))),
                                op: Infix::Add,
                                rhs: Box::new(Expr::Var(ident("b"))),
                            }]),
                        ])),
                        otherwise: Box::new(Expr::Raw(
                            "# branch comment\nlet s = 'hello\nworld'\nlet r = r#'raw\nline'#\n$s | str length".into(),
                        )),
                    },
                },
                Stmt::Pipeline(vec![Expr::External {
                    name: "my tool".into(),
                    args: vec![Expr::Var(ident("res"))],
                }]),
            ],
        };

        let one_line = print_line(&def);
        assert!(
            !one_line.contains('\n') && !one_line.contains('\r'),
            "expected single line, got:\n{one_line}"
        );
        assert!(
            one_line.contains(r#"^"my tool" $res"#),
            "expected quoted external command name, got:\n{one_line}"
        );
        assert!(
            one_line.contains("{ let a = 1; let b = 2; $a + $b }"),
            "expected semicolon-separated block statements, got:\n{one_line}"
        );
        crate::check_module("sample_mod", &one_line, None)
            .unwrap_or_else(|err| panic!("print_line output failed nu_parser:\n{one_line}\n{err}"));

        // Multi-line `print` must also quote `Expr::External` with spaces.
        let full = print(&Module {
            preamble: vec![],
            items: vec![Item::Def(def)],
        });
        assert!(
            full.contains(r#"^"my tool" $res"#),
            "expected quoted external in full print:\n{full}"
        );
        crate::check_module("sample_mod", &full, None)
            .unwrap_or_else(|err| panic!("full print failed nu_parser:\n{full}\n{err}"));
    }

    #[test]
    fn print_line_preserves_nested_raw_strings_and_strips_trailing_comments() {
        let cases = [
            ("(r#'a#b'#)", "(r#'a#b'#)"),
            ("(r##'a'#b'##)", "(r##'a'#b'##)"),
            ("(r#'a#b'# # trailing comment\n)", "(r#'a#b'#)"),
            ("r#'a#b'# # trailing comment", "r#'a#b'#"),
            (r#"($"val=(r#'a#b'#)")"#, r#"($"val=(r#'a#b'#)")"#),
            ("(r#'line1\nline2'# # comment\n)", r#"("line1\nline2")"#),
            ("(`a#b`)", "(`a#b`)"),
        ];

        for (raw_expr, expected_fragment) in cases {
            let def = Def {
                export: true,
                doc: vec![],
                attrs: vec![],
                name: CommandName::new("raw_test").unwrap(),
                params: Params::new(vec![]).unwrap(),
                io: None,
                body: vec![Stmt::Pipeline(vec![Expr::Raw(raw_expr.into())])],
            };
            let one_line = print_line(&def);
            assert!(
                !one_line.contains('\n') && !one_line.contains('\r'),
                "expected single line for `{raw_expr}`, got:\n{one_line}"
            );
            assert!(
                one_line.contains(expected_fragment),
                "expected `{expected_fragment}` in `{one_line}` for input `{raw_expr}`"
            );
            assert!(
                !one_line.contains("trailing comment"),
                "expected trailing comment to be stripped from `{one_line}`"
            );
            crate::check_module("raw_mod", &one_line, None).unwrap_or_else(|err| {
                panic!("print_line output for `{raw_expr}` failed nu_parser:\n{one_line}\n{err}")
            });
        }
    }

    #[test]
    fn print_line_preserves_statement_boundaries_and_execution_equivalence_in_nu() {
        let cases = [
            ("print and\nprint ok", "print and; print ok"),
            ("print or\nprint ok", "print or; print ok"),
            (
                "\"hi\" |\nstr length | print",
                "\"hi\" | str length | print",
            ),
            (
                "\"hi\"\n| str length | print",
                "\"hi\" | str length | print",
            ),
            (
                "print r#'line1\nline2'#\nprint ok",
                "print \"line1\\nline2\"; print ok",
            ),
            ("print (true\nand false)", "print (true and false)"),
            ("(print and\nprint ok)", "(print and print ok)"),
            (
                "do {\n  print and\n  print ok\n}",
                "do { print and; print ok }",
            ),
        ];

        for (raw_expr, expected_body) in cases {
            let def = Def {
                export: false,
                doc: vec![],
                attrs: vec![],
                name: CommandName::new("equiv").unwrap(),
                params: Params::new(vec![]).unwrap(),
                io: None,
                body: vec![Stmt::Pipeline(vec![Expr::Raw(raw_expr.into())])],
            };
            let one_line = print_line(&def);
            assert!(
                !one_line.contains('\n') && !one_line.contains('\r'),
                "expected single line for `{raw_expr}`, got:\n{one_line}"
            );
            assert!(
                one_line.contains(expected_body),
                "expected `{expected_body}` in `{one_line}` for `{raw_expr}`"
            );

            let multi = print(&Module {
                preamble: vec![],
                items: vec![Item::Def(def)],
            });

            // Verify execution equivalence in live Nu 0.117.
            let run_nu = |src: &str| {
                let script = format!("{src}\nequiv\n");
                let out = std::process::Command::new("nu")
                    .args(["-n", "-c", &script])
                    .output()
                    .expect("failed to execute `nu`");
                assert!(
                    out.status.success(),
                    "nu failed on:\n{script}\nstderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            assert_eq!(
                run_nu(&one_line),
                run_nu(&multi),
                "single-line execution diverged from multiline for `{raw_expr}`:\n  one_line: {one_line}\n  multi: {multi}"
            );
        }
    }

    #[test]
    fn print_line_preserves_multiline_match_arms_guards_blocks_and_nested_matches_in_nu() {
        let cases = [
            (
                "match 1 {\n  1 => 'one'\n  _ => 'other'\n}",
                "match 1 { 1 => 'one', _ => 'other' }",
            ),
            (
                "match 2 {\n  1 => 'one'\n  $x if ($x > 1) => {\n    let y = $x + 1\n    $y\n  }\n  _ => 0\n}",
                "match 2 { 1 => 'one', $x if ($x > 1) => { let y = $x + 1; $y }, _ => 0 }",
            ),
            (
                "match 2 {\n  $x if (do {\n    let threshold = 1\n    $x > $threshold\n  }) => {\n    match $x {\n      2 => {\n        let k = 10\n        $k + $x\n      }\n      _ => 0\n    }\n  }\n  _ => -1\n}",
                "match 2 { $x if (do { let threshold = 1; $x > $threshold }) => { match $x { 2 => { let k = 10; $k + $x }, _ => 0 } }, _ => -1 }",
            ),
            (
                "match 2 {\n  $x if (\n    $x > 1\n    and $x < 5\n  ) => 'mid'\n  _ => 'other'\n}",
                "match 2 { $x if ($x > 1 and $x < 5) => 'mid', _ => 'other' }",
            ),
            (
                "match {a: 1, b: 2} {\n  {\n    a: $x\n    b: $y\n  } => ($x + $y)\n  _ => 0\n}",
                "match {a: 1, b: 2} { { a: $x b: $y } => ($x + $y), _ => 0 }",
            ),
            (
                "$\"res=(match 1 {\n  1 => 'one'\n  _ => 'other'\n})\"",
                "$\"res=(match 1 { 1 => 'one', _ => 'other' })\"",
            ),
        ];

        for (raw_expr, expected_body) in cases {
            let def = Def {
                export: false,
                doc: vec![],
                attrs: vec![],
                name: CommandName::new("match_equiv").unwrap(),
                params: Params::new(vec![]).unwrap(),
                io: None,
                body: vec![Stmt::Pipeline(vec![Expr::Raw(raw_expr.into())])],
            };
            let one_line = print_line(&def);
            assert!(
                !one_line.contains('\n') && !one_line.contains('\r'),
                "expected single line for `{raw_expr}`, got:\n{one_line}"
            );
            assert!(
                one_line.contains(expected_body),
                "expected `{expected_body}` in `{one_line}` for `{raw_expr}`"
            );
            crate::check_module("match_mod", &one_line, None).unwrap_or_else(|err| {
                panic!("print_line output for `{raw_expr}` failed nu_parser:\n{one_line}\n{err}")
            });

            let multi = print(&Module {
                preamble: vec![],
                items: vec![Item::Def(def)],
            });

            let run_nu = |src: &str| {
                let script = format!("{src}\nmatch_equiv | print\n");
                let out = std::process::Command::new("nu")
                    .args(["-n", "-c", &script])
                    .output()
                    .expect("failed to execute `nu`");
                assert!(
                    out.status.success(),
                    "nu failed on:\n{script}\nstderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            assert_eq!(
                run_nu(&one_line),
                run_nu(&multi),
                "single-line execution diverged from multiline for `{raw_expr}`:\n  one_line: {one_line}\n  multi: {multi}"
            );
        }

        // Parameterized `def` where the scrutinee variable `$x` comes from the enclosing Def signature.
        let param_def = Def {
            export: false,
            doc: vec![],
            attrs: vec![],
            name: CommandName::new("match_param").unwrap(),
            params: Params::new(vec![Param::Positional {
                name: ident("x"),
                ty: Type::new("int").unwrap(),
                optional: false,
                default: None,
                completer: None,
                doc: None,
            }])
            .unwrap(),
            io: None,
            body: vec![Stmt::Pipeline(vec![Expr::Raw(
                "match $x {\n  1 => 'one'\n  _ => {\n    let msg = 'other'\n    $msg\n  }\n}"
                    .into(),
            )])],
        };
        let one_line = print_line(&param_def);
        assert!(
            one_line.contains("match $x { 1 => 'one', _ => { let msg = 'other'; $msg } }"),
            "unexpected parameterized match print_line: {one_line}"
        );
        crate::check_module("match_param_mod", &one_line, None).unwrap_or_else(|err| {
            panic!("parameterized match failed nu_parser:\n{one_line}\n{err}")
        });
    }
}
