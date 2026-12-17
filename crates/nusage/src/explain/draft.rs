//! An edited draft contains only explicit text occurrences. Only Usage can
//! decide what an emitted argument list means, including omitted values.
use super::{Occurrence, diagnostics, encode};
use crate::Diagnostic;
use nusage_model::CommandTree;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Draft {
    #[serde(default)]
    command: Vec<String>,
    fields: Vec<Occurrence>,
}

impl Draft {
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
        let fail = |mut diagnostics: Vec<Value>| {
            for d in &mut diagnostics {
                d["command"] = json!(command);
                if d.get("tokens").is_none() {
                    d["tokens"] = json!([]);
                }
            }
            let errors = diagnostics
                .iter()
                .map(|d| &d["message"])
                .collect::<Vec<_>>();
            Ok(
                json!({"argv":null, "prefix_len":null, "command":command,"draft":self,
                "tokens":[],"origins":{},"occurrences":[],"valid":false,"usage":null,
                "diagnostics":diagnostics,"errors":errors,"warnings":[],"pending":[],
                "fallbacks_applied":false,"refused":null,"builtin":null}),
            )
        };
        let Some(cmd) = tree
            .commands
            .iter()
            .find(|c| c.path.words() == command && command.starts_with(prefix))
        else {
            return fail(vec![diagnostics::issue(
                "unknown_command",
                "error",
                "Select a declared command under this target",
            )]);
        };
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
        report["draft"] = json!(self);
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
