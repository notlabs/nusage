//! A draft stores explicit text occurrences. Usage binds the emitted arguments.
use super::{Occurrence, diagnostics, encode};
use crate::{Diagnostic, MiseContext};
use nusage_model::CommandTree;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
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
        context: &mut Option<MiseContext>,
    ) -> Result<Value, Diagnostic> {
        if let Some(task) = crate::task_surface::Surface::resolve(target, context.as_ref())? {
            let tree = task.tree()?;
            if context.is_none() {
                *context = Some(task.snapshot());
            }
            return self.preview(&tree, &[], |args| task.explain(args));
        }
        let facts = context
            .as_ref()
            .map(MiseContext::spec_context)
            .unwrap_or_default();
        let (root, prefix) = crate::calls::place_in_tree(target)?;
        let path = if self.command.is_empty() {
            prefix.clone()
        } else {
            nusage_model::CommandPath(self.command.clone())
        };
        let mut asm =
            nusage_spec::declare_for_record(&root, &nusage_spec::Texts::new(), &facts, &path)?;
        crate::route::prepare_choices(&mut asm, false);
        let tree = nusage_model::model_with_context(&asm, Some(&facts))?;
        self.preview(&tree, prefix.words(), |args| {
            super::script(target, args, &facts)
        })
    }

    /// Only the checked words cross into planning or live execution.
    pub(crate) fn words(
        &self,
        target: &Path,
        context: &mut Option<MiseContext>,
    ) -> Result<Vec<String>, String> {
        let report = self
            .for_target(target, context)
            .map_err(|e| e.to_string())?;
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

    fn evidence(&self) -> Vec<Value> {
        let mut counts = HashMap::new();
        self.fields
            .iter()
            .map(|field| {
                let index = counts.entry((&field.owner, &field.path)).or_insert(0usize);
                let mut item = json!(field);
                item["tokens"] = json!([]);
                item["occurrence"] = json!(*index);
                *index += 1;
                item
            })
            .collect()
    }

    pub(crate) fn preview(
        &self,
        tree: &CommandTree,
        prefix: &[String],
        explain: impl FnOnce(&[String]) -> Result<Value, Diagnostic>,
    ) -> Result<Value, Diagnostic> {
        let fields = self.evidence();
        let command = if self.command.is_empty() {
            prefix
        } else {
            self.command.as_slice()
        };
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
        let mut typed = diagnostics::types(cmd, &fields);
        let words = match encode::encode(cmd, &self.fields) {
            Ok(words) => words,
            Err(mut issues) => {
                for item in &mut issues {
                    if let Some(field) = fields.iter().find(|f| {
                        f["path"] == item["path"] && f["occurrence"] == item["occurrence"]
                    }) {
                        diagnostics::locate(item, field);
                    }
                }
                issues.append(&mut typed);
                issues.extend(diagnostics::repetitions(cmd, &fields));
                return fail(issues);
            }
        };
        let Some(args) = words.strip_prefix(prefix) else {
            return fail(vec![diagnostics::issue(
                "wrong_prefix",
                "error",
                "Ancestor arguments require the root target",
            )]);
        };
        let mut report = explain(args)?;
        report["draft"] = draft;
        let mut extra = vec![];
        let found = report["occurrences"].as_array().unwrap().as_slice();
        // Compare by field and occurrence, not by overall order. The encoder
        // puts named arguments before positionals and keeps each row intact.
        if report["valid"] != false && report["fallbacks_applied"] == true {
            if report["command"] != json!(command) {
                extra.push(diagnostics::issue(
                    "command_changed",
                    "error",
                    "Arguments selected a different command",
                ));
            }
            for field in &fields {
                if !found.iter().any(|f| {
                    f["path"] == field["path"]
                        && f["occurrence"] == field["occurrence"]
                        && f["value"] == field["value"]
                        && (field["owner"].is_null()
                            || f["owner"] == field["owner"]
                            || (f["owner"].is_null() && field["owner"] == json!(command)))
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
        } else {
            // A hard refusal may stop the parser before unrelated typed fields.
            for d in typed {
                if !report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|seen| {
                        seen["path"] == d["path"]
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
