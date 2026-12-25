//! Typed Nushell commands from usage-annotated scripts, and typed wrappers from usage specs of binaries.
//!
//! [`generate`] is the whole pipeline: assemble the source into one spec, derive the command model, write the module for the target the source implies: the shim for scripts, the binary target for a spec file, the HTTP target for a spec file with the mapping of a service beside it.
//! Each stage prints: [`spec`] the assembled spec, [`model`] the command model, [`generate`] the module.
//! The CLI, [`cli`], is a thin shell around the library.

mod activate;
mod binary;
mod binding;
mod body_fields;
mod calls;
pub mod cli;
pub mod cli_clients;
mod client_common;
pub mod commands;
mod common;
mod conform;
mod explain;
pub mod extract;
mod granted;
mod http;
mod inspect;
mod interpret;
mod lsp;
mod mise_host;
mod mise_output;
mod modules;
mod nu;
mod observe;
mod packages;
mod plan;
pub mod plugin_cmd;
mod prelude;
mod protocol;
mod route;
mod script_contract;
mod shim;
mod switch_overlay;
mod task;
mod task_surface;
mod trace;
mod validate;

use std::path::{Path, PathBuf};

pub use explain::{
    DiagnosticProvider, Draft, EXPLAIN_REPORT_SCHEMA_VERSION, ExplainAlternative, ExplainAutomatic,
    ExplainClauseOrigins, ExplainDependency, ExplainDiagnostic, ExplainEffect, ExplainInput,
    ExplainOccurrence, ExplainOrigin, ExplainOrigins, ExplainReport, ExplainResult, ExplainToken,
    ExplainTokenRole, FieldResolution, Occurrence, SavedDraft, TaskIdentity, WireBody, WirePreview,
};
pub use inspect::{INSPECTION_SCHEMA_VERSION, inspect};
pub use interpret::{Parsed, interpret, interpret_inline, parse, parse_with_context, route};
pub use nusage_model::MODEL_REPORT_SCHEMA_VERSION;
pub use nusage_nu::plan::{
    AnalysisKind, EffectStatus, MiseContext, MiseContextKind, MiseTaskContext, MiseTool,
    PLAN_REPORT_SCHEMA_VERSION, PipelineInput,
};
pub use nusage_spec::{SpecContext, SuppliedTaskType, SuppliedTemplate};
pub use observe::OBSERVE_EVENT_SCHEMA_VERSION;
pub use plan::{PlanOptions, parse_context_json, plan};
#[cfg(unix)]
pub use trace::{WITNESS, witness};
pub use validate::validate;

pub use nusage_spec::Diagnostic;
use nusage_spec::Source;

/// Generate the module for a script, a tree of scripts, or a `.kdl` spec file.
///
/// Scripts get the shim target: a `def` per command that hands the script `$usage` and `run`s it.
/// A spec file gets the binary target: a `def` per command of the binary it describes that runs the binary with the argv its parameters say and decodes the output the call selected, with Nushell's reader for its media type or framing, or the pipeline its `nusage-decode` node states; written as `<bin>.nu`, `use <bin>.nu *` names the commands as the binary does.
/// `out` is where the module will be written; `run` paths inside a shim are relative to that file's directory, or to the current directory with `None`.
/// The result has been parsed by Nushell: what Nushell rejects is a diagnostic here, not at `use`.
pub fn generate(source: &Path, out: Option<&Path>) -> Result<String, Diagnostic> {
    generate_with(source, out, &[], None)
}

/// [`generate`], with overlays merged onto a spec file first, see [`nusage_spec::assemble_with`], and with the HTTP mapping of a spec that describes a service, see [`nusage_spec::assemble_http`]: then the module gets the HTTP target, a `def` per command that sends the request the mapping says and decodes the response as a binary's output is decoded, its body the input when the call sends one.
pub fn generate_with(
    source: &Path,
    out: Option<&Path>,
    overlays: &[PathBuf],
    http: Option<&Path>,
) -> Result<String, Diagnostic> {
    // A caller asking for a string has nowhere to put a second file.
    Ok(render(source, out, overlays, http, None)?.module)
}

/// A binary that delegates completion to Usage travels with its assembled spec.
struct Generated {
    module: String,
    completions: Option<(PathBuf, String)>,
}

fn render(
    source: &Path,
    out: Option<&Path>,
    overlays: &[PathBuf],
    http: Option<&Path>,
    sidecar: Option<PathBuf>,
) -> Result<Generated, Diagnostic> {
    let (assembled, tree) = assemble_and_model(source, overlays, http)?;
    let mut completions = None;
    let base = match out {
        Some(out) => out.parent().map(Path::to_path_buf).unwrap_or_default(),
        None => std::env::current_dir().map_err(|err| Diagnostic::new(source, err.to_string()))?,
    };
    let completion_spec = if matches!(assembled.source, Source::Binary) && binary::needs_spec(&tree)
    {
        let kdl = binary::completion_kdl(&assembled.spec);
        if let Some(path) = sidecar {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Diagnostic::new(&path, "expected a UTF-8 completion filename"))?
                .to_owned();
            completions = Some((path, kdl));
            Some(binary::CompletionSpec::File(name))
        } else {
            Some(binary::CompletionSpec::Inline(kdl))
        }
    } else {
        None
    };
    let module = match &assembled.source {
        Source::Scripts { .. } => shim::module(&tree, &base),
        Source::Binary if tree.service.is_some() => http::module(&tree, completion_spec),
        Source::Binary if tree.protocol.is_some() => {
            protocol::module(&tree, completion_spec, &base)
        }
        Source::Binary => binary::module(&tree, &assembled.spec, completion_spec),
    }
    .map_err(|err| Diagnostic::new(source, err.to_string()))?;
    let text = nusage_nu::print(&module);
    let name = out
        .and_then(|out| out.file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or("nus");
    let dir = out.and_then(Path::parent);
    nusage_nu::check_module(name, &text, dir)
        .map_err(|err| Diagnostic::new(source, err.to_string()))?;
    // What was written is held to usage's reading of the spec, not to the model's.
    let findings = conform::conform(&assembled, name, &text, dir)
        .map_err(|err| Diagnostic::new(source, err.to_string()))?;
    if !findings.is_empty() {
        return Err(Diagnostic::new(
            source,
            format!(
                "the generated module does not carry what the spec shows:\n  {}",
                findings.join("\n  ")
            ),
        ));
    }
    Ok(Generated {
        module: text,
        completions,
    })
}

/// Check a module written for the source, with overlays, against the spec as usage reads it. [`generate`] checks what it writes the same way.
pub fn check(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
    module: &Path,
) -> Result<(), Diagnostic> {
    check_with_context(source, overlays, http, module, None)
}

fn check_with_context(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
    module: &Path,
    context: Option<&SpecContext>,
) -> Result<(), Diagnostic> {
    let assembled = declarations(source, overlays, http, context)?;
    if let Some(need) = assembled.unresolved.first() {
        return Err(need.diagnostic());
    }
    let text = std::fs::read_to_string(module)
        .map_err(|err| Diagnostic::new(module, format!("cannot read: {err}")))?;
    let name = module
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("nus");
    let findings = conform::conform(&assembled, name, &text, module.parent())
        .map_err(|err| Diagnostic::new(module, err.to_string()))?;
    if findings.is_empty() {
        Ok(())
    } else {
        Err(Diagnostic::new(
            module,
            format!(
                "does not carry what the spec shows:\n  {}",
                findings.join("\n  ")
            ),
        ))
    }
}

/// Statically check a Nushell script for typed-error (`nusage-error`) match exhaustiveness, unhandled `Result` values, and undeclared escaping errors (plus header/call diagnostics for `#!/usr/bin/env nus` scripts).
///
/// Only uses explicitly supplied `--spec` files and active process `NU_LIB_DIRS`; never privately discovers unactivated `.config/mise/conf.d` files.
pub fn check_script(script: &Path, specs: &[PathBuf]) -> Result<(), Diagnostic> {
    check_script_with_context(script, specs, None, None)
}

/// [`check_script`], with explicit `NU_LIB_DIRS` and/or [`SpecContext`] facts (suppressing ambient env/Mise resolution when provided).
pub fn check_script_with_context(
    script: &Path,
    specs: &[PathBuf],
    explicit_nu_lib_dirs: Option<&[PathBuf]>,
    spec_context: Option<&nusage_spec::SpecContext>,
) -> Result<(), Diagnostic> {
    let abs = std::path::absolute(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot resolve path: {err}")))?;

    let mut nu_lib_dirs: Vec<PathBuf> = Vec::new();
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

    let targets = if abs.is_dir() {
        let root_mod = abs.join("mod.nu");
        if !root_mod.is_file() {
            vec![root_mod]
        } else {
            let mut scripts = Vec::new();
            collect_tree_scripts(&abs, &mut scripts)?;
            scripts
        }
    } else {
        vec![abs.clone()]
    };

    let mut host = mise_host::Resolver::default();
    let mut failures: Vec<Diagnostic> = Vec::new();
    for target in &targets {
        if let Err(diag) = check_script_file(target, specs, &nu_lib_dirs, spec_context, &mut host) {
            failures.push(diag);
        }
    }

    // Supplied facts stand for the host, so Mise isn't asked.
    if spec_context.is_none() {
        failures.extend(granted::check_with_host(&abs, &mut host));
    }

    match failures.len() {
        0 => Ok(()),
        1 => Err(failures.into_iter().next().unwrap()),
        _ => {
            let mut msg = String::from("script check failed:");
            for diag in failures {
                msg.push_str("\n  ");
                msg.push_str(&diag.to_string().replace('\n', "\n  "));
            }
            Err(Diagnostic::new(&abs, msg))
        }
    }
}

fn collect_tree_scripts(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), Diagnostic> {
    out.push(dir.join("mod.nu"));
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|err| Diagnostic::new(dir, format!("cannot list: {err}")))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for entry in entries {
        if entry.is_file() {
            let is_nu = entry.extension().and_then(|e| e.to_str()) == Some("nu");
            let is_mod = entry.file_name().and_then(|n| n.to_str()) == Some("mod.nu");
            if is_nu && !is_mod {
                out.push(entry);
            }
        } else if entry.is_dir() && calls::is_command_tree(&entry) {
            collect_tree_scripts(&entry, out)?;
        }
    }
    Ok(())
}

fn check_script_file(
    abs: &Path,
    specs: &[PathBuf],
    nu_lib_dirs: &[PathBuf],
    spec_context: Option<&nusage_spec::SpecContext>,
    host: &mut mise_host::Resolver,
) -> Result<(), Diagnostic> {
    let source = std::fs::read_to_string(abs)
        .map_err(|err| Diagnostic::new(abs, format!("cannot read: {err}")))?;

    let mut findings: Vec<String> = Vec::new();
    // A shebang chooses the interpreter. Without one, follow `nus nu`'s standalone routing.
    let standalone = calls::is_standalone(abs, &source, &nusage_spec::Texts::new());
    let error_diags = if calls::names_nusage(&source)
        || (standalone && interpret::asks_for_nusage(abs, &source))
    {
        let analysis = prelude::analyze_with_host(
            abs,
            &source,
            &nusage_spec::Texts::new(),
            specs,
            Some(nu_lib_dirs),
            spec_context,
            host,
        )?;
        let header_failed = analysis.header.is_some();
        let modules_failed = analysis.modules.is_some();
        if let Some(header) = analysis.header {
            findings.push(format!("header: {header}"));
        }
        if let Some(why) = analysis.modules {
            findings.push(format!("modules: {why}"));
        }
        for call_finding in analysis.calls.findings {
            let line = source[..call_finding.span.start.min(source.len())]
                .matches('\n')
                .count()
                + 1;
            findings.push(format!("line {line}: {}", call_finding.message));
        }
        for syntax_err in analysis.syntax_errors {
            if !standalone && syntax_err.line == 1 && (header_failed || modules_failed) {
                continue;
            }
            findings.push(format!(
                "line {} [{}]: {}",
                syntax_err.line, syntax_err.code, syntax_err.message
            ));
        }
        analysis.error_diagnostics
    } else {
        if calls::has_script_parent(abs) {
            let (root, path) = calls::place_in_tree(abs)?;
            declared_with_host(
                &root,
                &path,
                &nusage_spec::Texts::new(),
                spec_context,
                host,
                &mut Vec::new(),
            )?;
        }
        let no_extra = nusage_nu::UsageCheckFields::default();
        let mut catalog = nusage_nu::plan::EffectCatalog::with_defaults();
        for spec_path in specs {
            catalog.load_spec_file(spec_path)?;
        }
        let static_analysis =
            nusage_nu::plan::analyze_script_static(&nusage_nu::plan::StaticScriptCheck {
                parse_source: &source,
                header_source: &source,
                file: Some(abs),
                nu_lib_dirs,
                catalog: &catalog,
                has_synthetic_prelude: false,
                check_closed_usage: false,
                extra_usage: &no_extra,
                output_handlers: Vec::new(),
            });
        for syntax_err in static_analysis.syntax_errors {
            findings.push(format!(
                "line {} [{}]: {}",
                syntax_err.line, syntax_err.code, syntax_err.message
            ));
        }
        static_analysis.error_diagnostics
    };
    for diag in error_diags {
        if diag.level == "error" {
            findings.push(format!(
                "line {} [{}]: {}",
                diag.line, diag.code, diag.message
            ));
        } else if diag.level == "warn" {
            eprintln!(
                "warning: {}: line {} [{}]: {}",
                abs.display(),
                diag.line,
                diag.code,
                diag.message
            );
        }
    }

    if findings.is_empty() {
        Ok(())
    } else {
        Err(Diagnostic::new(
            abs,
            format!("script check failed:\n  {}", findings.join("\n  ")),
        ))
    }
}

/// The source assembled, with overlays and any protocol mapping (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.mcp.kdl`, or `.grpc.kdl`).
fn assemble(
    source: &Path,
    overlays: &[PathBuf],
    protocol: Option<&Path>,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    match protocol {
        Some(path) => nusage_spec::assemble_protocol(source, overlays, path),
        None if overlays.is_empty()
            && source.extension().and_then(|e| e.to_str()) != Some("kdl") =>
        {
            mise_host::assemble_script(source, &nusage_spec::Texts::new(), None)
        }
        None => nusage_spec::assemble_with(source, overlays),
    }
}

fn declarations(
    source: &Path,
    overlays: &[PathBuf],
    protocol: Option<&Path>,
    context: Option<&SpecContext>,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    if protocol.is_none()
        && overlays.is_empty()
        && source.extension().and_then(|e| e.to_str()) != Some("kdl")
    {
        let mut host = mise_host::Resolver::default();
        let (assembled, _, host_err) = declare_with_mise(
            source,
            &nusage_model::CommandPath::root(),
            &nusage_spec::Texts::new(),
            context,
            &mut host,
        )?;
        if let Some(err) = host_err {
            return Err(err);
        }
        return Ok(assembled);
    }
    assemble(source, overlays, protocol)
}

/// Read declarations for `root`, resolving missing Mise templates and task types when no explicit context was supplied.
pub(crate) fn declare_with_mise(
    root: &Path,
    requested: &nusage_model::CommandPath,
    texts: &nusage_spec::Texts,
    explicit: Option<&SpecContext>,
    host: &mut mise_host::Resolver,
) -> Result<(nusage_spec::Assembled, SpecContext, Option<Diagnostic>), Diagnostic> {
    let mut facts = explicit.cloned().unwrap_or_default();
    loop {
        let assembled = if texts
            .get(root)
            .is_some_and(|source| calls::is_standalone(root, source, texts))
        {
            nusage_spec::declare_script(root, texts, &facts)?
        } else {
            nusage_spec::declare_in(root, texts, &facts)?
        };
        if explicit.is_none() {
            let needs: Vec<_> = assembled
                .unresolved
                .iter()
                .filter(|need| {
                    need.kind != nusage_spec::DependencyKind::Mount
                        && (requested.words().starts_with(need.command.words())
                            || need.command.words().starts_with(requested.words()))
                })
                .collect();
            if !needs.is_empty() {
                let before = (facts.templates.len(), facts.task_types.len());
                match host.supply(root, &mut facts, &needs) {
                    Ok(()) => {
                        if (facts.templates.len(), facts.task_types.len()) != before {
                            continue;
                        }
                    }
                    Err(err) => return Ok((assembled, facts, Some(err))),
                }
            }
        }
        return Ok((assembled, facts, None));
    }
}

/// Check local declarations even when provider facts are missing.
/// A file inside a tree needs its own subtree and inherited declarations.
fn declared(
    root: &Path,
    requested: &nusage_model::CommandPath,
    texts: &nusage_spec::Texts,
    facts: Option<&SpecContext>,
    views: &mut Vec<nusage_model::HandlerView>,
) -> Result<nusage_model::CommandTree, Diagnostic> {
    let mut host = mise_host::Resolver::default();
    declared_with_host(root, requested, texts, facts, &mut host, views)
}

fn declared_with_host(
    root: &Path,
    requested: &nusage_model::CommandPath,
    texts: &nusage_spec::Texts,
    facts: Option<&SpecContext>,
    host: &mut mise_host::Resolver,
    views: &mut Vec<nusage_model::HandlerView>,
) -> Result<nusage_model::CommandTree, Diagnostic> {
    let (assembled, facts, host_err) = declare_with_mise(root, requested, texts, facts, host)?;
    let model = nusage_model::model_with_handlers(&assembled, Some(&facts), texts, views);
    let has_host_err = host_err.is_some();
    let mut errors = model
        .as_ref()
        .err()
        .cloned()
        .into_iter()
        .chain(host_err)
        .chain(
            assembled
                .unresolved
                .iter()
                .filter(|need| {
                    (!has_host_err || need.kind == nusage_spec::DependencyKind::Mount)
                        && (requested.words().starts_with(need.command.words())
                            || need.command.words().starts_with(requested.words()))
                })
                .map(nusage_spec::Dependency::diagnostic),
        );
    if let Some(mut error) = errors.next() {
        for other in errors {
            error.message.push_str(&format!("\n{other}"));
        }
        return Err(error);
    }
    model
}

fn assemble_and_model(
    source: &Path,
    overlays: &[PathBuf],
    protocol: Option<&Path>,
) -> Result<(nusage_spec::Assembled, nusage_model::CommandTree), Diagnostic> {
    if protocol.is_none()
        && overlays.is_empty()
        && source.extension().and_then(|e| e.to_str()) != Some("kdl")
    {
        return mise_host::assemble_and_model(source, &nusage_spec::Texts::new(), None);
    }
    let assembled = assemble(source, overlays, protocol)?;
    let tree = nusage_model::model(&assembled)?;
    Ok((assembled, tree))
}

/// The line that stands in for a script's first where Nushell checks it, importing the modules its calls name, binding `$usage` with its type and defining the shadows of the scripts it calls, and what those calls get wrong, each as `<script>:<line>:<column>: <what>`.
pub fn prelude(script: &Path) -> Result<(String, Vec<String>), Diagnostic> {
    prelude_with_context(script, &SpecContext::default())
}

fn prelude_with_context(
    script: &Path,
    context: &SpecContext,
) -> Result<(String, Vec<String>), Diagnostic> {
    let (line, calls) = prelude::line(script, context)?;
    let source = std::fs::read_to_string(script)
        .map_err(|err| Diagnostic::new(script, format!("cannot read: {err}")))?;
    let findings = calls
        .findings
        .iter()
        .map(|finding| {
            let before = &source[..finding.span.start];
            let line = before.matches('\n').count() + 1;
            let column = before.len() - before.rfind('\n').map_or(0, |at| at + 1) + 1;
            format!("{}:{line}:{column}: {}", script.display(), finding.message)
        })
        .collect();
    Ok((line, findings))
}

/// Serve Nushell's language server for the scripts nusage runs, on standard input and output: `nu --lsp`, with `args` after it, sees a script whose shebang names `nus` with the line [`prelude`] writes in place of its first.
/// The exit code is Nushell's.
pub fn lsp(args: &[String]) -> std::io::Result<i32> {
    lsp::serve_with_specs(args, &[])
}

/// [`lsp`], pre-loading additional `.usage.kdl` error-catalog spec files into the language server's static analysis.
pub fn lsp_with_specs(args: &[String], specs: &[PathBuf]) -> std::io::Result<i32> {
    lsp::serve_with_specs(args, specs)
}

/// Run as `nu` with nusage: a command (`-c`) or a script file with a header, `$mise` or a typed call runs as [`interpret_inline`] and [`interpret`] run it, under Nushell's own flags, `--lsp` is nusage's language server, through kakehashi when it is on PATH, and anything else is `nu` itself.
/// The exit code is what ran's.
pub fn nu(args: &[String]) -> std::io::Result<i32> {
    nu::run(args)
}

/// What the interpreter `source`s before the script: the imports of the modules its calls name, and the shadows of the scripts it calls, each running its script by its absolute path.
pub fn prelude_run(script: &Path) -> Result<String, Diagnostic> {
    prelude::definitions(script, Some(&SpecContext::default()))
}

/// The command model derived from the source, as NUON: what a target is handed, after every decision between usage's vocabulary and a Nushell signature is made and before any Nushell is written.
pub fn model(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
) -> Result<String, Diagnostic> {
    model_with_context(source, overlays, http, &SpecContext::default())
}

fn model_with_context(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
    context: &SpecContext,
) -> Result<String, Diagnostic> {
    let json = model_value_with_context(source, overlays, http, context)?;
    Ok(nusage_nu::nuon(&nu_value(json)))
}

fn model_json_with_context(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
    context: &SpecContext,
) -> Result<String, Diagnostic> {
    let json = model_value_with_context(source, overlays, http, context)?;
    serde_json::to_string_pretty(&json)
        .map_err(|err| Diagnostic::new(source, format!("the model does not serialize: {err}")))
}

fn model_value_with_context(
    source: &Path,
    overlays: &[PathBuf],
    http: Option<&Path>,
    context: &SpecContext,
) -> Result<serde_json::Value, Diagnostic> {
    let assembled = if source.extension().is_some_and(|ext| ext == "kdl") && source.is_file() {
        explain::wrapper::model_declarations(source, overlays, http, context)?
    } else {
        declarations(source, overlays, http, Some(context))?
    };
    nusage_model::model_with_context(&assembled, Some(context))?.document(source, false)
}

/// A JSON value as a Nushell one, for printing as NUON.
fn nu_value(json: serde_json::Value) -> nu_protocol::Value {
    use nu_protocol::{Span, Value};
    let span = Span::unknown();
    match json {
        serde_json::Value::Null => Value::nothing(span),
        serde_json::Value::Bool(b) => Value::bool(b, span),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::int(i, span),
            None => Value::float(n.as_f64().unwrap_or_default(), span),
        },
        serde_json::Value::String(s) => Value::string(s, span),
        serde_json::Value::Array(items) => {
            Value::list(items.into_iter().map(nu_value).collect(), span)
        }
        serde_json::Value::Object(fields) => {
            let mut record = nu_protocol::Record::new();
            for (key, value) in fields {
                record.push(key, nu_value(value));
            }
            Value::record(record, span)
        }
    }
}

/// The assembled spec as usage KDL, overlays merged, for every tool that reads usage specs.
pub fn spec(source: &Path, overlays: &[PathBuf]) -> Result<String, Diagnostic> {
    let assembled = assemble(source, overlays, None)?;
    Ok(assembled.spec.to_string())
}

/// An overlay declaring, for every command of the spec that has the switch, a framed output the switch selects, as usage KDL: what a binary with `--json` flags and no `output` declarations needs before its wrappers decode anything.
pub fn switch_overlay(
    source: &Path,
    overlays: &[PathBuf],
    switch: &str,
    framing: &str,
) -> Result<String, Diagnostic> {
    let assembled = nusage_spec::assemble_with(source, overlays)?;
    Ok(switch_overlay::switch_overlay(
        &assembled.spec,
        switch,
        framing,
    ))
}
