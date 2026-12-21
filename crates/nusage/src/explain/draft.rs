//! A draft stores explicit text occurrences. Usage binds the emitted arguments.
use super::{Occurrence, diagnostics, encode, occurrences::same_field};
use crate::{Diagnostic, MiseContext};
use nusage_model::{Command, CommandTree};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draft {
    #[serde(default)]
    command: Vec<String>,
    fields: Vec<Occurrence>,
    #[serde(default)]
    version: Option<u8>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    contract: Option<String>,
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
pub(crate) fn attach(report: &mut Value) {
    report["draft"] = Value::Null;
    if report["command"].is_null()
        || report["contract"].is_null()
        || !report["builtin"].is_null()
        || !report["refused"].is_null()
        || report["fallbacks_applied"] != true
        || report["editable"] != true
    {
        return;
    }
    let Ok(fields) = serde_json::from_value::<Vec<Occurrence>>(report["occurrences"].clone())
    else {
        return;
    };
    report["draft"] = saved(&report["command"], &report["contract"], &fields, None);
}

fn saved(command: &Value, contract: &Value, fields: &[Occurrence], prior: Option<&Draft>) -> Value {
    let mut draft = json!({"version":1,"command":command,"fields":fields,"contract":contract,
        "parent":prior.and_then(|d|d.parent.as_deref())});
    let mut id = digest(&draft);
    if let Some(parent) = prior.and_then(|d| d.id.as_ref())
        && parent != &id
    {
        draft["parent"] = json!(parent);
        id = digest(&draft);
    }
    draft["id"] = json!(id);
    draft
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
        Ok(Some(draft))
    }

    pub(crate) fn for_target(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
    ) -> Result<Value, Diagnostic> {
        if let Some(task) = task {
            return self.for_task(task).map(|(report, _)| report);
        }
        let facts = context.map(MiseContext::spec_context).unwrap_or_default();
        let (tree, prefix, headers) =
            crate::route::script_tree(target, &facts, Some(&self.command))?;
        self.preview(&tree, prefix.words(), Some(&headers), |args| {
            super::script(target, args, &facts)
        })
    }

    pub(crate) fn command(&self) -> &[String] {
        &self.command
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
    ) -> Result<(Value, Option<Command>), Diagnostic> {
        let (tree, prefix, headers) = task.tree(Some(&self.command))?;
        let report = self.preview(&tree, prefix.words(), Some(&headers), |args| {
            task.explain(args)
        })?;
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
        let file = !report["task"]["file"].is_null();
        let args = Self::checked_words(report)?;
        crate::task::for_observed_run(args, &cmd.ok_or("missing task command")?, file)
    }

    pub(crate) fn words(
        &self,
        target: &Path,
        context: Option<&MiseContext>,
        task: Option<crate::task_surface::Surface>,
    ) -> Result<Vec<String>, String> {
        let report = self
            .for_target(target, context, task)
            .map_err(|e| e.to_string())?;
        Self::checked_words(report)
    }

    /// Only the checked words cross into planning or live execution.
    fn checked_words(report: Value) -> Result<Vec<String>, String> {
        if report["valid"] == false
            || report["fallbacks_applied"] != true
            || !report["builtin"].is_null()
        {
            return Err(format!("invalid draft: {}", report["diagnostics"]));
        }
        let prefix = report["prefix_len"]
            .as_u64()
            .ok_or("missing argument prefix")? as usize;
        serde_json::from_value::<Vec<String>>(report["argv"].clone())
            .map(|args| args.into_iter().skip(prefix).collect())
            .map_err(|why| why.to_string())
    }

    pub(crate) fn preview(
        &self,
        tree: &CommandTree,
        prefix: &[String],
        headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
        explain: impl FnOnce(&[String]) -> Result<Value, Diagnostic>,
    ) -> Result<Value, Diagnostic> {
        let command = self.command_or(prefix);
        let selected = tree
            .commands
            .iter()
            .find(|c| c.path.words() == command && command.starts_with(prefix));
        let contract = selected.map(fingerprint);
        // A refusal or a command change must not destroy the editable input.
        // Keep the old fingerprint on stale drafts until explicitly rebound.
        let draft = saved(
            &json!(command),
            &json!(self.contract.as_ref().or(contract.as_ref())),
            &self.fields,
            Some(self),
        );
        let fail = |mut diagnostics: Vec<Value>| {
            for d in &mut diagnostics {
                d["command"] = json!(command);
                if d.get("tokens").is_none() {
                    d["tokens"] = json!([]);
                }
            }
            let errors = diagnostics
                .iter()
                .filter(|d| d["severity"] == "error")
                .map(|d| &d["message"])
                .collect::<Vec<_>>();
            let warnings = diagnostics
                .iter()
                .filter(|d| d["severity"] == "warning")
                .map(|d| &d["message"])
                .collect::<Vec<_>>();
            Ok(
                json!({"argv":null, "prefix_len":null, "command":command,"contract":contract,"draft":draft,
                "tokens":[],"origins":{},"occurrences":[],"valid":false,"usage":null,
                "editable":true,"dependencies":[],"result":null,"overridden":null,
                "diagnostics":diagnostics,"errors":errors,"warnings":warnings,"pending":[],
                "fallbacks_applied":false,"refused":null,"builtin":null}),
            )
        };
        let Some(cmd) = selected else {
            return fail(vec![diagnostics::issue(
                "unknown_command",
                "error",
                "Select a declared command under this target",
            )]);
        };
        if self.contract.is_some() && self.contract != contract {
            return fail(vec![diagnostics::issue(
                "stale_contract",
                "error",
                "The input contract changed. Inspect the new declaration before rebinding these fields.",
            )]);
        }
        let (fields, encoded) = encode::encode(tree, cmd, &self.fields);
        let mut typed = diagnostics::types(Some(cmd), None, &fields, Some(tree), headers);
        let words = match encoded {
            Ok(words) => words,
            Err(mut issues) => {
                issues.append(&mut typed);
                issues.extend(diagnostics::repetitions(cmd, &fields));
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
        report["draft"] = draft;
        let mut extra = words.collisions(&report, &fields);
        let found = report["occurrences"].as_array().unwrap().as_slice();
        // Compare by field and occurrence, not by overall order. The encoder
        // puts named arguments before positionals and keeps each row intact.
        if extra.is_empty() && report["valid"] != false && report["fallbacks_applied"] == true {
            if report["command"] != json!(command) {
                extra.push(diagnostics::issue(
                    "command_changed",
                    "error",
                    "Arguments selected a different command",
                ));
            }
            for field in &fields {
                if !found.iter().any(|f| {
                    same_field(f, field)
                        && f["occurrence"] == field["occurrence"]
                        && f["value"] == field["value"]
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
            if extra.is_empty() && found.len() != fields.len() {
                extra.push(diagnostics::issue(
                    "extra_fields",
                    "error",
                    "The emitted words introduced additional fields",
                ));
            }
        }
        // Always retain caller type diagnostics even when reconstruction succeeds
        // (e.g. wrapper selector injection or a hard refusal that stopped Usage early).
        if report["builtin"].is_null() {
            for d in typed {
                if !report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|seen| {
                        same_field(seen, &d)
                            && seen["occurrence"] == d["occurrence"]
                            && seen["code"] == d["code"]
                    })
                {
                    extra.push(d);
                }
            }
        }
        for mut issue in extra {
            issue["command"] = json!(command);
            report["errors"]
                .as_array_mut()
                .unwrap()
                .push(issue["message"].clone());
            report["diagnostics"].as_array_mut().unwrap().push(issue);
            report["valid"] = json!(false);
            report["usage"] = Value::Null;
        }
        Ok(report)
    }
}
