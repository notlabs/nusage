//! Preview the arguments of a generated binary or service command.
//! A wrapper has no script handler, so its report never fabricates a `$usage` record.

use super::Trace;
use crate::{Diagnostic, SpecContext};
use nusage_model::CommandTree;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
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

/// Resolve the same declarations for the generated signature and the editable CLI.
pub(crate) fn model_declarations(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    if !facts.mount_outputs.is_empty() {
        assembled.apply_supplied(facts, None)?;
    }
    Ok(assembled)
}

/// Use Usage's command descent, including aliases and globals before a subcommand.
/// A pre-existing selector belongs to the caller, even through a short spelling.
fn selector(tree: &CommandTree, out: &ParseOutput) -> Option<(usize, Vec<String>)> {
    let path = crate::route::command_path(out);
    let cmd = tree.commands.iter().find(|c| c.path == path)?;
    let args = cmd.wrapper_selector(out)?;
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
    wrapper_with_mode(source, overlays, mapping, args, facts, false)
}

/// Evaluate a binary wrapper with Usage's live parser enabled so strict `choices run=` providers are executed before spawning the wrapped binary.
pub(crate) fn wrapper_live(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    args: &[String],
    facts: &SpecContext,
) -> Result<Value, Diagnostic> {
    wrapper_with_mode(source, overlays, mapping, args, facts, true)
}

fn wrapper_with_mode(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    args: &[String],
    facts: &SpecContext,
    live: bool,
) -> Result<Value, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    if live {
        crate::route::prepare_choices(&mut assembled, true);
    }
    let mut argv = vec![assembled.spec.bin.clone()];
    argv.extend_from_slice(args);
    let original = argv.clone();
    let read = |spec: &usage::Spec, words: &[String]| {
        Trace::read_with_mode(
            words,
            || {
                if live {
                    let parser = usage::parse::Parser::new(spec);
                    if facts.mount_outputs.is_empty() {
                        parser
                    } else {
                        parser.with_mount_outputs(facts.mount_outputs.clone().into_iter().collect())
                    }
                } else {
                    facts.offline_parser(spec)
                }
            },
            |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
            live,
        )
    };
    let mut trace = read(&assembled.spec, &argv);
    if let Ok(out) = &trace.result {
        assembled.apply_route(&out.cmds)?;
    }
    let tree = nusage_model::task_model(&assembled, facts)?;
    let mut injected = 0..0;
    if let Some(out) = trace.complete()
        && let Some((at, words)) = selector(&tree, out)
    {
        // Let Usage decide whether this proposal conflicts with or overrides
        // caller inputs. A declined proposal leaves the original trace intact.
        let mut proposed = argv.clone();
        let range = at..at + words.len();
        proposed.splice(at..at, words);
        let candidate = read(&assembled.spec, &proposed);
        if let Some(next) = candidate.complete()
            && crate::route::command_path(next) == crate::route::command_path(out)
            && out.flags.keys().all(|flag| next.flags.contains_key(flag))
        {
            injected = range;
            argv = proposed;
            trace = candidate;
        }
    }
    let mut report = trace.document(
        &argv,
        1,
        None,
        Vec::new(),
        Some(&tree),
        Some(&assembled.headers),
    );
    report["mode"] = json!("wrapper");
    report["original_argv"] = json!(original);
    report["injected"] = json!(injected.clone().collect::<Vec<_>>());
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
