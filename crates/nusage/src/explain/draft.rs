//! A draft stores explicit text occurrences. Usage binds the emitted arguments.

use super::diagnostics::{self, ExplainDiagnostic};
use super::occurrences::{Occurrence, same_field};
use super::{EXPLAIN_REPORT_SCHEMA_VERSION, ExplainOrigins, ExplainReport, encode};
use crate::{Diagnostic, MiseContext};
use nusage_model::{Command, CommandTree};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

/// Input draft payload parsed from `--draft` or `--draft-json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    #[serde(default)]
    pub command: Vec<String>,
    pub fields: Vec<Occurrence>,
    #[serde(default)]
    pub version: Option<u8>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub contract: Option<String>,
}

/// Persisted version-1 draft emitted inside an [`ExplainReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedDraft {
    pub version: u8,
    pub command: Vec<String>,
    pub fields: Vec<Occurrence>,
    pub contract: Option<String>,
    pub parent: Option<String>,
    pub id: String,
}

// Fingerprints describe input semantics. They are never authority to run a
// command. Host facts and the target must be supplied again by the caller.
pub(super) fn fingerprint(cmd: &nusage_model::Command) -> String {
    digest(&json!([
        cmd.path,
        cmd.usage,
        cmd.positionals,
        cmd.flags,
        cmd.input
    ]))
}

fn digest(value: &Value) -> String {
    blake3::hash(value.to_string().as_bytes())
        .to_hex()
        .to_string()
}

/// Keep environment defaults out of the draft the application may persist.
pub(crate) fn attach(report: &mut ExplainReport) {
    report.draft = None;
    let Some(command) = report.command.as_deref() else {
        return;
    };
    if report.builtin.is_some()
        || report.refused.is_some()
        || !report.fallbacks_applied
        || !report.editable
    {
        return;
    }
    let fields: Vec<Occurrence> = report
        .occurrences
        .iter()
        .map(|o| o.to_draft_occurrence())
        .collect();
    report.draft = Some(saved(command, report.contract.as_deref(), &fields, None));
}

fn saved(
    command: &[String],
    contract: Option<&str>,
    fields: &[Occurrence],
    prior: Option<&Draft>,
) -> SavedDraft {
    let mut parent = prior.and_then(|d| d.parent.clone());
    let mut pre = json!({
        "version": 1,
        "command": command,
        "fields": fields,
        "contract": contract,
        "parent": parent,
    });
    let mut id = digest(&pre);
    if let Some(prior_id) = prior.and_then(|d| d.id.as_ref())
        && prior_id != &id
    {
        parent = Some(prior_id.clone());
        pre["parent"] = json!(prior_id);
        id = digest(&pre);
    }
    SavedDraft {
        version: 1,
        command: command.to_vec(),
        fields: fields.to_vec(),
        contract: contract.map(str::to_string),
        parent,
        id,
    }
}

impl Draft {
    pub(crate) fn read(file: Option<&Path>, inline: Option<&str>) -> Result<Option<Self>, String> {
        let text = match (file, inline) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => return Err("pass either --draft or --draft-json".into()),
            (Some(file), None) => {
                std::fs::read_to_string(file).map_err(|why| format!("{}: {why}", file.display()))?
            }
            (None, Some(text)) => text.to_owned(),
        };
        let draft: Self =
            serde_json::from_str(&text).map_err(|why| format!("invalid draft: {why}"))?;
        if draft.version.is_some_and(|v| v != 1) {
            return Err("unsupported draft version".into());
        }
        for field in &draft.fields {
            if field.path.len() < 2
                || !field
                    .path
                    .iter()
                    .all(|seg| seg.is_string() || seg.as_u64().is_some())
            {
                return Err(
                    "invalid draft: each field path must contain at least 2 string or non-negative integer segments"
                        .into(),
                );
            }
        }
        Ok(Some(draft))
    }

    pub(crate) fn for_target(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
    ) -> Result<ExplainReport, Diagnostic> {
        self.for_target_in_env(target, context, task, None)
    }

    pub(crate) fn for_target_in_env(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<ExplainReport, Diagnostic> {
        if let Some(task) = task {
            return self.for_task(task).map(|(report, _)| report);
        }
        let mut facts = context.map(MiseContext::spec_context).unwrap_or_default();
        if facts.usage_env.is_none()
            && let Some(vars) = env
        {
            facts.usage_env = Some(vars.clone());
        }
        let (tree, prefix) = crate::route::script_tree(target, &facts, Some(&self.command))?;
        self.preview(&tree, prefix.words(), |args| {
            super::script(target, args, &facts)
        })
    }

    fn command_or<'a>(&'a self, prefix: &'a [String]) -> &'a [String] {
        if self.command.is_empty() {
            prefix
        } else {
            &self.command
        }
    }

    fn for_task(
        &self,
        task: crate::task_surface::Surface,
    ) -> Result<(ExplainReport, Option<Command>), Diagnostic> {
        let (tree, prefix) = task.tree(Some(&self.command))?;
        let report = self.preview(&tree, prefix.words(), |args| task.explain(args))?;
        let selected = self.command_or(prefix.words());
        let cmd = tree
            .commands
            .into_iter()
            .find(|c| c.path.words() == selected);
        Ok((report, cmd))
    }

    /// Only observation passes the checked task words through the Mise CLI.
    pub(crate) fn mise_words(
        &self,
        task: crate::task_surface::Surface,
    ) -> Result<Vec<String>, String> {
        let (report, cmd) = self.for_task(task).map_err(|e| e.to_string())?;
        let file = report.task.as_ref().is_some_and(|t| t.file.is_some());
        let args = Self::checked_words(report)?;
        crate::task::for_observed_run(args, &cmd.ok_or("missing task command")?, file)
    }

    pub(crate) fn words(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
    ) -> Result<Vec<String>, String> {
        self.words_in_env(target, context, task, None)
    }

    pub(crate) fn words_in_env(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Vec<String>, String> {
        let report = self
            .for_target_in_env(target, context, task, env)
            .map_err(|e| e.to_string())?;
        Self::checked_words(report)
    }

    /// Only the checked words cross into planning or live execution.
    fn checked_words(report: ExplainReport) -> Result<Vec<String>, String> {
        if report.valid == Some(false) || !report.fallbacks_applied || report.builtin.is_some() {
            let diagnostics = serde_json::to_string(&report.diagnostics).unwrap_or_default();
            return Err(format!("invalid draft: {diagnostics}"));
        }
        let prefix = report.prefix_len.ok_or("missing argument prefix")?;
        let argv = report.argv.ok_or("missing argument vector")?;
        Ok(argv.into_iter().skip(prefix).collect())
    }

    pub(crate) fn preview(
        &self,
        tree: &CommandTree,
        prefix: &[String],
        explain: impl FnOnce(&[String]) -> Result<ExplainReport, Diagnostic>,
    ) -> Result<ExplainReport, Diagnostic> {
        let command = self.command_or(prefix);
        let selected = tree
            .commands
            .iter()
            .find(|c| c.path.words() == command && command.starts_with(prefix));
        let contract = selected.map(fingerprint);
        // A refusal or a command change must not destroy the editable input.
        // Keep the old fingerprint on stale drafts until explicitly rebound.
        let draft = saved(
            command,
            self.contract.as_deref().or(contract.as_deref()),
            &self.fields,
            Some(self),
        );
        let fail = |mut diagnostics: Vec<ExplainDiagnostic>| {
            for d in &mut diagnostics {
                d.command = Some(command.to_vec());
            }
            let errors = diagnostics
                .iter()
                .filter(|d| d.severity == "error")
                .map(|d| d.message.clone())
                .collect::<Vec<_>>();
            let warnings = diagnostics
                .iter()
                .filter(|d| d.severity == "warning")
                .map(|d| d.message.clone())
                .collect::<Vec<_>>();
            Ok(ExplainReport {
                schema_version: EXPLAIN_REPORT_SCHEMA_VERSION,
                argv: None,
                prefix_len: None,
                command: Some(command.to_vec()),
                contract: contract.clone(),
                editable: true,
                result: None,
                input: selected.and_then(super::ExplainInput::from_command),
                tokens: Vec::new(),
                origins: ExplainOrigins::default(),
                occurrences: Vec::new(),
                diagnostics,
                dependencies: Vec::new(),
                overridden: None,
                fallbacks_applied: false,
                valid: Some(false),
                pending: Vec::new(),
                errors,
                warnings,
                refused: None,
                builtin: None,
                usage: None,
                draft: Some(draft.clone()),
                task: None,
                mode: None,
                original_argv: None,
                injected: None,
                wire: None,
                effect: selected.and_then(|c| super::ExplainEffect::from_command(c, None)),
                requirements: selected.map(|c| c.requirements.clone()).unwrap_or_default(),
            })
        };
        let Some(cmd) = selected else {
            return fail(vec![diagnostics::issue(
                "unknown_command",
                "error",
                "Select a declared command under this target",
            )]);
        };
        if self.contract.is_some() && self.contract != contract {
            let mut issue = diagnostics::issue(
                "stale_contract",
                "error",
                "The input contract changed. Inspect the new declaration before rebinding these fields.",
            );
            issue.fields = encode::stale_resolutions(tree, cmd, &self.fields);
            return fail(vec![issue]);
        }
        let (fields, encoded) = encode::encode(tree, cmd, &self.fields);
        let mut typed = diagnostics::types(Some(tree), cmd, &fields, None);
        let words = match encoded {
            Ok(words) => words,
            Err(mut issues) => {
                issues.append(&mut typed);
                issues.extend(diagnostics::repetitions(Some(tree), cmd, &fields));
                return fail(issues);
            }
        };
        let Some(args) = words.argv.strip_prefix(prefix) else {
            return fail(vec![diagnostics::issue(
                "wrong_prefix",
                "error",
                "Ancestor arguments require the root target",
            )]);
        };
        let mut report = explain(args)?;
        report.draft = Some(draft);
        let mut extra = words.collisions(&report, &fields);
        // Compare by field and occurrence, not by overall order. The encoder
        // puts named arguments before positionals and keeps each row intact.
        if extra.is_empty() && report.valid != Some(false) && report.fallbacks_applied {
            if report.command.as_deref() != Some(command) {
                extra.push(diagnostics::issue(
                    "command_changed",
                    "error",
                    "Arguments selected a different command",
                ));
            }
            for field in &fields {
                if !report.occurrences.iter().any(|f| {
                    same_field(f, field)
                        && f.occurrence == field.occurrence
                        && f.value == field.value
                }) {
                    let mut issue = diagnostics::issue(
                        "field_changed",
                        "error",
                        "Usage did not bind this value to the requested field",
                    );
                    diagnostics::locate(&mut issue, field);
                    extra.push(issue);
                }
            }
            if extra.is_empty() && report.occurrences.len() != fields.len() {
                extra.push(diagnostics::issue(
                    "extra_fields",
                    "error",
                    "The emitted words introduced additional fields",
                ));
            }
        } else {
            // A hard refusal may stop the parser before unrelated typed fields.
            for d in typed {
                if !report.diagnostics.iter().any(|seen| {
                    seen.owner == d.owner
                        && seen.path == d.path
                        && seen.occurrence == d.occurrence
                        && seen.code == d.code
                }) {
                    extra.push(d);
                }
            }
        }
        for mut issue in extra {
            issue.command = Some(command.to_vec());
            report.errors.push(issue.message.clone());
            report.diagnostics.push(issue);
            report.valid = Some(false);
            report.usage = None;
        }
        Ok(report)
    }
}
