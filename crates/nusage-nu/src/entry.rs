//! What the interpreter has to know about a script's entry, the command it runs, to handle an error the script leaves uncaught.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::Path;

use nu_protocol::BlockId;
use nu_protocol::ast::{Block, Expr, Expression, Traverse};
use nu_protocol::engine::StateWorkingSet;

use crate::SyntaxError;
use crate::check::{ScriptBindings, ambient_lib_dirs, bindings, parse_script, staged};

/// A script as the interpreter runs it: by the handler of its command, its `main`, or its body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptEntry {
    pub bindings: ScriptBindings,
    /// Whether the script can reach a command whose error has a tool's exit code, as `nus::exit::23`: a generated one, or `mise run`.
    /// The commands the interpreter defines for it are not seen here.
    pub reports_exit_codes: bool,
    /// Whether the entry has to write to the script's own stdout, as its last command may be an external, or it asks `is-redirected`.
    /// Otherwise it ends in a value, which a pipe changes nothing for.
    pub keeps_stdout: bool,
}

/// Read the entry of the script at `path`, which is `handler`, or else its `main` or its body.
pub fn script_entry_at(
    path: &Path,
    source: &str,
    handler: Option<&str>,
) -> Result<ScriptEntry, SyntaxError> {
    staged(path, &ambient_lib_dirs(), |working_set, file| {
        let (block, mise) = parse_script(working_set, Some(file), source);
        let bindings = bindings(working_set, &block, mise);
        let entry = match handler {
            Some(name) => working_set.find_decl(name.as_bytes()),
            None => working_set.find_decl(b"main"),
        };
        let ends_in_external = match entry {
            Some(id) => working_set.get_decl(id).block_id().is_none_or(|id| {
                block_ends_in_external(working_set, working_set.get_block(id), &mut HashSet::new())
            }),
            // A handler the parser can't find may end in anything.
            None => {
                handler.is_some()
                    || block_ends_in_external(working_set, &block, &mut HashSet::new())
            }
        };
        ScriptEntry {
            bindings,
            reports_exit_codes: (0..working_set.num_decls()).any(|id| {
                working_set.get_decl(nu_protocol::DeclId::new(id)).name() == "nus failed"
            }) || any_expression(working_set, &block, |expr| {
                match &expr.expr {
                    Expr::ExternalCall(head, _) => {
                        working_set.get_span_contents(head.span) == b"mise"
                    }
                    _ => false,
                }
            }),
            keeps_stdout: ends_in_external
                || any_expression(working_set, &block, |expr| match &expr.expr {
                    Expr::Call(call) => {
                        working_set.get_decl(call.decl_id).name() == "is-redirected"
                    }
                    _ => false,
                }),
        }
    })
}

/// Whether an expression of the script, or of a module it uses, fits.
fn any_expression(
    working_set: &StateWorkingSet<'_>,
    script: &Block,
    fits: impl Fn(&Expression) -> bool,
) -> bool {
    std::iter::once(script)
        .chain(working_set.delta.blocks.iter().map(AsRef::as_ref))
        .any(|block| {
            block
                .find_map(working_set, &|expr: &Expression| {
                    if fits(expr) {
                        ControlFlow::Break(Some(()))
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .is_some()
        })
}

fn block_ends_in_external(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    seen: &mut HashSet<BlockId>,
) -> bool {
    block
        .pipelines
        .last()
        .and_then(|pipeline| pipeline.elements.last())
        .is_some_and(|last| ends_in_external(working_set, &last.expr, seen))
}

/// Whether the last thing the expression runs may be an external, or a closure that can't be read here.
fn ends_in_external(
    working_set: &StateWorkingSet<'_>,
    expr: &Expression,
    seen: &mut HashSet<BlockId>,
) -> bool {
    match &expr.expr {
        Expr::ExternalCall(..) => true,
        Expr::Block(id) | Expr::Closure(id) | Expr::Subexpression(id) => {
            seen.insert(*id)
                && block_ends_in_external(working_set, working_set.get_block(*id), seen)
        }
        Expr::Collect(_, inner) => ends_in_external(working_set, inner, seen),
        Expr::Keyword(keyword) => ends_in_external(working_set, &keyword.expr, seen),
        Expr::FullCellPath(path) if path.tail.is_empty() => {
            ends_in_external(working_set, &path.head, seen)
        }
        Expr::MatchBlock(arms) => arms
            .iter()
            .any(|arm| ends_in_external(working_set, &arm.body, seen)),
        Expr::Call(call) => {
            let decl = working_set.get_decl(call.decl_id);
            if let Some(id) = decl.block_id() {
                return seen.insert(id)
                    && block_ends_in_external(working_set, working_set.get_block(id), seen);
            }
            let mut args = call.positional_iter();
            match decl.name() {
                // The first argument is a condition, a value or an environment.
                "if" | "match" | "with-env" => args
                    .skip(1)
                    .any(|arg| ends_in_external(working_set, arg, seen)),
                "try" => args.any(|arg| ends_in_external(working_set, arg, seen)),
                // These run a closure with the caller's stdout. One in a variable is unknown.
                "do" | "timeit" | "metadata access" => args.next().is_none_or(|closure| {
                    !matches!(closure.expr, Expr::Closure(_) | Expr::Block(_))
                        || ends_in_external(working_set, closure, seen)
                }),
                "run" | "source" | "exec" | "run-external" => true,
                _ => decl.is_known_external(),
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(source: &str, handler: Option<&str>) -> ScriptEntry {
        script_entry_at(Path::new("/nowhere/script.nu"), source, handler).unwrap()
    }

    #[test]
    fn a_script_that_may_end_in_an_external_keeps_its_stdout() {
        for source in [
            "^ls",
            "ls | first; git status",
            "print hi; if true { ^ls } else { [1] }",
            "if true { [1] } else if false { 2 } else { ^ls }",
            "match 1 { 1 => { ^ls }, _ => { [2] } }",
            "try { ^ls } catch { [1] }",
            "try { [1] } catch {|e| ^ls }",
            "do { ^ls }",
            "let f = {|| 1 }\ndo $f",
            "with-env {A: 1} { ^ls }",
            "(^ls)",
            "def f [] { ^ls }\nf",
            "def f [] { g }\ndef g [] { if true { f } else { ^ls } }\ng",
            "def main [] { ^ls }",
            "extern tool []\ntool",
            "alias l = ^ls\nl",
            "exec ls",
            "$in | ^cat",
            // The script asks where its result goes, and a pipe would change the answer.
            "def main [] { if (is-redirected) { 1 } else { [1] } }",
        ] {
            assert!(entry(source, None).keeps_stdout, "{source}");
        }
    }

    #[test]
    fn a_script_that_ends_in_a_value_does_not_need_its_stdout() {
        for source in [
            "",
            "[1 2]",
            "^ls; [1]",
            "^ls | lines",
            "ls | each {|file| ^cat $file.name }",
            "if (^test -e x | complete).exit_code == 0 { [1] } else { [2] }",
            "for x in [1] { ^echo $x }",
            "let x = ^ls",
            "def f [] { f }\nf",
            "def main [] { ^ls; [1] }\n^ls",
            "$in | str length",
            "do { [1] }",
        ] {
            assert!(!entry(source, None).keeps_stdout, "{source}");
        }
    }

    #[test]
    fn a_handler_is_read_by_its_name() {
        let source = "export def value [usage] { [1] }\nexport def tool [usage] { ^ls }";
        assert!(!entry(source, Some("value")).keeps_stdout);
        assert!(entry(source, Some("tool")).keeps_stdout);
        assert!(entry(source, Some("missing")).keeps_stdout);
    }

    #[test]
    fn only_a_reachable_tool_error_reports_exit_codes() {
        for source in [
            "mise run build",
            "def main [] { [1] | each {|x| mise run build } }",
            "module tool { def \"nus failed\" [] {}; export def go [] { nus failed } }\nuse tool\ntool go",
        ] {
            assert!(entry(source, None).reports_exit_codes, "{source}");
        }
        for source in ["^ls", "'mise run'", "def main [] { error make {msg: no} }"] {
            assert!(!entry(source, None).reports_exit_codes, "{source}");
        }
    }
}
