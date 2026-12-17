//! Keep the parser's evidence when it exists. Never recover a path by parsing prose.
use super::occurrences::path;
use nusage_model::{Command, Param, ParamKind, identifier, value_from_text};
use serde_json::{Value, json};
use usage::error::UsageErr;

pub(super) fn deferred(
    check: &crate::route::Pending,
    fields: &[Value],
    command: Option<&Command>,
) -> Value {
    use crate::route::Pending;
    let Pending::Field {
        row,
        section,
        key,
        lookup,
    } = check
    else {
        return issue("mount", "pending", check.message());
    };
    let mut item = issue(
        if *lookup { "lookup" } else { "dynamic_choices" },
        "pending",
        check.message(),
    );
    let path = match row {
        Some((clause, i)) => json!(["clauses", clause, i, section, key]),
        None => json!([section, key]),
    };
    let p = command.and_then(|cmd| param(cmd, path.as_array()?));
    if *lookup && let Some(p) = p {
        item["providers"] = json!(
            p.task_types
                .iter()
                .map(|t| json!({
                    "task":t.task,"lookup":t.lookup,"search":t.search.is_some()
                }))
                .collect::<Vec<_>>()
        );
    }
    let choices = p
        .and_then(|p| p.argument())
        .and_then(|a| a.choices.as_ref());
    let affected = fields
        .iter()
        .filter(|f| {
            f["path"] == path
                && (*lookup
                    || !choices.is_some_and(|c| f["value"].as_str().is_some_and(|v| c.matches(v))))
        })
        .collect::<Vec<_>>();
    if let [field] = affected.as_slice() {
        locate(&mut item, field);
    } else {
        item["tokens"] = json!(
            affected
                .iter()
                .filter_map(|f| f["tokens"].as_array())
                .flatten()
                .collect::<Vec<_>>()
        );
    }
    item["path"] = path;
    item
}

pub(crate) fn issue(code: &str, severity: &str, message: impl ToString) -> Value {
    json!({"code":code,"severity":severity,"message":message.to_string(),"tokens":[]})
}

pub(super) fn locate(issue: &mut Value, field: &Value) {
    for name in ["path", "tokens", "occurrence", "owner", "value"] {
        if let Some(value) = field.get(name) {
            issue[name] = value.clone();
        }
    }
}

/// A refused flag can retain its declaration even when the value has no token role.
pub(super) fn refusal(why: &str, tokens: &[usage::parse::TokenBinding], fields: &[Value]) -> Value {
    use usage::parse::TokenRole;
    let mut item = issue("refused", "error", why);
    if let Some(t) = tokens.iter().find(|t| {
        t.roles
            .iter()
            .any(|r| matches!(r, TokenRole::Refused { .. }))
    }) {
        item["tokens"] = json!([t.index]);
        return item;
    }
    let Some((i, token)) = tokens
        .iter()
        .enumerate()
        .rfind(|(_, t)| !t.roles.is_empty())
    else {
        return item;
    };
    if let Some(TokenRole::Flag { flag, .. }) = token.roles.last()
        && flag.arg.as_ref().is_some_and(|a| a.required)
    {
        let target = json!(path("flags", &flag.name, None));
        item["occurrence"] = json!(fields.iter().filter(|f| f["path"] == target).count());
        item["path"] = target;
        item["tokens"] = json!([token.index]);
        if let Some((_, raw)) = token.word.split_once('=') {
            item["value"] = json!(raw);
        } else if let Some(value) = tokens.get(i + 1) {
            item["value"] = json!(value.word);
            item["tokens"] = json!([value.index]);
        }
    }
    item
}

pub(super) fn native(error: &UsageErr, out: &usage::parse::ParseOutput, fields: &[Value]) -> Value {
    use UsageErr::*;
    let arg = |name: &str| Some(path("args", name, None));
    let flag = |name: &str| Some(path("flags", name, None));
    let (code, target) = match error {
        MissingFlag(name) => ("missing_flag", flag(name)),
        MissingArg(name) => ("missing_arg", arg(name)),
        DuplicateFlag(name) => ("duplicate_flag", flag(name)),
        MissingClauseArg {
            clause,
            instance,
            arg,
        } => (
            "missing_clause_arg",
            Some(path(
                "args",
                arg,
                Some((clause, instance.saturating_sub(1))),
            )),
        ),
        VarArgTooFew { name, .. } => ("too_few", arg(name)),
        VarArgTooMany { name, .. } => ("too_many", arg(name)),
        VarFlagTooFew { name, .. } => ("too_few", flag(name)),
        VarFlagTooMany { name, .. } => ("too_many", flag(name)),
        ArgRequiresDoubleDash(name) => ("requires_separator", arg(name)),
        MissingSubcommand(..) => ("missing_subcommand", None),
        MissingGroup { group, .. } => {
            let mut item = issue("missing_group", "error", error);
            item["group"] = json!(group);
            return item;
        }
        InvalidFlag { token, .. } => {
            // Usage also uses this variant for conflicting positionals.
            if let Some(decl) = out.available_flags.get(token) {
                ("invalid_flag", flag(&decl.name))
            } else if out
                .cmds
                .iter()
                .any(|c| c.args.iter().any(|a| a.name == *token))
            {
                ("invalid_arg", arg(token))
            } else {
                ("invalid_flag", flag(token.trim_start_matches('-')))
            }
        }
        InvalidValue { name, value, .. } => {
            let mut item = issue("invalid_value", "error", error);
            let key = identifier(name).key;
            let mut matches = fields.iter().filter(|f| {
                f["value"] == *value
                    && f["path"]
                        .as_array()
                        .and_then(|p| p.last())
                        .is_some_and(|k| k == &key)
            });
            if let Some(field) = matches.next()
                && matches.next().is_none()
            {
                locate(&mut item, field);
            }
            return item;
        }
        _ => ("usage", None),
    };
    let mut item = issue(code, "error", error);
    if let Some(target) = target {
        item["path"] = json!(target);
        let matches = fields
            .iter()
            .filter(|f| f["path"] == item["path"])
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            locate(&mut item, matches[0]);
        } else {
            item["tokens"] = json!(
                matches
                    .iter()
                    .filter_map(|f| f["tokens"].as_array())
                    .flatten()
                    .collect::<Vec<_>>()
            );
        }
    }
    item
}

pub(super) fn param<'a>(cmd: &'a Command, path: &[Value]) -> Option<&'a Param> {
    let (row, section, key) = match path {
        [s, k] => (false, s, k),
        [scope, name, index, s, k]
            if scope == "clauses"
                && index.is_u64()
                && cmd
                    .clause
                    .as_ref()
                    .is_some_and(|c| name == &identifier(c).key) =>
        {
            (true, s, k)
        }
        _ => return None,
    };
    let params = match section.as_str()? {
        "args" => &cmd.positionals,
        "flags" => &cmd.flags,
        _ => return None,
    };
    params.iter().find(|p| p.clause == row && key == &p.key)
}

/// Explicit references identify rows needing lookup even if other fields failed.
pub(super) fn lookups(cmd: &Command, fields: &[Value]) -> Vec<crate::route::Pending> {
    fields
        .iter()
        .filter_map(|field| {
            let path = field["path"].as_array()?;
            let p = param(cmd, path)?;
            if p.task_types.is_empty() || !field["owner"].is_null() {
                return None;
            }
            let row = if p.clause {
                Some((path[1].as_str()?.to_owned(), path[2].as_u64()? as usize))
            } else {
                None
            };
            Some(crate::route::Pending::Field {
                row,
                section: if path[path.len() - 2] == "flags" {
                    "flags"
                } else {
                    "args"
                },
                key: p.key.clone(),
                lookup: true,
            })
        })
        .collect()
}

/// Report each repeat without deciding whether it overrides or conflicts.
/// Usage owns that decision, including for fields in partial drafts.
pub(super) fn repetitions(cmd: &Command, fields: &[Value]) -> Vec<Value> {
    fields
        .iter()
        .filter_map(|field| {
            let p = param(cmd, field["path"].as_array()?)?;
            if field["occurrence"].as_u64()? == 0
                || !matches!(p.kind, ParamKind::Switch | ParamKind::Valued)
                || !field["owner"].is_null()
            {
                return None;
            }
            let mut item = issue(
                "repeated_scalar",
                "warning",
                "Multiple occurrences of a scalar flag",
            );
            locate(&mut item, field);
            Some(item)
        })
        .collect()
}

/// Type check fallbacks without adding implicit occurrences to the draft.
pub(super) fn fallback_types(
    cmd: &Command,
    out: &usage::parse::ParseOutput,
    fields: &[Value],
) -> Vec<Value> {
    use usage::parse::ParseValue;
    let mut implicit = Vec::new();
    let mut add = |section: &str, name: &str, row, value: &ParseValue| {
        let target = json!(path(section, name, row));
        if fields.iter().any(|f| f["path"] == target) {
            return;
        }
        let values = match value {
            ParseValue::String(raw) => std::slice::from_ref(raw),
            ParseValue::MultiString(values) => values.as_slice(),
            _ => return,
        };
        for raw in values {
            implicit.push(json!({"path":target,"value":raw,"tokens":[]}));
        }
    };
    for (arg, value) in &out.args {
        if !crate::route::scoped(out, "args", &arg.name) {
            add("args", &arg.name, None, value);
        }
    }
    for (flag, value) in &out.flags {
        if !crate::route::scoped(out, "flags", &flag.name) {
            add("flags", &flag.name, None, value);
        }
    }
    for (name, rows) in &out.clause_flags {
        for (i, flags) in rows.iter().enumerate() {
            for (flag, value) in flags {
                add("flags", &flag.name, Some((name.as_str(), i)), value);
            }
        }
    }
    types(cmd, &implicit)
}

/// Apply script conversions even when Usage already reported a missing sibling.
pub(super) fn types(cmd: &Command, fields: &[Value]) -> Vec<Value> {
    let mut issues = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let Some(p) = field["path"].as_array().and_then(|path| param(cmd, path)) else {
            continue;
        };
        if !p.task_types.is_empty()
            || matches!(p.kind, ParamKind::Count | ParamKind::Switch)
            || !field["owner"].is_null()
        {
            continue;
        }
        if cmd.usage.args_override_self
            && p.kind == ParamKind::Valued
            && fields[index + 1..]
                .iter()
                .any(|f| f["path"] == field["path"])
        {
            continue;
        }
        let Some(raw) = field["value"].as_str() else {
            continue;
        };
        if let Err(why) = value_from_text(raw, &p.ty) {
            let mut item = issue("invalid_type", "error", why);
            locate(&mut item, field);
            item["expected"] = json!(p.ty.as_str());
            issues.push(item);
        }
    }
    issues
}
