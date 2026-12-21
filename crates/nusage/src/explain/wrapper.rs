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

/// Evaluate a binary wrapper with Usage's live parser enabled so live mounts and strict `choices run=` providers are executed before spawning the wrapped binary.
///
/// Draft-only `usage_env` and `mount_outputs` are always stripped so synthetic offline facts can never reach live execution.
pub(crate) fn wrapper_live(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    args: &[String],
    facts: &SpecContext,
) -> Result<Value, Diagnostic> {
    let mut live_facts = facts.clone();
    live_facts.usage_env = None;
    live_facts.mount_outputs.clear();
    wrapper_with_mode(source, overlays, mapping, args, &live_facts, true)
}

fn injected_strict_choice_flags(
    out: &ParseOutput,
    range: &std::ops::Range<usize>,
) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    for token in out.tokens.iter().filter(|t| range.contains(&t.index)) {
        for role in &token.roles {
            if let TokenRole::Value { flag, values, .. } = role
                && let Some(choices) = flag
                    .arg
                    .as_ref()
                    .and_then(|a| a.choices.as_ref())
                    .filter(|c| c.strict && c.run().is_some())
                && values.iter().any(|v| !choices.matches(v))
            {
                names.insert(flag.name.clone());
            }
        }
    }
    names
}

fn strip_choices_except(
    cmd: &mut usage::SpecCommand,
    keep_flags: &std::collections::BTreeSet<String>,
) {
    for arg in cmd
        .args
        .iter_mut()
        .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.args))
    {
        if let Some(choices) = &mut arg.choices {
            choices.run = None;
            choices.strict = false;
        }
    }
    for flag in cmd
        .flags
        .iter_mut()
        .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.flags))
    {
        if !keep_flags.contains(&flag.name)
            && let Some(arg) = &mut flag.arg
            && let Some(choices) = &mut arg.choices
        {
            choices.run = None;
            choices.strict = false;
        }
    }
    for sub in cmd.subcommands.values_mut() {
        strip_choices_except(sub, keep_flags);
    }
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
                    usage::parse::Parser::new(spec)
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
        let candidate = if live {
            // Pass 1 already resolved live mounts and validated caller-supplied strict
            // `choices run=` providers. Re-parse without running commands so caller
            // providers execute at most once, and only validate live if the injected
            // selector flag itself carries an unchecked strict `choices run=` provider.
            let mut candidate = Trace::read_with_mode(
                &proposed,
                || {
                    usage::parse::Parser::new(&assembled.spec)
                        .without_running_commands()
                        .with_mount_outputs(std::collections::HashMap::new())
                },
                |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
                true,
            );
            if let Some(next) = candidate.complete() {
                let injected_dynamic = injected_strict_choice_flags(next, &range);
                if !injected_dynamic.is_empty() {
                    let mut selector_spec = assembled.spec.clone();
                    strip_choices_except(&mut selector_spec.cmd, &injected_dynamic);
                    candidate = Trace::read_with_mode(
                        &proposed,
                        || {
                            usage::parse::Parser::new(&selector_spec)
                                .with_mount_outputs(std::collections::HashMap::new())
                        },
                        |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
                        true,
                    );
                }
            }
            candidate
        } else {
            read(&assembled.spec, &proposed)
        };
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
