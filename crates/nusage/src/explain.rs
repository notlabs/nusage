//! A read-only view of Usage's parse trace alongside the public script binding.
//! The report can contain sensitive arguments and values read from declared environment variables.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;

use crate::{Diagnostic, SpecContext};
use nusage_model::{
    Command, CommandPath, CommandTree, EffectKind, Encoder, Execution, Framing, InputReplacement,
    NuType, RequirementSpec, identifier,
};
use serde::Serialize;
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

pub use dependencies::ExplainDependency;
pub use diagnostics::{DiagnosticProvider, ExplainDiagnostic, FieldResolution};
pub(crate) use draft::attach;
pub use draft::{Draft, SavedDraft};
pub use occurrences::{ExplainOccurrence, Occurrence};
pub use results::{ExplainAlternative, ExplainAutomatic, ExplainResult};
pub use wrapper::{WireBody, WirePreview};

/// Current wire schema version emitted by [`ExplainReport`] (`explain-report.schema.json`).
pub const EXPLAIN_REPORT_SCHEMA_VERSION: u32 = 1;

/// Public Mise task identity attached to an [`ExplainReport`] when explaining a Mise task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskIdentity {
    pub requested: std::path::PathBuf,
    pub name: String,
    pub aliases: Vec<String>,
    pub file: Option<std::path::PathBuf>,
}

/// Typed pipeline-input contract (`nusage-input`) surfaced in an [`ExplainReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainInput {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub framing: Framing,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub ty: NuType,
    pub effective_ty: NuType,
    pub required: bool,
    pub encoder: Encoder,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<InputReplacement>,
}

impl ExplainInput {
    pub(crate) fn from_command(cmd: &Command) -> Option<Self> {
        let input = cmd.input.as_ref()?;
        Some(Self {
            name: input.name.clone(),
            doc: input.doc.clone(),
            media_type: input.media_type.clone(),
            framing: input.framing,
            schema: input.schema.clone(),
            ty: input.ty.clone(),
            effective_ty: cmd.input_type(),
            required: input.required,
            encoder: input.encoder.clone(),
            via: input.via.clone(),
            replaces: input.replaces.clone(),
        })
    }
}

/// Effective command effect summary combining `nusage-effect` and Usage 7.6 `effect=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainEffect {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<EffectKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub writes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_effect: Option<String>,
}

impl ExplainEffect {
    pub(crate) fn from_command(cmd: &Command, usage_effect: Option<String>) -> Option<Self> {
        if cmd.effect.is_none() && usage_effect.is_none() {
            return None;
        }
        let (kind, authority, reads, writes) = match &cmd.effect {
            Some(spec) => (
                Some(spec.kind),
                Some(spec.authority.clone()),
                spec.reads.clone(),
                spec.writes.clone(),
            ),
            None => (None, None, Vec::new(), Vec::new()),
        };
        Some(Self {
            kind,
            authority,
            reads,
            writes,
            usage_effect,
        })
    }
}

/// One argv word and its Usage parser roles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainToken {
    pub index: usize,
    pub text: String,
    pub synthesized: bool,
    pub roles: Vec<ExplainTokenRole>,
}

/// One parser role assigned to an argv token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExplainTokenRole {
    Program,
    Subcommand {
        name: String,
    },
    Flag {
        name: String,
        spelling: String,
        negated: bool,
    },
    Value {
        name: String,
        values: Vec<String>,
        attached: bool,
    },
    Arg {
        name: String,
        values: Vec<String>,
    },
    Sigil {
        name: String,
        sigil: String,
        values: Vec<String>,
    },
    Separator,
    Builtin {
        spelling: String,
    },
    ValueTerminator {
        ends: String,
    },
    ClauseSeparator {
        name: String,
    },
    Restart,
    UnknownFlag {
        bound_as: Option<String>,
    },
    Refused {
        reason: String,
    },
    External,
    Unread,
    Unknown,
}

/// Value provenance for every bound argument, flag, and clause field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExplainOrigins {
    pub args: BTreeMap<String, Vec<ExplainOrigin>>,
    pub flags: BTreeMap<String, Vec<ExplainOrigin>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub clauses: BTreeMap<String, Vec<ExplainClauseOrigins>>,
}

/// Per-instance provenance inside a repeatable clause.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExplainClauseOrigins {
    pub args: BTreeMap<String, Vec<ExplainOrigin>>,
    pub flags: BTreeMap<String, Vec<ExplainOrigin>>,
}

/// Provenance source for a bound value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExplainOrigin {
    Argv {
        tokens: Vec<usize>,
    },
    Wrapper {
        tokens: Vec<usize>,
    },
    Default,
    DefaultMissing,
    Env {
        name: String,
    },
    DefaultIf {
        selector: String,
        when: Option<String>,
    },
    Unknown,
}

/// Versioned structured JSON report emitted by `nus explain` (`explain-report.schema.json`).
#[derive(Debug, Clone, Serialize)]
pub struct ExplainReport {
    pub schema_version: u32,
    pub argv: Option<Vec<String>>,
    pub prefix_len: Option<usize>,
    pub command: Option<Vec<String>>,
    pub contract: Option<String>,
    pub editable: bool,
    pub result: Option<ExplainResult>,
    pub input: Option<ExplainInput>,
    pub tokens: Vec<ExplainToken>,
    pub origins: ExplainOrigins,
    pub occurrences: Vec<ExplainOccurrence>,
    pub diagnostics: Vec<ExplainDiagnostic>,
    pub dependencies: Vec<ExplainDependency>,
    pub overridden: Option<BTreeMap<String, String>>,
    pub fallbacks_applied: bool,
    pub valid: Option<bool>,
    pub pending: Vec<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub refused: Option<String>,
    pub builtin: Option<String>,
    pub usage: Option<Value>,
    pub draft: Option<SavedDraft>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub injected: Option<Vec<usize>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire: Option<WirePreview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<ExplainEffect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<RequirementSpec>,
}

pub(super) fn collect_route_mounts(root: &usage::SpecCommand, path: &[String]) -> Vec<String> {
    let mut mounts = Vec::new();
    let mut cur = Some(root);
    let mut depth = 0;
    while let Some(cmd) = cur {
        for mount in &cmd.mounts {
            if !mounts.contains(&mount.run) {
                mounts.push(mount.run.clone());
            }
        }
        cur = path.get(depth).and_then(|word| cmd.subcommands.get(word));
        depth += 1;
    }
    mounts
}

pub(crate) fn script(
    script: &Path,
    args: &[String],
    facts: &SpecContext,
) -> Result<ExplainReport, Diagnostic> {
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
    route.check_supplied_mount_cycles()?;
    let spec_completers: BTreeMap<String, usage::SpecComplete> = route
        .assembled
        .spec
        .complete
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let trace = Trace::read(
        &route.argv,
        || route.parser(),
        |run| route.missing_mount(run),
    );
    let route_mounts = trace
        .parsed()
        .map(|out| {
            let selected = crate::route::command_path(out);
            collect_route_mounts(&route.assembled.spec.cmd, selected.words())
        })
        .unwrap_or_default();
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
        None,
        &route_mounts,
        &spec_completers,
    ))
}

pub(crate) fn task(
    usage: &crate::task::TaskUsage,
    facts: &SpecContext,
    script: Option<&Path>,
) -> Result<ExplainReport, Diagnostic> {
    let backing = script
        .map(|path| crate::task_surface::backing_declarations(path, facts))
        .transpose()?
        .flatten();
    let mut normalized;
    let usage = if let Some(backing) = &backing {
        normalized = crate::task::TaskUsage {
            spec: usage.spec.clone(),
            argv: usage.argv.clone(),
        };
        crate::task_surface::normalize_sibling_choices(&mut normalized.spec, backing);
        &normalized
    } else {
        usage
    };
    let spec_completers: BTreeMap<String, usage::SpecComplete> = usage
        .spec
        .complete
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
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
    let route_mounts = trace
        .parsed()
        .map(|out| {
            let selected = crate::route::command_path(out);
            collect_route_mounts(&usage.spec.cmd, selected.words())
        })
        .unwrap_or_default();
    let script_prefix = backing.as_ref().map(|(_, prefix)| prefix.clone());
    let tree = usage.model(facts, backing)?;
    let mut pending = Vec::new();
    // Bind once against the merged task model using the single Usage parse output
    // so tokens, origins, occurrences, and `$usage` always agree.
    let record = trace.complete().map(|out| {
        binding_task(
            &tree,
            crate::route::command_path(out).words(),
            script_prefix.as_ref(),
            out,
            &mut pending,
        )
    });
    Ok(trace.document(
        &usage.argv,
        1,
        record,
        pending,
        Some(&tree),
        None,
        &route_mounts,
        &spec_completers,
    ))
}

struct Trace {
    result: Result<ParseOutput, Vec<TokenBinding>>,
    refused: Option<String>,
    mount: Option<String>,
}

impl Trace {
    fn read<'a>(
        argv: &[String],
        parser: impl Fn() -> usage::parse::Parser<'a>,
        missing: impl FnOnce(&str) -> Diagnostic,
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
                (parser().explain_refused(argv), refused)
            }
        };
        Self {
            result,
            refused,
            mount,
        }
    }

    fn parsed(&self) -> Option<&ParseOutput> {
        self.result.as_ref().ok()
    }

    fn complete(&self) -> Option<&ParseOutput> {
        self.result
            .as_ref()
            .ok()
            .filter(|out| self.refused.is_none() && self.mount.is_none() && out.errors.is_empty())
    }

    /// Usage's indices address the full argv, with the caller's words starting at `prefix_len`.
    #[allow(clippy::too_many_arguments)]
    fn document(
        self,
        argv: &[String],
        prefix_len: usize,
        binding: Option<Result<Value, String>>,
        mut pending: Vec<crate::route::Pending>,
        tree: Option<&CommandTree>,
        injected: Option<&Range<usize>>,
        route_mounts: &[String],
        spec_completers: &BTreeMap<String, usage::SpecComplete>,
    ) -> ExplainReport {
        let Self {
            result,
            refused,
            mount,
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
        let mut builtin: Option<String> = None;
        if let Some(out) = parsed {
            let path = crate::route::command_path(out);
            for error in &out.errors {
                match error {
                    UsageErr::Help(_) => builtin = Some("help".to_string()),
                    UsageErr::Version(_) => builtin = Some("version".to_string()),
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
        let (result_info, auto_error) = match selected.zip(parsed) {
            Some((cmd, out)) => results::inspect(cmd, out),
            None => (None, None),
        };
        if let Some(why) = auto_error {
            diagnostics.push(diagnostics::issue("invalid_output", "error", &why));
            if !errors.iter().any(|e| e == &why) {
                errors.push(why);
            }
            record = None;
        }
        if let Some(cmd) = selected
            && builtin.is_none()
        {
            let mut typed = diagnostics::types(tree, cmd, &fields, parsed);
            if let Some(out) = parsed
                && fallbacks_applied
            {
                typed.extend(diagnostics::fallback_types(tree, cmd, out, &fields));
            }
            if !typed.is_empty() {
                // The binder stops at the first conversion failure. Keep
                // its message alongside any other independent field errors.
                errors.extend(binding_error.take());
                for d in &typed {
                    let path = d
                        .path
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|p| {
                            p.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| p.to_string())
                        })
                        .collect::<Vec<_>>()
                        .join(".");
                    let why = d.message.as_str();
                    let message = format!("$usage.{path}: {why}");
                    if !errors.iter().any(|e| e == &message || e == why) {
                        errors.push(message);
                    }
                }
                record = None;
                diagnostics.extend(typed);
            }
            pending.extend(diagnostics::lookups(cmd, &fields));
        }
        if let Some(why) = binding_error {
            diagnostics.push(diagnostics::issue("binding", "error", &why));
            errors.push(why);
        }
        if let Some(out) = parsed {
            pending.extend(crate::route::pending_argv(out));
        }
        pending.sort();
        pending.dedup();
        diagnostics.extend(
            pending
                .iter()
                .map(|check| diagnostics::deferred(check, &fields, selected)),
        );
        let pending_messages = pending
            .iter()
            .map(crate::route::Pending::message)
            .collect::<Vec<_>>();
        if !pending_messages.is_empty() {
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
            let repeats = diagnostics::repetitions(tree, cmd, &fields);
            warnings.extend(repeats.iter().map(|d| d.message.clone()));
            diagnostics.extend(repeats);
        }
        let command_words = command.as_ref().map(|p| p.words().to_vec());
        for item in &mut diagnostics {
            item.command = command_words.clone();
        }
        let valid = if refused.is_some() || !errors.is_empty() {
            Some(false)
        } else {
            pending_messages.is_empty().then_some(true)
        };
        let usage_effect = parsed.and_then(|out| effective_usage_effect(tokens, out));
        let effect = selected.and_then(|cmd| ExplainEffect::from_command(cmd, usage_effect));
        let requirements = selected
            .map(|cmd| cmd.requirements.clone())
            .unwrap_or_default();
        let input = selected.and_then(ExplainInput::from_command);
        let dependencies = selected
            .zip(parsed)
            .map(|(cmd, out)| dependencies::for_command(cmd, out, route_mounts, spec_completers))
            .unwrap_or_default();
        ExplainReport {
            schema_version: EXPLAIN_REPORT_SCHEMA_VERSION,
            argv: Some(argv.to_vec()),
            prefix_len: Some(prefix_len),
            command: command_words,
            contract: selected.map(draft::fingerprint),
            editable: fallbacks_applied
                && builtin.is_none()
                && occurrences::editable(tokens, parsed),
            result: result_info,
            input,
            tokens: tokens.iter().map(token).collect(),
            origins: origins(tokens, parsed, injected),
            occurrences: fields,
            diagnostics,
            dependencies,
            overridden: parsed.map(|p| p.overridden_flags.clone()),
            fallbacks_applied,
            valid,
            pending: pending_messages,
            errors,
            warnings,
            refused,
            builtin,
            usage: record,
            draft: None,
            task: None,
            mode: None,
            original_argv: None,
            injected: None,
            wire: None,
            effect,
            requirements,
        }
    }
}

fn effective_usage_effect(tokens: &[TokenBinding], parsed: &ParseOutput) -> Option<String> {
    let mut flags = Vec::new();
    let mut args = Vec::new();
    for token in tokens {
        for role in &token.roles {
            match role {
                TokenRole::Flag { flag, .. } => flags.push(flag.as_ref()),
                TokenRole::Arg { arg, .. }
                | TokenRole::Sigil { arg, .. }
                | TokenRole::UnknownFlag {
                    bound_as: Some(arg),
                } => args.push(arg.as_ref()),
                _ => {}
            }
        }
    }
    parsed
        .cmd
        .effect_of(flags, args)
        .map(|eff| eff.as_str().to_string())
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
    let record = crate::interpret::usage_record_in(command, out, Some(tree), Some(headers))?;
    let value = nusage_plugin::value::to_json(&record).map_err(|e| e.to_string())?;
    if let Some(fields) = value.as_object() {
        // The trace adds argv checks even when the binding is incomplete.
        *pending = crate::route::pending(command, fields, Some(&[]));
    }
    Ok(value)
}

fn binding_task(
    tree: &CommandTree,
    path: &[String],
    script_prefix: Option<&CommandPath>,
    out: &ParseOutput,
    pending: &mut Vec<crate::route::Pending>,
) -> Result<Value, String> {
    let command = tree
        .commands
        .iter()
        .find(|c| c.path.words() == path && !matches!(c.execution, Execution::Group))
        .ok_or_else(|| format!("expected an invocable task command at `{}`", path.join(" ")))?;
    let record = crate::interpret::usage_record(command, out)?;
    let mut value = nusage_plugin::value::to_json(&record).map_err(|e| e.to_string())?;
    if let Some(prefix) = script_prefix
        && !prefix.is_root()
        && let Some(obj) = value.as_object_mut()
    {
        let mut full_cmd: Vec<Value> = prefix.words().iter().map(|w| json!(w)).collect();
        if let Some(existing) = obj.get("cmd").and_then(Value::as_array) {
            full_cmd.extend(existing.iter().cloned());
        }
        obj.insert("cmd".to_string(), Value::Array(full_cmd));
    }
    if let Some(fields) = value.as_object() {
        *pending = crate::route::pending(command, fields, Some(&[]));
    }
    Ok(value)
}

fn token(t: &TokenBinding) -> ExplainToken {
    let roles: Vec<_> = t
        .roles
        .iter()
        .map(|role| match role {
            TokenRole::Program => ExplainTokenRole::Program,
            TokenRole::Command { name } => ExplainTokenRole::Subcommand { name: name.clone() },
            TokenRole::Flag {
                flag,
                spelling,
                negated,
            } => ExplainTokenRole::Flag {
                name: flag.name.clone(),
                spelling: spelling.clone(),
                negated: *negated,
            },
            TokenRole::Value {
                flag,
                values,
                attached,
            } => ExplainTokenRole::Value {
                name: flag.name.clone(),
                values: values.clone(),
                attached: *attached,
            },
            TokenRole::Arg { arg, values } => ExplainTokenRole::Arg {
                name: arg.name.clone(),
                values: values.clone(),
            },
            TokenRole::Sigil { arg, sigil, values } => ExplainTokenRole::Sigil {
                name: arg.name.clone(),
                sigil: sigil.clone(),
                values: values.clone(),
            },
            TokenRole::Separator => ExplainTokenRole::Separator,
            TokenRole::Builtin { spelling } => ExplainTokenRole::Builtin {
                spelling: spelling.clone(),
            },
            TokenRole::ValueTerminator { ends } => {
                ExplainTokenRole::ValueTerminator { ends: ends.clone() }
            }
            TokenRole::ClauseSeparator { name } => {
                ExplainTokenRole::ClauseSeparator { name: name.clone() }
            }
            TokenRole::Restart => ExplainTokenRole::Restart,
            TokenRole::UnknownFlag { bound_as } => ExplainTokenRole::UnknownFlag {
                bound_as: bound_as.as_ref().map(|arg| arg.name.clone()),
            },
            TokenRole::Refused { reason } => ExplainTokenRole::Refused {
                reason: reason.clone(),
            },
            TokenRole::External => ExplainTokenRole::External,
            TokenRole::Unread => ExplainTokenRole::Unread,
            _ => ExplainTokenRole::Unknown,
        })
        .collect();
    ExplainToken {
        index: t.index,
        text: t.word.clone(),
        synthesized: t.synthesized,
        roles,
    }
}

/// A bare optional flag has a token but may take its value from `default_missing`.
/// Only count words supplying a value, attributing wrapper-injected selectors to `"wrapper"`.
fn origins(
    tokens: &[TokenBinding],
    parsed: Option<&ParseOutput>,
    injected: Option<&Range<usize>>,
) -> ExplainOrigins {
    let mut by_field: BTreeMap<(Option<usize>, &str, &String), Vec<usize>> = BTreeMap::new();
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
                .or_default()
                .push(token.index);
        }
    }
    let mut fields = ExplainOrigins::default();
    let clause = parsed.and_then(|out| out.cmd.clause.as_ref());
    if let (Some(out), Some(c)) = (parsed, clause) {
        let rows = out
            .clauses
            .get(&c.name)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, _)| {
                let mut origins = ExplainClauseOrigins::default();
                // Usage reports resolved scoped fallbacks but exposes no per-instance
                // origin map. Only a token can establish a concrete source here.
                if let Some(flags) = out.clause_flags.get(&c.name).and_then(|v| v.get(i)) {
                    for flag in flags.keys() {
                        origins
                            .flags
                            .insert(identifier(&flag.name).key, vec![ExplainOrigin::Unknown]);
                    }
                }
                origins
            })
            .collect();
        fields.clauses.insert(identifier(&c.name).key, rows);
    }
    for ((index, section, name), mut indices) in by_field {
        indices.dedup();
        let (wrapper_tokens, argv_tokens): (Vec<usize>, Vec<usize>) = indices
            .into_iter()
            .partition(|idx| injected.is_some_and(|range| range.contains(idx)));
        let mut sources = Vec::new();
        if !argv_tokens.is_empty() {
            sources.push(ExplainOrigin::Argv {
                tokens: argv_tokens,
            });
        }
        if !wrapper_tokens.is_empty() {
            sources.push(ExplainOrigin::Wrapper {
                tokens: wrapper_tokens,
            });
        }
        let key = identifier(name).key;
        if let (Some(c), Some(i)) = (clause, index) {
            if let Some(row) = fields
                .clauses
                .get_mut(&identifier(&c.name).key)
                .and_then(|rows| rows.get_mut(i))
            {
                let target = if section == "flags" {
                    &mut row.flags
                } else {
                    &mut row.args
                };
                target.insert(key, sources);
            }
        } else {
            let target = if section == "flags" {
                &mut fields.flags
            } else {
                &mut fields.args
            };
            target.insert(key, sources);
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
            let map = if section == "flags" {
                &mut fields.flags
            } else {
                &mut fields.args
            };
            let rows = map.entry(identifier(name).key).or_default();
            rows.extend(sources.iter().map(|origin| match origin {
                ValueOrigin::Default => ExplainOrigin::Default,
                ValueOrigin::DefaultMissing => ExplainOrigin::DefaultMissing,
                ValueOrigin::Env(name) => ExplainOrigin::Env { name: name.clone() },
                ValueOrigin::DefaultIf { selector, when } => ExplainOrigin::DefaultIf {
                    selector: selector.clone(),
                    when: when.clone(),
                },
                _ => ExplainOrigin::Unknown,
            }));
        }
    }
    fields
}
