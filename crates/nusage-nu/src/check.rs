use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use nu_protocol::ast::{Block, CellPath, Expr, Expression, PathMember, Traverse};
use nu_protocol::engine::{EngineState, StateWorkingSet, VirtualPath};
use nu_protocol::{BlockId, Span, Type, Value, VarId};
use nusage_spec::Texts;

use crate::SyntaxError;

/// Nushell's parser with its commands, so calls resolve and type-check.
/// Reading a script's bindings, which every run does, needs no more; what reports parse errors uses [`STD_ENGINE`].
pub(crate) static ENGINE: LazyLock<EngineState> = LazyLock::new(|| {
    nu_cmd_plugin::add_plugin_command_context(nu_cmd_extra::add_extra_command_context(
        nu_command::add_shell_command_context(nu_cmd_lang::create_default_context()),
    ))
});

/// [`ENGINE`] with the standard library, which `nu` loads before it runs a script: without it, `use std/…` is a parse error here and not there.
/// `$nu` has no value here, so nothing that an analysis says can come from this machine or process.
pub(crate) static STD_ENGINE: LazyLock<EngineState> = LazyLock::new(|| {
    let mut engine_state = ENGINE.clone();
    nu_std::load_standard_library(&mut engine_state)
        .expect("Nushell's own standard library parses");
    engine_state
});

/// [`STD_ENGINE`] with `$nu`, `$NU_LIB_DIRS` and `$NU_PLUGIN_DIRS`, which `nu` knows when it parses a script: a constant can use them, as one in `std/util` does.
/// It is only for finding syntax errors.
pub(crate) static SYNTAX_ENGINE: LazyLock<EngineState> = LazyLock::new(|| {
    let mut engine_state = STD_ENGINE.clone();
    if let Ok((dirs, _)) =
        nu_config::resolve_paths(&nu_config::SystemEnv, &nu_config::CliOverrides::default())
    {
        engine_state.config_dirs = dirs;
    }
    engine_state.generate_nu_constant();
    // The program `nu` defines these two, with the same directories.
    let home = &engine_state.config_dirs;
    let mut plugins = vec![home.config_home.join("plugins")];
    if let Ok(program) = std::env::current_exe() {
        plugins.extend(program.parent().map(Path::to_path_buf));
    }
    let search = [
        (
            "$NU_LIB_DIRS",
            vec![
                home.config_home.join("scripts"),
                home.data_home.join("completions"),
            ],
        ),
        ("$NU_PLUGIN_DIRS", plugins),
    ];
    let mut working_set = StateWorkingSet::new(&engine_state);
    for (name, dirs) in search {
        let span = Span::unknown();
        let ty = Type::List(Box::new(Type::String));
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
});

/// Whether Nushell parses the module, as `use <name>.nu` would: the source is parsed inside `module <name> { }`, which is where Nushell also rejects a definition named after the module or a parser keyword, or a parameter named like a built-in variable.
/// `dir` is where the module file will live, for what the parser resolves at parse time: `run`'s path, and `path self`, which is the file's own.
/// The error names the line of generated Nushell at fault.
pub fn check_module(name: &str, source: &str, dir: Option<&Path>) -> Result<(), SyntaxError> {
    with_module(name, source, dir, None, |_, _, _| ())
}

/// Whether a module can export an alias by this name.
/// Nushell refuses a parser keyword such as `run`, `main`, and a word it reads as a number.
pub fn can_alias(name: &str) -> bool {
    let source = format!("export alias {} = echo", crate::word(name));
    check_module("nus", &source, None).is_ok()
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
    /// Whether it is a `def --wrapped`, which passes on flags it does not declare.
    pub forwards: bool,
}

impl Decl {
    /// Whether a call of one is a call of the other, as with an alias and its target.
    pub fn same_signature(&self, other: &Decl) -> bool {
        self.required == other.required
            && self.optional == other.optional
            && self.rest == other.rest
            && self.flags == other.flags
    }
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
                    forwards: sig.allows_unknown_args,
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
#[cfg(test)]
fn handlers(file: &Path, source: &str) -> Result<BTreeMap<String, Handler>, SyntaxError> {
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

pub(crate) fn handler_reads(
    ws: &StateWorkingSet<'_>,
    body: &Block,
    usage: VarId,
) -> Vec<(CellPath, Span)> {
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

/// Attribute aliases matching Nushell's interpreter and planner scope so `@const`, `@usage`, and `@mise` parse cleanly.
const ATTR_PREAMBLE: &str =
    "alias \"attr const\" = echo\nalias \"attr usage\" = echo\nalias \"attr mise\" = echo\n";

fn relative_between(base: &Path, target: &Path) -> Option<PathBuf> {
    let base_comps: Vec<_> = base.components().collect();
    let target_comps: Vec<_> = target.components().collect();
    let common = base_comps
        .iter()
        .zip(&target_comps)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return None;
    }
    let mut out = PathBuf::new();
    for _ in common..base_comps.len() {
        out.push("..");
    }
    for comp in &target_comps[common..] {
        out.push(comp.as_os_str());
    }
    Some(out)
}

/// Parse the module as [`check_module`] describes and hand the parsed state to `read`, or all parse errors attributed to their originating file and line.
fn with_module<T>(
    name: &str,
    source: &str,
    dir: Option<&Path>,
    texts: Option<&Texts>,
    read: impl FnOnce(&StateWorkingSet<'_>, &nu_protocol::Module, usize) -> T,
) -> Result<T, SyntaxError> {
    let mut engine_state = STD_ENGINE.clone();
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
            if let Some(rel) = relative_between(&dir, &path)
                && rel.starts_with("..")
            {
                let alias = dir.join(rel).to_string_lossy().into_owned();
                let _ = working_set.add_virtual_path(alias, VirtualPath::File(id));
            }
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
    if working_set.parse_errors.is_empty() {
        let id = working_set
            .find_module(name.as_bytes())
            .ok_or_else(|| SyntaxError(format!("Nushell did not find module `{name}`")))?;
        return Ok(read(
            &working_set,
            working_set.get_module(id),
            offset + prefix.len(),
        ));
    }

    let formatted: Vec<(bool, usize, Option<String>, String, String)> = working_set
        .parse_errors
        .iter()
        .map(|err| {
            let span = err.span();
            // An `UnexpectedEof` at the very end of an imported virtual file can share the byte
            // offset where the entry wrapper begins; prefer the file that ended at `offset`.
            let origin = if span.start == offset && span.end == offset {
                working_set
                    .files()
                    .find(|f| f.covered_span.end == offset && f.covered_span.start < offset)
                    .or_else(|| working_set.find_file_by_span(span))
            } else {
                working_set.find_file_by_span(span)
            };
            if let Some(origin) = origin
                && origin.covered_span.start != offset
            {
                let rel = span
                    .start
                    .saturating_sub(origin.covered_span.start)
                    .min(origin.content.len());
                let line = origin.content[..rel]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count()
                    + 1;
                let snippet = String::from_utf8_lossy(&origin.content)
                    .lines()
                    .nth(line.saturating_sub(1))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                (
                    false,
                    line,
                    Some(origin.name.to_string()),
                    snippet,
                    err.to_string(),
                )
            } else {
                // The wrapper adds one line above the module's own.
                let line = wrapped[..span.start.saturating_sub(offset).min(wrapped.len())]
                    .matches('\n')
                    .count();
                let snippet = wrapped.lines().nth(line).unwrap_or("").trim().to_string();
                (true, line, None, snippet, err.to_string())
            }
        })
        .collect();

    if texts.is_some() {
        if let [(true, line, None, _, msg)] = formatted.as_slice() {
            return Err(SyntaxError(format!(
                "invalid handler module at line {line}: {msg} Static subcommands need `export def <name> [usage] {{ ... }}` or `export use`."
            )));
        }
        if let [(false, line, Some(origin_name), _, msg)] = formatted.as_slice() {
            return Err(SyntaxError(format!(
                "invalid handler module ({origin_name}:{line}): {msg} Static subcommands need `export def <name> [usage] {{ ... }}` or `export use`."
            )));
        }
        let lines: Vec<String> = formatted
            .iter()
            .map(|(_, line, origin_name, _, msg)| match origin_name {
                Some(path) => format!("{path}:{line}: {msg}"),
                None => format!("line {line}: {msg}"),
            })
            .collect();
        return Err(SyntaxError(format!(
            "invalid handler module:\n  {}\nStatic subcommands need `export def <name> [usage] {{ ... }}` or `export use`.",
            lines.join("\n  ")
        )));
    }

    if let [(true, line, None, snippet, msg)] = formatted.as_slice() {
        return Err(SyntaxError(format!(
            "Nushell does not parse the generated module (line {line}: `{snippet}`): {msg}"
        )));
    }
    if let [(false, line, Some(origin_name), snippet, msg)] = formatted.as_slice() {
        return Err(SyntaxError(format!(
            "Nushell does not parse the generated module ({origin_name}:{line}: `{snippet}`): {msg}"
        )));
    }
    let lines: Vec<String> = formatted
        .iter()
        .map(|(_, line, origin_name, snippet, msg)| match origin_name {
            Some(path) => format!("{path}:{line}: `{snippet}`: {msg}"),
            None => format!("line {line}: `{snippet}`: {msg}"),
        })
        .collect();
    Err(SyntaxError(format!(
        "Nushell does not parse the generated module:\n  {}",
        lines.join("\n  ")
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptBindings {
    pub has_main: bool,
    pub main_takes_arg: bool,
    pub captures_mise: bool,
}

#[cfg(test)]
fn script_bindings(source: &str) -> ScriptBindings {
    let mut working_set = StateWorkingSet::new(&ENGINE);
    let (block, mise) = parse_script(&mut working_set, None, source);
    bindings(&working_set, &block, mise)
}

/// Stage the actual file so Nu resolves nested `use`, `source`, and `run` paths relative to it and active `NU_LIB_DIRS`, with attribute aliases enabled.
pub fn script_bindings_at(path: &Path, source: &str) -> Result<ScriptBindings, SyntaxError> {
    script_bindings_at_with_lib_dirs(path, source, &ambient_lib_dirs())
}

/// The directories `NU_LIB_DIRS` has in the environment.
pub(crate) fn ambient_lib_dirs() -> Vec<PathBuf> {
    let mut nu_lib_dirs = Vec::new();
    if let Some(raw_dirs) = std::env::var_os("NU_LIB_DIRS") {
        for dir in std::env::split_paths(&raw_dirs) {
            if !dir.as_os_str().is_empty() && !nu_lib_dirs.contains(&dir) {
                nu_lib_dirs.push(dir);
            }
        }
    }
    nu_lib_dirs
}

/// Like [`script_bindings_at`], with explicit `NU_LIB_DIRS` instead of reading the ambient environment.
pub fn script_bindings_at_with_lib_dirs(
    path: &Path,
    source: &str,
    nu_lib_dirs: &[PathBuf],
) -> Result<ScriptBindings, SyntaxError> {
    staged(path, nu_lib_dirs, |working_set, file| {
        let (block, mise) = parse_script(working_set, Some(file), source);
        bindings(working_set, &block, mise)
    })
}

/// Read with the script at `path` staged, which `read` gets the name of.
pub(crate) fn staged<T>(
    path: &Path,
    nu_lib_dirs: &[PathBuf],
    read: impl FnOnce(&mut StateWorkingSet<'_>, &str) -> T,
) -> Result<T, SyntaxError> {
    let path = std::path::absolute(path).map_err(|err| SyntaxError(err.to_string()))?;
    let mut engine_state = ENGINE.clone();
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    engine_state.add_env_var(
        "PWD".into(),
        Value::string(dir.to_string_lossy(), Span::unknown()),
    );
    let dirs: Vec<Value> = nu_lib_dirs
        .iter()
        .filter(|d| !d.as_os_str().is_empty() && d.is_dir())
        .map(|d| Value::string(d.to_string_lossy(), Span::unknown()))
        .collect();
    if !dirs.is_empty() {
        engine_state.add_env_var("NU_LIB_DIRS".into(), Value::list(dirs, Span::unknown()));
    }
    let mut working_set = StateWorkingSet::new(&engine_state);
    working_set
        .files
        .push(path.clone(), Span::unknown())
        .map_err(|err| SyntaxError(format!("cannot stage {}: {err}", path.display())))?;
    Ok(read(&mut working_set, &path.to_string_lossy()))
}

/// The script's block, and the `$mise` it may capture.
pub(crate) fn parse_script(
    working_set: &mut StateWorkingSet<'_>,
    file: Option<&str>,
    source: &str,
) -> (Arc<Block>, VarId) {
    host_record(working_set, "usage");
    let mise = host_record(working_set, "mise");
    let full_source = format!("{ATTR_PREAMBLE}{source}");
    let block = nu_parser::parse(working_set, file, full_source.as_bytes(), false);
    (block, mise)
}

pub(crate) fn bindings(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    mise: VarId,
) -> ScriptBindings {
    let main_decl = working_set.find_decl(b"main");
    let has_main = main_decl.is_some();
    let main_takes_arg = main_decl.is_some_and(|id| {
        let sig = working_set.get_decl(id).signature();
        !sig.required_positional.is_empty() || !sig.optional_positional.is_empty()
    });
    let captures_mise = |block: &Block| block.captures.iter().any(|(id, _)| *id == mise);
    ScriptBindings {
        has_main,
        main_takes_arg,
        captures_mise: captures_mise(block)
            || working_set.delta.blocks.iter().any(|b| captures_mise(b)),
    }
}

/// A static syntax, type, or `$usage` field diagnostic from checking a Nushell script with `nu_parser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptCheckError {
    pub line: usize,
    pub code: &'static str,
    pub message: String,
}

/// Extra `$usage` fields valid for the resolved command beyond its visible Nu signature (hidden flags, ancestor-only bindings, and `external` when `external_subcommand` is enabled).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageCheckFields {
    pub allow_external: bool,
    pub extra_args: Vec<String>,
    pub extra_flags: Vec<String>,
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

    #[test]
    fn with_module_attributes_reexported_file_errors_and_surfaces_all() {
        let root = std::env::current_dir().unwrap();
        let broken = root.join("broken_child.nu");
        let texts = Texts::from([(
            broken.clone(),
            "export def ok [] { 1 }\nexport def bad [] {\n  let x = (\n}\n".to_string(),
        )]);
        let err = handlers_with_texts(
            &root.join("parent.nu"),
            "export use broken_child.nu",
            &texts,
        )
        .unwrap_err();
        assert!(
            err.0.contains("broken_child.nu"),
            "expected imported filename in error, got: {err}"
        );
        assert!(
            !err.0.contains("line 0"),
            "must not misattribute imported error to parent line 0: {err}"
        );

        // Multiple parse errors in one module are all surfaced (not truncated to first).
        let multi = check_module(
            "m",
            "export def a [] { let x: int = \"bad\"; 1 }\nexport def b [] { $undefined_var }\n",
            None,
        )
        .unwrap_err();
        assert!(
            multi.0.contains("line 1") && multi.0.contains("line 2"),
            "expected both parse errors to be reported, got: {multi}"
        );
    }

    #[test]
    fn script_bindings_at_resolves_pwd_and_attributes() {
        let dir =
            std::env::temp_dir().join(format!("nusage-nu-bindings-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("helper.nu"), "export def hi [] { \"hi\" }\n").unwrap();
        let script = dir.join("run.nu");
        let source = "use ./helper.nu *\n@const\ndef helper [] { 1 }\ndef main [usage] { [ (hi) $mise.vars.env ] }\n";
        let bindings = script_bindings_at(&script, source).unwrap();
        assert!(bindings.main_takes_arg);
        assert!(bindings.captures_mise);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn static_analysis_catches_parse_type_and_usage_typo_errors() {
        let check = |source: &str, prelude, extra_usage: &UsageCheckFields| {
            // The prelude takes the place of the first line.
            let header = match source.split_once('\n') {
                Some((_, rest)) if prelude => format!("#!/usr/bin/env nus\n{rest}"),
                _ => source.to_string(),
            };
            crate::plan::analyze_script_static(&crate::plan::StaticScriptCheck {
                parse_source: source,
                header_source: &header,
                file: None,
                nu_lib_dirs: &[],
                catalog: &crate::plan::EffectCatalog::default(),
                check_closed_usage: prelude,
                extra_usage,
                output_handlers: vec![],
            })
            .syntax_errors
        };
        let none = UsageCheckFields::default();

        let missing = check("use nowhere.nu; use absent.nu\n", false, &none);
        for name in ["nowhere.nu", "absent.nu"] {
            assert!(
                missing
                    .iter()
                    .any(|e| e.line == 1 && e.code == "nu_parse_error" && e.message.contains(name)),
                "{missing:?}"
            );
        }

        // Broken Nu syntax
        let syntax_errs = check("let x = (\n", false, &none);
        assert!(
            !syntax_errs.is_empty(),
            "expected parse error on broken Nu syntax"
        );

        // Nu type error
        let type_errs = check("let x: int = \"not_an_int\"\n$x\n", false, &none);
        assert!(!type_errs.is_empty(), "expected Nu type mismatch error");

        // Closed `$usage` field typo (both direct and via immutable alias)
        let prelude = "let usage: record<cmd: list<string>, args: record<name: string>, flags: record<verbose: bool>> = ($env.NUS_USAGE? | default \"{}\" | from nuon); let mise: record = {}; let __nus_mise = $mise";
        let bad_direct = format!("{prelude}\n$usage.args.typo\n");
        let errs = check(&bad_direct, true, &none);
        assert!(
            errs.iter().any(|e| e.code == "undeclared_usage_field"
                && e.message.contains("$usage.args.typo")
                && e.line == 2),
            "expected undeclared_usage_field for $usage.args.typo, got: {errs:?}"
        );

        let bad_alias = format!("{prelude}\nlet a = $usage.args\n$a.missing\n");
        let errs_alias = check(&bad_alias, true, &none);
        assert!(
            errs_alias.iter().any(|e| e.code == "undeclared_usage_field"
                && e.message.contains("$usage.args.missing")
                && e.line == 3),
            "expected undeclared_usage_field for aliased $usage.args.missing, got: {errs_alias:?}"
        );

        // Valid `$usage` field access passes cleanly.
        let good = format!("{prelude}\n[$usage.args.name $usage.flags.verbose]\n");
        let ok_errs = check(&good, true, &none);
        assert!(ok_errs.is_empty(), "expected no errors, got: {ok_errs:?}");

        // Hidden flags, ancestor bindings, and `external` pass when declared in `UsageCheckFields`.
        let extra = UsageCheckFields {
            allow_external: true,
            extra_args: vec!["parent_arg".into()],
            extra_flags: vec!["secret".into()],
        };
        let with_extra =
            format!("{prelude}\n[$usage.args.parent_arg $usage.flags.secret $usage.external]\n");
        let extra_errs = check(&with_extra, true, &extra);
        assert!(
            extra_errs.is_empty(),
            "expected extra usage fields to pass, got: {extra_errs:?}"
        );
    }
}
