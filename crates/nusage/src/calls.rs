//! Scripts that call scripts.
//! A script calls another the way it calls a binary, by its path: `./x.nu ...`, `nus x.nu ...` or `nu x.nu ...`, and Nushell types none of them: an external call returns text, whatever the script returned.
//! So a call of a script whose shebang names `nus` is shadowed by a command named as the call writes it, which is that script's typed command: its signature is the script's header, and its body binds `$usage` from its parameters and `run`s the script, which returns its value in the caller's own Nushell, of the type its output declares, while what it prints passes through.
//! The shadows of the scripts the called script calls are defined inside that body, since a call's path is its script's, and `run` reads a script's calls where it parses it.
//! The shadows are defined where the script runs, by the interpreter and by the module, and stand in its first line where Nushell checks it, so what is checked is what runs.
//! Runtime and editor definitions also import each called script's project packages in that script's scope, checking their tool versions before any script runs.
//! `^./x.nu` is still the external, and its text.
//!
//! A path is the caller's: `./x.nu` names the script beside the caller, wherever it runs from.
//! `run x.nu` hands a nusage script the caller's `$usage` rather than the arguments after it; it is reported, not shadowed.
//!
//! Calls may go round, a script calling itself or two calling each other.
//! A script met again on the way down is not read again: its definition `run`s it, and its own calls are the definitions already around it, which Nushell finds where it parses the script.
//! That holds as long as each of those names the script the call names there; where one does not, the call is left the external it is, and a finding says why.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use nusage_model::{Command, CommandPath};
use nusage_nu::{
    CommandName, Def, Expr, Ident, Params, ScriptBindings, ScriptCall, Stmt, SyntaxError, Type,
    Word,
};
use nusage_spec::{Diagnostic, SpecContext, Texts};

use crate::binding::{script_bindings, script_params};
use crate::common::{Target, relative};
use crate::modules;

type CommandCacheKey = (PathBuf, Vec<String>);

struct CachedCommands {
    watch_epoch: u64,
    fingerprint: u64,
    dependencies: BTreeSet<PathBuf>,
    commands: Vec<(Vec<String>, Command)>,
}

/// Memoized sibling script analysis cache keyed by `(path, trailing_args)` and verified by content fingerprint across all tracked dependencies.
///
/// Shared across LSP requests and invalidated on `workspace/didChangeWatchedFiles` or spec configuration updates.
#[derive(Default)]
pub struct CallsCache {
    /// Generation counter bumped whenever watched workspace files (`.usage.kdl`, schemas, `mise.toml`, closed scripts) change on disk.
    pub watch_epoch: u64,
    commands: HashMap<CommandCacheKey, CachedCommands>,
    bindings: HashMap<PathBuf, (u64, u64, ScriptBindings)>,
}

impl CallsCache {
    /// Invalidate all memoized sibling specs and bindings.
    pub fn invalidate(&mut self) {
        self.watch_epoch = self.watch_epoch.wrapping_add(1);
        self.commands.clear();
        self.bindings.clear();
    }

    /// Invalidate entries tied to a specific path (or all entries if it may affect tree/schema/spec resolution), pruning obsolete epoch entries.
    pub fn invalidate_path(&mut self, path: &Path) {
        let is_nu = path.extension().and_then(|e| e.to_str()) == Some("nu");
        let is_mod = path.file_name().and_then(|n| n.to_str()) == Some("mod.nu");
        if !is_nu || is_mod {
            self.invalidate();
            return;
        }
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let epoch = self.watch_epoch;
        self.commands.retain(|(target, _), entry| {
            entry.watch_epoch == epoch
                && *target != abs
                && target.parent() != abs.parent()
                && !entry.dependencies.contains(&abs)
        });
        self.bindings
            .retain(|script, (entry_epoch, _, _)| *entry_epoch == epoch && *script != abs);
    }

    fn script_bindings(
        &mut self,
        script: &Path,
        source: &str,
        nu_lib_dirs: Option<&[PathBuf]>,
    ) -> Result<ScriptBindings, SyntaxError> {
        let epoch = self.watch_epoch;
        let epoch_bytes = epoch.to_le_bytes();
        let mut parts: Vec<&[u8]> = vec![source.as_bytes(), &epoch_bytes];
        let lib_str;
        if let Some(dirs) = nu_lib_dirs {
            lib_str = dirs
                .iter()
                .map(|d| d.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\0");
            parts.push(lib_str.as_bytes());
        }
        let hash = hash_bytes(&parts);
        if let Some(&(entry_epoch, entry_hash, bindings)) = self.bindings.get(script)
            && entry_epoch == epoch
            && entry_hash == hash
        {
            return Ok(bindings);
        }
        let bindings = match nu_lib_dirs {
            Some(dirs) => nusage_nu::script_bindings_at_with_lib_dirs(script, source, dirs)?,
            None => nusage_nu::script_bindings_at(script, source)?,
        };
        self.bindings
            .insert(script.to_path_buf(), (epoch, hash, bindings));
        Ok(bindings)
    }
}

fn hash_bytes(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &byte in *part {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        hash = (hash ^ 0xff).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn feed_file_fingerprint(hash: &mut u64, path: &Path, texts: &Texts) {
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        *hash = (*hash ^ 0xff).wrapping_mul(0x0100_0000_01b3);
    };
    feed(path.to_string_lossy().as_bytes());
    if let Some(text) = texts.get(path) {
        feed(&[1]);
        feed(text.as_bytes());
    } else if let Ok(bytes) = std::fs::read(path) {
        feed(&[2]);
        feed(&bytes);
    } else {
        feed(&[0]);
    }
}

fn sidecar_of(script: &Path) -> Option<PathBuf> {
    let name = script.file_name()?.to_str()?;
    Some(script.with_file_name(format!(".{name}.usage.kdl")))
}

fn entry_fingerprint(
    root: &Path,
    target: &Path,
    dependencies: &BTreeSet<PathBuf>,
    texts: &Texts,
    watch_epoch: u64,
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in watch_epoch.to_le_bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    let mut files = BTreeSet::new();
    if root.is_dir() {
        collect_tree_files(root, texts, &mut files);
        for open_path in texts.keys() {
            if open_path.starts_with(root) {
                files.insert(open_path.clone());
            }
        }
    } else {
        files.insert(target.to_path_buf());
        if let Some(sidecar) = sidecar_of(target) {
            files.insert(sidecar);
        }
    }
    files.extend(dependencies.iter().cloned());
    for file in files {
        feed_file_fingerprint(&mut hash, &file, texts);
    }
    hash
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn collect_include_files_from_kdl(
    kdl: &str,
    base_dir: &Path,
    texts: &Texts,
    out: &mut BTreeSet<PathBuf>,
) {
    let Ok(doc) = kdl.parse::<usage::kdl::KdlDocument>() else {
        return;
    };
    for node in doc.nodes() {
        if node.name().value() == "include" {
            let file_arg = node
                .get("file")
                .and_then(|v| v.as_string())
                .or_else(|| node.entries().first().and_then(|e| e.value().as_string()));
            let Some(rel) = file_arg else { continue };
            let abs = resolve(base_dir, rel);
            if out.insert(abs.clone()) {
                let text = texts
                    .get(&abs)
                    .cloned()
                    .or_else(|| std::fs::read_to_string(&abs).ok());
                if let Some(text) = text {
                    let next_dir = abs.parent().unwrap_or(base_dir);
                    collect_include_files_from_kdl(&text, next_dir, texts, out);
                }
            }
        }
    }
}

fn collect_route_dependencies(
    route: &crate::route::Route,
    tree: &nusage_model::CommandTree,
    views: &[nusage_model::HandlerView],
    texts: &Texts,
) -> BTreeSet<PathBuf> {
    let mut deps = BTreeSet::new();
    for header in route.assembled.headers.values() {
        let abs = normalize_path(&header.path);
        let base_dir = abs.parent().unwrap_or(Path::new(""));
        deps.insert(abs.clone());
        for node in &header.nodes {
            if node.name == "include" {
                collect_include_files_from_kdl(&node.text, base_dir, texts, &mut deps);
            }
        }
    }
    for cmd in &tree.commands {
        if let Some(script) = cmd.execution.script() {
            deps.insert(normalize_path(script));
        }
    }
    for view in views {
        deps.insert(normalize_path(&view.handler.file));
        if let Some(decl) = &view.declaration {
            deps.insert(normalize_path(&decl.file));
        }
    }
    deps
}

fn collect_tree_files(dir: &Path, texts: &Texts, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".nu") || name.ends_with(".usage.kdl") {
                out.insert(path);
            }
        } else if path.is_dir() && is_command_tree_in(&path, texts) {
            collect_tree_files(&path, texts, out);
        }
    }
}

/// A command standing in for calls of one command of another script.
#[derive(Debug, Clone)]
pub struct Shadow {
    /// The call's words, as written, then the words of the called script's subcommand.
    pub name: String,
    /// Structured command path words matching `name` (preserving spaces inside a quoted script path).
    pub words: Vec<String>,
    /// The script the call names.
    pub target: PathBuf,
    /// The command, as the module for the script's tree would define it.
    pub command: Command,
    /// Where the first call of it names its script, in the caller.
    pub at: Range<usize>,
    /// Whether Nushell syntax allows shadowing this call site with a `def` (false for quoted/spaced paths or leading-flag subcommand invocations).
    pub shadowable: bool,
}

/// Something about a call that a reader should know, at its byte range in the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub span: Range<usize>,
    pub message: String,
    /// What to call instead, when that is known.
    pub direct: Option<DirectCall>,
}

/// A script to call by its path, in place of some bytes of the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectCall {
    pub span: Range<usize>,
    pub path: String,
}

/// The shadows a script needs, one per name, and what its calls of scripts got wrong.
#[derive(Debug, Clone, Default)]
pub struct Calls {
    pub shadows: Vec<Shadow>,
    pub findings: Vec<Finding>,
    /// Direct and transitive script paths referenced by calls in this script (for cross-file LSP invalidation).
    pub dependencies: BTreeSet<PathBuf>,
}

/// Conservative check for whether a script source can invoke `mise run` (directly or via dynamic Nu imports/overlays/runs).
pub(crate) fn script_may_invoke_mise(source: &str) -> bool {
    source.contains("mise")
        || source.contains("source ")
        || source.contains("source\t")
        || source.contains("source-env ")
        || source.contains("source-env\t")
        || source.contains("use ")
        || source.contains("use\t")
        || source.contains("overlay ")
        || source.contains("overlay\t")
        || source.contains("run ")
        || source.contains("run\t")
}

/// The calls of scripts in `source`, the text of the script at `path`, with each script it calls read from `texts` when that holds it.
/// A call whose script cannot be read as a nusage script is left the external it is: running it says why, and so does a finding here.
#[cfg(test)]
pub fn scan(path: &Path, source: &str, texts: &Texts, facts: Option<&SpecContext>) -> Calls {
    scan_with_options(path, source, texts, facts, None, None)
}

/// Scans script calls in `source`, accepting optional explicit `NU_LIB_DIRS` and a [`CallsCache`] for memoizing sibling specs.
#[cfg(test)]
pub fn scan_with_options(
    path: &Path,
    source: &str,
    texts: &Texts,
    facts: Option<&SpecContext>,
    nu_lib_dirs: Option<&[PathBuf]>,
    cache: Option<&mut CallsCache>,
) -> Calls {
    // Every call of a script names a `.nu` file; most scripts have none to parse for.
    if !source.contains(".nu") {
        return Calls::default();
    }
    let parsed = match nu_lib_dirs {
        Some(dirs) => nusage_nu::script_calls_with_lib_dirs(source, path, dirs),
        None => nusage_nu::script_calls(source, path),
    };
    let mut host = crate::mise_host::Resolver::default();
    scan_from_calls(path, source, &parsed, texts, facts, &mut host, cache, true)
}

/// Scans script calls in `path`, reusing already-parsed [`ScriptCall`]s, a shared [`crate::mise_host::Resolver`], and an optional [`CallsCache`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_from_calls(
    path: &Path,
    source: &str,
    script_calls: &[ScriptCall],
    texts: &Texts,
    facts: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    mut cache: Option<&mut CallsCache>,
    allow_mounts: bool,
) -> Calls {
    let mut calls = Calls::default();
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut shadows: BTreeMap<Vec<String>, Shadow> = BTreeMap::new();
    for call in script_calls {
        let (call_words, head, named, words) = match call {
            ScriptCall::External { head, args } => match named_script(head, args) {
                Some((call_words, named)) => (call_words, head, named, args),
                None => continue,
            },
            ScriptCall::Run { path: named, span } => {
                let target = resolve(dir, &named.text);
                calls.dependencies.insert(target.clone());
                if runs_with_nusage(&target, texts) {
                    let direct = as_path(&named.text);
                    calls.findings.push(Finding {
                        span: named.span.clone(),
                        message: format!(
                            "`run {}` hands the script this one's `$usage`, not the arguments \
                             after it; call it as `{direct}` instead, without `run`, to have \
                             them parsed",
                            named.text,
                        ),
                        direct: Some(DirectCall {
                            span: span.clone(),
                            path: direct,
                        }),
                    });
                }
                continue;
            }
        };
        let target = resolve(dir, &named.text);
        calls.dependencies.insert(target.clone());
        if !target.is_file() && !texts.contains_key(&target) {
            calls.findings.push(Finding {
                span: named.span.clone(),
                message: format!("{} is not a file", target.display()),
                direct: None,
            });
            continue;
        }
        if !runs_with_nusage(&target, texts) {
            continue;
        }
        let trailing: Vec<_> = words
            .iter()
            .filter(|word| word.span.start >= named.span.end)
            .map(|word| word.text.clone())
            .collect();
        let quoted_call = is_quoted_span(source, &head.span) || is_quoted_span(source, &named.span);
        let has_leading_flag = trailing
            .first()
            .is_some_and(|word| word.starts_with('-') && word != "-");
        match commands_of(
            &target,
            &trailing,
            texts,
            facts,
            host,
            cache.as_deref_mut(),
            allow_mounts,
        ) {
            Ok((commands, deps)) => {
                calls.dependencies.extend(deps);
                let has_subcommand = commands.iter().any(|(subwords, _)| !subwords.is_empty());
                for (subwords, command) in commands {
                    let is_root = subwords.is_empty();
                    let mut full_words = Vec::with_capacity(call_words.len() + subwords.len());
                    full_words.extend(call_words.iter().cloned());
                    full_words.extend(subwords);
                    let has_whitespace_word = full_words
                        .iter()
                        .any(|w| w.chars().any(char::is_whitespace));
                    let shadowable = !quoted_call
                        && !has_whitespace_word
                        && !(has_leading_flag && has_subcommand && is_root);
                    let name = full_words.join(" ");
                    shadows
                        .entry(full_words.clone())
                        .and_modify(|existing| existing.shadowable |= shadowable)
                        .or_insert(Shadow {
                            name,
                            words: full_words,
                            target: target.clone(),
                            command,
                            at: named.span.clone(),
                            shadowable,
                        });
                }
            }
            Err(err) => calls.findings.push(Finding {
                span: named.span.clone(),
                message: err.to_string(),
                direct: None,
            }),
        }
    }
    calls.shadows = shadows.into_values().collect();
    calls
}

fn is_quoted_span(source: &str, span: &Range<usize>) -> bool {
    source
        .get(span.clone())
        .is_some_and(|raw| raw.starts_with(['"', '\'', '`']) || raw.starts_with("r#"))
}

/// The call's leading words and the word naming its script, for the forms that call a script: a path to one, or `nus` or `nu` with one.
fn named_script<'a>(head: &'a Word, args: &'a [Word]) -> Option<(Vec<String>, &'a Word)> {
    if head.text.ends_with(".nu") && is_path(&head.text) {
        return Some((vec![head.text.clone()], head));
    }
    let script = args.first().filter(|arg| arg.text.ends_with(".nu"))?;
    matches!(head.text.as_str(), "nus" | "nu")
        .then(|| (vec![head.text.clone(), script.text.clone()], script))
}

/// Whether Nushell runs the word as a path rather than looking it up as a name: relative to here or to home, or absolute, and on Windows with a backslash too.
fn is_path(word: &str) -> bool {
    let prefixes: &[&str] = if cfg!(windows) {
        &["./", "../", "~/", ".\\", "..\\", "~\\"]
    } else {
        &["./", "../", "~/"]
    };
    prefixes.iter().any(|prefix| word.starts_with(prefix))
        || word.starts_with('/')
        || Path::new(word).is_absolute()
}

/// The word as a path call: `./x.nu` for `x.nu`.
fn as_path(word: &str) -> String {
    if is_path(word) {
        word.to_string()
    } else {
        format!("./{word}")
    }
}

/// A path as the caller wrote it, against the caller's directory, folded without touching the filesystem: `~` is the home directory.
fn resolve(dir: &Path, word: &str) -> PathBuf {
    let home = word
        .strip_prefix("~/")
        .or_else(|| word.strip_prefix("~\\").filter(|_| cfg!(windows)));
    let joined = match home {
        Some(rest) => std::env::home_dir().unwrap_or_default().join(rest),
        None => dir.join(word),
    };
    let absolute = std::path::absolute(&joined).unwrap_or(joined);
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) use nusage_spec::is_command_tree_in;
pub use nusage_spec::names_nusage;

/// Whether a script has no shebang and therefore runs on its own, as `nus nu` runs it.
/// One in the folder of a command tree is a command of that tree instead, or its root.
pub(crate) fn is_standalone(path: &Path, source: &str, texts: &Texts) -> bool {
    !source.starts_with("#!")
        && !path
            .parent()
            .is_some_and(|dir| is_command_tree_in(dir, texts))
}

/// Whether the file is a script run by nusage: its shebang names it.
pub fn is_nusage_script(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|source| names_nusage(&source))
}

/// [`is_command_tree_in`], reading from disk.
pub(crate) fn is_command_tree(dir: &Path) -> bool {
    is_command_tree_in(dir, &Texts::new())
}

/// Whether a script's text opens with a shebang naming a program other than nusage.
/// A module without one may still be a command that nus runs.
pub(crate) fn names_other_program(source: &str) -> bool {
    source.starts_with("#!") && !names_nusage(source)
}

/// A plain module may implement a command declared in its parent.
pub(crate) fn has_script_parent(path: &Path) -> bool {
    path.parent().is_some_and(is_command_tree)
}

/// [`is_nusage_script`], for the text `texts` holds for the file when it holds one.
fn runs_with_nusage(path: &Path, texts: &Texts) -> bool {
    match texts.get(path) {
        Some(text) => names_nusage(text),
        None => is_nusage_script(path),
    }
}

/// The command the script is in its tree, and the commands below it, each with the words that select it after the script, plus tracked dependency paths (sidecars, included `.kdl` files, and re-exported handler files).
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn commands_of(
    script: &Path,
    trailing: &[String],
    texts: &Texts,
    facts: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    cache: Option<&mut CallsCache>,
    allow_mounts: bool,
) -> Result<(Vec<(Vec<String>, Command)>, BTreeSet<PathBuf>), Diagnostic> {
    let (root, path) = place_in_tree_in(script, texts)?;
    let can_cache = facts.is_none_or(|f| {
        f.usage_env.is_none()
            && f.mount_outputs.is_empty()
            && f.templates.is_empty()
            && f.task_types.is_empty()
    });
    let cache_key = (script.to_path_buf(), trailing.to_vec());
    if can_cache
        && let Some(cache_ref) = cache.as_deref()
        && let Some(entry) = cache_ref.commands.get(&cache_key)
        && entry.watch_epoch == cache_ref.watch_epoch
    {
        let fp = entry_fingerprint(
            &root,
            script,
            &entry.dependencies,
            texts,
            cache_ref.watch_epoch,
        );
        if fp == entry.fingerprint {
            return Ok((entry.commands.clone(), entry.dependencies.clone()));
        }
    }

    let prefix = extract_subcommand_prefix(&root, &path, trailing, texts, facts);
    let mut route =
        crate::route::select_with_host(&root, &path, &prefix, texts, facts, facts.is_none(), host)?;
    if !allow_mounts {
        route.offline_mounts();
    }
    let mut views = Vec::new();
    let tree = route.shadows(texts, &mut views)?;
    let dependencies = collect_route_dependencies(&route, &tree, &views, texts);
    let depth = path.words().len();
    let commands: Vec<(Vec<String>, Command)> = tree
        .commands
        .into_iter()
        .filter(|command| command.path.words().starts_with(path.words()))
        .filter(|command| {
            !tree.unresolved.iter().any(|need| {
                need.kind != nusage_spec::DependencyKind::Mount
                    && command.path.words().starts_with(need.command.words())
            })
        })
        .filter(|command| command.exported())
        .map(|command| (command.path.words()[depth..].to_vec(), command))
        .collect();

    if can_cache && let Some(cache_mut) = cache {
        let fp = entry_fingerprint(&root, script, &dependencies, texts, cache_mut.watch_epoch);
        cache_mut.commands.insert(
            cache_key,
            CachedCommands {
                watch_epoch: cache_mut.watch_epoch,
                fingerprint: fp,
                dependencies: dependencies.clone(),
                commands: commands.clone(),
            },
        );
    }
    Ok((commands, dependencies))
}

/// Extract leading subcommand words from `trailing`, skipping leading parent/global flags (both boolean flags like `-v` and value-taking flags like `-c foo.toml` or `--config=foo.toml`).
fn extract_subcommand_prefix(
    root: &Path,
    path: &CommandPath,
    trailing: &[String],
    texts: &Texts,
    facts: Option<&SpecContext>,
) -> Vec<String> {
    if trailing.is_empty() {
        return Vec::new();
    }
    let empty = SpecContext::default();
    let spec_ctx = facts.unwrap_or(&empty);
    let Ok(assembled) = nusage_spec::declare_in(root, texts, spec_ctx) else {
        return trailing
            .iter()
            .take_while(|word| !word.starts_with('-'))
            .cloned()
            .collect();
    };
    let mut global_flags: Vec<&usage::SpecFlag> = Vec::new();
    let mut current = &assembled.spec.cmd;
    for flag in &current.flags {
        if flag.global {
            global_flags.push(flag);
        }
    }
    for word in path.words() {
        let Some(next) = find_subcommand(current, word) else {
            return Vec::new();
        };
        current = next;
        for flag in &current.flags {
            if flag.global {
                global_flags.push(flag);
            }
        }
    }

    let mut prefix = Vec::new();
    let mut i = 0;
    while i < trailing.len() {
        let tok = &trailing[i];
        if tok == "--" {
            break;
        }
        if tok.starts_with('-') && tok != "-" {
            if tok.contains('=') {
                i += 1;
                continue;
            }
            if flag_takes_value(tok, current, &global_flags) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(next) = find_subcommand(current, tok) {
            prefix.push(tok.clone());
            current = next;
            for flag in &current.flags {
                if flag.global {
                    global_flags.push(flag);
                }
            }
            i += 1;
        } else if !current.mounts.is_empty()
            || assembled.unresolved.iter().any(|need| {
                need.kind != nusage_spec::DependencyKind::Mount
                    && path.words().starts_with(need.command.words())
            })
        {
            prefix.push(tok.clone());
            i += 1;
        } else {
            break;
        }
    }
    prefix
}

fn find_subcommand<'a>(cmd: &'a usage::SpecCommand, word: &str) -> Option<&'a usage::SpecCommand> {
    if let Some(sub) = cmd.subcommands.get(word) {
        return Some(sub);
    }
    cmd.subcommands.values().find(|sub| {
        sub.aliases.iter().any(|a| a == word) || sub.hidden_aliases.iter().any(|a| a == word)
    })
}

fn flag_takes_value(
    token: &str,
    cmd: &usage::SpecCommand,
    global_flags: &[&usage::SpecFlag],
) -> bool {
    let all_flags = cmd.flags.iter().chain(global_flags.iter().copied());
    if let Some(long) = token.strip_prefix("--") {
        for flag in all_flags {
            if flag.long.iter().any(|l| l == long) {
                return flag.arg.is_some();
            }
        }
        return false;
    }
    if let Some(shorts) = token.strip_prefix('-')
        && let Some(last_short) = shorts.chars().last()
    {
        for flag in all_flags {
            if flag.short.contains(&last_short) {
                return flag.arg.is_some();
            }
        }
    }
    false
}

/// Where the script stands: the root of the tree it belongs to and its path in it, or the script itself and the root path when no command-tree `mod.nu` lies beside it.
/// The tree's root is the outermost directory that forms a command tree in each directory down to the script's.
pub fn place_in_tree(script: &Path) -> Result<(PathBuf, CommandPath), Diagnostic> {
    place_in_tree_in(script, &Texts::new())
}

/// [`place_in_tree`], reading unsaved editor buffers from `texts` when present.
pub(crate) fn place_in_tree_in(
    script: &Path,
    texts: &Texts,
) -> Result<(PathBuf, CommandPath), Diagnostic> {
    let script = std::path::absolute(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot resolve: {err}")))?;
    let Some(mut dir) = script.parent().filter(|dir| is_command_tree_in(dir, texts)) else {
        return Ok((script, CommandPath::root()));
    };
    while let Some(parent) = dir
        .parent()
        .filter(|parent| is_command_tree_in(parent, texts))
    {
        dir = parent;
    }
    let mut words: Vec<String> = script
        .strip_prefix(dir)
        .map_err(|_| Diagnostic::new(&script, "not inside its tree"))?
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    // `db/migrate.nu` is `db migrate`; `db/mod.nu` is `db`.
    if let Some(last) = words.pop()
        && last != "mod.nu"
    {
        words.push(last.trim_end_matches(".nu").to_string());
    }
    let path = words
        .iter()
        .fold(CommandPath::root(), |path, word| path.child(word));
    Ok((dir.to_path_buf(), path))
}

/// How the scripts the definitions `run` are written.
#[derive(Debug, Clone, Copy)]
pub enum Paths<'a> {
    /// Relative to the directory of the module the definitions are in, as Nushell reads a `run` from that file.
    From(&'a Path),
    /// Absolute: for the interpreter, and for the line that stands in for a script's first.
    Absolute,
}

/// Why a definition could not be written.
#[derive(Debug)]
pub enum Unwritten {
    Syntax(SyntaxError),
    /// A package required by this script cannot be used.
    /// Execution must stop rather than dropping the typed definition and leaving an external call behind.
    Modules(Diagnostic),
    /// A script its definition would run, which cannot be read.
    Unreadable {
        script: PathBuf,
        why: String,
    },
    /// A script met again on the way down calls `name`, and the definition of that name around it is another script's, or none.
    Round {
        script: PathBuf,
        name: String,
    },
}

impl std::fmt::Display for Unwritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unwritten::Syntax(err) => write!(f, "{err}"),
            Unwritten::Modules(err) => write!(f, "{err}"),
            Unwritten::Unreadable { script, why } => write!(f, "{}: {why}", script.display()),
            Unwritten::Round { script, name } => write!(
                f,
                "the calls come back round to {}, whose `{name}` would reach another script \
                 there; the call is left the external it is",
                script.display()
            ),
        }
    }
}

impl From<SyntaxError> for Unwritten {
    fn from(err: SyntaxError) -> Self {
        Unwritten::Syntax(err)
    }
}

/// The definitions of the shadows of `calls`, the calls of the script at `script`, as they stand before the script: each with the definitions its own script needs inside its body.
/// A shadow whose definition cannot be written is taken out of `calls`, the call left the external it is, and what kept it out joins the findings at its call; the definitions follow the shadows that remain, one each, in order.
/// A required package that cannot be used is an error, including in nested calls.
#[cfg(test)]
pub fn definitions(
    script: &Path,
    calls: &mut Calls,
    paths: Paths,
    texts: &Texts,
    modules: &modules::Context,
    facts: Option<&SpecContext>,
) -> Result<Vec<Def>, Diagnostic> {
    definitions_with_options(script, calls, paths, texts, modules, facts, None, None)
}

/// Writes shadow definitions for `calls`, accepting optional explicit `NU_LIB_DIRS` and a [`CallsCache`].
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn definitions_with_options(
    script: &Path,
    calls: &mut Calls,
    paths: Paths,
    texts: &Texts,
    modules: &modules::Context,
    facts: Option<&SpecContext>,
    nu_lib_dirs: Option<&[PathBuf]>,
    cache: Option<&mut CallsCache>,
) -> Result<Vec<Def>, Diagnostic> {
    let mut host = crate::mise_host::Resolver::default();
    let mut needs_mise_output = false;
    definitions_with_host(
        script,
        calls,
        paths,
        texts,
        modules,
        facts,
        &mut host,
        &mut needs_mise_output,
        nu_lib_dirs,
        cache,
        Purpose::Run,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn definitions_with_host(
    script: &Path,
    calls: &mut Calls,
    paths: Paths,
    texts: &Texts,
    modules: &modules::Context,
    facts: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    needs_mise_output: &mut bool,
    nu_lib_dirs: Option<&[PathBuf]>,
    cache: Option<&mut CallsCache>,
    purpose: Purpose,
) -> Result<Vec<Def>, Diagnostic> {
    let mut writer = Writer::new(paths, texts, Some(modules), facts, host, nu_lib_dirs, cache);
    writer.purpose = purpose;
    writer.chain.push(script.to_path_buf());
    writer.scope.push(names(&calls.shadows));
    let mut defs = Vec::new();
    let mut kept = Vec::new();
    for shadow in std::mem::take(&mut calls.shadows) {
        if !shadow.shadowable {
            kept.push(shadow);
            continue;
        }
        match writer.def(&shadow) {
            Ok(def) => {
                defs.push(def);
                kept.push(shadow);
            }
            Err(Unwritten::Modules(err)) => return Err(err),
            Err(why) => calls.findings.push(Finding {
                span: shadow.at.clone(),
                message: why.to_string(),
                direct: None,
            }),
        }
    }
    *needs_mise_output |= writer.needs_mise_output;
    calls.dependencies.extend(writer.dependencies);
    calls.shadows = kept;
    Ok(defs)
}

/// The body of a definition that runs `command`'s script: the definitions of the scripts it calls, `$usage` from the definition's parameters, and the script `run` with the definition's input.
pub fn script_body(command: &Command, paths: Paths, texts: &Texts) -> Result<Vec<Stmt>, Unwritten> {
    // Exported modules are independent of the generating project's installed packages.
    let mut host = crate::mise_host::Resolver::default();
    Writer::new(paths, texts, None, None, &mut host, None, None).body(command)
}

/// Whether definitions are written to run, check, or for a plan to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Run,
    /// A check resolves Mise templates and task types when no explicit context is supplied, but never executes `mount` commands and surfaces findings from nested scripts.
    Check,
    /// A plan lists what a called script requires. It has no use for the check that the script has it.
    Plan,
}

/// What the definitions are written with: the scripts the definition being written sits inside, outermost first, and the names each of them defines around it.
struct Writer<'a> {
    paths: Paths<'a>,
    texts: &'a Texts,
    modules: Option<&'a modules::Context>,
    facts: Option<&'a SpecContext>,
    host: &'a mut crate::mise_host::Resolver,
    nu_lib_dirs: Option<&'a [PathBuf]>,
    cache: Option<&'a mut CallsCache>,
    chain: Vec<PathBuf>,
    scope: Vec<Vec<(String, PathBuf)>>,
    dependencies: BTreeSet<PathBuf>,
    captures_mise: bool,
    needs_mise_output: bool,
    purpose: Purpose,
}

impl<'a> Writer<'a> {
    fn new(
        paths: Paths<'a>,
        texts: &'a Texts,
        modules: Option<&'a modules::Context>,
        facts: Option<&'a SpecContext>,
        host: &'a mut crate::mise_host::Resolver,
        nu_lib_dirs: Option<&'a [PathBuf]>,
        cache: Option<&'a mut CallsCache>,
    ) -> Self {
        Writer {
            paths,
            texts,
            modules,
            facts,
            host,
            nu_lib_dirs,
            cache,
            chain: Vec::new(),
            scope: Vec::new(),
            dependencies: BTreeSet::new(),
            captures_mise: false,
            needs_mise_output: false,
            purpose: Purpose::Run,
        }
    }

    fn def(&mut self, shadow: &Shadow) -> Result<Def, Unwritten> {
        let params = script_params(&shadow.command, Target::Call)?;
        Ok(Def {
            export: false,
            doc: Vec::new(),
            attrs: Vec::new(),
            name: CommandName::new(&shadow.name)?,
            params: Params::new(params)?,
            io: io(&shadow.command)?,
            body: self.body(&shadow.command)?,
        })
    }

    fn body(&mut self, command: &Command) -> Result<Vec<Stmt>, Unwritten> {
        let script = script_of(command)?;
        self.dependencies.insert(script.clone());
        let source = self.source_of(&script)?;
        if script_may_invoke_mise(&source) {
            self.needs_mise_output = true;
        }
        let mut body = Vec::new();
        let steps = match self.purpose {
            Purpose::Run | Purpose::Check => crate::trace::step_definitions(&source),
            Purpose::Plan => crate::trace::step_outline(&source),
        };
        body.extend(steps.map(|steps| Stmt::Pipeline(vec![Expr::Raw(steps)])));
        let wants_modules = self
            .modules
            .is_some_and(|modules| modules.may_call(&source));
        let wants_nu_calls = source.contains(".nu");
        let parsed_calls = if wants_modules || wants_nu_calls {
            match self.nu_lib_dirs {
                Some(dirs) => nusage_nu::script_calls_with_lib_dirs(&source, &script, dirs),
                None => nusage_nu::script_calls(&source, &script),
            }
        } else {
            Vec::new()
        };
        if let Some(context) = self.modules
            && wants_modules
        {
            let imports = context
                .implicit_from_calls(&parsed_calls)
                .map_err(|why| Unwritten::Modules(Diagnostic::new(&script, why)))?;
            if !imports.is_empty() {
                self.needs_mise_output = true;
            }
            body.extend(modules::statements(&imports));
        }
        let nested = if wants_nu_calls {
            scan_from_calls(
                &script,
                &source,
                &parsed_calls,
                self.texts,
                self.facts,
                self.host,
                self.cache.as_deref_mut(),
                self.purpose == Purpose::Run,
            )
        } else {
            Calls::default()
        };
        self.dependencies
            .extend(nested.dependencies.iter().cloned());
        if (self.facts.is_some() || self.purpose == Purpose::Check)
            && let Some(finding) = nested.findings.first()
        {
            return Err(Unwritten::Syntax(SyntaxError(format!(
                "{}: {}",
                script.display(),
                finding.message
            ))));
        }
        let shadows: Vec<_> = nested
            .shadows
            .into_iter()
            .filter(|shadow| shadow.shadowable)
            .collect();
        if self.chain.contains(&script) {
            // Met again: Nushell finds its calls among the definitions around it.
            for shadow in &shadows {
                let around = self
                    .scope
                    .iter()
                    .rev()
                    .flatten()
                    .find(|(name, _)| name == &shadow.name);
                if around.map(|(_, target)| target) != Some(&shadow.target) {
                    return Err(Unwritten::Round {
                        script,
                        name: shadow.name.clone(),
                    });
                }
            }
        } else {
            self.chain.push(script.clone());
            self.scope.push(names(&shadows));
            let defs = shadows
                .iter()
                .map(|shadow| self.def(shadow))
                .collect::<Result<Vec<_>, _>>();
            self.scope.pop();
            self.chain.pop();
            body.extend(defs?.into_iter().map(|def| Stmt::Def(Box::new(def))));
        }
        body.extend(script_bindings(command)?);
        let bindings = if source.contains("main")
            || source.contains("mise")
            || source.contains("source")
            || source.contains("use")
            || source.contains("run")
            || source.contains("overlay")
        {
            match self.cache.as_deref_mut() {
                Some(cache) => cache.script_bindings(&script, &source, self.nu_lib_dirs)?,
                None => match self.nu_lib_dirs {
                    Some(dirs) => {
                        nusage_nu::script_bindings_at_with_lib_dirs(&script, &source, dirs)?
                    }
                    None => nusage_nu::script_bindings_at(&script, &source)?,
                },
            }
        } else {
            nusage_nu::ScriptBindings {
                has_main: false,
                main_takes_arg: false,
                captures_mise: false,
            }
        };
        self.captures_mise |= bindings.captures_mise;
        // The interpreter supplies this binding before sourcing the definitions.
        // An export supplies it once, before any nested definition captures it.
        if self.modules.is_none() && self.chain.is_empty() && self.captures_mise {
            body.insert(
                0,
                Stmt::Let {
                    name: Ident::new("__nus_mise")?,
                    value: Expr::Raw(
                        "(if (plugin list --engine | any {|p| \"nus mise-context\" in $p.commands.name }) { nus mise-context } else { ^nus mise-context | from json --strict })".into(),
                    ),
                },
            );
        }
        // A parameter named mise must reach $usage before the host name is bound.
        if bindings.captures_mise {
            body.push(Stmt::Let {
                name: Ident::new("mise")?,
                value: Expr::Var(Ident::new("__nus_mise")?),
            });
        }
        let runner = match self.paths {
            Paths::Absolute => crate::script_contract::SchemaRunner::runtime(),
            Paths::From(_) => crate::script_contract::SchemaRunner::Portable,
        };
        if matches!(self.purpose, Purpose::Run | Purpose::Check) {
            body.splice(0..0, crate::script_contract::requirement_stmts(command));
        }
        let (input_capture, input_check, input_var) =
            crate::script_contract::input_stmts(command, &runner)?;
        if !input_capture.is_empty() {
            // Capture pipeline presence/value as the very first statement before any `let`, `def`, or clause check consumes the incoming pipeline.
            body.splice(0..0, input_capture);
        }
        body.extend(input_check);
        let (call_preamble, run_expr) = invocation_parts(
            self.path(&script),
            command.execution.handler(),
            bindings.main_takes_arg,
            Some(input_var),
        )?;
        body.extend(call_preamble);
        body.extend(crate::script_contract::output_stmts(
            command,
            run_expr,
            crate::script_contract::BoundaryMode::InProcess,
            None,
            &runner,
        )?);
        Ok(body)
    }

    /// Read an editor's unsaved text when available, for both kinds of dependency.
    fn source_of(&self, script: &Path) -> Result<String, Unwritten> {
        match self.texts.get(script) {
            Some(text) => Ok(text.clone()),
            None => std::fs::read_to_string(script).map_err(|err| Unwritten::Unreadable {
                script: script.to_path_buf(),
                why: err.to_string(),
            }),
        }
    }

    fn path(&self, script: &Path) -> String {
        match self.paths {
            Paths::From(base) => relative(base, script),
            Paths::Absolute => script.to_string_lossy().into_owned(),
        }
    }
}

/// Keep generated calls and the interpreter on the same Nu calling convention: returns any `use` preamble statements and the single pipeline expression that runs the script once.
pub(crate) fn invocation_parts(
    path: String,
    handler: Option<&str>,
    main_takes_arg: bool,
    input: Option<&str>,
) -> Result<(Vec<Stmt>, Expr), SyntaxError> {
    let mut preamble = Vec::new();
    let (name, mut args) = match handler {
        Some(name) if name != "main" => {
            preamble.push(Stmt::Use {
                path,
                member: Some(CommandName::new(name)?),
            });
            (name, Vec::new())
        }
        _ => ("run", vec![Expr::Str(path)]),
    };
    if handler.is_some() || main_takes_arg {
        args.push(Expr::Var(Ident::new("usage")?));
    }
    let call = Expr::Call {
        name: CommandName::new(name)?,
        args,
    };
    let expr = match input {
        Some(var) => Expr::Pipeline(vec![Expr::Var(Ident::new(var)?), call]),
        None => call,
    };
    Ok((preamble, expr))
}

/// The script a command runs.
fn script_of(command: &Command) -> Result<PathBuf, Unwritten> {
    command
        .execution
        .script()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            Unwritten::Syntax(SyntaxError(format!(
                "`{}` is not a script's command",
                command.path
            )))
        })
}

fn names(shadows: &[Shadow]) -> Vec<(String, PathBuf)> {
    shadows
        .iter()
        .filter(|shadow| shadow.shadowable)
        .map(|shadow| (shadow.name.clone(), shadow.target.clone()))
        .collect()
}

/// A script's pipeline signature: declared `nusage-input` (else `nothing`) -> declared output/Result.
fn io(command: &Command) -> Result<Option<(Type, Type)>, SyntaxError> {
    Ok(match (command.input.as_ref(), command.result_type()) {
        (Some(_), Some(output)) => Some((
            Type::new(command.input_type().as_str())?,
            Type::new(output.as_str())?,
        )),
        (Some(_), None) => Some((Type::new(command.input_type().as_str())?, Type::new("any")?)),
        (None, Some(output)) => Some((Type::new("nothing")?, Type::new(output.as_str())?)),
        (None, None) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_the_callers() {
        let dir = Path::new("/a/b");
        // On Windows, with the drive.
        let absolute = |path| std::path::absolute(path).unwrap();
        assert_eq!(resolve(dir, "./x.nu"), absolute("/a/b/x.nu"));
        assert_eq!(resolve(dir, "x.nu"), absolute("/a/b/x.nu"));
        assert_eq!(resolve(dir, "../c/./x.nu"), absolute("/a/c/x.nu"));
        assert_eq!(resolve(dir, "/d/x.nu"), absolute("/d/x.nu"));
    }

    #[test]
    fn the_forms_that_call_a_script() {
        let word = |text: &str| Word {
            text: text.into(),
            span: 0..text.len(),
        };
        let named = |head: &str, args: &[&str]| {
            let args: Vec<Word> = args.iter().map(|arg| word(arg)).collect();
            named_script(&word(head), &args)
                .map(|(words, script)| (words.join(" "), script.text.clone()))
        };
        assert_eq!(
            named("./x.nu", &["--flag"]),
            Some(("./x.nu".into(), "./x.nu".into()))
        );
        assert_eq!(
            named("nu", &["x.nu", "sub"]),
            Some(("nu x.nu".into(), "x.nu".into()))
        );
        assert_eq!(
            named("nus", &["../y.nu"]),
            Some(("nus ../y.nu".into(), "../y.nu".into()))
        );
        // A bare name is looked up on PATH, and `nu` with something else is not a script.
        assert_eq!(named("x.nu", &[]), None);
        assert_eq!(named("nu", &["-c", "x.nu"]), None);
        assert_eq!(as_path("x.nu"), "./x.nu");
        assert_eq!(as_path("../x.nu"), "../x.nu");
    }

    /// A directory of its own for a test's scripts.
    fn scripts(files: &[(&str, &str)]) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nusage-calls-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            let file = dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        dir
    }

    fn written(script: &Path) -> (Vec<String>, Vec<Finding>) {
        let source = std::fs::read_to_string(script).unwrap();
        let mut calls = scan(script, &source, &Texts::new(), None);
        let defs = definitions(
            script,
            &mut calls,
            Paths::Absolute,
            &Texts::new(),
            &modules::Context::default(),
            None,
        )
        .unwrap();
        (
            defs.iter().map(nusage_nu::print_line).collect(),
            calls.findings,
        )
    }

    #[test]
    fn a_definition_binds_usage_from_its_parameters_and_runs_the_script() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/script-calls");
        let (defs, findings) = written(&fixture.join("script.nu"));
        assert!(findings.is_empty(), "{findings:?}");
        let path = resolve(&fixture, "callee.nu");
        let def = defs
            .iter()
            .find(|def| def.starts_with("def \"./callee.nu\""))
            .expect("the path call's definition");
        assert!(
            def.contains("--times: int = 1"),
            "a declared default applies: {def}"
        );
        assert!(
            def.contains(
                "let usage = { cmd: [] args: {name: $name} flags: {loud: $loud, times: $times, chatty: $chatty} }"
            ),
            "{def}"
        );
        assert!(
            def.contains(&format!(
                "$in | run {:?} | let __nusage_raw",
                path.to_string_lossy()
            )),
            "{def}"
        );
        assert!(
            def.contains("let __nusage_typed: record<greeting: string, times: int, at: datetime>"),
            "{def}"
        );
    }

    #[test]
    fn the_scripts_a_called_script_calls_are_defined_inside_its_definition() {
        let shebang = "#!/usr/bin/env nus\n";
        let dir = scripts(&[
            ("main.nu", &format!("{shebang}./a/a.nu\n./b.nu\n")),
            ("b.nu", &format!("{shebang}\"root b\"\n")),
            ("a/a.nu", &format!("{shebang}./b.nu\n")),
            ("a/b.nu", &format!("{shebang}\"a/b\"\n")),
        ]);
        let (defs, findings) = written(&dir.join("main.nu"));
        assert!(findings.is_empty(), "{findings:?}");
        let a = defs
            .iter()
            .find(|def| def.starts_with("def \"./a/a.nu\""))
            .unwrap();
        // `a.nu`'s own `./b.nu` is its sibling, defined where only its run sees it.
        let inner = format!(
            "def \"./b.nu\" [] {{ let usage = {{ cmd: [] args: {{}} flags: {{}} }}; $in | run {:?} }}",
            dir.join("a").join("b.nu").to_string_lossy()
        );
        assert!(a.contains(&inner), "{a}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_script_met_again_runs_with_the_definitions_around_it() {
        let shebang = "#!/usr/bin/env nus\n#USAGE arg \"<n>\"\n";
        let dir = scripts(&[
            ("a.nu", &format!("{shebang}./b.nu 1\n")),
            ("b.nu", &format!("{shebang}./a.nu 0\n")),
        ]);
        let (defs, findings) = written(&dir.join("a.nu"));
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(defs.len(), 1);
        // `b.nu`'s `./a.nu` is defined inside, and `a.nu`'s `./b.nu` there is the one around.
        let a_again = format!(
            "def \"./a.nu\" [n: string] {{ let usage = {{ cmd: [] args: {{n: $n}} flags: {{}} }}; $in | run {:?} }}",
            dir.join("a.nu").to_string_lossy()
        );
        assert!(defs[0].contains(&a_again), "{}", defs[0]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_round_whose_names_reach_other_scripts_is_left_external() {
        let shebang = "#!/usr/bin/env nus\n";
        // `x/a.nu` calls `./c.nu` (its sibling) and `../y/b.nu`; `y/b.nu` calls `./c.nu` (its
        // own sibling) and `../x/a.nu`. Met again inside `b.nu`'s definition, `a.nu`'s
        // `./c.nu` would reach `y/c.nu`.
        let dir = scripts(&[
            ("x/a.nu", &format!("{shebang}./c.nu\n../y/b.nu\n")),
            ("x/c.nu", &format!("{shebang}1\n")),
            ("y/b.nu", &format!("{shebang}./c.nu\n../x/a.nu\n")),
            ("y/c.nu", &format!("{shebang}2\n")),
        ]);
        let (defs, findings) = written(&dir.join("x/a.nu"));
        assert!(defs.iter().any(|def| def.starts_with("def \"./c.nu\"")));
        assert!(!defs.iter().any(|def| def.starts_with("def \"../y/b.nu\"")));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(
            findings[0].message.contains("come back round"),
            "{findings:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_backslash_makes_a_path_on_windows_alone() {
        // Elsewhere it is a character of the name, which Nushell looks up on PATH.
        for word in [".\\x.nu", "..\\x.nu", "~\\x.nu"] {
            assert_eq!(is_path(word), cfg!(windows), "{word}");
        }
        assert!(is_path("/x.nu"));
        if cfg!(windows) {
            assert!(is_path("C:\\x.nu"));
        }
    }

    #[test]
    fn quoted_script_paths_and_leading_global_flags_discover_subcommands() {
        let dir = scripts(&[
            (
                "my script.nu",
                "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n$usage.args.who\n",
            ),
            (
                "tool/mod.nu",
                "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE flag \"-v --verbose\" global=#true\n#USAGE flag \"-c --config <path>\" global=#true\n",
            ),
            (
                "tool/deploy.nu",
                "#!/usr/bin/env nus\n#USAGE arg \"<env>\"\n$usage.args.env\n",
            ),
            (
                "caller.nu",
                "#!/usr/bin/env nus\n\
                 nu \"./my script.nu\" world\n\
                 run \"./my script.nu\"\n\
                 ./tool/mod.nu -v deploy prod\n\
                 ./tool/mod.nu -c prod.toml deploy prod\n",
            ),
        ]);
        let caller = dir.join("caller.nu");
        let source = std::fs::read_to_string(&caller).unwrap();
        let mut cache = CallsCache::default();
        let scanned = scan_with_options(
            &caller,
            &source,
            &Texts::new(),
            None,
            None,
            Some(&mut cache),
        );
        assert!(
            scanned.shadows.iter().any(
                |s| s.target == dir.join("my script.nu") && s.words == ["nu", "./my script.nu"]
            ),
            "expected quoted sibling shadow: {:?}",
            scanned.shadows
        );
        assert!(
            scanned
                .shadows
                .iter()
                .any(|s| s.name == "./tool/mod.nu deploy"),
            "expected subcommand shadow across leading flags: {:?}",
            scanned.shadows
        );
        assert!(
            scanned
                .findings
                .iter()
                .any(|f| f.message.starts_with("`run ./my script.nu`")),
            "expected quoted run finding: {:?}",
            scanned.findings
        );

        // Memoized cache returns identical result on repeat scan and picks up content edits immediately.
        let cached_again = scan_with_options(
            &caller,
            &source,
            &Texts::new(),
            None,
            None,
            Some(&mut cache),
        );
        assert_eq!(cached_again.shadows.len(), scanned.shadows.len());

        let mut edited = Texts::new();
        edited.insert(
            dir.join("my script.nu"),
            "#!/usr/bin/env nus\n#USAGE arg (int)\"<count>\"\n$usage.args.count\n".into(),
        );
        let refreshed = scan_with_options(&caller, &source, &edited, None, None, Some(&mut cache));
        let updated = refreshed
            .shadows
            .iter()
            .find(|s| s.target == dir.join("my script.nu"))
            .unwrap();
        assert_eq!(updated.command.positionals[0].usage_name, "count");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quoted_paths_and_leading_flags_skip_broken_defs_while_resolving_errors() {
        let dir = scripts(&[
            (
                "my script.nu",
                "#!/usr/bin/env nus\n#USAGE arg \"<who>\"\n#NUSAGE nusage-error \"SpacedFail\"\n{_tag: \"Ok\", value: $usage.args.who}\n",
            ),
            (
                "tool/mod.nu",
                "#!/usr/bin/env nus\n#USAGE flag \"-v --verbose\" global=#true\n1\n",
            ),
            (
                "tool/deploy.nu",
                "#!/usr/bin/env nus\n#USAGE arg \"<target>\"\n#NUSAGE nusage-error \"DeployFail\"\n{_tag: \"Ok\", value: $usage.args.target}\n",
            ),
            (
                "caller.nu",
                "#!/usr/bin/env nus\n\
                 match (nu \"./my script.nu\" world) { { _tag: \"Ok\", value: $v } => $v }\n\
                 match (`./my script.nu` world) { { _tag: \"Ok\", value: $v } => $v }\n\
                 match (./tool/mod.nu -v deploy prod) { { _tag: \"Ok\", value: $v } => $v }\n",
            ),
        ]);
        let caller = dir.join("caller.nu");
        let source = std::fs::read_to_string(&caller).unwrap();
        let (defs, findings) = written(&caller);
        assert!(findings.is_empty(), "{findings:?}");
        assert!(
            defs.iter()
                .all(|d| !d.contains("my script.nu") && !d.starts_with("def \"./tool/mod.nu\" [")),
            "quoted/spaced paths and root def on leading-flag subcommand call must not emit broken Nu defs: {defs:?}"
        );
        assert!(
            defs.iter()
                .any(|d| d.starts_with("def \"./tool/mod.nu deploy\"")),
            "expected subcommand shadow def for ./tool/mod.nu deploy: {defs:?}"
        );

        // Full prelude analysis must parse with zero Nu syntax errors and still diagnose missing error arms!
        let analysis = crate::prelude::analyze(&caller, &source, &Texts::new()).unwrap();
        assert!(
            analysis.syntax_errors.is_empty(),
            "expected zero Nu syntax errors: {:?}",
            analysis.syntax_errors
        );
        assert!(
            analysis.error_diagnostics.iter().any(
                |d| d.code == "non_exhaustive_result_match" && d.message.contains("SpacedFail")
            ),
            "expected SpacedFail diagnostic: {:?}",
            analysis.error_diagnostics
        );
        assert!(
            analysis.error_diagnostics.iter().any(
                |d| d.code == "non_exhaustive_result_match" && d.message.contains("DeployFail")
            ),
            "expected DeployFail diagnostic across leading -v flag: {:?}",
            analysis.error_diagnostics
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn calls_cache_refreshes_on_unsaved_included_kdl_and_reexported_handler_and_prunes_epochs() {
        let dir = scripts(&[
            ("shared/common.kdl", "cmd \"show\" { flag \"--old\" }\n"),
            ("shared/show.nu", "export def main [u] { $u.flags.old }\n"),
            (
                "sub/callee.nu",
                "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE include file=\"../shared/common.kdl\"\nexport use ../shared/show.nu\n",
            ),
            ("caller.nu", "#!/usr/bin/env nus\n./sub/callee.nu show\n"),
        ]);
        let caller = dir.join("caller.nu");
        let source = std::fs::read_to_string(&caller).unwrap();
        let common_kdl = dir.join("shared/common.kdl");
        let impl_nu = dir.join("shared/show.nu");

        let mut cache = CallsCache::default();
        let first = scan_with_options(
            &caller,
            &source,
            &Texts::new(),
            None,
            None,
            Some(&mut cache),
        );
        assert!(first.findings.is_empty(), "{:?}", first.findings);
        assert!(
            first.dependencies.contains(&common_kdl) && first.dependencies.contains(&impl_nu),
            "expected included kdl & re-exported handler in dependencies: {:?}",
            first.dependencies
        );
        assert!(
            first.shadows[0]
                .command
                .flags
                .iter()
                .any(|f| f.key == "old")
        );
        let initial_entries = cache.commands.len();

        // Unsaved edit to included `.kdl` in `texts` must immediately bypass stale cache entry.
        let mut unsaved_kdl = Texts::new();
        unsaved_kdl.insert(
            common_kdl.clone(),
            "cmd \"show\" { flag \"--fresh\" }\n".into(),
        );
        unsaved_kdl.insert(
            impl_nu.clone(),
            "export def main [u] { $u.flags.fresh }\n".into(),
        );
        let refreshed =
            scan_with_options(&caller, &source, &unsaved_kdl, None, None, Some(&mut cache));
        assert!(refreshed.findings.is_empty(), "{:?}", refreshed.findings);
        assert!(
            refreshed.shadows[0]
                .command
                .flags
                .iter()
                .any(|f| f.key == "fresh"),
            "expected refreshed flag from unsaved included kdl: {:?}",
            refreshed.shadows[0].command.flags
        );
        // Updating the entry replaces it in-place rather than growing unboundedly.
        assert_eq!(cache.commands.len(), initial_entries);

        // Unsaved edit to re-exported handler `.nu` (introducing an invalid field read) must also invalidate cache.
        let mut bad_handler = Texts::new();
        bad_handler.insert(
            impl_nu.clone(),
            "export def main [u] { $u.flags.nonexistent }\n".into(),
        );
        let with_bad_handler =
            scan_with_options(&caller, &source, &bad_handler, None, None, Some(&mut cache));
        assert!(
            !with_bad_handler.findings.is_empty(),
            "expected finding from unsaved broken re-exported handler"
        );

        // `invalidate_path` on a dependency removes the dependent entry.
        cache.invalidate_path(&impl_nu);
        assert!(
            cache.commands.is_empty(),
            "invalidate_path on dependency must prune dependent cache entry"
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn command_tree_predicate_distinguishes_plain_mod_nu_from_trees() {
        let dir = scripts(&[
            ("plain/mod.nu", "export def greet [] { \"hi\" }\n"),
            ("plain/script.nu", "#!/usr/bin/env nus\n\"hi\"\n"),
            (
                "nu_shebang/mod.nu",
                "#!/usr/bin/env nu\nexport def f [] { 1 }\n",
            ),
            ("nus_shebang/mod.nu", "#!/usr/bin/env nus\n"),
            ("sidecar/mod.nu", "export def f [] { 1 }\n"),
            ("sidecar/.mod.nu.usage.kdl", "subcommand_required #true\n"),
            ("missing_shebang/mod.nu", "#USAGE flag \"--loud\"\n"),
        ]);
        assert!(!is_command_tree(&dir.join("plain")));
        assert!(!is_command_tree(&dir.join("nu_shebang")));
        assert!(is_command_tree(&dir.join("nus_shebang")));
        assert!(is_command_tree(&dir.join("sidecar")));
        assert!(is_command_tree(&dir.join("missing_shebang")));

        let (root, path) = place_in_tree(&dir.join("plain/script.nu")).unwrap();
        assert_eq!(root, dir.join("plain/script.nu"));
        assert_eq!(path, CommandPath::root());

        // Unsaved editor text turning a plain `mod.nu` into a tree is honored by `place_in_tree_in`.
        let mut texts = Texts::new();
        texts.insert(dir.join("plain/mod.nu"), "#!/usr/bin/env nus\n".into());
        let (root, path) = place_in_tree_in(&dir.join("plain/script.nu"), &texts).unwrap();
        assert_eq!(root, dir.join("plain"));
        assert_eq!(path, CommandPath::root().child("script"));

        std::fs::remove_dir_all(dir).unwrap();
    }
}
