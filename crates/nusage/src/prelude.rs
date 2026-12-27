//! What a script has before its first line.
//! The interpreter binds `$usage` and any host-supplied `$mise` before running the script.
//! An editor sees these bindings and the called scripts' definitions ([`crate::calls`]) in place of the shebang.
//! Replacing a line with a line keeps every other line where it was.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nusage_model::Command;
pub use nusage_model::usage_type;
use nusage_nu::{Def, Item, Module};
use nusage_spec::{Diagnostic, SpecContext, Texts};

use crate::calls::{self, Calls, CallsCache, Paths};
use crate::modules;

/// Reusable memoization cache across static analysis runs (primarily for `nus lsp`).
///
/// Caches parsed sibling script specs/bindings by `(path, content_hash)` and loaded `--spec` error catalogs.
#[derive(Default)]
pub struct AnalysisCache {
    pub(crate) calls: CallsCache,
    catalog_key: Vec<(PathBuf, u64)>,
    catalog: Option<Arc<nusage_nu::plan::EffectCatalog>>,
}

impl AnalysisCache {
    /// Drop all memoized specs, bindings, and loaded catalogs.
    pub fn invalidate(&mut self) {
        self.calls.invalidate();
        self.catalog_key.clear();
        self.catalog = None;
    }

    /// Invalidate cache entries potentially affected by a file change at `path`.
    pub fn invalidate_path(&mut self, path: &Path) {
        self.calls.invalidate_path(path);
        let is_nu = path.extension().and_then(|e| e.to_str()) == Some("nu");
        if !is_nu {
            self.catalog_key.clear();
            self.catalog = None;
        }
    }

    fn base_catalog(
        &mut self,
        specs: &[PathBuf],
    ) -> Result<nusage_nu::plan::EffectCatalog, Diagnostic> {
        if specs.is_empty() {
            return Ok(nusage_nu::plan::EffectCatalog::with_defaults());
        }
        let key: Vec<(PathBuf, u64)> = specs
            .iter()
            .map(|p| {
                let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
                let hash = std::fs::read(&abs)
                    .map(|bytes| fnv1a_u64(&bytes))
                    .unwrap_or(0);
                (abs, hash)
            })
            .collect();
        if key == self.catalog_key
            && let Some(cached) = &self.catalog
        {
            return Ok((**cached).clone());
        }
        let mut cat = nusage_nu::plan::EffectCatalog::with_defaults();
        for spec_path in specs {
            cat.load_spec_file(spec_path)?;
        }
        self.catalog_key = key;
        self.catalog = Some(Arc::new(cat.clone()));
        Ok(cat)
    }
}

fn fnv1a_u64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The same dependencies for execution and checking, including each called script's imports inside its definition.
/// A package failure anywhere stops preparation.
struct Prepared {
    modules: Vec<PathBuf>,
    calls: Calls,
    definitions: Vec<Def>,
    /// Nushell source with the definitions for `with-span`, when the script has one.
    steps: Option<String>,
    needs_mise_output: bool,
}

impl Prepared {
    fn print(self) -> String {
        if self.modules.is_empty() && self.definitions.is_empty() && self.steps.is_none() {
            return String::new();
        }
        nusage_nu::print(&Module {
            preamble: modules::statements(&self.modules),
            items: self
                .steps
                .map(Item::Verbatim)
                .into_iter()
                .chain(self.definitions.into_iter().map(Item::Def))
                .collect(),
        })
    }
}

fn prepare(
    script: &Path,
    source: &str,
    texts: &Texts,
    facts: Option<&SpecContext>,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
    nu_lib_dirs: Option<&[PathBuf]>,
    cache: Option<&mut CallsCache>,
) -> Result<Prepared, Diagnostic> {
    let mut host = crate::mise_host::Resolver::default();
    prepare_with_host(
        script,
        source,
        texts,
        facts,
        &mut host,
        caller_env,
        nu_lib_dirs,
        cache,
        calls::Purpose::Run,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_with_host(
    script: &Path,
    source: &str,
    texts: &Texts,
    facts: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
    nu_lib_dirs: Option<&[PathBuf]>,
    mut cache: Option<&mut CallsCache>,
    purpose: calls::Purpose,
) -> Result<Prepared, Diagnostic> {
    let context = match caller_env {
        Some(env) => modules::Context::from_env_map(env),
        None => modules::Context::from_env(),
    }
    .map_err(|why| Diagnostic::new(script, why))?;
    let wants_modules = context.may_call(source);
    let wants_nu_calls = source.contains(".nu");
    let parsed_calls = if wants_modules || wants_nu_calls {
        match nu_lib_dirs {
            Some(dirs) => nusage_nu::script_calls_with_lib_dirs(source, script, dirs),
            None => nusage_nu::script_calls(source, script),
        }
    } else {
        Vec::new()
    };
    let modules = if wants_modules {
        context
            .implicit_from_calls(&parsed_calls)
            .map_err(|why| Diagnostic::new(script, why))?
    } else {
        Vec::new()
    };
    let mut calls = if wants_nu_calls {
        calls::scan_from_calls(
            script,
            source,
            &parsed_calls,
            texts,
            facts,
            host,
            cache.as_deref_mut(),
            purpose == calls::Purpose::Run,
        )
    } else {
        Calls::default()
    };
    let mut needs_mise_output = calls::script_may_invoke_mise(source) || !modules.is_empty();
    let definitions = calls::definitions_with_host(
        script,
        &mut calls,
        Paths::Absolute,
        texts,
        &context,
        facts,
        host,
        &mut needs_mise_output,
        nu_lib_dirs,
        cache,
        purpose,
    )?;
    Ok(Prepared {
        modules,
        calls,
        definitions,
        steps: crate::trace::step_definitions(source),
        needs_mise_output,
    })
}

/// The line that stands in for a script's first, and what a checker reports with it.
#[derive(Debug, Clone)]
pub struct Analysis {
    /// Signature and source mappings for each resolved public export.
    pub handlers: Vec<nusage_model::HandlerView>,
    /// Resolved commands backed by this script file (for hover metadata and output checking).
    pub commands: Vec<Command>,
    /// Whether this script backs a single command directly (closed `$usage` type).
    pub alone: bool,
    pub line: String,
    /// Only this declaration on the generated line originates in the script's Usage header.
    pub usage_span: Range<usize>,
    /// Where on the line each shadow is defined, by byte range, and the script it runs.
    pub shadows: Vec<(Range<usize>, PathBuf)>,
    /// What the script's calls of scripts get wrong.
    pub calls: Calls,
    /// Why the header cannot be read, when it cannot: the line then binds `$usage` with no type, so the script still checks.
    pub header: Option<Diagnostic>,
    /// Why the script cannot have a module its calls name ([`crate::modules`]), which the interpreter would refuse it for.
    pub modules: Option<String>,
    /// Nushell syntax and type diagnostics from the shared parse pass, without those that only follow from `header` or `modules`.
    pub syntax_errors: Vec<nusage_nu::ScriptCheckError>,
    /// Shared diagnostics for usage fields, typed errors and outputs.
    pub error_diagnostics: Vec<nusage_nu::plan::PlanDiagnostic>,
}

/// The analysis of the script at `script` as `source` has it, with the other scripts it reads as `texts` has them: an editor's, saved or not.
/// The script must be one nusage runs: its shebang names it.
#[cfg(test)]
pub fn analyze(script: &Path, source: &str, texts: &Texts) -> Result<Analysis, Diagnostic> {
    analyze_with_context(script, source, texts, &[], None, None)
}

/// Analyzes a script with optional explicit error-catalog specs, `NU_LIB_DIRS`, and [`SpecContext`] facts.
/// Never privately discovers unactivated `.config/mise/conf.d` files.
pub fn analyze_with_context(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
) -> Result<Analysis, Diagnostic> {
    analyze_with_cache_in_env(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
        None,
        None,
    )
}

pub(crate) fn analyze_with_context_in_env(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Analysis, Diagnostic> {
    analyze_with_cache_in_env(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
        caller_env,
        None,
    )
}

/// [`analyze_with_context`], reusing an [`AnalysisCache`] for sibling script specs/bindings and loaded error catalogs.
pub fn analyze_with_cache(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
    cache: Option<&mut AnalysisCache>,
) -> Result<Analysis, Diagnostic> {
    analyze_with_cache_in_env(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
        None,
        cache,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_with_host(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
) -> Result<Analysis, Diagnostic> {
    analyze_with_cache_in_env_and_host(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
        None,
        None,
        host,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_with_cache_in_env(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
    cache: Option<&mut AnalysisCache>,
) -> Result<Analysis, Diagnostic> {
    // Editor buffers need a shebang to replace. The CLI has already selected its interpreter.
    if !calls::names_nusage(source) {
        return Err(Diagnostic::new(
            script,
            "not a script nusage runs: its first line is no shebang naming nusage",
        )
        .at_line(1));
    }
    let mut host = crate::mise_host::Resolver::default();
    analyze_with_cache_in_env_and_host(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
        caller_env,
        cache,
        &mut host,
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_with_cache_in_env_and_host(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
    mut cache: Option<&mut AnalysisCache>,
    host: &mut crate::mise_host::Resolver,
) -> Result<Analysis, Diagnostic> {
    let mut texts = texts.clone();
    texts.insert(script.to_path_buf(), source.to_string());
    let mut nu_lib_dirs = Vec::new();
    match explicit_nu_lib_dirs {
        Some(dirs) => nu_lib_dirs.extend(dirs.iter().cloned()),
        None => {
            let raw_dirs = match caller_env {
                Some(env) => env.get("NU_LIB_DIRS").map(std::ffi::OsString::from),
                None => std::env::var_os("NU_LIB_DIRS"),
            };
            if let Some(raw_dirs) = raw_dirs {
                for dir in std::env::split_paths(&raw_dirs) {
                    if !dir.as_os_str().is_empty() && !nu_lib_dirs.contains(&dir) {
                        nu_lib_dirs.push(dir);
                    }
                }
            }
        }
    }
    // What a checker needs is the type. Run as it is, the line binds the record `NUS_USAGE`
    // holds as NUON, so a harness can hold a record to the type, as the fixtures' does.
    let value = "($env.NUS_USAGE? | default \"{}\" | from nuon)";
    // The modules the script's calls get come first, as the interpreter gives them.
    let (mut line, calls, defs, modules) = match prepare_with_host(
        script,
        source,
        &texts,
        spec_context,
        host,
        caller_env,
        Some(&nu_lib_dirs),
        cache.as_deref_mut().map(|c| &mut c.calls),
        calls::Purpose::Check,
    ) {
        Ok(prepared) => (
            modules::uses(&prepared.modules)
                .into_iter()
                .chain(
                    prepared
                        .steps
                        .filter(|_| !crate::trace::has_own_steps(source))
                        .as_deref()
                        .map(nusage_nu::one_line),
                )
                .map(|line| line + "; ")
                .collect::<String>(),
            prepared.calls,
            prepared.definitions,
            None,
        ),
        Err(why) => (
            String::new(),
            Calls::default(),
            Vec::new(),
            Some(why.to_string()),
        ),
    };
    let usage_start = line.len();
    let mut handlers = Vec::new();
    let (resolved_commands, header) =
        match command_of(script, &texts, spec_context, host, &mut handlers) {
            Ok((command, alone, owned)) => {
                // A script that runs commands its spec declares below its own reads a different
                // `$usage` for each, which `cmd` says: no one command's arguments are its type.
                let ty = if alone {
                    usage_type(&command)
                } else {
                    "record<cmd: list<string>, args: record, flags: record>".to_string()
                };
                line.push_str(&format!("let usage: {ty} = {value}"));
                (Some((command, alone, owned)), None)
            }
            Err(err) => {
                line.push_str(&format!("let usage = {value}"));
                (None, Some(err))
            }
        };
    let usage_span = usage_start..line.len();
    // Checking a file needs the lexical shape alone. Never embed live host data in the editor.
    line.push_str(
        "; let mise: record<vars: record, tools: record, task: record<name: string, file: string, dir: string, color: string, timings: string>, config_root: string, cwd: string, mise_env: oneof<list<string>, nothing>, project: record<root: string>, monorepo: record<root: string>, config: record<root: string>, original: record<cwd: string>, affected: record<value: string, base: string, head: string>, env: record<value: string, file: string>, mise_bin: string, mise_pid: int, mise_config_dir: string, xdg_cache_home: string, xdg_config_home: string, xdg_state_home: string, xdg_data_home: string, system_brew_prefix: oneof<string, nothing>> = {vars: {}, tools: {}, task: {name: \"\", file: \"\", dir: \"\", color: \"\", timings: \"\"}, config_root: \"\", cwd: \"\", mise_env: null, project: {root: \"\"}, monorepo: {root: \"\"}, config: {root: \"\"}, original: {cwd: \"\"}, affected: {value: \"\", base: \"\", head: \"\"}, env: {value: \"\", file: \"\"}, mise_bin: \"\", mise_pid: 0, mise_config_dir: \"\", xdg_cache_home: \"\", xdg_config_home: \"\", xdg_state_home: \"\", xdg_data_home: \"\", system_brew_prefix: null}; let __nus_mise = $mise",
    );
    let mut shadows = Vec::new();
    // Made for each check, never kept, so it can name the script where it is.
    for (shadow, def) in calls
        .shadows
        .iter()
        .filter(|shadow| shadow.shadowable)
        .zip(&defs)
    {
        line.push_str("; ");
        let start = line.len();
        line.push_str(&nusage_nu::print_line(def));
        shadows.push((start..line.len(), shadow.target.clone()));
    }
    let mut error_catalog = match cache {
        Some(c) => c.base_catalog(specs)?,
        None => {
            let mut cat = nusage_nu::plan::EffectCatalog::with_defaults();
            for spec_path in specs {
                cat.load_spec_file(spec_path)?;
            }
            cat
        }
    };
    for shadow in &calls.shadows {
        let words: Vec<&str> = shadow.words.iter().map(String::as_str).collect();
        let tags: Vec<&str> = shadow
            .command
            .errors
            .iter()
            .map(|e| e.tag.as_str())
            .collect();
        if !words.is_empty() {
            error_catalog.set_errors(&words, &tags);
        }
    }
    let standalone = calls::is_standalone(script, source, &texts);
    let body = if standalone {
        source
    } else {
        source.split_once('\n').map_or("", |(_, rest)| rest)
    };
    let check_src = format!("{line}\n{body}");
    let usage_check_fields = if let Some((primary, alone, owned)) = &resolved_commands {
        let allow_external = if *alone {
            primary.usage.external_subcommand
        } else {
            owned.iter().any(|c| c.usage.external_subcommand)
        };
        let extra_args = primary
            .usage
            .ancestors
            .iter()
            .flat_map(|a| &a.args)
            .map(|a| nusage_model::identifier(&a.name).key)
            .collect();
        let extra_flags = primary
            .usage
            .hidden_flags
            .iter()
            .chain(primary.usage.ancestors.iter().flat_map(|a| &a.flags))
            .map(|f| nusage_model::identifier(&f.name).key)
            .collect();
        nusage_nu::UsageCheckFields {
            allow_external,
            extra_args,
            extra_flags,
        }
    } else {
        nusage_nu::UsageCheckFields::default()
    };
    let script_abs = std::path::absolute(script).unwrap_or_else(|_| script.to_path_buf());
    let (alone, commands, output_targets): (bool, Vec<Command>, Vec<Command>) =
        match resolved_commands {
            Some((primary, alone, owned)) => {
                let targets: Vec<Command> = if alone {
                    vec![primary.clone()]
                } else {
                    owned
                        .iter()
                        .filter(|c| {
                            c.execution.handler().is_some()
                                && c.execution.script() == Some(script_abs.as_path())
                        })
                        .cloned()
                        .collect()
                };
                (alone, owned, targets)
            }
            None => (false, Vec::new(), Vec::new()),
        };
    let check_closed_usage = header.is_none() && line[usage_span.clone()].contains("args: record<");
    let output_handlers: Vec<Option<String>> = output_targets
        .iter()
        .map(|cmd| cmd.execution.handler().map(str::to_owned))
        .collect();
    let static_analysis =
        nusage_nu::plan::analyze_script_static(&nusage_nu::plan::StaticScriptCheck {
            parse_source: &check_src,
            header_source: source,
            file: Some(script),
            nu_lib_dirs: &nu_lib_dirs,
            catalog: &error_catalog,
            has_synthetic_prelude: true,
            check_closed_usage,
            extra_usage: &usage_check_fields,
            output_handlers,
        });
    let mut syntax_errors = static_analysis.syntax_errors;
    let mut error_diagnostics = static_analysis.error_diagnostics;
    // Nu's language server supplies its own parse diagnostics, but only we know these fields.
    for field in syntax_errors.extract_if(.., |err| err.code == "undeclared_usage_field") {
        error_diagnostics.push(nusage_nu::plan::PlanDiagnostic {
            level: "error".into(),
            code: field.code.into(),
            message: field.message,
            line: field.line,
        });
    }
    for (cmd, (_, exits)) in output_targets.iter().zip(&static_analysis.handler_exits) {
        error_diagnostics.extend(crate::script_contract::check_static_outputs(
            cmd, None, exits,
        ));
    }
    if standalone {
        for line in syntax_errors
            .iter_mut()
            .map(|e| &mut e.line)
            .chain(error_diagnostics.iter_mut().map(|e| &mut e.line))
        {
            *line = line.saturating_sub(1).max(1);
        }
    } else if header.is_some() || modules.is_some() {
        // Line 1 is the generated one, which a failed header or module leaves incomplete: that failure is the finding.
        syntax_errors.retain(|err| err.line != 1);
    }
    Ok(Analysis {
        handlers,
        commands,
        alone,
        line,
        usage_span,
        shadows,
        calls,
        header,
        modules,
        syntax_errors,
        error_diagnostics,
    })
}

/// The line that stands in for the script's first as it is on disk, and what its calls of scripts get wrong; a header that cannot be read is the error.
pub fn line(script: &Path, facts: &SpecContext) -> Result<(String, Calls), Diagnostic> {
    let source = read(script)?;
    let analysis = analyze_with_context(script, &source, &Texts::new(), &[], None, Some(facts))?;
    match analysis.header {
        Some(err) => Err(err),
        None => Ok((analysis.line, analysis.calls)),
    }
}

/// Prepared runtime prelude output along with whether `mise_output::module` may be needed.
pub(crate) struct RuntimePrepared {
    pub definitions: String,
    pub needs_mise_output: bool,
}

/// The imports and definitions the interpreter places before the script, reusing already-read script text and a shared [`crate::mise_host::Resolver`].
pub(crate) fn runtime_with(
    script: &Path,
    source: &str,
    texts: &Texts,
    host: &mut crate::mise_host::Resolver,
) -> Result<RuntimePrepared, Diagnostic> {
    let prepared = prepare_with_host(
        script,
        source,
        texts,
        None,
        host,
        None,
        None,
        None,
        calls::Purpose::Run,
    )?;
    Ok(RuntimePrepared {
        needs_mise_output: prepared.needs_mise_output,
        definitions: prepared.print(),
    })
}

pub fn definitions(script: &Path, facts: Option<&SpecContext>) -> Result<String, Diagnostic> {
    let source = read(script)?;
    definitions_of(script, &source, facts)
}

fn definitions_of(
    script: &Path,
    source: &str,
    facts: Option<&SpecContext>,
) -> Result<String, Diagnostic> {
    let prepared = prepare(script, source, &Texts::new(), facts, None, None, None)?;
    if facts.is_some()
        && let Some(finding) = prepared.calls.findings.first()
    {
        return Err(Diagnostic::new(script, &finding.message));
    }
    Ok(prepared.print())
}

fn read(script: &Path) -> Result<String, Diagnostic> {
    std::fs::read_to_string(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot read: {err}")))
}

/// The command the script is in its tree, whether it is the only command the script runs, and all commands backed by this script file.
fn command_of(
    script: &Path,
    texts: &Texts,
    spec_context: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    views: &mut Vec<nusage_model::HandlerView>,
) -> Result<(Command, bool, Vec<Command>), Diagnostic> {
    let (root, path) = if texts
        .get(script)
        .is_some_and(|source| calls::is_standalone(script, source, texts))
    {
        (script.to_path_buf(), nusage_model::CommandPath::root())
    } else {
        calls::place_in_tree_in(script, texts)?
    };
    let tree = crate::declared_with_host(&root, &path, texts, spec_context, host, views)?;
    let commands = tree.commands;
    let command = commands
        .iter()
        .find(|command| command.path == path)
        .cloned()
        .ok_or_else(|| {
            Diagnostic::new(
                script,
                format!("the tree at {} has no command `{path}`", root.display()),
            )
        })?;
    let runs = |other: &Command| other.execution == command.execution;
    let alone = !matches!(command.execution, nusage_model::Execution::Group)
        && commands.iter().filter(|other| runs(other)).count() == 1;
    let script_abs = std::path::absolute(script).unwrap_or_else(|_| script.to_path_buf());
    let script_path = command
        .execution
        .script()
        .map(Path::to_path_buf)
        .unwrap_or(script_abs);
    let owned = commands
        .into_iter()
        .filter(|other| {
            other.execution.script() == Some(script_path.as_path())
                || views.iter().any(|view| view.command == other.path)
        })
        .collect();
    Ok((command, alone, owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyze_does_not_privately_discover_unactivated_mise_conf_d() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-prelude-no-private-mise-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".config/mise/conf.d/ghost")).unwrap();
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("mise.toml"), "").unwrap();
        let ghost_spec = dir.join(".config/mise/conf.d/ghost/ghost.usage.kdl");
        std::fs::write(
            &ghost_spec,
            "name \"ghost\"\nbin \"ghost\"\ncmd \"run\" {\n    nusage-error \"GhostFail\" code=2 channel=\"none\"\n}\n",
        )
        .unwrap();
        let script = dir.join("scripts/caller.nu");
        let source = "#!/usr/bin/env nus\nghost run\n";
        std::fs::write(&script, source).unwrap();

        let analysis = analyze(&script, source, &Texts::new()).unwrap();
        assert!(
            analysis.error_diagnostics.is_empty(),
            "prelude::analyze (used by LSP) must not privately scan .config/mise/conf.d: {:?}",
            analysis.error_diagnostics
        );

        let with_spec = analyze_with_context(
            &script,
            source,
            &Texts::new(),
            &[ghost_spec],
            Some(&[]),
            None,
        )
        .unwrap();
        assert!(
            with_spec
                .error_diagnostics
                .iter()
                .any(|d| d.message.contains("GhostFail")),
            "explicitly supplied spec must produce GhostFail diagnostic: {:?}",
            with_spec.error_diagnostics
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn analyze_reports_static_output_mismatch_and_sibling_script_error_exhaustiveness() {
        let dir =
            std::env::temp_dir().join(format!("nusage-prelude-contracts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mismatch = dir.join("mismatch.nu");
        let mismatch_src = "#!/usr/bin/env nus\n#USAGE output (\"record<n: int>\")\"nuon\" default=#true\n{n: \"bad\"}\n";
        std::fs::write(&mismatch, mismatch_src).unwrap();
        let m_analysis = analyze(&mismatch, mismatch_src, &Texts::new()).unwrap();
        assert!(
            m_analysis
                .error_diagnostics
                .iter()
                .any(|d| d.code == "output_type_mismatch"),
            "LSP prelude analysis must diagnose output_type_mismatch: {:?}",
            m_analysis.error_diagnostics
        );

        let callee = dir.join("callee.nu");
        let callee_src = "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\n#NUSAGE nusage-error \"NoVertexShards\"\n{_tag: \"Ok\", value: 1}\n";
        std::fs::write(&callee, callee_src).unwrap();

        let caller = dir.join("caller.nu");
        let bad_caller =
            "#!/usr/bin/env nus\nmatch (./callee.nu) {\n  {_tag: \"Ok\", value: $v} => $v\n}\n";
        std::fs::write(&caller, bad_caller).unwrap();
        let c_analysis = analyze(&caller, bad_caller, &Texts::new()).unwrap();
        assert!(
            c_analysis
                .error_diagnostics
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"
                    && d.message.contains("NoVertexShards")),
            "LSP prelude analysis must catch sibling ./callee.nu incomplete match: {:?}",
            c_analysis.error_diagnostics
        );

        // Also works for unsaved editor buffers via `texts` without touching disk!
        let mut unsaved = Texts::new();
        unsaved.insert(
            callee.clone(),
            "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\n#NUSAGE nusage-error \"UnsavedVariant\"\n{_tag: \"Ok\", value: 1}\n".into(),
        );
        let u_analysis = analyze(&caller, bad_caller, &unsaved).unwrap();
        assert!(
            u_analysis
                .error_diagnostics
                .iter()
                .any(|d| d.code == "non_exhaustive_result_match"
                    && d.message.contains("UnsavedVariant")),
            "LSP prelude analysis must respect unsaved sibling buffers: {:?}",
            u_analysis.error_diagnostics
        );

        // Deleting the last `#NUSAGE nusage-error` in an unsaved sibling buffer must NOT fall back to stale on-disk tags!
        let mut cleared = Texts::new();
        cleared.insert(
            callee.clone(),
            "#!/usr/bin/env nus\n#USAGE output (int)\"nuon\" default=#true\n1\n".into(),
        );
        let plain_caller = "#!/usr/bin/env nus\n./callee.nu\n";
        let cleared_analysis = analyze(&caller, plain_caller, &cleared).unwrap();
        assert!(
            cleared_analysis.error_diagnostics.is_empty(),
            "unsaved sibling with removed nusage-error must not resurrect on-disk tags: {:?}",
            cleared_analysis.error_diagnostics
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
