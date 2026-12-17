//! Keep the parser's evidence when it exists. Never recover a path by parsing prose.
use super::occurrences::path;
use nusage_model::{Command, Param, ParamKind, identifier, value_from_text};
use serde_json::{Value, json};
use usage::error::UsageErr;

pub(super) fn issue(code: &str, severity: &str, message: impl ToString) -> Value {
    json!({"code":code,"severity":severity,"message":message.to_string(),"tokens":[]})
}

pub(super) fn locate(issue: &mut Value, field: &Value) {
    for name in ["path", "tokens", "occurrence", "owner", "value"] {
        if let Some(value) = field.get(name) {
            issue[name] = value.clone();
        }
    }
}

pub(super) fn native(error: &UsageErr, fields: &[Value]) -> Value {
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
        InvalidFlag { token, .. } => ("invalid_flag", flag(token.trim_start_matches('-'))),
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

/// Apply the same lexical conversions as script binding even if Usage has
/// already reported a missing sibling. No provider, default or handler runs.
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
