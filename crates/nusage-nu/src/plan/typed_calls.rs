//! Calls of a generated command that Nushell accepts and a script does not mean.
//!
//! The root of a generated module is a `def --wrapped`, so a misspelled `jj stauts` parses and fails only when it runs.
//! Others parse to something else than the binary would make of the same words, silently: a flag given twice counts once, a bare `--` is dropped, and a flag whose value is optional takes the next word for it.

use std::collections::HashSet;

use nu_protocol::ast::{Argument, Call, Expr, Expression, Traverse};
use nu_protocol::engine::Command;
use nu_protocol::{DeclId, Span, SyntaxShape, Value, did_you_mean};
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
            [
                unknown_word(prog, call),
                repeated_flag(prog, call),
                next_word_taken(prog, call),
                dropped_dashes(prog, expr, call),
                interpolated_pattern(prog, call),
            ]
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

/// The declarations of the Usage spec that a generated command carries, which start with `node` and hold `property`, written here without the quotes that its value can have.
fn declared(decl: &dyn Command, node: &str, property: &str) -> Vec<String> {
    fn texts(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String { val, .. } => found.push(val.clone()),
            Value::List { vals, .. } => vals.iter().for_each(|val| texts(val, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for (name, value) in decl.attributes() {
        if name == "usage" {
            texts(&value, &mut found);
        }
    }
    found.retain(|text| {
        // The properties of the node itself, and not those of what it holds.
        let own = text.split(" {\n").next().unwrap_or(text);
        own.strip_prefix(node)
            .is_some_and(|rest| rest.starts_with(' '))
            && own.split(' ').any(|word| word.replace('"', "") == property)
    });
    found
}

/// A flag that takes a list, or a switch of a binary, given more than once.
fn repeated_flag(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    let signature = decl.signature();
    let mut seen = HashSet::new();
    call.arguments.iter().find_map(|arg| {
        let Argument::Named((long, short, value)) = arg else {
            return None;
        };
        // A flag with only a short name has no long one.
        let short = short.as_ref().map(|short| short.item.as_str());
        let key = if long.item.is_empty() { short? } else { &long.item };
        if seen.insert(key) {
            return None;
        }
        let name = decl.name();
        if value.is_none() {
            let generated = !declared(decl, "arg", "double_dash=preserve").is_empty();
            return generated.then(|| {
                (
                    "repeated_flag",
                    format!("`{name}` has `{}` more than once, and Nushell counts it once; call the binary: `^{name}`", spelled(key)),
                )
            });
        }
        let shape = signature.get_long_flag(&long.item)?.arg?;
        let advice = if takes_list(&shape) {
            format!("write `--{key} [a b]`")
        } else if value_optional(decl, key).is_some() {
            format!("call the binary: `^{name}`")
        } else {
            return None;
        };
        Some((
            "repeated_flag",
            format!("`{name}` has `--{key}` more than once, and Nushell keeps only the last; {advice}"),
        ))
    })
}

/// The declaration of a generated command's flag whose value is optional.
fn value_optional(decl: &dyn Command, long: &str) -> Option<String> {
    let flag = format!("--{long}");
    declared(decl, "flag", "value_optional=#true")
        .into_iter()
        .find(|text| {
            // Its names are the first word, quoted when there are several or a value.
            let names = text["flag ".len()..].trim_start();
            let names = match names.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next(),
                None => names.split(' ').next(),
            };
            names.is_some_and(|names| names.split(' ').any(|name| name == flag))
        })
}

fn spelled(name: &str) -> String {
    let dashes = if name.chars().count() == 1 { "-" } else { "--" };
    format!("{dashes}{name}")
}

/// The word after a flag whose value is optional and only ever attached, as in `git push --force-with-lease origin`: an operand to the binary, and the flag's value to Nushell.
fn next_word_taken(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    call.arguments.iter().find_map(|arg| {
        let Argument::Named((long, _, Some(value))) = arg else {
            return None;
        };
        // `true` is the flag without a value, and `null` is no flag.
        if matches!(value.expr, Expr::Bool(_) | Expr::Nothing)
            || !value_optional(decl, &long.item)?.contains(" require_equals=#true")
        {
            return None;
        }
        let flag = format!("--{}", long.item);
        let word = prog.span_text(value.span);
        let between = prog.span_text(Span::new(long.span.start, value.span.start));
        (!between.ends_with('=')).then(|| {
            (
                "next_word_taken",
                format!(
                    "`{}` takes `{word}` for the value of `{flag}`; write `{flag}={word}` if it is, and `{flag} true {word}` if not",
                    decl.name()
                ),
            )
        })
    })
}

/// A pattern in an interpolated operand, `$"($dir)/*.md"`: one word to `^git`, and to Nushell a glob that a command's parameter gets expanded.
fn interpolated_pattern(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    call.arguments.iter().find_map(|arg| {
        let Argument::Positional(value) = arg else {
            return None;
        };
        let Expr::GlobInterpolation(parts, _) = &value.expr else {
            return None;
        };
        let word = prog.span_text(value.span);
        let pattern = parts
            .iter()
            .any(|part| matches!(&part.expr, Expr::String(text) if text.contains(['*', '?', '['])));
        (word.starts_with('$') && pattern && !declared(decl, "arg", "double_dash=preserve").is_empty())
            .then(|| {
                (
                    "interpolated_pattern",
                    format!(
                        "Nushell expands the pattern in `{word}` for `{}`; write `({word})` to pass it as it is",
                        decl.name()
                    ),
                )
            })
    })
}

/// A bare `--`, which a binary can need to tell a path from a revision: `git checkout -- main`.
fn dropped_dashes(
    prog: &ParsedProgram<'_>,
    expr: &Expression,
    call: &Call,
) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    if declared(decl, "arg", "double_dash=preserve").is_empty() {
        return None;
    }
    let mut spans: Vec<Span> = call.arguments.iter().map(Argument::span).collect();
    spans.sort_by_key(|span| span.start);
    spans.push(Span::new(expr.span.end, expr.span.end));
    let mut from = call.head.end;
    for span in spans {
        if span.start > from {
            let gap = prog.span_text(Span::new(from, span.start));
            let bare = gap
                .lines()
                .filter_map(|line| line.split('#').next())
                .any(|line| line.split_whitespace().any(|word| word == "--"));
            if bare {
                return Some((
                    "dropped_dashes",
                    format!(
                        "Nushell drops the `--` of `{}`; write `\"--\"` to pass it on",
                        decl.name()
                    ),
                ));
            }
        }
        from = from.max(span.end);
    }
    None
}

fn takes_list(shape: &SyntaxShape) -> bool {
    match shape {
        SyntaxShape::List(_) => true,
        SyntaxShape::OneOf(shapes) => shapes.iter().any(takes_list),
        _ => false,
    }
}
