//! What a script has before its first line.
//! The interpreter binds `$usage` and any host-supplied `$mise` before running the script.
//! An editor sees these bindings and the called scripts' definitions ([`crate::calls`]) in place of the shebang.
//! Replacing a line with a line keeps every other line where it was.

use std::ops::Range;
use std::path::{Path, PathBuf};

use nusage_model::{Command, Param, ParamKind};
use nusage_nu::{Def, Item, Module};
use nusage_spec::{Diagnostic, SpecContext, Texts};

use crate::calls::{self, Calls, Paths};
use crate::{mise_host, modules};

/// The same dependencies for execution and checking, including each called script's imports inside its definition.
/// A package failure anywhere stops preparation.
struct Prepared {
    modules: Vec<PathBuf>,
    calls: Calls,
    definitions: Vec<Def>,
}

fn prepare(script: &Path, source: &str, texts: &Texts) -> Result<Prepared, Diagnostic> {
    let context = modules::Context::from_env().map_err(|why| Diagnostic::new(script, why))?;
    let modules = context
        .implicit(script, source)
        .map_err(|why| Diagnostic::new(script, why))?;
    let mut calls = calls::scan(script, source, texts);
    let definitions = calls::definitions(script, &mut calls, Paths::Absolute, texts, &context)?;
    Ok(Prepared {
        modules,
        calls,
        definitions,
    })
}

/// The line that stands in for a script's first, and what a checker reports with it.
#[derive(Debug, Clone)]
pub struct Analysis {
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
    let (mut line, calls, defs, modules) = match prepare(script, source, &texts) {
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
    let header = match command_of(script, &texts, spec_context) {
        Ok((command, alone)) => {
            // A script that runs commands its spec declares below its own reads a different
            // `$usage` for each, which `cmd` says: no one command's arguments are its type.
            let ty = if alone {
                usage_type(&command)
            } else {
                "record<cmd: list<string>, args: record, flags: record>".to_string()
            };
            line.push_str(&format!("let usage: {ty} = {value}"));
            None
        }
        Err(err) => {
            line.push_str(&format!("let usage = {value}"));
            Some(err)
        }
    };
    let usage_span = usage_start..line.len();
    // Checking a file needs the lexical name alone. Never embed live host data in the editor.
    line.push_str("; let mise: record = {}; let __nus_mise = $mise");
    let mut shadows = Vec::new();
    // Made for each check, never kept, so it can name the script where it is.
    for (shadow, def) in calls.shadows.iter().zip(&defs) {
        line.push_str("; ");
        let start = line.len();
        line.push_str(&nusage_nu::print_line(def));
        shadows.push((start..line.len(), shadow.target.clone()));
    }
    let mut error_catalog = nusage_nu::plan::EffectCatalog::default();
    for spec_path in specs {
        error_catalog.load_spec_file(spec_path);
    }
    let mut nu_lib_dirs = Vec::new();
    match explicit_nu_lib_dirs {
        Some(dirs) => nu_lib_dirs.extend(dirs.iter().cloned()),
        None => {
            if let Some(raw_dirs) = std::env::var_os("NU_LIB_DIRS") {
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
    let error_diagnostics = nusage_nu::plan::check_script_errors_with_header(
        &check_src,
        source,
        Some(script),
        &nu_lib_dirs,
        &error_catalog,
    );
    Ok(Analysis {
        line,
        usage_span,
        shadows,
        calls,
        header,
        modules,
        error_diagnostics,
    })
}

/// The line that stands in for the script's first as it is on disk, and what its calls of scripts get wrong; a header that cannot be read is the error.
pub fn line(script: &Path) -> Result<(String, Calls), Diagnostic> {
    let source = read(script)?;
    let analysis = analyze(script, &source, &Texts::new())?;
    match analysis.header {
        Some(err) => Err(err),
        None => Ok((analysis.line, analysis.calls)),
    }
}

/// The imports and definitions the interpreter places before the script, with each called script's dependencies in its own definition.
/// Paths are absolute.
pub fn runtime(script: &Path) -> Result<String, Diagnostic> {
    let source = read(script)?;
    let prepared = prepare(script, &source, &Texts::new())?;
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

/// The command the script is in its tree, and whether it is the only command the script runs, or its spec declares more below it.
fn command_of(
    script: &Path,
    texts: &Texts,
    spec_context: Option<&SpecContext>,
) -> Result<(Command, bool), Diagnostic> {
    let (root, path) = calls::place_in_tree(script)?;
    let (_, tree) = mise_host::assemble_and_model(&root, texts, spec_context)?;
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
    Ok((command, alone))
}

/// The type of the `$usage` record the command's script sees: every declared name is there, an absent value `null` unless a default applies.
pub fn usage_type(command: &Command) -> String {
    let fields = |params: &[Param]| {
        params
            .iter()
            .map(|param| format!("{}: {}", param.key, param_type(param)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "record<cmd: list<string>, args: record<{}>, flags: record<{}>>",
        fields(&command.positionals),
        fields(&command.flags)
    )
}

fn param_type(param: &Param) -> String {
    let ty = param.ty.as_str();
    let or_null = || {
        if param.default.is_some() {
            ty.to_string()
        } else {
            format!("oneof<{ty}, nothing>")
        }
    };
    match param.kind {
        ParamKind::Required => ty.to_string(),
        ParamKind::Optional | ParamKind::Valued => or_null(),
        ParamKind::Rest | ParamKind::Repeated => format!("list<{ty}>"),
        ParamKind::Switch => "bool".to_string(),
        ParamKind::Count => "int".to_string(),
    }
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
}
