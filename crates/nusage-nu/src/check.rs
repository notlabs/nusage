use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use nu_protocol::ast::{Block, CellPath, Expr, Expression, PathMember, Traverse};
use nu_protocol::engine::{EngineState, StateWorkingSet, VirtualPath};
use nu_protocol::{BlockId, Span, Type, Value, VarId};
use nusage_spec::Texts;

use crate::SyntaxError;

/// Nushell's parser with its commands, so calls in a module resolve and type-check.
pub(crate) static ENGINE: LazyLock<EngineState> =
    LazyLock::new(|| nu_command::add_shell_command_context(nu_cmd_lang::create_default_context()));

/// Whether Nushell parses the module, as `use <name>.nu` would: the source is parsed inside `module <name> { }`, which is where Nushell also rejects a definition named after the module or a parser keyword, or a parameter named like a built-in variable.
/// `dir` is where the module file will live, for what the parser resolves at parse time: `run`'s path, and `path self`, which is the file's own.
/// The error names the line of generated Nushell at fault.
pub fn check_module(name: &str, source: &str, dir: Option<&Path>) -> Result<(), SyntaxError> {
    with_module(name, source, dir, None, |_, _, _| ())
}

/// A definition of a parsed module, as Nushell sees it: what `scope commands` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    pub name: String,
    /// The first paragraph of its doc comment.
    pub description: String,
    /// The rest of its doc comment.
    pub extra_description: String,
    pub required: Vec<DeclArg>,
    pub optional: Vec<DeclArg>,
    pub rest: Option<DeclArg>,
    pub flags: Vec<DeclFlag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclArg {
    pub name: String,
    pub completer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclFlag {
    pub long: String,
    pub short: Option<char>,
    pub takes_value: bool,
    pub completer: bool,
}

/// The definitions the module declares, as Nushell parses them, after [`check_module`]'s check.
/// Nushell's own `--help` flag is left out.
pub fn signatures(name: &str, source: &str, dir: Option<&Path>) -> Result<Vec<Decl>, SyntaxError> {
    with_module(name, source, dir, None, |working_set, module, _| {
        // Imports, private helpers and scripts parsed by `run` can all declare
        // names such as `main`. Only the module's own exports form its API.
        module
            .decls
            .iter()
            .map(|(name, id)| (name.as_slice(), *id))
            .chain(module.main.map(|id| (b"main".as_slice(), id)))
            .map(|(name, id)| {
                let sig = working_set.get_decl(id).signature();
                let arg = |arg: &nu_protocol::PositionalArg| DeclArg {
                    name: arg.name.clone(),
                    completer: arg.completion.is_some(),
                };
                Decl {
                    name: String::from_utf8_lossy(name).into_owned(),
                    description: sig.description.clone(),
                    extra_description: sig.extra_description.clone(),
                    required: sig.required_positional.iter().map(arg).collect(),
                    optional: sig.optional_positional.iter().map(arg).collect(),
                    rest: sig.rest_positional.as_ref().map(arg),
                    flags: sig
                        .named
                        .iter()
                        .filter(|flag| flag.long != "help")
                        .map(|flag| DeclFlag {
                            long: flag.long.clone(),
                            short: flag.short,
                            takes_value: flag.arg.is_some(),
                            completer: flag.completion.is_some(),
                        })
                        .collect(),
                }
            })
            .collect()
    })
}

/// A public command and the definition it resolves to, including `export use`.
#[derive(Debug, Clone)]
pub struct Handler {
    pub file: PathBuf,
    pub definition: String,
    /// Byte ranges in `file`, including when a different module re-exports this definition.
    pub definition_span: Range<usize>,
    pub parameter_span: Range<usize>,
    pub parameter: Type,
    /// Literal paths rooted in the handler's argument, tracked by Nu variable identity.
    pub fields: Vec<CellPath>,
    /// The final checked member of each path in `fields`, in the same order.
    pub field_spans: Vec<Range<usize>>,
    // Keep the parsed bytes for diagnostics, including an unsaved imported module.
    source: std::sync::Arc<[u8]>,
    prefix_len: usize,
}

impl Handler {
    pub fn line_at(&self, byte: usize) -> usize {
        self.source
            .iter()
            .skip(self.prefix_len)
            .take(byte)
            .filter(|b| **b == b'\n')
            .count()
            + 1
    }
}

/// Read a handler module without evaluating it.
/// Public names belong to Usage and private definitions remain ordinary Nu helpers.
pub fn handlers(file: &Path, source: &str) -> Result<BTreeMap<String, Handler>, SyntaxError> {
    handlers_with_texts(file, source, &Texts::new())
}

/// Read an exported handler and its imports from the editor's current buffers.
pub fn handlers_with_texts(
    file: &Path,
    source: &str,
    texts: &Texts,
) -> Result<BTreeMap<String, Handler>, SyntaxError> {
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SyntaxError("expected a UTF-8 module name".into()))?;
    with_module(
        stem,
        source,
        file.parent(),
        Some(texts),
        |ws, module, start| {
            check_unique_exports(ws, module)?;
            let definitions = definition_spans(ws);
            let mut handlers = BTreeMap::new();
            for (export, id) in module
                .decls
                .iter()
                .map(|(key, id)| (key.as_slice(), *id))
                .chain(module.main.map(|id| (b"main".as_slice(), id)))
            {
                let name = String::from_utf8_lossy(export).into_owned();
                let decl = ws.get_decl(id);
                // A call prints the declaration's name as bare words. Let Nu
                // distinguish words like `v2` from pipes, redirects or separators.
                let (tokens, error) = nu_parser::lex(decl.name().as_bytes(), 0, &[], &[], false);
                if error.is_some()
                    || tokens
                        .iter()
                        .any(|token| token.contents != nu_parser::TokenContents::Item)
                {
                    return Err(SyntaxError(format!(
                        "handler `{name}` needs a callable Nu command name"
                    )));
                }
                let sig = decl.signature();
                let wrong = || {
                    SyntaxError(format!(
                        "handler `{name}` must be a Nu definition taking one required usage record, e.g. `export def {} [usage] {{ ... }}`",
                        crate::word(&name)
                    ))
                };
                let [param] = sig.required_positional.as_slice() else {
                    return Err(wrong());
                };
                if !matches!(param.shape.to_type(), Type::Any | Type::Record(_))
                    || !sig.optional_positional.is_empty()
                    || sig.rest_positional.is_some()
                    || sig.named.iter().any(|flag| flag.long != "help")
                {
                    return Err(wrong());
                }
                let usage = param.var_id.ok_or_else(wrong)?;
                let block_id = decl.block_id().ok_or_else(wrong)?;
                let body = ws.get_block(block_id);
                let origin = body
                    .span
                    .and_then(|span| ws.find_file_by_span(span))
                    .ok_or_else(wrong)?;
                // Only the entry file has a synthetic `module` prefix.
                let offset = if origin.covered_span.contains(start) {
                    start
                } else {
                    origin.covered_span.start
                };
                let local = |span: Span| span.start - offset..span.end - offset;
                let definition_span = local(*definitions.get(&block_id).ok_or_else(wrong)?);
                let (fields, field_spans) = handler_reads(ws, body, usage)
                    .into_iter()
                    .map(|(path, span)| (path, local(span)))
                    .unzip();
                handlers.insert(
                    name,
                    Handler {
                        file: PathBuf::from(origin.name.as_ref()),
                        source: origin.content.clone(),
                        prefix_len: offset - origin.covered_span.start,
                        definition: decl.name().into(),
                        definition_span,
                        parameter_span: local(ws.get_variable(usage).declaration_span),
                        parameter: param.shape.to_type(),
                        fields,
                        field_spans,
                    },
                );
            }
            Ok(handlers)
        },
    )?
}

/// Match by the definition's block ID so several imported `main` definitions stay distinct.
fn definition_spans(ws: &StateWorkingSet<'_>) -> BTreeMap<BlockId, Span> {
    ws.delta
        .blocks
        .iter()
        .flat_map(|block| &block.pipelines)
        .flat_map(|pipe| &pipe.elements)
        .filter_map(|element| {
            let expr = match &element.expr.expr {
                Expr::AttributeBlock(attr) => &attr.item.expr,
                expr => expr,
            };
            let Expr::Call(call) = expr else { return None };
            if !matches!(ws.get_decl(call.decl_id).name(), "export def" | "def") {
                return None;
            }
            let mut args = call.positional_iter();
            let name = args.next()?.span;
            Some((args.nth(1)?.as_block()?, name))
        })
        .collect()
}

/// A plain immutable alias can forward the record, a parameter section or a clause row.
/// A pipeline or computed expression can change its shape, so stop there.
fn alias_path(
    ws: &StateWorkingSet<'_>,
    expr: &Expression,
    aliases: &BTreeMap<VarId, CellPath>,
) -> Option<CellPath> {
    match &expr.expr {
        Expr::Block(id) | Expr::Subexpression(id) => {
            let [pipe] = ws.get_block(*id).pipelines.as_slice() else {
                return None;
            };
            let [element] = pipe.elements.as_slice() else {
                return None;
            };
            alias_path(ws, &element.expr, aliases)
        }
        Expr::Collect(_, expr) => alias_path(ws, expr, aliases),
        Expr::Var(id) => aliases.get(id).cloned(),
        Expr::FullCellPath(path) => {
            let mut base = alias_path(ws, &path.head, aliases)?;
            base.members.extend_from_slice(&path.tail);
            Some(base)
        }
        _ => None,
    }
}

/// Stop at the parameter because its value may be an opaque record.
/// Row indexing and column projection reach the same declared names.
fn declaration_path(path: &mut CellPath) {
    let names = match path.members.first() {
        Some(PathMember::String { val, .. }) if val == "clauses" => 4, // clauses.name.args.param
        Some(PathMember::String { val, .. }) if matches!(val.as_str(), "args" | "flags") => 2,
        _ => 1,
    };
    if let Some((index, _)) = path
        .members
        .iter()
        .enumerate()
        .filter(|(_, part)| matches!(part, PathMember::String { .. }))
        .nth(names - 1)
    {
        path.members.truncate(index + 1);
    }
}

fn handler_reads(ws: &StateWorkingSet<'_>, body: &Block, usage: VarId) -> Vec<(CellPath, Span)> {
    let mut aliases = BTreeMap::from([(usage, CellPath::empty())]);
    let mut nodes = Vec::new();
    body.flat_map(
        ws,
        &|expr| match &expr.expr {
            Expr::Call(call) if ws.get_decl(call.decl_id).name() == "let" => vec![&expr.expr],
            Expr::FullCellPath(_) => vec![&expr.expr],
            _ => Vec::new(),
        },
        &mut nodes,
    );
    let mut reads = Vec::new();
    for expr in nodes {
        if let Expr::Call(call) = expr {
            let mut args = call.positional_iter();
            if let Some(id) = args.next().and_then(Expression::as_var)
                && let Some(path) = args.next().and_then(|expr| alias_path(ws, expr, &aliases))
            {
                aliases.insert(id, path);
            }
        } else if let Expr::FullCellPath(path) = expr
            && let Some(mut parts) = alias_path(ws, &path.head, &aliases)
        {
            let base_len = parts.members.len();
            parts.members.extend_from_slice(&path.tail);
            declaration_path(&mut parts);
            if parts.members.len() > base_len {
                let span = parts.members.last().unwrap().span();
                reads.push((parts, span));
            }
        }
    }
    reads
}

/// Nu allows a re-export to replace an earlier export.
/// Inspect the statements before relying on the module's deduplicated declaration map.
fn check_unique_exports(
    ws: &StateWorkingSet<'_>,
    module: &nu_protocol::Module,
) -> Result<(), SyntaxError> {
    let block = ws
        .delta
        .blocks
        .iter()
        .find(|block| block.span == module.span)
        .ok_or_else(|| SyntaxError("cannot inspect handler module".into()))?;
    let mut names = BTreeSet::new();
    let mut add = |name: String| {
        if names.insert(name.clone()) {
            Ok(())
        } else {
            Err(SyntaxError(format!("duplicate handler `{name}`")))
        }
    };
    for element in block.pipelines.iter().flat_map(|pipe| &pipe.elements) {
        let expr = match &element.expr.expr {
            Expr::AttributeBlock(attr) => &attr.item.expr,
            expr => expr,
        };
        let Expr::Call(call) = expr else { continue };
        match ws.get_decl(call.decl_id).name() {
            "export def" | "export extern" | "export alias" => {
                if let Some(name) = call
                    .positional_iter()
                    .next()
                    .and_then(|expr| expr.as_string())
                {
                    add(name)?;
                }
            }
            "export use" => {
                if let Some(Expr::ImportPattern(pattern)) = call
                    .get_parser_info("import_pattern")
                    .map(|expr| &expr.expr)
                    && let Some(id) = pattern.head.id
                {
                    let (imports, _) = ws.get_module(id).resolve_import_pattern(
                        ws,
                        id,
                        &pattern.members,
                        None,
                        pattern.head.span,
                        &mut Vec::new(),
                    );
                    for (name, _) in imports.decls {
                        add(String::from_utf8_lossy(&name).into_owned())?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parse the module as [`check_module`] describes and hand the parsed state to `read`, or the first parse error, naming the line of generated Nushell at fault.
fn with_module<T>(
    name: &str,
    source: &str,
    dir: Option<&Path>,
    texts: Option<&Texts>,
    read: impl FnOnce(&StateWorkingSet<'_>, &nu_protocol::Module, usize) -> T,
) -> Result<T, SyntaxError> {
    let mut engine_state = ENGINE.clone();
    // The parser resolves against `PWD` as an absolute path.
    let dir = dir
        .and_then(|dir| std::path::absolute(dir).ok())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    engine_state.add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::unknown()),
    );
    let mut working_set = StateWorkingSet::new(&engine_state);
    if let Some(texts) = texts {
        host_record(&mut working_set, "mise");
        for (path, contents) in texts {
            let path = std::path::absolute(path).map_err(|err| SyntaxError(err.to_string()))?;
            let name = path.to_string_lossy();
            let id = working_set.add_file(&name, contents.as_bytes());
            let _ = working_set.add_virtual_path(name.into_owned(), VirtualPath::File(id));
        }
    }
    let prefix = format!("module {} {{\n", crate::word(name));
    let wrapped = format!("{prefix}{source}\n}}\n");
    // `use` pushes the module's file for `path self` to find; a bare parse must too.
    let file = dir.join(format!("{name}.nu"));
    let offset = working_set.next_span_start();
    working_set
        .files
        .push(file.clone(), Span::unknown())
        .map_err(|err| SyntaxError(format!("cannot stage {}: {err}", file.display())))?;
    nu_parser::parse(
        &mut working_set,
        Some(&file.to_string_lossy()),
        wrapped.as_bytes(),
        false,
    );
    let Some(err) = working_set.parse_errors.first() else {
        let id = working_set
            .find_module(name.as_bytes())
            .ok_or_else(|| SyntaxError(format!("Nushell did not find module `{name}`")))?;
        return Ok(read(
            &working_set,
            working_set.get_module(id),
            offset + prefix.len(),
        ));
    };
    // The wrapper adds one line above the module's own.
    let line = wrapped[..err.span().start.saturating_sub(offset).min(wrapped.len())]
        .matches('\n')
        .count();
    if texts.is_some() {
        return Err(SyntaxError(format!(
            "invalid handler module at line {line}: {err} Static subcommands need `export def <name> [usage] {{ ... }}` or `export use`."
        )));
    }
    let text = wrapped.lines().nth(line).unwrap_or("").trim();
    Err(SyntaxError(format!(
        "Nushell does not parse the generated module (line {line}: `{text}`): {err}"
    )))
}

/// The interpreter binds these records outside the script. Nu resolves shadowing and captures.
pub(crate) fn host_record(working_set: &mut StateWorkingSet<'_>, name: &str) -> VarId {
    working_set.add_variable(
        name.as_bytes().to_vec(),
        Span::unknown(),
        Type::record(),
        false,
    )
}

/// What a wrapper needs to supply when it runs a script.
pub struct ScriptBindings {
    pub has_main: bool,
    pub main_takes_arg: bool,
    pub captures_mise: bool,
}

pub fn script_bindings(source: &str) -> ScriptBindings {
    let mut working_set = StateWorkingSet::new(&ENGINE);
    parse_bindings(&mut working_set, None, source)
}

/// Stage the actual file so Nu resolves nested `source` and `run` paths relative to it.
pub fn script_bindings_at(path: &Path, source: &str) -> Result<ScriptBindings, SyntaxError> {
    let path = std::path::absolute(path).map_err(|err| SyntaxError(err.to_string()))?;
    let mut working_set = StateWorkingSet::new(&ENGINE);
    working_set
        .files
        .push(path.clone(), Span::unknown())
        .map_err(|err| SyntaxError(format!("cannot stage {}: {err}", path.display())))?;
    Ok(parse_bindings(
        &mut working_set,
        Some(&path.to_string_lossy()),
        source,
    ))
}

fn parse_bindings(
    working_set: &mut StateWorkingSet<'_>,
    file: Option<&str>,
    source: &str,
) -> ScriptBindings {
    host_record(working_set, "usage");
    let mise = host_record(working_set, "mise");
    let block = nu_parser::parse(working_set, file, source.as_bytes(), false);
    let main_decl = working_set.find_decl(b"main");
    let has_main = main_decl.is_some();
    let main_takes_arg = main_decl.is_some_and(|id| {
        let sig = working_set.get_decl(id).signature();
        !sig.required_positional.is_empty() || !sig.optional_positional.is_empty()
    });
    let captures_mise =
        |block: &nu_protocol::ast::Block| block.captures.iter().any(|(id, _)| *id == mise);
    ScriptBindings {
        has_main,
        main_takes_arg,
        captures_mise: captures_mise(&block)
            || working_set.delta.blocks.iter().any(|b| captures_mise(b)),
    }
}

/// Whether `run <script>` should pass the usage record to `def main [usage]`.
pub fn main_takes_arg(source: &str) -> bool {
    script_bindings(source).main_takes_arg
}

/// The commands available from a task-backed type's Nu module.
pub struct TaskExports {
    pub lookup: &'static str,
    pub shared: bool,
    pub result: Type,
    pub search: Option<Type>,
}

/// Resolve module exports and re-exports.
/// Private definitions and builtins in the parsing engine cannot serve as providers.
pub fn task_exports(path: &Path, source: &str) -> Result<TaskExports, SyntaxError> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SyntaxError("expected a UTF-8 module name".into()))?;
    with_module(stem, source, path.parent(), None, |ws, module, _| {
        check_unique_exports(ws, module)?;
        let signature = |name: &str| -> Result<(bool, Type), SyntaxError> {
            let id = module.decls.get(name.as_bytes()).ok_or_else(|| {
                SyntaxError("expected an exported Nu definition named 'lookup' or 'parse'".into())
            })?;
            let decl = ws.get_decl(*id);
            let sig = decl.signature();
            let arity = sig.required_positional.len() + sig.optional_positional.len();
            let mut args = sig
                .required_positional
                .iter()
                .chain(&sig.optional_positional);
            let wrong = || {
                SyntaxError(format!(
                    "exported '{name}' must take one string (optionally preceded by a kind string) and declare nothing -> <type>"
                ))
            };
            if decl.block_id().is_none()
                || !(1..=2).contains(&arity)
                || sig.optional_positional.len() > usize::from(name == "search")
                || args.any(|a| a.shape.to_type() != Type::String)
                || sig.rest_positional.is_some()
                || sig.named.iter().any(|flag| flag.long != "help")
            {
                return Err(wrong());
            }
            let [(Type::Nothing, output)] = sig.input_output_types.as_slice() else {
                return Err(wrong());
            };
            if matches!(output, Type::Any | Type::Nothing) {
                return Err(wrong());
            }
            Ok((arity == 2, output.clone()))
        };
        let lookup = if module.decls.contains_key(b"lookup".as_slice()) {
            "lookup"
        } else {
            "parse"
        };
        let (shared, result) = signature(lookup)?;
        let vertex = |ty: &Type| {
            matches!(ty,Type::Record(fields)
            if fields.get("id") == Some(&Type::String))
        };
        if lookup == "lookup" && !vertex(&result) {
            return Err(SyntaxError(
                "lookup must return one record with id: string".into(),
            ));
        }
        let search = if module.decls.contains_key(b"search".as_slice()) {
            let (search_shared, rows) = signature("search")?;
            let valid = match &rows {
                Type::List(item) => vertex(item),
                Type::Table(fields) => vertex(&Type::Record(fields.clone())),
                _ => false,
            };
            if !valid || search_shared != shared {
                return Err(SyntaxError("search must take the same arguments as lookup and return a list of records with id: string".into()));
            }
            Some(rows)
        } else {
            None
        };
        Ok(TaskExports {
            lookup,
            shared,
            result,
            search,
        })
    })?
}

/// Whether Nushell reserves the name for one of its own variables, such as `env`, `in` and `nu`, so that no parameter can be called that. nu-parser keeps the list private; it is asked through `let`.
pub fn reserved_variable(name: &str) -> bool {
    let mut working_set = StateWorkingSet::new(&ENGINE);
    let source = format!("let {name} = 1");
    nu_parser::parse(&mut working_set, None, source.as_bytes(), false);
    working_set
        .parse_errors
        .iter()
        .any(|err| matches!(err, nu_protocol::ParseError::NameIsBuiltinVar(..)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handler_paths_follow_immutable_bindings_and_keep_member_locations() {
        let source = r#"# Unicode before the definition — λ
export def "repo list" [request] {
    let copy = $request
    let args = ($copy.args)
    let flags = $request.flags
    let unrelated = $args | merge {other: 1}
    do {|args| $args.shadowed } {shadowed: 2}
    [$args.typo $flags.mode $unrelated.other]
}"#;
        let defs = handlers(Path::new("tools.nu"), source).unwrap();
        let def = &defs["repo list"];
        assert_eq!(&source[def.definition_span.clone()], r#""repo list""#);
        assert_eq!(&source[def.parameter_span.clone()], "request");
        let reads: Vec<_> = def
            .fields
            .iter()
            .zip(&def.field_spans)
            .map(|(field, span)| (field.to_column_name(), &source[span.clone()]))
            .filter(|(field, _)| field.contains('.'))
            .collect();
        assert_eq!(
            reads,
            [
                ("args.typo".to_owned(), "typo"),
                ("flags.mode".to_owned(), "mode")
            ]
        );
    }

    #[test]
    fn reexported_handlers_have_locations_in_the_unsaved_module() {
        let root = std::env::current_dir().unwrap();
        let path = root.join("show.nu");
        let source = "# λ\nexport def main [u] { $u.args.id }";
        let texts = Texts::from([(path.clone(), source.to_owned())]);
        let defs =
            handlers_with_texts(&root.join("tools.nu"), "export use show.nu", &texts).unwrap();
        let def = &defs["show"];
        assert_eq!(def.file, path);
        assert_eq!(&source[def.definition_span.clone()], "main");
        assert_eq!(&source[def.parameter_span.clone()], "u");
        assert_eq!(&source[def.field_spans[0].clone()], "id");
    }

    #[test]
    fn only_a_capture_of_the_host_record_needs_mise() {
        for source in [
            "# $mise.task.name\n'local'",
            "'$mise.task.name'",
            "let mise = 'local'\n$mise",
            "def main [mise] { $mise }",
        ] {
            assert!(!script_bindings(source).captures_mise, "{source}");
        }
        for source in [
            "$mise.task.name",
            "def read [] { $mise.vars.channel }\nread",
            "def main [usage] { [$usage $mise.task.name] }",
            "do { $mise.task.name }",
        ] {
            assert!(script_bindings(source).captures_mise, "{source}");
        }
    }

    #[test]
    fn nushell_reserves_its_own_variables() {
        assert!(reserved_variable("env"));
        assert!(reserved_variable("in"));
        assert!(reserved_variable("nu"));
        assert!(!reserved_variable("environment"));
        assert!(!reserved_variable("env_"));
    }

    #[test]
    fn a_module_that_parses_passes() {
        assert!(check_module("m", "export def main [x: int] { $x }", None).is_ok());
    }

    #[test]
    fn nushell_rejections_are_reported_with_their_line() {
        let err = check_module("m", "export def run [] { 1 }", None).unwrap_err();
        assert!(
            err.0.contains("line 1") && err.0.contains("keyword"),
            "{err}"
        );
        let err = check_module("m", "export def main [--env] { 1 }", None).unwrap_err();
        assert!(err.0.contains("variable name"), "{err}");
        let err = check_module("m", "export def m [] { 1 }", None).unwrap_err();
        assert!(err.0.contains("module"), "{err}");
    }
}
