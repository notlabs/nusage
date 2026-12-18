//! An occurrence is supplied text, never an effective value or a default.
use nusage_model::identifier;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use usage::parse::{ParseOutput, TokenBinding, TokenRole};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct Occurrence {
    pub path: Vec<Value>,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
}

/// Evidence omits the owner for a field on the selected command.
pub(super) fn same_field(left: &Value, right: &Value) -> bool {
    left["owner"] == right["owner"] && left["path"] == right["path"]
}

/// Count the same canonical field for a draft and for Usage's token trace.
#[derive(Default)]
pub(super) struct Evidence {
    counts: std::collections::HashMap<(Option<Vec<String>>, Vec<Value>), usize>,
    pub fields: Vec<Value>,
}

impl Evidence {
    pub fn push(&mut self, field: Occurrence, token: Option<usize>) -> usize {
        let mut item = json!(field);
        let count = self.counts.entry((field.owner, field.path)).or_default();
        let index = *count;
        *count += 1;
        item["occurrence"] = json!(index);
        item["tokens"] = json!(token.as_slice());
        self.fields.push(item);
        index
    }
}

/// Retain raw argv for bare optional flags, restarts and opaque tails.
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
                    && !matches!(roles.peek(), Some((_, TokenRole::Value {flag:f,..})) if f.name == flag.name)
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
pub(super) fn collect(tokens: &[TokenBinding], parsed: Option<&ParseOutput>) -> Vec<Value> {
    let mut evidence = Evidence::default();
    let mut row = 0;
    let mut depth = 0;
    for token in tokens {
        for role in &token.roles {
            let (section, name, values) = match role {
                TokenRole::Command { .. } => {
                    depth += 1;
                    continue;
                }
                TokenRole::ClauseSeparator { .. } => {
                    row += 1;
                    continue;
                }
                TokenRole::Arg { arg, values } | TokenRole::Sigil { arg, values, .. } => {
                    ("args", &arg.name, values.clone())
                }
                TokenRole::UnknownFlag {
                    bound_as: Some(arg),
                } => ("args", &arg.name, vec![token.word.clone()]),
                TokenRole::Value { flag, values, .. } => ("flags", &flag.name, values.clone()),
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
                    ("flags", &flag.name, vec![value])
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
    }
    evidence.fields
}
