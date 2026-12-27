//! Calls of a generated command that Nushell accepts and a script does not mean.
//!
//! The root of a generated module is a `def --wrapped`, so a misspelled `jj stauts` parses and fails only when it runs.
//! Others parse to something else than the binary would make of the same words, silently: a flag given twice counts once, a bare `--` is dropped, quotes inside a word stay in it, a flag whose value is optional takes the next word for it, and a list with an error in it is text.

use std::cell::RefCell;
use std::collections::HashSet;

use nu_protocol::ast::{Argument, Call, Expr, Expression, ExternalArgument, ListItem, Traverse};
use nu_protocol::engine::{Command, StateWorkingSet};
use nu_protocol::{DeclId, ParseError, Span, SyntaxShape, Value, did_you_mean};
use nusage_spec::forward::Forward;

use super::analyze::static_literal_string;
use super::{ParsedProgram, PlanDiagnostic};

/// The findings for every call in the program, those nested in blocks and definitions included.
pub(super) fn check(prog: &ParsedProgram<'_>) -> Vec<PlanDiagnostic> {
    // A word whose quote or bracket has no end takes in what comes after it.
    let mut errors = prog.working_set.parse_errors.iter();
    if errors.any(|error| matches!(error, ParseError::Unclosed(..))) {
        return Vec::new();
    }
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
                unexpanded_home(prog, call),
                quotes_inside(prog, call),
                list_as_text(prog, call),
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

/// The words of an argument: itself, or those of a list that is written out, and of a list spread in it.
fn words(value: &Expression) -> Vec<&Expression> {
    match &value.expr {
        Expr::FullCellPath(path) if path.tail.is_empty() => words(&path.head),
        Expr::List(items) => items.iter().map(ListItem::expr).flat_map(words).collect(),
        _ => vec![value],
    }
}

/// A pattern in an interpolated operand, `$"($dir)/*.md"`: one word to `^git`, and to Nushell a glob that a command's parameter gets expanded.
/// `^git` expands one without quotes as well, unless code comes first.
fn interpolated_pattern(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    if declared(decl, "arg", "double_dash=preserve").is_empty() {
        return None;
    }
    let pattern = |value: &&Expression| match &value.expr {
        Expr::GlobInterpolation(parts, _) => parts
            .iter()
            .any(|part| matches!(&part.expr, Expr::String(text) if text.contains(['*', '?', '[']))),
        _ => false,
    };
    let (value, text) = call.arguments.iter().find_map(|arg| {
        let (Argument::Positional(value) | Argument::Spread(value)) = arg else {
            return None;
        };
        if text_list(prog, decl, arg).is_some() {
            return None;
        }
        words(value).into_iter().filter(pattern).find_map(|value| {
            let word = Word::new(prog, value)?;
            // `^git` too leaves the quotes in the words of a list.
            if matches!(arg, Argument::Spread(_)) {
                return Some((value, Some(quoted(word.parts))));
            }
            // It expands the pattern too in `docs/($name)-*.md`, and not in `($dir)/*.md`.
            match word.external(prog, "") {
                Some((_, true)) => None,
                _ => Some((value, rewritten(prog, value))),
            }
        })
    })?;
    let advice = text.map_or(QUOTE_ALL.to_string(), |text| {
        format!("write `({text})` to pass it as it is")
    });
    Some((
        "interpolated_pattern",
        format!(
            "Nushell expands the pattern in `{}` for `{}`; {advice}",
            prog.span_text(value.span),
            decl.name(),
        ),
    ))
}

/// An unquoted `~` in an option's value, which Nushell expands for `^git` and leaves alone in a string of a command.
fn unexpanded_home(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    if declared(decl, "arg", "double_dash=preserve").is_empty() {
        return None;
    }
    let signature = decl.signature();
    call.arguments.iter().find_map(|arg| {
        let Argument::Named((long, short, Some(value))) = arg else {
            return None;
        };
        let short = short.as_ref().map(|short| short.item.as_str());
        let key = if long.item.is_empty() {
            short?
        } else {
            &long.item
        };
        // A `path` is expanded.
        if signature
            .get_long_flag(&long.item)
            .and_then(|flag| flag.arg)
            .is_some_and(|shape| expands_home(&shape))
        {
            return None;
        }
        let value = words(value).into_iter().find(|value| {
            let word = prog.span_text(value.span);
            // Backticks make one word of `~/a b`, and leave it unquoted.
            let word = word.trim_matches('`');
            word == "~" || word.starts_with("~/")
        })?;
        let advice = rewritten(prog, value).map_or(QUOTE_ALL.to_string(), |text| {
            format!("write `{text}` for the home directory, or quote it")
        });
        Some((
            "unexpanded_home",
            format!(
                "`{}` gets the `~` of `{} {}` as it is written; {advice}",
                decl.name(),
                spelled(key),
                prog.span_text(value.span),
            ),
        ))
    })
}

/// Quotes that are a part of a word, `--message=fix:"a (b)"`: Nushell removes them for `^git`, and for a command it leaves them in and runs what is in parentheses.
fn quotes_inside(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    if declared(decl, "arg", "double_dash=preserve").is_empty() {
        return None;
    }
    let (value, advice) = call.arguments.iter().find_map(|arg| {
        if text_list(prog, decl, arg).is_some() {
            return None;
        }
        let (value, before) = match arg {
            Argument::Positional(value) => (value, ""),
            Argument::Named((long, _, Some(value))) => {
                let flag = prog.span_text(Span::new(long.span.start, value.span.start));
                (value, if flag.ends_with('=') { "--flag=" } else { "" })
            }
            Argument::Spread(value) => (value, ""),
            Argument::Unknown(_) | Argument::Named(_) => return None,
        };
        words(value).into_iter().find_map(|value| {
            let word = Word::new(prog, value)?;
            if !word.has_quotes() || word.is_quoted() {
                return None;
            }
            // `^git` leaves them in the words of a list too, except that `"a"b` is an error.
            if matches!(arg, Argument::Spread(_))
                && !['"', '\'']
                    .iter()
                    .any(|quote| word.text.starts_with(*quote) && !word.text.ends_with(*quote))
            {
                return None;
            }
            let Some(meant) = word.external(prog, before) else {
                return Some((value, QUOTE_ALL.to_string()));
            };
            let (meant, _) = meant;
            if interpolation(&word.parts) == interpolation(&meant) {
                return None;
            }
            let text = quoted(meant);
            let glob = !matches!(arg, Argument::Named(_)) && text.contains(['*', '?', '[']);
            let advice = if glob {
                format!("write `({text} | into glob)`")
            } else {
                format!("write `{text}`")
            };
            Some((value, advice))
        })
    })?;
    Some((
        "quotes_inside",
        format!(
            "`{}` gets the quotes inside `{}` as they are written; {advice}",
            decl.name(),
            prog.span_text(value.span)
        ),
    ))
}

/// A list that Nushell takes for text, `--message [k $typo]`: where a value can also be a string, that is what a list with an error in it becomes, and an operand is never a list.
fn list_as_text(prog: &ParsedProgram<'_>, call: &Call) -> Option<(&'static str, String)> {
    let decl = prog.working_set.get_decl(call.decl_id);
    let value = call
        .arguments
        .iter()
        .find_map(|arg| text_list(prog, decl, arg).map(|value| (value, arg)));
    let (value, arg) = value?;
    let list = prog.span_text(value.span);
    let advice = if matches!(arg, Argument::Named(_)) {
        "check the variables in it, and quote `true`, `false`, `null` and a word that starts with code".to_string()
    } else {
        format!("write `...{list}` for the words in it, or quote all of it")
    };
    Some((
        "list_as_text",
        format!(
            "`{}` gets `{list}` as one text and not as a list; {advice}",
            decl.name()
        ),
    ))
}

/// The value of an argument that is written as a list and that Nushell read as text.
fn text_list<'a>(
    prog: &ParsedProgram<'_>,
    decl: &dyn Command,
    arg: &'a Argument,
) -> Option<&'a Expression> {
    let (value, operand) = match arg {
        Argument::Named((long, short, Some(value))) => {
            let signature = decl.signature();
            let flag = match short {
                Some(short) if long.item.is_empty() => {
                    signature.get_short_flag(short.item.chars().next()?)
                }
                _ => signature.get_long_flag(&long.item),
            };
            if !takes_list(&flag?.arg?) {
                return None;
            }
            (value, false)
        }
        Argument::Positional(value)
            if decl.attributes().iter().any(|(name, _)| name == "usage") =>
        {
            (value, true)
        }
        _ => return None,
    };
    // A list that Nushell reads as one is no word.
    let word = Word::new(prog, value)?;
    let inside = bracketed(&word.text)?;
    // An operand `[true]` is the pattern that it is for the binary.
    let list = !word.code.is_empty() || is_list(inside, !operand);
    list.then_some(value)
}

/// Whether what is in brackets is meant as a list: it has several words, a variable, a spread, or with `literals` a word such as `true`.
/// The rest is a pattern, as `[ab]`, `[^$]`, `[$_]`, `[$a-z]` and `[a|b]`.
fn is_list(inside: &str, literals: bool) -> bool {
    let (tokens, _) = nu_parser::lex(inside.as_bytes(), 0, b"\n\r,", &[], true);
    let variable = |word: &str| {
        // A name has no `-`.
        word.strip_prefix('$').is_some_and(|word| {
            let name = word
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .next();
            name.is_some_and(|name| {
                name.starts_with(|c: char| c.is_alphabetic() || c == '_')
                    && !name.trim_matches('_').is_empty()
                    && !word[name.len()..].starts_with('-')
            })
        })
    };
    let several = tokens
        .windows(2)
        .any(|pair| inside[pair[0].span.end..pair[1].span.start].contains(char::is_whitespace));
    several
        || tokens.iter().any(|token| {
            let word = &inside[token.span.start..token.span.end];
            let spread = word.strip_prefix("...");
            variable(spread.unwrap_or(word))
                || spread.is_some_and(|list| list.starts_with('['))
                || bracketed(word).is_some_and(|inside| is_list(inside, literals))
                || (literals && matches!(word, "true" | "false" | "null"))
        })
}

/// What is between the brackets of one list, or nothing for other text, such as `[a-z][0-9]` and `"[a b]"`.
fn bracketed(text: &str) -> Option<&str> {
    let inside = text.strip_prefix('[')?.strip_suffix(']')?;
    let (_, error) = nu_parser::lex(inside.as_bytes(), 0, b"\n\r,", &[], true);
    error.is_none().then_some(inside)
}

const QUOTE_ALL: &str = "quote all of it";

/// A word of a call as Nushell reads it for a command.
struct Word {
    parts: Vec<Part>,
    /// The word as it is written, with a number for the code in each `(…)`.
    text: String,
    code: Vec<String>,
}

enum Part {
    Text(String),
    Code(String),
}

impl Word {
    /// Nothing for a variable, a list and other values that are no word.
    fn new(prog: &ParsedProgram<'_>, value: &Expression) -> Option<Self> {
        let spans = RefCell::new(Vec::new());
        let parts = parts(value, |span| {
            spans.borrow_mut().push(span);
            prog.span_text(span)
        })?;
        let mut text = String::new();
        let mut code = Vec::new();
        let mut from = value.span.start;
        for span in spans.into_inner() {
            text += &prog.span_text(Span::new(from, span.start));
            text += &Self::number(code.len());
            code.push(prog.span_text(span));
            from = span.end;
        }
        text += &prog.span_text(Span::new(from, value.span.end));
        Some(Self { parts, text, code })
    }

    /// A number that no script has, so that it can be found again.
    fn number(index: usize) -> String {
        format!("({})", 7_350_917_000_000 + index)
    }

    /// Whether it has quotes, other than those in its code.
    fn has_quotes(&self) -> bool {
        self.text.contains(['"', '\'', '`'])
    }

    /// Whether it is a single raw or interpolated string, which `^git` would not take for one after `--flag=`.
    fn is_quoted(&self) -> bool {
        if self.text.starts_with("r#") {
            return true;
        }
        let quote = self
            .text
            .strip_prefix('$')
            .and_then(|text| text.chars().next());
        match quote {
            Some('"') => {
                let text = self.text.replace(r"\\", "").replace("\\\"", "");
                text.matches('"').count() == 2
            }
            Some('\'') => self.text.matches('\'').count() == 2,
            _ => false,
        }
    }

    /// What Nushell makes of it for an external command, where `before` is written directly before it, and whether it expands a pattern there, or nothing when that is an error.
    fn external(&self, prog: &ParsedProgram<'_>, before: &str) -> Option<(Vec<Part>, bool)> {
        let mut ws = StateWorkingSet::new(prog.working_set.permanent_state);
        let call = format!("^x {before}{}", self.text);
        let block = nu_parser::parse(&mut ws, None, call.as_bytes(), false);
        let mut call = &block.pipelines.first()?.elements.first()?.expr;
        let args = loop {
            call = match &call.expr {
                Expr::ExternalCall(_, args) => break args,
                // Nushell wraps a call that has `$in`.
                Expr::Collect(_, inner) => inner,
                Expr::Subexpression(id) => {
                    let block = ws.get_block(*id);
                    &block.pipelines.first()?.elements.first()?.expr
                }
                _ => return None,
            };
        };
        let [ExternalArgument::Regular(value)] = args.as_ref() else {
            return None;
        };
        let spans = RefCell::new(Vec::new());
        let mut parts = parts(value, |span| {
            spans.borrow_mut().push(span);
            String::from_utf8_lossy(ws.get_span_contents(span)).into_owned()
        })?;
        // `"a"($b)` is all text to a command, so its code is still in it.
        // The script's variables and commands are unknown here, and only a quote without its end is an error of the word.
        let spans = spans.into_inner();
        let of_code = |error: &ParseError| {
            !matches!(error, ParseError::Unclosed(..))
                && spans.iter().any(|code| code.contains_span(error.span()))
        };
        if !ws.parse_errors.iter().all(of_code) {
            return None;
        }
        if let Some(Part::Text(text)) = parts.first_mut() {
            *text = text.strip_prefix(before)?.to_string();
        }
        for part in &mut parts {
            let (Part::Text(text) | Part::Code(text)) = part;
            for (index, code) in self.code.iter().enumerate() {
                *text = text.replace(&Self::number(index), code);
            }
        }
        let expands = matches!(
            value.expr,
            Expr::GlobPattern(_, false) | Expr::GlobInterpolation(_, false)
        );
        Some((parts, expands))
    }
}

/// The text of a word and the code in it, or nothing for what is no word.
fn parts(value: &Expression, source: impl Fn(Span) -> String) -> Option<Vec<Part>> {
    let part = |value: &Expression| match &value.expr {
        Expr::String(text)
        | Expr::GlobPattern(text, _)
        | Expr::Filepath(text, _)
        | Expr::Directory(text, _) => Some(Part::Text(text.clone())),
        _ => None,
    };
    match &value.expr {
        Expr::StringInterpolation(parts) | Expr::GlobInterpolation(parts, _) => Some(
            parts
                .iter()
                .map(|value| part(value).unwrap_or_else(|| Part::Code(source(value.span))))
                .collect(),
        ),
        _ => part(value).map(|part| vec![part]),
    }
}

/// A word as one quoted string, with the value that `^git` would get of it, or nothing when that is an error.
fn rewritten(prog: &ParsedProgram<'_>, value: &Expression) -> Option<String> {
    let word = Word::new(prog, value)?;
    if word.is_quoted() {
        return Some(prog.span_text(value.span));
    }
    word.external(prog, "").map(|(parts, _)| quoted(parts))
}

fn quoted(mut parts: Vec<Part>) -> String {
    let mut home = "";
    if let Some(Part::Text(text)) = parts.first_mut()
        && (text == "~" || text.starts_with("~/"))
    {
        text.remove(0);
        home = "($nu.home-dir)";
    }
    match (parts.as_slice(), home) {
        ([Part::Text(text)], "") => nu_utils::escape_quote_string(text),
        _ => format!("$\"{home}{}\"", interpolation(&parts)),
    }
}

/// The parts as they are written in `$"…"`.
fn interpolation(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|part| match part {
            Part::Text(text) => text
                .replace('\\', r"\\")
                .replace('"', "\\\"")
                .replace('(', r"\("),
            Part::Code(code) => code.clone(),
        })
        .collect()
}

fn expands_home(shape: &SyntaxShape) -> bool {
    match shape {
        SyntaxShape::Filepath | SyntaxShape::Directory | SyntaxShape::GlobPattern => true,
        SyntaxShape::List(shape) => expands_home(shape),
        SyntaxShape::OneOf(shapes) => shapes.iter().any(expands_home),
        _ => false,
    }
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
