//! Calls of a generated command that Nushell accepts and a script does not mean.
//!
//! The root of a generated module is a `def --wrapped`, so a misspelled `jj stauts` parses and fails only when it runs.
//! A repeatable flag given twice parses too, and Nushell silently keeps only the last value.

use std::collections::HashSet;

use nu_protocol::ast::{Argument, Call, Expr, Expression, Traverse};
use nu_protocol::{DeclId, SyntaxShape, Value, did_you_mean};
use nusage_spec::forward::Forward;

use super::analyze::static_literal_string;
use super::{ParsedProgram, PlanDiagnostic};

/// The findings for every call in the program, those nested in blocks and definitions included.
pub(super) fn check(prog: &ParsedProgram<'_>) -> Vec<PlanDiagnostic> {
    let mut calls: Vec<(&Expression, &Call)> = Vec::new();
    prog.root_block.flat_map(
        &prog.working_set,
        &|expr| match &expr.expr {
            Expr::Call(call) => vec![(expr, call.as_ref())],
            _ => Vec::new(),
        },
        &mut calls,
    );
    calls
        .into_iter()
        .flat_map(|(expr, call)| {
            [unknown_word(prog, call), repeated_flag(prog, call)]
                .into_iter()
                .flatten()
                .map(|(code, message)| PlanDiagnostic {
                    level: "error".into(),
                    code: code.into(),
                    message,
                    line: prog.line_of(expr.span),
                })
        })
        .collect()
}

/// The first word a forwarding command would hand to its binary, when it is written out and the spec does not know it.
/// Words after a known one belong to it, and a word from a variable or a spread is known only when it runs.
fn unknown_word(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let ws = &prog.working_set;
    let decl = ws.get_decl(call.decl_id);
    let Forward { bin, words: known } = decl
        .attributes()
        .iter()
        .find_map(|(name, value)| (name == "usage").then(|| forward(value))?)?;
    let (first, word) = call
        .arguments
        .iter()
        .filter_map(|arg| match arg {
            Argument::Positional(expr) | Argument::Unknown(expr) => {
                Some((expr.span.start, static_literal_string(expr)))
            }
            Argument::Spread(expr) => Some((expr.span.start, None)),
            Argument::Named(_) => None,
        })
        .min_by_key(|(start, _)| *start)?;
    let word = word?;
    let spelled = word.split_once('=').map_or(word.as_str(), |(flag, _)| flag);
    if word == "--" || known.iter().any(|known| known == spelled) {
        return None;
    }

    let prefix = format!("{bin} ");
    let commands: HashSet<&str> = (0..ws.num_decls())
        .filter_map(|id| ws.get_decl(DeclId::new(id)).name().strip_prefix(&prefix))
        .filter_map(|path| path.split(' ').next())
        .collect();
    if commands.contains(word.as_str()) {
        // Nushell would have picked the command, had a flag not come before it.
        let flags = prog.span_text(nu_protocol::Span::new(call.head.end, first));
        return Some((
            "flags_before_command",
            format!(
                "flags before `{word}` make this a call of `{bin}`, which returns text; write `{bin} {word}` first and then `{}`",
                flags.trim()
            ),
        ));
    }
    let (kind, near) = if word.starts_with('-') {
        let signature = decl.signature();
        let own = signature
            .named
            .iter()
            .map(|flag| format!("--{}", flag.long));
        let flags: Vec<String> = known
            .into_iter()
            .filter(|known| known.starts_with("--"))
            .chain(own)
            .collect();
        ("flag", did_you_mean(&flags, spelled))
    } else {
        ("command", did_you_mean(commands.iter().copied(), &word))
    };
    let near = near.map_or(".".into(), |near| format!(", did you mean `{near}`?"));
    Some((
        "unknown_word",
        format!(
            "`{bin}` has no {kind} `{word}`{near} To run it anyway, call the binary: `^{bin} {word}`"
        ),
    ))
}

fn forward(value: &Value) -> Option<Forward> {
    match value {
        Value::String { val, .. } => Forward::parse_attr(val),
        Value::List { vals, .. } => vals.iter().find_map(forward),
        _ => None,
    }
}

/// A flag that takes a list, given more than once.
fn repeated_flag(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    let mut seen = HashSet::new();
    let long = call.arguments.iter().find_map(|arg| match arg {
        Argument::Named((long, _, Some(_))) => {
            (!seen.insert(long.item.as_str())).then_some(&long.item)
        }
        _ => None,
    })?;
    let signature = decl.signature();
    let shape = signature.get_long_flag(long)?.arg?;
    takes_list(&shape).then(|| {
        (
            "repeated_flag",
            format!(
                "`{}` has `--{long}` more than once, and Nushell keeps only the last; write `--{long} [a b]`",
                decl.name()
            ),
        )
    })
}

fn takes_list(shape: &SyntaxShape) -> bool {
    match shape {
        SyntaxShape::List(_) => true,
        SyntaxShape::OneOf(shapes) => shapes.iter().any(takes_list),
        _ => false,
    }
}
