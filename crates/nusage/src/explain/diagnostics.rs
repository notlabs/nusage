//! Keep the parser's evidence when it exists. Never recover a path by parsing prose.
use super::occurrences::{path, same_field};
use nusage_model::{Command, Param, ParamKind, identifier, value_from_text};
use serde_json::{Value, json};
use usage::error::UsageErr;
use usage::parse::{ParseOutput, ParseValue};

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
pub(super) fn refusal(
    why: &str,
    tokens: &[usage::parse::TokenBinding],
    fields: &[Value],
    parsed: Option<&ParseOutput>,
) -> Value {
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
        let clause = parsed
            .filter(|out| crate::route::scoped(out, "flags", &flag.name))
            .and_then(|out| out.cmd.clause.as_ref())
            .map(|clause| {
                let row = tokens[..=i]
                    .iter()
                    .flat_map(|t| &t.roles)
                    .filter(|role| matches!(role, TokenRole::ClauseSeparator { .. }))
                    .count();
                (clause.name.as_str(), row)
            });
        let target = json!(path("flags", &flag.name, clause));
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

/// Match errors that lack a row number against the rows Usage bound.
fn native_path(
    error: &UsageErr,
    out: &ParseOutput,
    fields: &[Value],
    section: &str,
    name: &str,
) -> Vec<Value> {
    use UsageErr::*;
    let Some(clause) = &out.cmd.clause else {
        return path(section, name, None);
    };
    let rows = out.clauses.get(&clause.name).map_or(&[][..], Vec::as_slice);
    let at = |i, key| path(section, key, Some((&clause.name, i)));
    if matches!(error, VarArgTooFew { .. } | VarArgTooMany { .. }) {
        // Usage 7.6 qualifies the structured name of a variadic clause
        // positional. Compare known identifiers, never the rendered error.
        for (i, row) in rows.iter().enumerate() {
            for arg in row.keys().filter(|a| a.var) {
                if name == format!("{} instance {}: {}", clause.name, i + 1, arg.name) {
                    return at(i, &arg.name);
                }
            }
        }
    }
    if !crate::route::scoped(out, section, name) {
        return path(section, name, None);
    }
    let flags = out.clause_flags.get(&clause.name);
    let candidates: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, args)| {
            let value = if section == "args" {
                args.iter().find_map(|(a, v)| (a.name == name).then_some(v))
            } else {
                flags?
                    .get(i)?
                    .iter()
                    .find_map(|(f, v)| (f.name == name).then_some(v))
            };
            let matches = match error {
                MissingFlag(_) | MissingArg(_) => value.is_none(),
                DuplicateFlag(_) => {
                    let target = json!(at(i, name));
                    fields
                        .iter()
                        .any(|f| f["path"] == target && f["occurrence"] != 0)
                }
                VarFlagTooFew { got, .. }
                | VarFlagTooMany { got, .. }
                | VarArgTooFew { got, .. }
                | VarArgTooMany { got, .. } => match value? {
                    ParseValue::MultiString(v) => v.len() == *got,
                    ParseValue::MultiBool(v) => v.len() == *got,
                    _ => *got == 1,
                },
                _ => value.is_some(),
            };
            matches.then_some(i)
        })
        .collect();
    if let [i] = candidates.as_slice() {
        return at(*i, name);
    }
    // Missing flags are emitted in row order. A conditional requirement
    // can leave several absent rows but only one error. Never guess which.
    if let MissingFlag(_) = error {
        let mut missing = out
            .errors
            .iter()
            .filter(|e| matches!(e, MissingFlag(n) if n == name));
        if missing.clone().count() == candidates.len()
            && let Some(n) = missing.position(|e| std::ptr::eq(e, error))
        {
            return at(candidates[n], name);
        }
    }
    vec![json!("clauses"), json!(identifier(&clause.name).key)]
}

pub(super) fn native(error: &UsageErr, out: &ParseOutput, fields: &[Value]) -> Value {
    use UsageErr::*;
    let arg = |name: &str| Some(native_path(error, out, fields, "args", name));
    let flag = |name: &str| Some(native_path(error, out, fields, "flags", name));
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
            } else if crate::route::scoped(out, "args", token)
                || out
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
        if matches!(error, DuplicateFlag(_)) && matches.len() == 2 {
            locate(&mut item, matches[1]);
        } else if matches.len() == 1 {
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
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Vec<Value> {
    let mut implicit = Vec::new();
    let mut add =
        |section: &str, name: &str, row, owner: Option<Vec<String>>, value: &ParseValue| {
            let target = json!(path(section, name, row));
            let owner_val = owner.as_ref().map(|o| json!(o)).unwrap_or(Value::Null);
            if fields
                .iter()
                .any(|f| f["path"] == target && f["owner"] == owner_val)
            {
                return;
            }
            let values = match value {
                ParseValue::String(raw) => std::slice::from_ref(raw),
                ParseValue::MultiString(values) => values.as_slice(),
                _ => return,
            };
            for raw in values {
                let mut item = json!({"path": target, "value": raw, "tokens": []});
                if let Some(owner) = &owner {
                    item["owner"] = json!(owner);
                }
                implicit.push(item);
            }
        };
    for (arg, value) in &out.args {
        if !crate::route::scoped(out, "args", &arg.name) {
            let owner = out
                .cmds
                .iter()
                .rposition(|c| c.args.iter().any(|a| a.name == arg.name))
                .filter(|&idx| idx + 1 < out.cmds.len())
                .map(|idx| {
                    out.cmds
                        .iter()
                        .skip(1)
                        .take(idx)
                        .map(|c| c.name.clone())
                        .collect::<Vec<_>>()
                });
            add("args", &arg.name, None, owner, value);
        }
    }
    for (flag, value) in &out.flags {
        if !crate::route::scoped(out, "flags", &flag.name) {
            let owner = if flag.global {
                None
            } else {
                out.cmds
                    .iter()
                    .rposition(|c| c.flags.iter().any(|f| f.name == flag.name && !f.global))
                    .filter(|&idx| idx + 1 < out.cmds.len())
                    .map(|idx| {
                        out.cmds
                            .iter()
                            .skip(1)
                            .take(idx)
                            .map(|c| c.name.clone())
                            .collect::<Vec<_>>()
                    })
            };
            add("flags", &flag.name, None, owner, value);
        }
    }
    for (name, rows) in &out.clause_flags {
        for (i, flags) in rows.iter().enumerate() {
            for (flag, value) in flags {
                add("flags", &flag.name, Some((name.as_str(), i)), None, value);
            }
        }
    }
    types(cmd, &implicit, tree, headers)
}

struct DeclaredField {
    ty: nusage_model::NuType,
    is_task_type: bool,
    is_scalar_valued: bool,
    args_override_self: bool,
}

fn explicit_owner_words(field: &Value) -> Option<Vec<String>> {
    let arr = field.get("owner")?.as_array()?;
    arr.iter()
        .map(|word| word.as_str().map(str::to_owned))
        .collect()
}

/// Resolve the declared KDL/model type for any bound field across the selected command and its ancestors, including visible parameters, clause fields, hidden flags, and inherited hidden globals.
fn declared_field(
    selected: &Command,
    field: &Value,
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Option<DeclaredField> {
    let path = field["path"].as_array()?;
    let (is_clause, section, key) = match path.as_slice() {
        [s, k] => (false, s.as_str()?, k.as_str()?),
        [scope, name, index, s, k]
            if scope == "clauses"
                && index.is_u64()
                && selected
                    .clause
                    .as_ref()
                    .is_some_and(|c| name == &identifier(c).key) =>
        {
            (true, s.as_str()?, k.as_str()?)
        }
        _ => return None,
    };

    let owner_path = match explicit_owner_words(field) {
        Some(words) => nusage_spec::CommandPath(words),
        None => selected.path.clone(),
    };
    let owner_cmd = if owner_path == selected.path {
        Some(selected)
    } else {
        tree.and_then(|t| t.commands.iter().find(|c| c.path == owner_path))
    };

    if let Some(cmd) = owner_cmd {
        let params = match section {
            "args" => &cmd.positionals,
            "flags" => &cmd.flags,
            _ => return None,
        };
        if let Some(p) = params
            .iter()
            .find(|p| p.clause == is_clause && p.key == key)
        {
            if matches!(p.kind, ParamKind::Count | ParamKind::Switch) {
                return None;
            }
            return Some(DeclaredField {
                ty: p.ty.clone(),
                is_task_type: !p.task_types.is_empty(),
                is_scalar_valued: !p.clause && p.kind == ParamKind::Valued,
                args_override_self: cmd.usage.args_override_self,
            });
        }
    }

    if !is_clause && section == "flags" {
        let flag = owner_cmd
            .and_then(|cmd| {
                cmd.usage
                    .hidden_flags
                    .iter()
                    .find(|f| identifier(&f.name).key == key)
            })
            .or_else(|| {
                selected
                    .usage
                    .ancestors
                    .iter()
                    .find(|a| a.path == owner_path)
                    .and_then(|a| a.flags.iter().find(|f| identifier(&f.name).key == key))
            })?;
        if flag.arg.is_none() || flag.count {
            return None;
        }
        let search_paths = if flag.global {
            crate::interpret::path_chain(&owner_path)
        } else {
            vec![owner_path.clone()]
        };
        let raw_ty = search_paths
            .iter()
            .find_map(|p| {
                headers
                    .and_then(|h| h.get(p))
                    .and_then(|header| crate::interpret::flag_header_node(header, flag))
                    .and_then(nusage_spec::HeaderNode::value_type)
            })?
            .trim();
        if raw_ty.is_empty() {
            return None;
        }
        return Some(DeclaredField {
            ty: nusage_model::NuType(raw_ty.to_string()),
            is_task_type: crate::interpret::is_task_type_annotation(raw_ty),
            is_scalar_valued: !flag.var && !flag.arg.as_ref().is_some_and(|a| a.var),
            args_override_self: owner_cmd.is_some_and(|c| c.usage.args_override_self),
        });
    }

    if !is_clause && section == "args" {
        let arg = selected
            .usage
            .ancestors
            .iter()
            .find(|a| a.path == owner_path)
            .and_then(|a| a.args.iter().find(|a| identifier(&a.name).key == key))?;
        let raw_ty = headers
            .and_then(|h| h.get(&owner_path))
            .and_then(|header| crate::interpret::arg_header_node(header, arg))
            .and_then(nusage_spec::HeaderNode::value_type)?
            .trim();
        if raw_ty.is_empty() {
            return None;
        }
        return Some(DeclaredField {
            ty: nusage_model::NuType(raw_ty.to_string()),
            is_task_type: crate::interpret::is_task_type_annotation(raw_ty),
            is_scalar_valued: false,
            args_override_self: false,
        });
    }

    None
}

/// Apply declared type conversions across visible, hidden, global, and ancestor fields even when Usage already reported a missing sibling.
pub(super) fn types(
    cmd: &Command,
    fields: &[Value],
    tree: Option<&nusage_model::CommandTree>,
    headers: Option<&std::collections::BTreeMap<nusage_spec::CommandPath, nusage_spec::Header>>,
) -> Vec<Value> {
    let mut issues = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let Some(declared) = declared_field(cmd, field, tree, headers) else {
            continue;
        };
        if declared.is_task_type {
            continue;
        }
        if declared.args_override_self
            && declared.is_scalar_valued
            && fields[index + 1..].iter().any(|f| same_field(f, field))
        {
            continue;
        }
        let Some(raw) = field["value"].as_str() else {
            continue;
        };
        if let Err(why) = value_from_text(raw, &declared.ty) {
            let mut item = issue("invalid_type", "error", why);
            locate(&mut item, field);
            item["expected"] = json!(declared.ty.as_str());
            issues.push(item);
        }
    }
    issues
}
