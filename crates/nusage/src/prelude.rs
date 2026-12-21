//! What a script has before its first line.
//! The interpreter binds `$usage` and any host-supplied `$mise` before running the script.
//! An editor sees these bindings and the called scripts' definitions ([`crate::calls`]) in place of the shebang.
//! Replacing a line with a line keeps every other line where it was.

use std::ops::Range;
use std::path::{Path, PathBuf};

use nusage_model::Command;
pub use nusage_model::usage_type;
use nusage_nu::{Def, Item, Module};
use nusage_spec::{Diagnostic, SpecContext, Texts};

use crate::calls::{self, Calls, Paths};
use crate::modules;

/// The same dependencies for execution and checking, including each called script's imports inside its definition.
/// A package failure anywhere stops preparation.
struct Prepared {
    modules: Vec<PathBuf>,
    calls: Calls,
    definitions: Vec<Def>,
    needs_mise_output: bool,
}

fn prepare(
    script: &Path,
    source: &str,
    texts: &Texts,
    facts: Option<&SpecContext>,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Prepared, Diagnostic> {
    let mut host = crate::mise_host::Resolver::default();
    prepare_with_host(script, source, texts, facts, &mut host, caller_env)
}

fn prepare_with_host(
    script: &Path,
    source: &str,
    texts: &Texts,
    facts: Option<&SpecContext>,
    host: &mut crate::mise_host::Resolver,
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Prepared, Diagnostic> {
    let context = match caller_env {
        Some(env) => modules::Context::from_env_map(env),
        None => modules::Context::from_env(),
    }
    .map_err(|why| Diagnostic::new(script, why))?;
    let wants_modules = context.has_modules();
    let wants_nu_calls = source.contains(".nu");
    let parsed_calls = if wants_modules || wants_nu_calls {
        nusage_nu::script_calls(source, script)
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
        calls::scan_from_calls(script, &parsed_calls, texts, facts, host)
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
    )?;
    Ok(Prepared {
        modules,
        calls,
        definitions,
        needs_mise_output,
    })
}

/// The line that stands in for a script's first, and what a checker reports with it.
#[derive(Debug, Clone)]
pub struct Analysis {
    /// Signature and source mappings for each resolved public export.
    pub handlers: Vec<nusage_model::HandlerView>,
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
    /// Static typed-error (`nusage-error`) match exhaustiveness and propagation diagnostics.
    pub error_diagnostics: Vec<nusage_nu::plan::PlanDiagnostic>,
    /// Extra `$usage` fields valid for the resolved command (hidden flags, ancestor bindings, and `external` when `external_subcommand` is enabled).
    pub usage_check_fields: nusage_nu::UsageCheckFields,
}

/// The analysis of the script at `script` as `source` has it, with the other scripts it reads as `texts` has them: an editor's, saved or not.
/// The script must be one nusage runs: its shebang names it.
pub fn analyze(script: &Path, source: &str, texts: &Texts) -> Result<Analysis, Diagnostic> {
    analyze_with_context(script, source, texts, &[], None, None)
}

/// [`analyze`], with optional explicit error-catalog specs, `NU_LIB_DIRS`, and [`SpecContext`] facts.
/// Never privately discovers unactivated `.config/mise/conf.d` files.
pub fn analyze_with_context(
    script: &Path,
    source: &str,
    texts: &Texts,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&SpecContext>,
) -> Result<Analysis, Diagnostic> {
    analyze_with_context_in_env(
        script,
        source,
        texts,
        specs,
        explicit_nu_lib_dirs,
        spec_context,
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
    if !calls::names_nusage(source) {
        return Err(Diagnostic::new(
            script,
            "not a script nusage runs: its first line is no shebang naming nusage",
        )
        .at_line(1));
    }
    let mut texts = texts.clone();
    texts.insert(script.to_path_buf(), source.to_string());
    // What a checker needs is the type. Run as it is, the line binds the record `NUS_USAGE`
    // holds as NUON, so a harness can hold a record to the type, as the fixtures' does.
    let value = "($env.NUS_USAGE? | default \"{}\" | from nuon)";
    // The modules the script's calls get come first, as the interpreter gives them.
    let empty = SpecContext::default();
    let facts = spec_context.unwrap_or(&empty);
    let (mut line, calls, defs, modules) =
        match prepare(script, source, &texts, Some(facts), caller_env) {
            Ok(prepared) => (
                modules::uses(&prepared.modules)
                    .into_iter()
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
    let (resolved_commands, header) = match command_of(script, &texts, facts, &mut handlers) {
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
    for (shadow, def) in calls.shadows.iter().zip(&defs) {
        line.push_str("; ");
        let start = line.len();
        line.push_str(&nusage_nu::print_line(def));
        shadows.push((start..line.len(), shadow.target.clone()));
    }
    let mut error_catalog = nusage_nu::plan::EffectCatalog::with_defaults();
    for spec_path in specs {
        error_catalog.load_spec_file(spec_path);
    }
    for shadow in &calls.shadows {
        let words: Vec<&str> = shadow.name.split_whitespace().collect();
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
    let check_src = match source.split_once('\n') {
        Some((_, rest)) => format!("{line}\n{rest}"),
        None => line.clone(),
    };
    let mut error_diagnostics = nusage_nu::plan::check_script_errors_with_header(
        &check_src,
        source,
        Some(script),
        &nu_lib_dirs,
        &error_catalog,
    );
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
    if let Some((primary, alone, owned)) = resolved_commands {
        let targets: Vec<Command> = if alone {
            vec![primary]
        } else {
            owned
                .into_iter()
                .filter(|c| c.execution.handler().is_some())
                .collect()
        };
        for cmd in &targets {
            let exits = nusage_nu::plan::collect_exit_returns(
                &check_src,
                source,
                Some(script),
                cmd.execution.handler(),
                &nu_lib_dirs,
            );
            error_diagnostics.extend(crate::script_contract::check_static_outputs(
                cmd, None, &exits,
            ));
        }
    }
    Ok(Analysis {
        handlers,
        line,
        usage_span,
        shadows,
        calls,
        header,
        modules,
        error_diagnostics,
        usage_check_fields,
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
    let prepared = prepare_with_host(script, source, texts, None, host, None)?;
    let definitions = if prepared.modules.is_empty() && prepared.definitions.is_empty() {
        String::new()
    } else {
        nusage_nu::print(&Module {
            preamble: modules::statements(&prepared.modules),
            items: prepared.definitions.into_iter().map(Item::Def).collect(),
        })
    };
    Ok(RuntimePrepared {
        definitions,
        needs_mise_output: prepared.needs_mise_output,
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
    let prepared = prepare(script, source, &Texts::new(), facts, None)?;
    if facts.is_some()
        && let Some(finding) = prepared.calls.findings.first()
    {
        return Err(Diagnostic::new(script, &finding.message));
    }
    if prepared.modules.is_empty() && prepared.definitions.is_empty() {
        return Ok(String::new());
    }
    Ok(nusage_nu::print(&Module {
        preamble: modules::statements(&prepared.modules),
        items: prepared.definitions.into_iter().map(Item::Def).collect(),
    }))
}

fn read(script: &Path) -> Result<String, Diagnostic> {
    std::fs::read_to_string(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot read: {err}")))
}

/// The command the script is in its tree, whether it is the only command the script runs, and all commands backed by this script file.
fn command_of(
    script: &Path,
    texts: &Texts,
    spec_context: &SpecContext,
    views: &mut Vec<nusage_model::HandlerView>,
) -> Result<(Command, bool, Vec<Command>), Diagnostic> {
    let (root, path) = calls::place_in_tree(script)?;
    let tree = crate::declared(&root, &path, texts, spec_context, views)?;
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
    let alone = commands.iter().filter(|other| runs(other)).count() == 1;
    let script_path = command.execution.script().map(Path::to_path_buf);
    let owned = commands
        .into_iter()
        .filter(|other| other.execution.script() == script_path.as_deref())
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
