//! The script analysis as data, without generated source or execution.
use std::path::{Path, PathBuf};

use nusage_spec::{Diagnostic, Texts};
use serde_json::{Value, json};

/// The version of the document `nus inspect` prints, `schema_version` in `inspection.schema.json`: raised whenever a reader of the last one could misread the next.
pub const INSPECTION_SCHEMA_VERSION: u32 = 3;

/// Inspect the calls, handlers, and static diagnostics known to the same analysis the interpreter and language server use.
///
/// Paths are absolute, as they are in the analysis; spans are zero-based, end-exclusive UTF-8 byte offsets in the caller.
/// Calls list resolved command shadows, not every call occurrence or a complete dependency graph.
/// Header, package, call, syntax, type and typed-error findings are data, even when incomplete; failure to read the script or a missing nusage shebang is an error.
/// The wire shape is documented by `crates/nusage/schemas/inspection.schema.json`.
pub fn inspect(script: &Path) -> Result<Value, Diagnostic> {
    with_context(script, &crate::SpecContext::default(), &[])
}

pub(crate) fn with_context(
    script: &Path,
    context: &crate::SpecContext,
    specs: &[PathBuf],
) -> Result<Value, Diagnostic> {
    with_context_in(script, context, specs, None)
}

pub(crate) fn with_context_in(
    script: &Path,
    context: &crate::SpecContext,
    specs: &[PathBuf],
    caller_env: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<Value, Diagnostic> {
    let script =
        std::path::absolute(script).map_err(|err| Diagnostic::new(script, err.to_string()))?;
    let source = std::fs::read_to_string(&script)
        .map_err(|err| Diagnostic::new(&script, format!("cannot read: {err}")))?;
    let analysis = crate::prelude::analyze_with_context_in_env(
        &script,
        &source,
        &Texts::new(),
        specs,
        None,
        Some(context),
        caller_env,
    )?;
    let calls: Vec<_> = analysis
        .calls
        .shadows
        .iter()
        .map(|shadow| {
            json!({
                "name": shadow.name,
                "target": shadow.target,
                "command": shadow.command,
            })
        })
        .collect();
    let findings: Vec<_> = analysis
        .calls
        .findings
        .iter()
        .map(|finding| {
            json!({
                "span": {"start": finding.span.start, "end": finding.span.end},
                "message": finding.message,
            })
        })
        .collect();
    let header = analysis.header.map(|finding| {
        json!({
            "path": finding.path,
            "line": finding.line,
            "message": finding.message,
        })
    });
    let syntax_errors: Vec<_> = analysis
        .syntax_errors
        .iter()
        .map(|err| {
            json!({
                "code": err.code,
                "message": err.message,
                "line": err.line,
            })
        })
        .collect();
    let error_diagnostics: Vec<_> = analysis
        .error_diagnostics
        .iter()
        .map(|diag| {
            json!({
                "level": diag.level,
                "code": diag.code,
                "message": diag.message,
                "line": diag.line,
            })
        })
        .collect();
    let handlers: Vec<_> = analysis
        .handlers
        .iter()
        .map(|view| {
            let declaration = view.declaration.as_ref().map(|decl| {
                json!({
                    "file": decl.file,
                    "span": {"start": decl.name.start, "end": decl.name.end},
                })
            });
            json!({
                "command": view.command,
                "file": view.handler.file,
                "definition": view.handler.definition,
                "line": view.handler.line_at(view.handler.definition_span.start),
                "span": {
                    "start": view.handler.definition_span.start,
                    "end": view.handler.definition_span.end,
                },
                "usage_type": view.ty.to_string(),
                "declaration": declaration,
            })
        })
        .collect();
    Ok(json!({
        "schema_version": INSPECTION_SCHEMA_VERSION,
        "script": script,
        "calls": calls,
        "findings": findings,
        "header": header,
        "module_error": analysis.modules,
        "syntax_errors": syntax_errors,
        "error_diagnostics": error_diagnostics,
        "handlers": handlers,
    }))
}
