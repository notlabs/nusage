//! What `nus check` and the language server find in a script without running it: syntax, `$usage` fields, error handling and what the script returns.

mod catalog;
mod errors;
mod outputs;
mod typed_calls;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nu_protocol::ast::{Block, Expr, Expression};
use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{DeclId, Span, Value, VarId};

use crate::check::{STD_ENGINE, SYNTAX_ENGINE, host_record};
pub use catalog::ErrorCatalog;
pub use outputs::{ExitReturn, ResultLiteral};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckDiagnostic {
    pub level: String,
    pub code: String,
    pub message: String,
    pub line: usize,
    /// What an editor can write to resolve this, which reports leave out.
    #[serde(skip)]
    pub fix: Option<Fix>,
}

/// What to write to resolve a [`CheckDiagnostic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fix {
    /// Add arms to a `match`.
    AddArms {
        /// The bytes of the match's `{ … }` in the script.
        block: std::ops::Range<usize>,
        matched: Matched,
        /// Whether the arm for `Ok` is missing.
        ok: bool,
        /// The error tags without an arm.
        errors: Vec<String>,
    },
    /// Declare these error tags with `#NUSAGE nusage-error`.
    DeclareErrors(Vec<String>),
}

impl Fix {
    /// Declare those of the tags that a header can declare.
    pub fn declare<'a>(tags: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let tags = tags
            .into_iter()
            .filter(|tag| nusage_spec::errors::is_tag(tag));
        let tags: Vec<String> = tags.map(str::to_owned).collect();
        (!tags.is_empty()).then_some(Self::DeclareErrors(tags))
    }
}

/// What a `match` on the result of a command looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matched {
    /// `$r`
    Result,
    /// `$r._tag`
    ResultTag,
    /// `$r.error`
    Error,
    /// `$r.error._tag`
    ErrorTag,
}

/// Parsed program state held over a single `EngineState` / `StateWorkingSet`.
pub(crate) struct ParsedProgram<'a> {
    pub working_set: StateWorkingSet<'a>,
    /// The line before the script, which `root_block` doesn't have.
    pub prelude_block: Option<Arc<Block>>,
    pub root_block: Arc<Block>,
    /// Where the prelude line starts. The modules it imports are between its end and `base_offset`.
    pub first_offset: usize,
    pub prelude_end: usize,
    pub base_offset: usize,
    pub preamble_len: usize,
    pub orig_source: String,
    pub file: Option<PathBuf>,
    pub entrypoint_decl: Option<DeclId>,
    pub local_decls: Vec<DeclId>,
}

impl<'a> ParsedProgram<'a> {
    /// Convert a span in the parsed source into a 1-based line number in the original script.
    pub fn line_of(&self, span: Span) -> usize {
        if span.start >= self.base_offset + self.preamble_len {
            let rel = span.start - (self.base_offset + self.preamble_len);
            let clamped = rel.min(self.orig_source.len());
            self.orig_source[..clamped].matches('\n').count() + 1
        } else {
            1
        }
    }

    /// Return the source text for any `Span` (including imported modules).
    pub fn span_text(&self, span: Span) -> String {
        String::from_utf8_lossy(self.working_set.get_span_contents(span)).into_owned()
    }

    /// Whether `span` is immediately preceded by `^` (explicit external escape).
    pub fn has_caret_prefix(&self, span: Span) -> bool {
        if span.start == 0 {
            return false;
        }
        let prev = Span::new(span.start - 1, span.start);
        self.working_set.get_span_contents(prev) == b"^"
    }

    /// Whether `decl_id` was synthesized on line 1 as part of a script prelude.
    pub fn is_prelude_decl(&self, decl_id: DeclId) -> bool {
        self.working_set
            .get_decl(decl_id)
            .block_id()
            .and_then(|bid| self.working_set.get_block(bid).span)
            .is_some_and(|span| (self.first_offset..self.prelude_end).contains(&span.start))
    }
}

/// Build an `EngineState` configured with `PWD` and `NU_LIB_DIRS` for native `use` resolution.
/// A constant, default or import that uses `$nu` is a parse error in it, which says nothing about the script: see [`build_syntax_engine`].
pub(crate) fn build_engine(file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    engine_from(&STD_ENGINE, file, nu_lib_dirs)
}

/// [`build_engine`] for finding the errors that `nu` does, with what `nu` knows on this machine when it reads a script: `$nu`, `$NU_LIB_DIRS` and `$NU_PLUGIN_DIRS`.
/// The program of `$nu.current-exe` and of the last plugin directory is this one.
fn build_syntax_engine(file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    let mut engine_state = engine_from(&SYNTAX_ENGINE, file, nu_lib_dirs);
    let home = &engine_state.config_dirs;
    let mut modules = nu_lib_dirs.to_vec();
    modules.extend([
        home.config_home.join("scripts"),
        home.data_home.join("completions"),
    ]);
    let mut plugins = vec![home.config_home.join("plugins")];
    if let Ok(program) = std::env::current_exe() {
        plugins.extend(program.parent().map(Path::to_path_buf));
    }
    let mut working_set = StateWorkingSet::new(&engine_state);
    for (name, dirs) in [("$NU_LIB_DIRS", modules), ("$NU_PLUGIN_DIRS", plugins)] {
        let span = Span::unknown();
        let ty = nu_protocol::Type::List(Box::new(nu_protocol::Type::String));
        let id = working_set.add_variable(name.into(), span, ty, false);
        let dirs = dirs
            .iter()
            .map(|dir| Value::string(dir.to_string_lossy(), span))
            .collect();
        working_set.set_variable_const_val(id, Value::list(dirs, span));
    }
    let delta = working_set.render();
    engine_state
        .merge_delta(delta)
        .expect("two variables fit any state");
    engine_state
}

fn engine_from(base: &EngineState, file: Option<&Path>, nu_lib_dirs: &[PathBuf]) -> EngineState {
    let mut engine_state = base.clone();
    let dir = file
        .and_then(|f| f.parent())
        .and_then(|d| std::path::absolute(d).ok())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    engine_state.add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::unknown()),
    );
    let dirs: Vec<Value> = nu_lib_dirs
        .iter()
        .filter(|d| d.is_dir())
        .map(|d| Value::string(d.to_string_lossy(), Span::unknown()))
        .collect();
    if !dirs.is_empty() {
        engine_state.add_env_var("NU_LIB_DIRS".into(), Value::list(dirs, Span::unknown()));
    }
    engine_state
}

/// Parse a script whose line 1 may contain a synthetic prelude while reading header metadata from `header_source`.
#[cfg(test)]
pub(crate) fn parse_program_with_header<'a>(
    engine_state: &'a EngineState,
    source: &str,
    header_source: &str,
    file: Option<&Path>,
) -> ParsedProgram<'a> {
    parse_program_inner(engine_state, source, header_source, file, true)
}

/// Parse the prelude line on its own, as a run does, which gives Nushell the script after it.
/// Nushell declares a file's commands before it reads the file, and a module resolves its calls among those that are declared when it is read.
/// In one source, a script with its own `first` would change what `first` is in the line and in every module it imports.
/// Return the line's block and where the line ends.
fn parse_prelude(
    working_set: &mut StateWorkingSet,
    preamble: &str,
    source: &str,
) -> (Arc<Block>, usize) {
    let line = source.lines().next().unwrap_or_default();
    let text = format!("{preamble}{line}");
    let end = working_set.next_span_start() + text.len();
    let block = nu_parser::parse(working_set, None, text.as_bytes(), false);
    (block, end)
}

fn parse_program_inner<'a>(
    engine_state: &'a EngineState,
    source: &str,
    header_source: &str,
    file: Option<&Path>,
    bind_host_records: bool,
) -> ParsedProgram<'a> {
    let preamble =
        "alias \"attr const\" = echo\nalias \"attr usage\" = echo\nalias \"attr mise\" = echo\n";
    let preamble_len = preamble.len();
    let has_synthetic_prelude = source != header_source;
    // The prelude line is parsed before the script, where spaces take its place.
    let mut full_source = format!("{preamble}{source}");
    if has_synthetic_prelude {
        let line = source.lines().next().unwrap_or_default();
        full_source.replace_range(
            preamble_len..preamble_len + line.len(),
            &" ".repeat(line.len()),
        );
    }

    let mut working_set = StateWorkingSet::new(engine_state);
    if let Some(path) = file {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let _ = working_set.files.push(abs, Span::unknown());
    }
    if bind_host_records {
        host_record(&mut working_set, "usage");
        host_record(&mut working_set, "mise");
    }
    let first_offset = working_set.next_span_start();
    let (prelude_block, prelude_end) = if has_synthetic_prelude {
        let (block, end) = parse_prelude(&mut working_set, preamble, source);
        (Some(block), end)
    } else {
        (None, first_offset)
    };
    let base_offset = working_set.next_span_start();
    let fname = file.map(|f| f.to_string_lossy().into_owned());
    let root_block = nu_parser::parse(
        &mut working_set,
        fname.as_deref(),
        full_source.as_bytes(),
        false,
    );

    let engine_decls = engine_state.num_decls();
    let mut local_decls = Vec::new();

    for id in engine_decls..working_set.num_decls() {
        let decl_id = DeclId::new(id);
        let decl = working_set.get_decl(decl_id);
        if let Some(bid) = decl.block_id() {
            let blk = working_set.get_block(bid);
            let in_this_file = blk.span.is_some_and(|s| {
                s.start >= base_offset && s.end <= base_offset + full_source.len()
            });
            if in_this_file {
                local_decls.push(decl_id);
            }
        }
    }

    // `run` finds `main` this way, and `nus` runs a script with `run`.
    let main = nu_parser::find_main_block_id_in_script(&working_set, &root_block);
    let entrypoint_decl = main.and_then(|main| {
        let mut own = local_decls.iter().copied();
        own.find(|id| working_set.get_decl(*id).block_id() == Some(main))
    });

    ParsedProgram {
        working_set,
        prelude_block,
        root_block,
        first_offset,
        prelude_end,
        base_offset,
        preamble_len,
        orig_source: source.to_string(),
        file: file.map(Path::to_path_buf),
        entrypoint_decl,
        local_decls,
    }
}

/// Request parameters for a single-pass static analysis over one shared `ParsedProgram`.
#[derive(Debug, Clone)]
pub struct StaticScriptCheck<'a> {
    pub parse_source: &'a str,
    pub header_source: &'a str,
    pub file: Option<&'a Path>,
    pub nu_lib_dirs: &'a [PathBuf],
    pub catalog: &'a ErrorCatalog,
    pub check_closed_usage: bool,
    pub extra_usage: &'a crate::UsageCheckFields,
    pub output_handlers: Vec<Option<String>>,
}

/// Combined results from a single-pass static analysis over one shared `ParsedProgram`.
#[derive(Debug, Clone, Default)]
pub struct StaticScriptAnalysis {
    pub syntax_errors: Vec<crate::ScriptCheckError>,
    pub error_diagnostics: Vec<CheckDiagnostic>,
    pub handler_exits: Vec<(Option<String>, Vec<ExitReturn>)>,
}

/// Parse a script once into a shared `ParsedProgram` and run syntax/type checks, `$usage` field checks, typed-error exhaustiveness/propagation checks and per-handler exit-return collection.
pub fn analyze_script_static(req: &StaticScriptCheck<'_>) -> StaticScriptAnalysis {
    fn parse<'a>(engine: &'a EngineState, req: &StaticScriptCheck<'_>) -> ParsedProgram<'a> {
        parse_program_inner(engine, req.parse_source, req.header_source, req.file, false)
    }
    let engine = build_engine(req.file, req.nu_lib_dirs);
    let mut prog = parse(&engine, req);
    let syntax_engine;
    if !prog.working_set.parse_errors.is_empty() {
        syntax_engine = build_syntax_engine(req.file, req.nu_lib_dirs);
        prog = parse(&syntax_engine, req);
    }
    let syntax_errors = check_program_syntax(&prog, req.check_closed_usage, req.extra_usage);
    let error_diagnostics =
        errors::check_program_errors_with_header(&prog, req.header_source, req.catalog, req.file);
    let mut handler_exits = Vec::with_capacity(req.output_handlers.len());
    if prog.working_set.parse_errors.is_empty() {
        for handler in &req.output_handlers {
            let exits = outputs::collect_from_program(&prog, handler.as_deref());
            handler_exits.push((handler.clone(), exits));
        }
    }
    StaticScriptAnalysis {
        syntax_errors,
        error_diagnostics,
        handler_exits,
    }
}

fn check_program_syntax(
    prog: &ParsedProgram<'_>,
    check_closed_usage: bool,
    extra_usage: &crate::UsageCheckFields,
) -> Vec<crate::ScriptCheckError> {
    use nu_protocol::Type;
    use nu_protocol::ast::{Expr, PathMember};

    let working_set = &prog.working_set;
    let content_start = prog.base_offset + prog.preamble_len;
    let mut errors = Vec::new();
    let mut missing_modules = BTreeSet::new();
    for err in &working_set.parse_errors {
        let span = err.span();
        // Both module lookup and `use` can report the same missing import.
        if matches!(err, nu_protocol::ParseError::ModuleNotFound(..))
            && !missing_modules.insert((span.start, span.end))
        {
            continue;
        }
        let message = match err {
            nu_protocol::ParseError::ModuleNotFound(_, name) => {
                format!("Module `{name}` not found.")
            }
            nu_protocol::ParseError::VariableNotFound(_, _)
                if span.start >= content_start
                    && span.end <= content_start + prog.orig_source.len()
                    && matches!(working_set.get_span_contents(span), b"$usage" | b"$mise")
                    && prog
                        .orig_source
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("#!"))
                        .is_some_and(|line| {
                            line.split_whitespace()
                                .any(|word| word == "nu" || word.ends_with("/nu"))
                        }) =>
            {
                format!(
                    "{} is unavailable because this shebang starts plain Nushell. Use `#!/usr/bin/env nus`.",
                    prog.span_text(span)
                )
            }
            _ => err.to_string(),
        };
        // A file ends where the next one starts, and an error at its end is in both spans.
        let origin = working_set
            .files()
            .find(|file| file.covered_span.contains_span(span));
        if let Some(origin) = origin
            && ![prog.first_offset, prog.base_offset].contains(&origin.covered_span.start)
        {
            let rel = span
                .start
                .saturating_sub(origin.covered_span.start)
                .min(origin.content.len());
            let imp_line = origin.content[..rel]
                .iter()
                .filter(|b| **b == b'\n')
                .count()
                + 1;
            errors.push(crate::ScriptCheckError {
                line: 1,
                code: "nu_parse_error",
                message: format!("{}:{imp_line}: {message}", origin.name),
            });
        } else {
            errors.push(crate::ScriptCheckError {
                line: prog.line_of(span),
                code: "nu_parse_error",
                message,
            });
        }
    }

    if !check_closed_usage {
        return errors;
    }

    let effective_block: &Block = if let [pipe] = prog.root_block.pipelines.as_slice()
        && let [elem] = pipe.elements.as_slice()
        && let Expr::Collect(_, inner) = &elem.expr.expr
        && let Expr::Block(bid) = inner.expr
    {
        working_set.get_block(bid)
    } else {
        &prog.root_block
    };

    let mut usage_binding: Option<(VarId, Type)> = None;
    let prelude = prog.prelude_block.iter().flat_map(|block| &block.pipelines);
    for elem in prelude.flat_map(|pipe| &pipe.elements) {
        if let Expr::Call(call) = &elem.expr.expr
            && working_set.get_decl(call.decl_id).name() == "let"
            && let Some(lhs) = call.positional_iter().next()
            && let Some(vid) = lhs.as_var()
            && working_set.get_span_contents(lhs.span) == b"usage"
        {
            let ty = working_set.get_variable(vid).ty.clone();
            if matches!(ty, Type::Record(_)) {
                usage_binding = Some((vid, ty));
            }
        }
    }

    if let Some((usage_vid, usage_ty)) = usage_binding {
        let mut user_block = Block::new();
        user_block.pipelines = effective_block
            .pipelines
            .iter()
            .filter(|pipe| {
                pipe.elements
                    .first()
                    .is_none_or(|first| first.expr.span.end > content_start)
            })
            .cloned()
            .collect();
        let mut reads = crate::check::handler_reads(working_set, &user_block, usage_vid);

        if let Some(main_id) = working_set.find_decl(b"main") {
            let decl = working_set.get_decl(main_id);
            let sig = decl.signature();
            if let [param] = sig.required_positional.as_slice()
                && sig.optional_positional.is_empty()
                && sig.rest_positional.is_none()
                && sig.named.iter().all(|f| f.long == "help")
                && matches!(param.shape.to_type(), Type::Any | Type::Record(_))
                && let Some(param_vid) = param.var_id
                && let Some(bid) = decl.block_id()
            {
                let main_block = working_set.get_block(bid);
                if main_block
                    .span
                    .is_some_and(|s| s.start >= content_start && prog.line_of(s) > 1)
                {
                    reads.extend(crate::check::handler_reads(
                        working_set,
                        main_block,
                        param_vid,
                    ));
                }
            }
        }

        let mut seen = BTreeSet::new();
        for (field, span) in reads {
            let valid = usage_ty.follow_cell_path(&field.members).is_some()
                || (extra_usage.allow_external
                    && matches!(field.members.as_slice(), [PathMember::String { val, .. }] if val == "external"))
                || matches!(
                    field.members.as_slice(),
                    [
                        PathMember::String { val: section, .. },
                        PathMember::String { val: key, .. }
                    ] if (section == "args" && extra_usage.extra_args.iter().any(|k| k == key))
                        || (section == "flags"
                            && extra_usage.extra_flags.iter().any(|k| k == key))
                );
            if !valid {
                let line = prog.line_of(span);
                let col = field.to_column_name();
                if seen.insert((line, col.clone())) {
                    errors.push(crate::ScriptCheckError {
                        line,
                        code: "undeclared_usage_field",
                        message: format!("undeclared field `$usage.{col}`"),
                    });
                }
            }
        }
    }

    errors
}

/// The text of an argument or a key that the script spells out.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyze_script_static_shares_one_parse_across_checks() {
        let mut catalog = ErrorCatalog::default();
        catalog.insert_errors(&["gate", "check"], &["Missing"]);
        let prelude = "let usage: record<cmd: list<string>, args: record<id: int>, flags: record<>> = ($env.NUS_USAGE? | default \"{}\" | from nuon); let mise: record = {}; let __nus_mise = $mise";
        let header = "#!/usr/bin/env nus\n#USAGE arg (int)\"<id>\"\nlet _ = $usage.args.typo\nmatch (gate check) {\n  { _tag: \"Ok\", value: $v } => $v\n}\n42\n";
        let parse_src = format!("{prelude}\n{}", header.split_once('\n').unwrap().1);
        let result = analyze_script_static(&StaticScriptCheck {
            parse_source: &parse_src,
            header_source: header,
            file: Some(Path::new("/tmp/shared-check.nu")),
            nu_lib_dirs: &[],
            catalog: &catalog,
            check_closed_usage: true,
            extra_usage: &crate::UsageCheckFields::default(),
            output_handlers: vec![None],
        });
        assert!(
            result
                .syntax_errors
                .iter()
                .any(|e| e.code == "undeclared_usage_field"
                    && e.message.contains("$usage.args.typo")),
            "expected undeclared_usage_field: {:?}",
            result.syntax_errors
        );
        assert!(
            result
                .error_diagnostics
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match" && d.message.contains("Missing")),
            "expected non_exhaustive_result_match: {:?}",
            result.error_diagnostics
        );
        assert_eq!(result.handler_exits.len(), 1);
        assert!(
            result.handler_exits[0]
                .1
                .iter()
                .any(|e| e.ty == nu_protocol::Type::Int),
            "expected int exit return: {:?}",
            result.handler_exits
        );
    }
}
