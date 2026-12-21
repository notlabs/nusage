//! A read-only view of Usage's parse trace alongside the public script binding.
//! The report can contain sensitive arguments and values read from declared environment variables.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{Diagnostic, SpecContext};
use nusage_model::{CommandTree, identifier};
use serde_json::{Value, json};
use usage::error::UsageErr;
use usage::parse::{ParseOutput, TokenBinding, TokenRole, ValueOrigin};

mod dependencies;
pub(crate) mod diagnostics;
mod draft;
mod encode;
mod fields;
mod occurrences;
mod results;
pub(crate) mod wrapper;
pub(crate) use draft::{Draft, attach};
use occurrences::Occurrence;

pub(crate) fn script(
    script: &Path,
    args: &[String],
    facts: &SpecContext,
) -> Result<Value, Diagnostic> {
    let (root, path) = crate::calls::place_in_tree(script)?;
    let mut route = crate::route::select(
        &root,
        &path,
        args,
        &nusage_spec::Texts::new(),
        Some(facts),
        false,
    )?
    .for_binding();
    let trace = Trace::read(
        &route.argv,
        || route.parser(),
        |run| route.missing_mount(run),
    );
    let mut pending = Vec::new();
    let tree = if let Some(out) = trace.complete() {
        Some(route.model(out)?)
    } else {
        nusage_model::model_with_context(&route.assembled, Some(facts)).ok()
    };
    let record = if let (Some(out), Some(tree)) = (trace.complete(), tree.as_ref()) {
        Some(binding(
            tree,
            &route.assembled.headers,
            crate::route::command_path(out).words(),
            out,
            &mut pending,
        ))
    } else {
        None
    };
    Ok(trace.document(
        &route.argv,
        path.words().len() + 1,
        record,
        pending,
        tree.as_ref(),
        Some(&route.assembled.headers),
    ))
}

pub(crate) fn task(
    usage: &crate::task::TaskUsage,
    facts: &SpecContext,
    script: Option<&Path>,
) -> Result<Value, Diagnostic> {
    let trace = Trace::read(
        &usage.argv,
        || usage.parser(facts),
        |run| {
            Diagnostic::new(
                Path::new(&usage.argv[0]),
                format!("unresolved mount `{run}`"),
            )
        },
    );
    let mut pending = Vec::new();
    let record = trace.complete().map(|out| {
        let Some(script) = script else {
            return usage
                .bound(out, facts)
                .map(Value::Object)
                .map_err(|e| e.to_string());
        };
        // Keep task-level validation evidence when a backing script adds a typed binding.
        let (parsed, selected) =
            crate::interpret::route_offline(script, &usage.argv[1..], Some(facts))
                .map_err(|why| why.to_string())?;
        let value = match parsed {
            crate::Parsed::Record(value) => {
                nusage_plugin::value::to_json(&value).map_err(|why| why.to_string())?
            }
            crate::Parsed::Rejected(why) | crate::Parsed::Help(why) => return Err(why),
        };
        if let (Some(selected), Some(fields)) = (selected, value.as_object()) {
            pending.extend(crate::route::pending(
                &selected.command,
                fields,
                selected.argv_checks.as_deref(),
            ));
        }
        Ok(value)
    });
    let headers = script
        .map(|path| nusage_spec::declare_in(path, &nusage_spec::Texts::new(), facts))
        .transpose()?;
    let header_map = headers.as_ref().map(|assembled| assembled.headers.clone());
    let tree = usage.model(facts, headers)?;
    Ok(trace.document(
        &usage.argv,
        1,
        record,
        pending,
        Some(&tree),
        header_map.as_ref(),
    ))
}

struct Trace {
    result: Result<ParseOutput, Vec<TokenBinding>>,
    refused: Option<String>,
    mount: Option<String>,
    live: bool,
}

impl Trace {
    fn read<'a>(
        argv: &[String],
        parser: impl Fn() -> usage::parse::Parser<'a>,
        missing: impl FnOnce(&str) -> Diagnostic,
    ) -> Self {
        Self::read_with_mode(argv, parser, missing, false)
    }

    fn read_with_mode<'a>(
        argv: &[String],
        parser: impl Fn() -> usage::parse::Parser<'a>,
        missing: impl FnOnce(&str) -> Diagnostic,
        live: bool,
    ) -> Self {
        // A hard refusal may leave just the tokens, or a partial parse before fallbacks.
        // A completed parse can still carry diagnostics, e.g. a group conflict.
        let mut mount = None;
        let (result, refused) = match parser().explain(argv) {
            Ok(out) => (Ok(out), None),
            Err(err) => {
                let refused = if let Some(UsageErr::MissingMountOutput(run)) = err.downcast_ref() {
                    mount = Some(missing(run).message);
                    None
                } else {
                    Some(err.to_string())
                };
                let refused_parser = if live {
                    // Never re-execute failing live mounts or `choices run=` providers when collecting error tokens.
                    parser()
                        .without_running_commands()
                        .with_mount_outputs(std::collections::HashMap::new())
                } else {
                    parser()
                };
                (refused_parser.explain_refused(argv), refused)
            }
        };
        Self {
            result,
            refused,
            mount,
            live,
        }
    }

    fn complete(&self) -> Option<&ParseOutput> {
        self.result
            .as_ref()
            .ok()
            .filter(|out| self.refused.is_none() && self.mount.is_none() && out.errors.is_empty())
    }

    /// Usage's indices address the full argv, with the caller's words starting at `prefix_len`.
    fn document(
        self,
        argv: &[String],
        prefix_len: usize,
        binding: Option<Result<Value, String>>,
        mut pending: Vec<crate::route::Pending>,
        tree: Option<&CommandTree>,
        headers: Option<&BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
    ) -> Value {
        let Self {
            result,
            refused,
            mount,
            live,
        } = self;
        let fallbacks_applied = refused.is_none() && mount.is_none();
        pending.extend(mount.map(crate::route::Pending::Mount));
        let tokens = match &result {
            Ok(out) => &out.tokens,
            Err(tokens) => tokens,
        };
        let parsed = result.as_ref().ok();
        let fields = occurrences::collect(tokens, parsed);
        let mut diagnostics = vec![];
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        let mut command = None;
        let mut record = None;
        let mut binding_error = None;
        let mut builtin = None;
        if let Some(out) = parsed {
            let path = crate::route::command_path(out);
            for error in &out.errors {
                match error {
                    UsageErr::Help(_) => builtin = Some("help"),
                    UsageErr::Version(_) => builtin = Some("version"),
                    _ => {
                        diagnostics.push(diagnostics::native(error, out, &fields));
                        errors.push(error.to_string());
                    }
                }
            }
            warnings.extend(out.warnings.iter().map(|w| w.render()));
            if let Some(result) = binding {
                match result {
                    Ok(value) if pending.is_empty() => record = Some(value),
                    Ok(_) => {}
                    Err(why) => binding_error = Some(why),
                }
            }
            command = Some(path);
        }
        if let Some(why) = &refused {
            diagnostics.push(diagnostics::refusal(why, tokens, &fields, parsed));
        }
        let selected = tree.and_then(|t| {
            t.commands
                .iter()
                .find(|c| Some(&c.path) == command.as_ref())
        });
        if builtin.is_none() && (selected.is_some() || parsed.is_some()) {
            let mut typed = diagnostics::types(selected, parsed, &fields, tree, headers);
            if let Some(out) = parsed
                && fallbacks_applied
            {
                typed.extend(diagnostics::fallback_types(out, &fields, tree, headers));
            }
            if !typed.is_empty() {
                // The binder stops at the first conversion failure. Keep
                // its message alongside any other independent field errors.
                errors.extend(binding_error.take());
                for d in &typed {
                    let path = d["path"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| {
                            p.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| p.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(".");
                    let why = d["message"].as_str().unwrap();
                    let message = format!("$usage.{path}: {why}");
                    if !errors.iter().any(|e| e == &message || e == why) {
                        errors.push(message);
                    }
                }
                record = None;
                diagnostics.extend(typed);
            }
            if let Some(cmd) = selected {
                pending.extend(diagnostics::lookups(cmd, &fields));
            }
        }
        if let Some(why) = binding_error {
            diagnostics.push(diagnostics::issue("binding", "error", &why));
            errors.push(why);
        }
        if !live && let Some(out) = parsed {
            pending.extend(crate::route::pending_argv(out));
        }
        pending.sort();
        pending.dedup();
        diagnostics.extend(
            pending
                .iter()
                .map(|check| diagnostics::deferred(check, &fields, selected)),
        );
        let pending = pending
            .iter()
            .map(crate::route::Pending::message)
            .collect::<Vec<_>>();
        if !pending.is_empty() {
            record = None;
        }
        diagnostics.extend(
            warnings
                .iter()
                .map(|w| diagnostics::issue("usage_warning", "warning", w)),
        );
        if let Some(cmd) = selected
            && builtin.is_none()
        {
            let repeats = diagnostics::repetitions(cmd, &fields);
            warnings.extend(
                repeats
                    .iter()
                    .map(|d| d["message"].as_str().unwrap().to_owned()),
            );
            diagnostics.extend(repeats);
        }
        for item in &mut diagnostics {
            item["command"] = json!(command);
        }
        let valid = if refused.is_some() || !errors.is_empty() {
            Some(false)
        } else {
            pending.is_empty().then_some(true)
        };
        json!({
            "argv": argv, "prefix_len": prefix_len, "command": command,
            "contract":selected.map(draft::fingerprint),
            "editable":selected.is_some() && fallbacks_applied && builtin.is_none() && occurrences::editable(tokens,parsed),
            "result": selected.zip(parsed).map(|(cmd,out)|results::inspect(cmd,out)),
            "tokens": tokens.iter().map(token).collect::<Vec<_>>(),
            "origins": origins(tokens, parsed),
            "occurrences": fields, "diagnostics":diagnostics,
            "dependencies": selected.zip(parsed).map(|(cmd,out)| dependencies::for_command(cmd,out)).unwrap_or_default(),
            "overridden": parsed.map(|p| &p.overridden_flags),
            "fallbacks_applied": fallbacks_applied,
            "valid": valid,
            "pending": pending,
            "errors": errors, "warnings": warnings, "refused": refused,
            "builtin": builtin, "usage": record,
        })
    }
}

fn binding(
    tree: &CommandTree,
    headers: &BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>,
    path: &[String],
    out: &ParseOutput,
    pending: &mut Vec<crate::route::Pending>,
) -> Result<Value, String> {
    let command = tree
        .commands
        .iter()
        .find(|c| c.path.words() == path)
        .ok_or_else(|| format!("no command for `{}`", path.join(" ")))?;
    if command.execution.script().is_none() {
        return Err(format!("`{}` needs a subcommand", command.path));
    }
    let record = crate::interpret::usage_record(command, out, Some(tree), Some(headers))?;
    let value = nusage_plugin::value::to_json(&record).map_err(|e| e.to_string())?;
    if let Some(fields) = value.as_object() {
        // The trace adds argv checks even when the binding is incomplete.
        *pending = crate::route::pending(command, fields, Some(&[]));
    }
    Ok(value)
}

fn token(t: &TokenBinding) -> Value {
    let roles: Vec<_> = t
        .roles
        .iter()
        .map(|role| match role {
            TokenRole::Program => json!({"kind": "program"}),
            TokenRole::Command { name } => json!({"kind": "subcommand", "name": name}),
            TokenRole::Flag {
                flag,
                spelling,
                negated,
            } => json!({
                "kind": "flag", "name": flag.name, "spelling": spelling, "negated": negated
            }),
            TokenRole::Value {
                flag,
                values,
                attached,
            } => json!({
                "kind": "value", "name": flag.name, "values": values, "attached": attached
            }),
            TokenRole::Arg { arg, values } => {
                json!({"kind": "arg", "name": arg.name, "values": values})
            }
            TokenRole::Sigil { arg, sigil, values } => json!({
                "kind": "sigil", "name": arg.name, "sigil": sigil, "values": values
            }),
            TokenRole::Separator => json!({"kind": "separator"}),
            TokenRole::Builtin { spelling } => json!({"kind": "builtin", "spelling": spelling}),
            TokenRole::ValueTerminator { ends } => {
                json!({"kind": "value_terminator", "ends": ends})
            }
            TokenRole::ClauseSeparator { name } => {
                json!({"kind": "clause_separator", "name": name})
            }
            TokenRole::Restart => json!({"kind": "restart"}),
            TokenRole::UnknownFlag { bound_as } => json!({
                "kind": "unknown_flag", "bound_as": bound_as.as_ref().map(|arg| &arg.name)
            }),
            TokenRole::Refused { reason } => json!({"kind": "refused", "reason": reason}),
            TokenRole::External => json!({"kind": "external"}),
            TokenRole::Unread => json!({"kind": "unread"}),
            _ => json!({"kind": "unknown"}),
        })
        .collect();
    json!({"index": t.index, "text": t.word, "synthesized": t.synthesized, "roles": roles})
}

/// A bare optional flag has a token but may take its value from `default_missing`.
/// Only count words supplying a value.
fn origins(tokens: &[TokenBinding], parsed: Option<&ParseOutput>) -> Value {
    let mut by_field = BTreeMap::new();
    let mut row = 0;
    for token in tokens {
        for role in &token.roles {
            let (section, name) = match role {
                TokenRole::ClauseSeparator { .. } => {
                    row += 1;
                    continue;
                }
                TokenRole::Value { flag, .. } => ("flags", &flag.name),
                TokenRole::Flag { flag, .. } if flag.arg.is_none() => ("flags", &flag.name),
                TokenRole::Arg { arg, .. }
                | TokenRole::Sigil { arg, .. }
                | TokenRole::UnknownFlag {
                    bound_as: Some(arg),
                } => ("args", &arg.name),
                _ => continue,
            };
            let index = parsed
                .is_some_and(|p| crate::route::scoped(p, section, name))
                .then_some(row);
            by_field
                .entry((index, section, name))
                .or_insert_with(Vec::new)
                .push(token.index);
        }
    }
    let mut fields = json!({"args": {}, "flags": {}});
    let clause = parsed.and_then(|out| out.cmd.clause.as_ref());
    if let (Some(out), Some(c)) = (parsed, clause) {
        let rows = out
            .clauses
            .get(&c.name)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, _)| {
                let mut origins = json!({"args":{}, "flags":{}});
                // Usage reports resolved scoped fallbacks but exposes no per-instance
                // origin map. Only a token can establish a concrete source here.
                if let Some(flags) = out.clause_flags.get(&c.name).and_then(|v| v.get(i)) {
                    for flag in flags.keys() {
                        origins["flags"][identifier(&flag.name).key] = json!([{"kind":"unknown"}]);
                    }
                }
                origins
            })
            .collect();
        fields["clauses"][identifier(&c.name).key] = Value::Array(rows);
    }
    for ((index, section, name), mut indices) in by_field {
        indices.dedup();
        let source = json!([{"kind": "argv", "tokens": indices}]);
        if let (Some(c), Some(i)) = (clause, index) {
            if let Some(row) = fields["clauses"][identifier(&c.name).key].get_mut(i) {
                row[section][identifier(name).key] = source;
            }
        } else {
            fields[section][identifier(name).key] = source;
        }
    }
    if let Some(out) = parsed {
        let args = out
            .arg_origins
            .iter()
            .map(|(arg, v)| ("args", &arg.name, v));
        let flags = out
            .flag_origins
            .iter()
            .map(|(flag, v)| ("flags", &flag.name, v));
        for (section, name, sources) in args.chain(flags) {
            if crate::route::scoped(out, section, name) {
                continue;
            }
            let field = &mut fields[section][identifier(name).key];
            let mut rows = match field.take() {
                Value::Array(rows) => rows,
                _ => Vec::new(),
            };
            rows.extend(sources.iter().map(|origin| match origin {
                ValueOrigin::Default => json!({"kind": "default"}),
                ValueOrigin::DefaultMissing => json!({"kind": "default_missing"}),
                ValueOrigin::Env(name) => json!({"kind": "env", "name": name}),
                ValueOrigin::DefaultIf { selector, when } => json!({
                    "kind": "default_if", "selector": selector, "when": when
                }),
                _ => json!({"kind": "unknown"}),
            }));
            *field = Value::Array(rows);
        }
    }
    fields
}
