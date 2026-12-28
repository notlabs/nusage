//! The calls in a script that may run another script, as Nushell's parser reads them: what is an external command and what is a definition is the parser's decision, not a pattern's.

use std::ops::Range;
use std::path::{Path, PathBuf};

use nu_protocol::Span;
use nu_protocol::ast::{Block, Expr, Expression, ExternalArgument, Traverse};
use nu_protocol::engine::StateWorkingSet;

use crate::static_check::build_engine;

/// A word of the script as written, at its byte range in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub span: Range<usize>,
}

/// A call that may run a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptCall {
    /// An external command: its head and the bare words right after it, up to the first word that is not one.
    /// A head written `^x` says the external is meant and is left out.
    External { head: Word, args: Vec<Word> },
    /// `run <path>`, with the path as written and the bytes from `run` to the path's end.
    Run { path: Word, span: Range<usize> },
}

/// The script's calls that may run a script, in source order, nested blocks included: a definition's body, a closure, a subexpression.
/// `file` is where the script lives, for what the parser resolves at parse time.
/// A script that does not parse still has calls to read; its errors are Nushell's to report.
pub fn script_calls(source: &str, file: &Path) -> Vec<ScriptCall> {
    let mut nu_lib_dirs = Vec::new();
    if let Some(raw_dirs) = std::env::var_os("NU_LIB_DIRS") {
        for dir in std::env::split_paths(&raw_dirs) {
            if !dir.as_os_str().is_empty() && !nu_lib_dirs.contains(&dir) {
                nu_lib_dirs.push(dir);
            }
        }
    }
    script_calls_with_lib_dirs(source, file, &nu_lib_dirs)
}

/// Like [`script_calls`], with explicit `NU_LIB_DIRS` for resolving `use` imports at parse time.
pub fn script_calls_with_lib_dirs(
    source: &str,
    file: &Path,
    nu_lib_dirs: &[PathBuf],
) -> Vec<ScriptCall> {
    const PREAMBLE: &str =
        "alias \"attr const\" = echo\nalias \"attr usage\" = echo\nalias \"attr mise\" = echo\n";
    let engine_state = build_engine(Some(file), nu_lib_dirs);
    let mut working_set = StateWorkingSet::new(&engine_state);
    let abs = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    let _ = working_set.files.push(abs, Span::unknown());
    let full_source = format!("{PREAMBLE}{source}");
    let offset = working_set.next_span_start() + PREAMBLE.len();
    let block = nu_parser::parse(
        &mut working_set,
        Some(&file.to_string_lossy()),
        full_source.as_bytes(),
        false,
    );
    script_calls_in_block(&working_set, &block, source, offset)
}

/// Extract script calls from an already-parsed Nushell block.
pub(crate) fn script_calls_in_block(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    source: &str,
    offset: usize,
) -> Vec<ScriptCall> {
    let mut calls = Vec::new();
    block.flat_map(
        working_set,
        &|expr: &Expression| {
            if expr.span.start < offset {
                return Vec::new();
            }
            match &expr.expr {
                Expr::ExternalCall(head, args) => {
                    let Some(head) = path_word(source, offset, head) else {
                        return Vec::new();
                    };
                    if source[..head.span.start].ends_with('^') {
                        return Vec::new();
                    }
                    let is_nu_launcher = matches!(head.text.as_str(), "nu" | "nus");
                    let mut collected = Vec::new();
                    let mut prev_is_flag = false;
                    for (idx, arg) in args.iter().enumerate() {
                        let ExternalArgument::Regular(expr) = arg else {
                            break;
                        };
                        let word = if idx == 0 && is_nu_launcher {
                            path_word(source, offset, expr).filter(|w| {
                                w.text.ends_with(".nu") || !is_quoted_literal(source, &w.span)
                            })
                        } else if prev_is_flag {
                            path_word(source, offset, expr)
                        } else {
                            bare_word(source, offset, expr)
                        };
                        let Some(word) = word else {
                            break;
                        };
                        prev_is_flag = word.text.starts_with('-')
                            && word.text != "-"
                            && word.text != "--"
                            && !word.text.contains('=');
                        collected.push(word);
                    }
                    vec![ScriptCall::External {
                        head,
                        args: collected,
                    }]
                }
                Expr::Call(call) if working_set.get_decl(call.decl_id).name() == "run" => call
                    .positional_iter()
                    .next()
                    .and_then(|expr| path_word(source, offset, expr))
                    .map(|path| {
                        let span = call.head.start - offset..path.span.end;
                        ScriptCall::Run { path, span }
                    })
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            }
        },
        &mut calls,
    );
    calls
}

fn is_quoted_literal(source: &str, span: &Range<usize>) -> bool {
    source
        .get(span.clone())
        .is_some_and(|raw| raw.starts_with(['"', '\'', '`']) || raw.starts_with("r#"))
}

/// A literal path or command word: accepts bare words and quoted string/filepath literals, unquoting quoted literals while keeping their exact source byte span.
fn path_word(source: &str, offset: usize, expr: &Expression) -> Option<Word> {
    let span = expr.span.start.checked_sub(offset)?..expr.span.end.checked_sub(offset)?;
    let raw = source.get(span.clone())?;
    if raw.is_empty() {
        return None;
    }
    let quoted = is_quoted_literal(source, &span);
    let text = match &expr.expr {
        Expr::String(s) | Expr::RawString(s) => {
            if quoted {
                s.clone()
            } else {
                raw.to_string()
            }
        }
        Expr::GlobPattern(s, is_quoted) | Expr::Filepath(s, is_quoted) => {
            if quoted || *is_quoted {
                s.clone()
            } else {
                raw.to_string()
            }
        }
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(Word { text, span })
}

/// The expression as a word written bare, as Nushell reads a path or a name: not quoted, not interpolated, not a variable.
fn bare_word(source: &str, offset: usize, expr: &Expression) -> Option<Word> {
    if !matches!(
        expr.expr,
        Expr::String(_) | Expr::GlobPattern(..) | Expr::Filepath(..)
    ) {
        return None;
    }
    let span = expr.span.start.checked_sub(offset)?..expr.span.end.checked_sub(offset)?;
    let text = source.get(span.clone())?;
    if text.is_empty() || text.starts_with(['"', '\'', '`']) {
        return None;
    }
    Some(Word {
        text: text.to_string(),
        span,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(source: &str) -> Vec<ScriptCall> {
        script_calls(source, Path::new("/nowhere/script.nu"))
    }

    fn texts(call: &ScriptCall) -> Vec<&str> {
        match call {
            ScriptCall::External { head, args } => std::iter::once(head)
                .chain(args)
                .map(|word| word.text.as_str())
                .collect(),
            ScriptCall::Run { path, .. } => vec!["run", path.text.as_str()],
        }
    }

    #[test]
    fn external_heads_and_their_bare_words() {
        let source = "let a = ./x.nu --count 1 | length\n\
                      nu ../y.nu sub $a\n\
                      def main [] { [1] | each { nus z.nu \"quoted\" } }\n\
                      ^./skip.nu\n\
                      run w.nu --flag\n";
        let calls = calls(source);
        let found: Vec<Vec<&str>> = calls.iter().map(texts).collect();
        assert_eq!(
            found,
            [
                vec!["./x.nu", "--count", "1"],
                vec!["nu", "../y.nu", "sub"],
                vec!["nus", "z.nu"],
                vec!["run", "w.nu"],
            ]
        );
        // The spans are the source's.
        let ScriptCall::External { head, .. } = &calls[0] else {
            panic!("an external call");
        };
        assert_eq!(&source[head.span.clone()], "./x.nu");
    }

    #[test]
    fn a_definition_is_not_an_external() {
        let source = "def \"./x.nu\" [] { 1 }\n./x.nu\n";
        assert_eq!(calls(source), []);
    }

    #[test]
    fn quoted_script_paths_and_flag_values_are_extracted() {
        let source = "`./my script.nu` -v sub\n\
                      nu \"./my script.nu\" --config \"a b.toml\" subcmd\n\
                      nus './other script.nu' -v run\n\
                      run \"./my script.nu\"\n\
                      ^`./skip me.nu`\n";
        let calls = calls(source);
        let found: Vec<Vec<&str>> = calls.iter().map(texts).collect();
        assert_eq!(
            found,
            [
                vec!["./my script.nu", "-v", "sub"],
                vec!["nu", "./my script.nu", "--config", "a b.toml", "subcmd"],
                vec!["nus", "./other script.nu", "-v", "run"],
                vec!["run", "./my script.nu"],
            ]
        );
        let ScriptCall::Run { path, .. } = &calls[3] else {
            panic!("expected Run call");
        };
        assert_eq!(&source[path.span.clone()], "\"./my script.nu\"");
    }

    #[test]
    fn script_calls_respects_nu_lib_dirs_for_imported_definitions() {
        let dir =
            std::env::temp_dir().join(format!("nusage-nu-calls-libdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lib = dir.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("helpers.nu"),
            "export def \"./helper.nu\" [] { 1 }\n",
        )
        .unwrap();
        let script = dir.join("main.nu");
        let source = "use helpers.nu *\n./helper.nu\n./other.nu\n";
        let found = script_calls_with_lib_dirs(source, &script, std::slice::from_ref(&lib));
        let names: Vec<Vec<&str>> = found.iter().map(texts).collect();
        assert_eq!(names, [vec!["./other.nu"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
