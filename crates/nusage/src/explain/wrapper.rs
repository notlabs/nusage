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
    model_declarations_for(source, overlays, mapping, facts, None)
}

/// Resolve declarations for a specific command route (or the whole tree when `selected` is `None`), preserving declared mount metadata across supplied-output resolution so contract fingerprints stay identical between `explain` and draft replay.
pub(crate) fn model_declarations_for(
    source: &Path,
    overlays: &[PathBuf],
    mapping: Option<&Path>,
    facts: &SpecContext,
    selected: Option<&nusage_spec::CommandPath>,
) -> Result<nusage_spec::Assembled, Diagnostic> {
    let mut assembled = declarations(source, overlays, mapping, facts)?;
    if !facts.mount_outputs.is_empty() {
        assembled.apply_supplied(facts, selected)?;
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

type ChoiceCache = std::collections::HashMap<String, Result<Vec<String>, String>>;

struct ChoiceCheck {
    choices: usage::SpecChoices,
    values: Vec<String>,
}

/// Clone `spec` with already-expanded live `mount` nodes cleared along `out.cmds`.
///
/// Unexpanded mounts elsewhere in the tree remain intact so reparsing with an empty `mount_outputs` map still refuses any new mount without re-executing live mounts.
fn freeze_expanded_mounts(
    spec: &usage::Spec,
    out: &ParseOutput,
    root_expanded: bool,
) -> usage::Spec {
    let mut frozen = spec.clone();
    let mut current = &mut frozen.cmd;
    for (index, cmd) in out.cmds.iter().enumerate() {
        if index == 0 {
            if root_expanded {
                current.mounts.clear();
            }
            continue;
        }
        let Some(next) = current.subcommands.get_mut(&cmd.name) else {
            break;
        };
        current = next;
        // Usage unconditionally runs `subcommand.mount(...)` on every descended
        // subcommand (`out.cmds[1..]`), so `apply_route` has already merged its output.
        current.mounts.clear();
    }
    frozen
}

fn parse_value_strings(value: &usage::parse::ParseValue) -> &[String] {
    match value {
        usage::parse::ParseValue::String(s) => std::slice::from_ref(s),
        usage::parse::ParseValue::MultiString(v) => v,
        _ => &[],
    }
}

/// Collect every bound value in `out` (flags, positionals, sigils, clauses, bare `default_missing` occurrences, and fallbacks) whose strict `choices run=` provider has not yet been satisfied by static choices.
fn collect_choice_checks(out: &ParseOutput) -> Vec<ChoiceCheck> {
    let mut checks = Vec::new();
    let mut record = |arg: Option<&usage::SpecArg>, values: &[String]| {
        let Some(choices) = arg
            .and_then(|a| a.choices.as_ref())
            .filter(|c| c.strict && c.run().is_some())
        else {
            return;
        };
        let unchecked: Vec<String> = values
            .iter()
            .filter(|value| !choices.matches(value))
            .cloned()
            .collect();
        if !unchecked.is_empty() {
            checks.push(ChoiceCheck {
                choices: choices.clone(),
                values: unchecked,
            });
        }
    };

    for (idx, token) in out.tokens.iter().enumerate() {
        for (role_idx, role) in token.roles.iter().enumerate() {
            match role {
                TokenRole::Value { flag, values, .. } => {
                    record(flag.arg.as_ref(), values);
                }
                TokenRole::Arg { arg, values } | TokenRole::Sigil { arg, values, .. } => {
                    record(Some(arg), values);
                }
                TokenRole::Flag {
                    flag,
                    negated: false,
                    ..
                } if flag.default_missing.is_some() => {
                    if let Some(default_missing) = flag.default_missing.as_deref() {
                        // A bare flag occurrence has neither an attached value on this token
                        // nor a detached value on the following token. Usage records
                        // `ValueOrigin::DefaultMissing` in `out.flag_origins` whenever
                        // `try_bind_default_missing` validates that occurrence — including
                        // repeated bare flags (`--mode --mode ok`) whose `overridden_flags`
                        // map is empty because the second occurrence self-replaces the first.
                        let has_attached_value = token.roles[role_idx + 1..].iter().any(|r| {
                            matches!(
                                r,
                                TokenRole::Value {
                                    flag: vf,
                                    attached: true,
                                    ..
                                } if vf.name == flag.name
                            )
                        });
                        let has_detached_next_value = out.tokens.get(idx + 1).is_some_and(|next| {
                            next.roles.iter().any(|r| {
                                matches!(
                                    r,
                                    TokenRole::Value {
                                        flag: vf,
                                        attached: false,
                                        ..
                                    } if vf.name == flag.name
                                )
                            })
                        });
                        let bound_default_missing =
                            out.flag_origins.get(flag).is_some_and(|origins| {
                                origins.contains(&usage::parse::ValueOrigin::DefaultMissing)
                            });
                        if !has_attached_value && !has_detached_next_value && bound_default_missing
                        {
                            record(flag.arg.as_ref(), &[default_missing.to_owned()]);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for (flag, origins) in &out.flag_origins {
        if origins.contains(&usage::parse::ValueOrigin::DefaultMissing)
            && let Some(default_missing) = flag.default_missing.as_deref()
        {
            record(flag.arg.as_ref(), &[default_missing.to_owned()]);
        }
    }
    for (arg, value) in &out.args {
        record(Some(arg), parse_value_strings(value));
    }
    for (flag, value) in &out.flags {
        record(flag.arg.as_ref(), parse_value_strings(value));
    }
    for instances in out.clauses.values() {
        for instance in instances {
            for (arg, value) in instance {
                record(Some(arg), parse_value_strings(value));
            }
        }
    }
    for instances in out.clause_flags.values() {
        for instance in instances {
            for (flag, value) in instance {
                record(flag.arg.as_ref(), parse_value_strings(value));
            }
        }
    }
    checks
}

fn apply_cached_choices(cmd: &mut usage::SpecCommand, cache: &ChoiceCache) -> bool {
    let mut changed = false;
    let mut apply = |choices: &mut Option<usage::SpecChoices>| {
        let Some(choices) = choices.as_mut() else {
            return;
        };
        if !choices.strict {
            return;
        }
        let Some(run) = choices.run() else {
            return;
        };
        if let Some(Ok(values)) = cache.get(run) {
            for value in values {
                if !choices.choices.contains(value) {
                    choices.choices.push(value.clone());
                }
            }
            choices.run = None;
            changed = true;
        }
    };
    for arg in cmd
        .args
        .iter_mut()
        .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.args))
    {
        apply(&mut arg.choices);
    }
    for flag in cmd
        .flags
        .iter_mut()
        .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.flags))
    {
        if let Some(arg) = &mut flag.arg {
            apply(&mut arg.choices);
        }
    }
    for sub in cmd.subcommands.values_mut() {
        changed |= apply_cached_choices(sub, cache);
    }
    changed
}

/// Resolve strict `choices run=` providers needed by `trace` through `choice_cache` (executing each distinct provider command at most once across Pass 1 and Pass 2), materialize cached outputs onto `frozen_spec`, and re-parse `words` with mounts frozen.
fn validate_live_choices(
    source: &Path,
    frozen_spec: &mut usage::Spec,
    words: &[String],
    trace: &mut Trace,
    choice_cache: &mut ChoiceCache,
) {
    loop {
        let Some(out) = trace.complete() else {
            return;
        };
        let checks = collect_choice_checks(out);
        if checks.is_empty() {
            return;
        }
        for check in &checks {
            let Some(run) = check.choices.run() else {
                continue;
            };
            let outcome = choice_cache
                .entry(run.to_owned())
                .or_insert_with(|| {
                    let mut probe = usage::SpecChoices::default();
                    probe.run = Some(run.to_owned());
                    probe.values_from_run(None).map_err(|err| err.to_string())
                })
                .clone();
            match outcome {
                Ok(values) => {
                    let all_match = check.values.iter().all(|v| {
                        values.iter().any(|cand| {
                            if check.choices.ignore_case {
                                cand.eq_ignore_ascii_case(v)
                            } else {
                                cand == v
                            }
                        })
                    });
                    if !all_match {
                        // Fail fast in parse order before running unrelated later providers.
                        break;
                    }
                }
                Err(why) => {
                    trace.refused = Some(format!("Could not check choices from `{run}`: {why}"));
                    return;
                }
            }
        }
        if !apply_cached_choices(&mut frozen_spec.cmd, choice_cache) {
            return;
        }
        *trace = Trace::read_with_mode(
            words,
            || {
                usage::parse::Parser::new(frozen_spec)
                    .without_running_commands()
                    .with_mount_outputs(std::collections::HashMap::new())
            },
            |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
            true,
        );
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
    let pre_expansion_spec = assembled.spec.clone();
    if live {
        crate::route::prepare_choices(&mut assembled, true);
    }
    let mut argv = vec![assembled.spec.bin.clone()];
    argv.extend_from_slice(args);
    let original = argv.clone();
    let mut choice_cache = ChoiceCache::new();
    let mut trace = if live {
        // Pass 1 executes live mounts at most once while deferring strict `choices run=`
        // providers so each distinct provider runs at most once through `choice_cache`.
        Trace::read_with_mode(
            &argv,
            || usage::parse::Parser::new(&assembled.spec).without_running_commands(),
            |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
            true,
        )
    } else {
        Trace::read_with_mode(
            &argv,
            || facts.offline_parser(&assembled.spec),
            |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
            false,
        )
    };
    let root_expanded =
        trace.result.is_ok() && super::root_mount_triggered(&pre_expansion_spec, &original);
    let mut frozen_spec = if let Ok(out) = &trace.result {
        assembled.apply_route(&out.cmds)?;
        Some(freeze_expanded_mounts(&assembled.spec, out, root_expanded))
    } else {
        None
    };
    if live && let Some(frozen) = frozen_spec.as_mut() {
        validate_live_choices(source, frozen, &argv, &mut trace, &mut choice_cache);
    }
    let canonical_model = if !live
        && !facts.mount_outputs.is_empty()
        && let Ok(out) = &trace.result
    {
        let selected_path = crate::route::command_path(out);
        model_declarations_for(source, overlays, mapping, facts, Some(&selected_path))
            .ok()
            .and_then(|supplied| {
                let tree = nusage_model::task_model(&supplied, facts).ok()?;
                tree.commands
                    .iter()
                    .any(|cmd| cmd.path == selected_path)
                    .then_some((tree, supplied.headers))
            })
    } else {
        None
    };
    let (tree, model_headers) = match canonical_model {
        Some((tree, headers)) => (tree, headers),
        None => (
            nusage_model::task_model(&assembled, facts)?,
            assembled.headers.clone(),
        ),
    };
    let mut injected = 0..0;
    let mut caller_snapshot: Option<(Vec<Value>, bool)> = None;
    if let Some(out) = trace.complete() {
        // Validate the original caller fields against their declared types BEFORE
        // considering selector injection so injected positionals/clauses can never
        // shift an invalid caller value into a differently typed slot.
        let caller_path = crate::route::command_path(out);
        let caller_cmd = tree.commands.iter().find(|c| c.path == caller_path);
        let caller_fields = super::occurrences::collect(&out.tokens, Some(out));
        let mut caller_typed = super::diagnostics::types(
            caller_cmd,
            Some(out),
            &caller_fields,
            Some(&tree),
            Some(&model_headers),
        );
        caller_typed.extend(super::diagnostics::fallback_types(
            out,
            &caller_fields,
            Some(&tree),
            Some(&model_headers),
        ));
        if caller_typed.is_empty()
            && let Some((at, words)) = selector(&tree, out)
        {
            // Let Usage decide whether this proposal conflicts with or overrides
            // caller inputs. A declined proposal leaves the original trace intact.
            let mut proposed = argv.clone();
            let range = at..at + words.len();
            proposed.splice(at..at, words);
            let candidate = if live {
                // Reparse against `frozen_spec` so already-expanded live mounts and
                // already-resolved `choices run=` outputs are reused without re-running
                // commands, while any newly bound flag/positional/sigil dynamic choice
                // validates live through `choice_cache`.
                let frozen = frozen_spec
                    .as_mut()
                    .expect("complete live trace froze expanded mounts");
                let mut candidate = Trace::read_with_mode(
                    &proposed,
                    || {
                        usage::parse::Parser::new(frozen)
                            .without_running_commands()
                            .with_mount_outputs(std::collections::HashMap::new())
                    },
                    |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
                    true,
                );
                let structurally_acceptable = candidate.complete().is_some_and(|next| {
                    crate::route::command_path(next) == caller_path
                        && out.flags.keys().all(|flag| next.flags.contains_key(flag))
                });
                if structurally_acceptable {
                    validate_live_choices(
                        source,
                        frozen,
                        &proposed,
                        &mut candidate,
                        &mut choice_cache,
                    );
                }
                candidate
            } else {
                let frozen = frozen_spec
                    .as_ref()
                    .expect("complete offline trace froze expanded mounts");
                Trace::read_with_mode(
                    &proposed,
                    || {
                        let mut parser = usage::parse::Parser::new(frozen)
                            .without_running_commands()
                            .with_mount_outputs(std::collections::HashMap::new());
                        if let Some(env) = &facts.usage_env {
                            parser = parser.with_env(env.clone().into_iter().collect());
                        }
                        parser
                    },
                    |run| Diagnostic::new(source, format!("unresolved mount `{run}`")),
                    false,
                )
            };
            let effective_type_ok = candidate.complete().is_some_and(|next| {
                let next_fields = super::occurrences::collect(&next.tokens, Some(next));
                let mut next_typed = super::diagnostics::types(
                    caller_cmd,
                    Some(next),
                    &next_fields,
                    Some(&tree),
                    Some(&model_headers),
                );
                next_typed.extend(super::diagnostics::fallback_types(
                    next,
                    &next_fields,
                    Some(&tree),
                    Some(&model_headers),
                ));
                next_typed.is_empty()
            });
            if let Some(next) = candidate.complete()
                && crate::route::command_path(next) == caller_path
                && out.flags.keys().all(|flag| next.flags.contains_key(flag))
                && effective_type_ok
            {
                // Derive editable caller occurrences and editability from the original
                // pre-injection parse so injected clauses, positionals, or repeated flags
                // never shift caller row indices, positional slots, or occurrence counts.
                let mut fields = caller_fields;
                for field in &mut fields {
                    if let Some(tokens) = field["tokens"].as_array_mut() {
                        for tok in tokens {
                            if let Some(index) = tok.as_u64() {
                                let index = index as usize;
                                let mapped = if index >= range.start {
                                    index + range.len()
                                } else {
                                    index
                                };
                                *tok = json!(mapped);
                            }
                        }
                    }
                }
                let caller_editable = super::occurrences::editable(&out.tokens, Some(out));
                caller_snapshot = Some((fields, caller_editable));
                injected = range;
                argv = proposed;
                trace = candidate;
            }
        }
    }
    let mut report = trace.document(
        &argv,
        1,
        None,
        Vec::new(),
        Some(&tree),
        Some(&model_headers),
    );
    report["mode"] = json!("wrapper");
    report["original_argv"] = json!(original);
    report["injected"] = json!(injected.clone().collect::<Vec<_>>());
    // All trace indices address effective argv. Wrapper-owned selector values
    // must not become explicit occurrences or shift caller fields on draft edits.
    if let Some((fields, caller_editable)) = caller_snapshot {
        report["occurrences"] = Value::Array(fields);
        let editable = !report["contract"].is_null()
            && report["fallbacks_applied"] == true
            && report["builtin"].is_null()
            && caller_editable;
        report["editable"] = json!(editable);
    }
    if !live
        && report["editable"] == true
        && !super::preserves_mount_discovery(&pre_expansion_spec, facts, &tree, &original, &report)
    {
        report["editable"] = json!(false);
    }
    Ok(report)
}
