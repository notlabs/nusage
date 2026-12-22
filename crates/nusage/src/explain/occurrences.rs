//! An occurrence is supplied text, never an effective value or a default.
use nusage_model::identifier;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use usage::parse::{ParseOutput, TokenBinding, TokenRole};

/// One explicit field occurrence stored in a portable [`super::Draft`].
///
/// `value` is `None` for a bare `value_optional` or `default_missing` flag occurrence supplied without an attached or detached value.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Occurrence {
    pub path: Vec<Value>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
}

/// One explicit occurrence recorded in an [`super::ExplainReport`], with its occurrence ordinal and argv token indices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainOccurrence {
    pub path: Vec<Value>,
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
    pub occurrence: usize,
    pub tokens: Vec<usize>,
}

impl ExplainOccurrence {
    pub(super) fn to_draft_occurrence(&self) -> Occurrence {
        Occurrence {
            path: self.path.clone(),
            value: self.value.clone(),
            owner: self.owner.clone(),
        }
    }
}

/// Evidence omits the owner for a field on the selected command.
pub(super) fn same_field(left: &ExplainOccurrence, right: &ExplainOccurrence) -> bool {
    left.owner == right.owner && left.path == right.path
}

/// Count the same canonical field for a draft and for Usage's token trace.
#[derive(Default)]
pub(super) struct Evidence {
    counts: std::collections::HashMap<(Option<Vec<String>>, Vec<Value>), usize>,
    pub fields: Vec<ExplainOccurrence>,
}

impl Evidence {
    pub fn push(&mut self, field: Occurrence, token: Option<usize>) -> usize {
        let count = self
            .counts
            .entry((field.owner.clone(), field.path.clone()))
            .or_default();
        let index = *count;
        *count += 1;
        self.fields.push(ExplainOccurrence {
            path: field.path,
            value: field.value,
            owner: field.owner,
            occurrence: index,
            tokens: token.into_iter().collect(),
        });
        index
    }
}

/// Retain raw argv for restarts, shadowed flags, ignored switch text, and opaque tails.
pub(super) fn editable(tokens: &[TokenBinding], parsed: Option<&ParseOutput>) -> bool {
    let Some(parsed) = parsed else { return false };
    let mut depth = 0;
    let mut roles = tokens
        .iter()
        .flat_map(|t| t.roles.iter().map(move |role| (t, role)))
        .peekable();
    while let Some((token, role)) = roles.next() {
        match role {
            TokenRole::Command { .. } => depth += 1,
            TokenRole::Flag { flag, spelling, .. } => {
                // A descendant can shadow a parent's spelling. The selected
                // command's public signature omits the shadowed declaration.
                if !flag.global
                    && parsed
                        .cmds
                        .iter()
                        .skip(depth + 1)
                        .any(|c| c.flags.iter().any(|f| f.name == flag.name))
                {
                    return false;
                }
                if flag.arg.is_some()
                    && !matches!(roles.peek(), Some((_, TokenRole::Value { flag: f, values, .. })) if f.name == flag.name && !values.is_empty())
                    && !(flag.value_optional || flag.default_missing.is_some())
                {
                    return false;
                }
                // Usage ignores attached text on a presence-only switch.
                // Re-emitting --force=false as --force would hide that text.
                if flag.arg.is_none()
                    && !flag.bool_value
                    && token
                        .word
                        .strip_prefix(spelling)
                        .is_some_and(|tail| tail.starts_with('='))
                {
                    return false;
                }
            }
            TokenRole::External
            | TokenRole::Restart
            | TokenRole::Unread
            | TokenRole::Refused { .. }
            | TokenRole::UnknownFlag { bound_as: None } => return false,
            _ => {}
        }
    }
    true
}

pub(super) fn path(section: &str, name: &str, clause: Option<(&str, usize)>) -> Vec<Value> {
    let mut path = vec![];
    if let Some((name, index)) = clause {
        path.extend([json!("clauses"), json!(identifier(name).key), json!(index)]);
    }
    path.extend([json!(section), json!(identifier(name).key)]);
    path
}

/// Clause separators are parser events, including implicit boundaries.
/// A bundled count has one role per occurrence, even on a single token.
pub(super) fn collect(
    tokens: &[TokenBinding],
    parsed: Option<&ParseOutput>,
) -> Vec<ExplainOccurrence> {
    let mut evidence = Evidence::default();
    let mut row = 0;
    let mut depth = 0;
    let mut stream = tokens
        .iter()
        .flat_map(|t| t.roles.iter().map(move |role| (t, role)))
        .peekable();
    while let Some((token, role)) = stream.next() {
        let (section, name, values): (&str, &String, Vec<Option<String>>) = match role {
            TokenRole::Command { .. } => {
                depth += 1;
                continue;
            }
            TokenRole::ClauseSeparator { .. } => {
                row += 1;
                continue;
            }
            TokenRole::Arg { arg, values } | TokenRole::Sigil { arg, values, .. } => (
                "args",
                &arg.name,
                values.iter().cloned().map(Some).collect(),
            ),
            TokenRole::UnknownFlag {
                bound_as: Some(arg),
            } => ("args", &arg.name, vec![Some(token.word.clone())]),
            TokenRole::Value { flag, values, .. } => (
                "flags",
                &flag.name,
                values.iter().cloned().map(Some).collect(),
            ),
            TokenRole::Flag { flag, negated, .. } if flag.arg.is_none() => {
                let value = if flag.count {
                    "1".into()
                } else if flag.bool_value
                    && let Some((_, raw)) = token.word.split_once('=')
                {
                    match raw {
                        "true" => (!negated).to_string(),
                        "false" => negated.to_string(),
                        _ => raw.to_owned(),
                    }
                } else {
                    (!negated).to_string()
                };
                ("flags", &flag.name, vec![Some(value)])
            }
            TokenRole::Flag { flag, .. }
                if flag.arg.is_some()
                    && (flag.value_optional || flag.default_missing.is_some())
                    && !matches!(stream.peek(), Some((_, TokenRole::Value { flag: f, values, .. })) if f.name == flag.name && !values.is_empty()) =>
            {
                ("flags", &flag.name, vec![None])
            }
            _ => continue,
        };
        let clause = parsed.and_then(|out| {
            out.cmd
                .clause
                .as_ref()
                .filter(|_| crate::route::scoped(out, section, name))
        });
        let path = path(section, name, clause.map(|c| (c.name.as_str(), row)));
        let owner = parsed.and_then(|out| {
            let idx = out.cmds.iter().take(depth + 1).rposition(|cmd| {
                if section == "flags" {
                    cmd.flags.iter().any(|f| f.name == *name && !f.global)
                } else {
                    cmd.args.iter().any(|a| a.name == *name)
                }
            })?;
            (clause.is_none() && idx + 1 < out.cmds.len()).then(|| {
                out.cmds
                    .iter()
                    .skip(1)
                    .take(idx)
                    .map(|cmd| cmd.name.clone())
                    .collect::<Vec<_>>()
            })
        });
        for value in values {
            evidence.push(
                Occurrence {
                    path: path.clone(),
                    value,
                    owner: owner.clone(),
                },
                Some(token.index),
            );
        }
    }
    evidence.fields
}
