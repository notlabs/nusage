//! Preview the arguments of a generated binary or service command.
//! A wrapper has no script handler, so its report never fabricates a `$usage` record.

use super::Trace;
use crate::{Diagnostic, SpecContext};
use nusage_model::{CommandTree, Execution};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use usage::parse::{ParseOutput, TokenRole};

fn declarations(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    if !source.is_file() || source.extension().is_none_or(|ext| ext != "kdl") {
        return Err(Diagnostic::new(
            source,
            "a wrapper requires a KDL spec file",
        ));
    }
    crate::declarations(source, overlays, mapping, facts)
}

pub(crate) fn model(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
) -> Result<CommandTree, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    if !facts.mount_outputs.is_empty() {
        assembled.apply_supplied(facts, None)?;
    }
    nusage_model::model_with_context(&assembled, Some(facts))
}

/// Use Usage's command descent, including aliases and globals before a subcommand.
/// A pre-existing selector belongs to the caller, even through a short spelling.
fn selector<'a>(tree: &'a CommandTree, out: &ParseOutput) -> Option<(usize, &'a [String])> {
    let path = crate::route::command_path(out);
    let cmd = tree.commands.iter().find(|c| c.path == path)?;
    let args = &cmd.structured.as_ref()?.args;
    if !matches!(cmd.execution, Execution::External) || args.is_empty() {
        return None;
    }
    let supplied = cmd
        .usage
        .select
        .iter()
        .chain(cmd.usage.outputs.iter().filter_map(|o| o.select.as_ref()))
        .chain(args)
        .filter_map(|word| out.available_flags.get(word.split('=').next()?))
        .any(|selector| {
            out.tokens.iter().flat_map(|t| &t.roles).any(|role| {
                matches!(role, TokenRole::Flag { flag, .. } if Arc::ptr_eq(selector, flag))
            })
        });
    if supplied {
        return None;
    }
    // As in the generated wrapper, insert immediately after the path and before
    // any positional arguments, forwarding boundary or literal `--`.
    let after_path = out
        .tokens
        .iter()
        .rev()
        .find(|t| {
            t.roles
                .iter()
                .any(|r| matches!(r, TokenRole::Command { .. }))
        })
        .map_or(1, |t| t.index + 1);
    Some((after_path, args))
}

pub(crate) fn wrapper(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    args: &[String],
    facts: &SpecContext,
) -> Result<Value, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    let mut argv = vec![assembled.spec.bin.clone()];
    argv.extend_from_slice(args);
    let original = argv.clone();
    let read = |spec: &usage::Spec, words: &[String]| {
        let parser = || facts.offline_parser(spec);
        match Trace::read(words, parser, |run| {
            Diagnostic::new(source, format!("unresolved mount `{run}`"))
        }) {
            Ok(trace) => (trace, Vec::new()),
            // A missing mount is pending. Preserve the parser's evidence up to
            // that point without attributing the unconsumed words to the user.
            Err(missing) => (
                Trace {
                    result: parser().explain_refused(words),
                    refused: None,
                },
                vec![missing.message],
            ),
        }
    };
    let (mut trace, mut pending) = read(&assembled.spec, &argv);
    if let Ok(out) = &trace.result {
        assembled.apply_route(&out.cmds)?;
    }
    let tree = nusage_model::model_with_context(&assembled, Some(facts))?;
    let mut injected = 0..0;
    if let Ok(out) = &trace.result
        && trace.refused.is_none()
        && let Some((at, words)) = selector(&tree, out)
    {
        injected = at..at + words.len();
        argv.splice(at..at, words.iter().cloned());
        (trace, pending) = read(&assembled.spec, &argv);
    }
    let missing_mount = !pending.is_empty();
    if let Ok(out) = &trace.result {
        pending.extend(crate::route::pending_argv(out));
    }
    let mut report = trace.document(&argv, 1, None, pending, Some(&tree));
    report["mode"] = json!("wrapper");
    report["original_argv"] = json!(original);
    report["injected"] = json!(injected.clone().collect::<Vec<_>>());
    if missing_mount {
        report["fallbacks_applied"] = json!(false);
    }
    // All trace indices address effective argv. Wrapper-owned selector values
    // must not become explicit occurrences on the next draft edit.
    if !injected.is_empty()
        && let Some(fields) = report["occurrences"].as_array_mut()
    {
        fields.retain(|field| {
            field["tokens"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .all(|n| !injected.contains(&(n as usize)))
        });
    }
    Ok(report)
}
