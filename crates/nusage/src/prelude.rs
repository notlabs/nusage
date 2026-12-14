//! What a script has before its first line.
//! Where it runs, the interpreter defines the shadows of the scripts it calls ([`crate::calls`]) and binds `$usage`; where Nushell checks it, as an editor does, one line stands in for the script's first, the shebang, saying the same: `$usage` with its type, and the shadows as the interpreter defines them.
//! Replacing a line with a line keeps every other line where it was.

use std::ops::Range;
use std::path::{Path, PathBuf};

use nusage_model::{Command, Param, ParamKind};
use nusage_nu::{Def, Item, Module};
use nusage_spec::{Diagnostic, Texts};

use crate::calls::{self, Calls, Paths};
use crate::modules;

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
    let header = match command_of(script, &texts) {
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
    let mut shadows = Vec::new();
    // Made for each check, never kept, so it can name the script where it is.
    for (shadow, def) in calls.shadows.iter().zip(&defs) {
        line.push_str("; ");
        let start = line.len();
        line.push_str(&nusage_nu::print_line(def));
        shadows.push((start..line.len(), shadow.target.clone()));
    }
    let mut error_catalog = nusage_nu::plan::EffectCatalog::default();
    let mut nu_lib_dirs = Vec::new();
    if let Some(ws) = nusage_spec::mise::MiseWorkspace::discover(script) {
        for spec_path in &ws.usage_specs {
            error_catalog.load_spec_file(spec_path);
        }
        nu_lib_dirs.extend(ws.nu_lib_dirs);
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
fn command_of(script: &Path, texts: &Texts) -> Result<(Command, bool), Diagnostic> {
    let (root, path) = calls::place_in_tree(script)?;
    let assembled = nusage_spec::assemble_in(&root, texts)?;
    let commands = nusage_model::model(&assembled)?.commands;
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
