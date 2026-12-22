//! Keep the parser's evidence when it exists. Never recover a path by parsing prose.

use super::occurrences::{ExplainOccurrence, path, same_field};
use nusage_model::{
    Command, CommandTree, Param, ParamKind, ParamUsage, identifier, value_from_text,
};
use serde::Serialize;
use serde_json::{Value, json};
use usage::SpecFlag;
use usage::error::UsageErr;
use usage::parse::{ParseOutput, ParseValue};

/// Task-backed type provider summary attached to a `lookup` diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticProvider {
    pub task: String,
    pub lookup: String,
    pub search: bool,
}

/// Field-level resolution status reported on a `stale_contract` diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldResolution {
    pub path: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
    pub value: Option<String>,
    pub occurrence: usize,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Structured diagnostic entry in an [`super::ExplainReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainDiagnostic {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub tokens: Vec<usize>,
    pub command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<DiagnosticProvider>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<FieldResolution>,
}

pub(crate) fn issue(code: &str, severity: &str, message: impl ToString) -> ExplainDiagnostic {
    ExplainDiagnostic {
        code: code.to_string(),
        severity: severity.to_string(),
        message: message.to_string(),
        tokens: Vec::new(),
        command: None,
        path: None,
        occurrence: None,
        owner: None,
        value: None,
        expected: None,
        group: None,
        members: Vec::new(),
        prefix: None,
        names: Vec::new(),
        providers: Vec::new(),
        fields: Vec::new(),
    }
}

pub(super) fn locate(issue: &mut ExplainDiagnostic, field: &ExplainOccurrence) {
    issue.path = Some(field.path.clone());
    issue.tokens = field.tokens.clone();
    issue.occurrence = Some(field.occurrence);
    issue.owner = field.owner.clone();
    issue.value = field.value.clone();
}

pub(super) fn deferred(
    check: &crate::route::Pending,
    fields: &[ExplainOccurrence],
    command: Option<&Command>,
) -> ExplainDiagnostic {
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
    let target = match row {
        Some((clause, i)) => vec![
            json!("clauses"),
            json!(clause),
            json!(i),
            json!(section),
            json!(key),
        ],
        None => vec![json!(section), json!(key)],
    };
    let p = command.and_then(|cmd| param(cmd, &target));
    if *lookup && let Some(p) = p {
        item.providers = p
            .task_types
            .iter()
            .map(|t| DiagnosticProvider {
                task: t.task.clone(),
                lookup: t.lookup.to_string(),
                search: t.search.is_some(),
            })
            .collect();
    }
    let choices = p
        .and_then(|p| p.argument())
        .and_then(|a| a.choices.as_ref());
    let affected = fields
        .iter()
        .filter(|f| {
            f.path == target
                && (*lookup
                    || !choices.is_some_and(|c| f.value.as_deref().is_some_and(|v| c.matches(v))))
        })
        .collect::<Vec<_>>();
    if let [field] = affected.as_slice() {
        locate(&mut item, field);
    } else {
        item.tokens = affected
            .iter()
            .flat_map(|f| f.tokens.iter().copied())
            .collect();
    }
    item.path = Some(target);
    item
}

/// A refused flag can retain its declaration even when the value has no token role.
pub(super) fn refusal(
    why: &str,
    tokens: &[usage::parse::TokenBinding],
    fields: &[ExplainOccurrence],
    parsed: Option<&ParseOutput>,
) -> ExplainDiagnostic {
    use usage::parse::TokenRole;
    let mut item = issue("refused", "error", why);
    if let Some(t) = tokens.iter().find(|t| {
        t.roles
            .iter()
            .any(|r| matches!(r, TokenRole::Refused { .. }))
    }) {
        item.tokens = vec![t.index];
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
        let target = path("flags", &flag.name, clause);
        item.occurrence = Some(fields.iter().filter(|f| f.path == target).count());
        item.path = Some(target);
        item.tokens = vec![token.index];
        if let Some((_, raw)) = token.word.split_once('=') {
            item.value = Some(raw.to_string());
        } else if let Some(value) = tokens.get(i + 1) {
            item.value = Some(value.word.clone());
            item.tokens = vec![value.index];
        }
    }
    item
}

/// Match errors that lack a row number against the rows Usage bound.
fn native_path(
    error: &UsageErr,
    out: &ParseOutput,
    fields: &[ExplainOccurrence],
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
                    let target = at(i, name);
                    fields.iter().any(|f| f.path == target && f.occurrence != 0)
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
    // DuplicateFlag errors are emitted in occurrence order across clause rows.
    if let DuplicateFlag(_) = error {
        let dup_errors: Vec<&UsageErr> = out
            .errors
            .iter()
            .filter(|e| matches!(e, DuplicateFlag(n) if n == name))
            .collect();
        if let Some(pos) = dup_errors.iter().position(|e| std::ptr::eq(*e, error)) {
            let mut seen_dups = 0usize;
            for &row_idx in &candidates {
                let target = at(row_idx, name);
                let count = fields.iter().filter(|f| f.path == target).count();
                let row_dups = count.saturating_sub(1);
                if pos < seen_dups + row_dups {
                    return target;
                }
                seen_dups += row_dups;
            }
        }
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

fn parse_value_contains(parsed: &ParseValue, value: &str) -> bool {
    match parsed {
        ParseValue::String(s) => s == value,
        ParseValue::MultiString(values) => values.iter().any(|s| s == value),
        _ => false,
    }
}

fn resolve_invalid_value_paths(out: &ParseOutput, name: &str, value: &str) -> Vec<Vec<Value>> {
    let mut found = Vec::new();
    for (arg, parsed) in &out.args {
        if arg.name == name
            && !crate::route::scoped(out, "args", &arg.name)
            && parse_value_contains(parsed, value)
        {
            found.push(path("args", &arg.name, None));
        }
    }
    for (flag, parsed) in &out.flags {
        if flag.name == name
            && !crate::route::scoped(out, "flags", &flag.name)
            && parse_value_contains(parsed, value)
        {
            found.push(path("flags", &flag.name, None));
        }
    }
    if let Some(clause) = &out.cmd.clause {
        if let Some(rows) = out.clauses.get(&clause.name) {
            for (i, row) in rows.iter().enumerate() {
                if row
                    .iter()
                    .any(|(arg, parsed)| arg.name == name && parse_value_contains(parsed, value))
                {
                    found.push(path("args", name, Some((&clause.name, i))));
                }
            }
        }
        if let Some(rows) = out.clause_flags.get(&clause.name) {
            for (i, row) in rows.iter().enumerate() {
                if row
                    .iter()
                    .any(|(flag, parsed)| flag.name == name && parse_value_contains(parsed, value))
                {
                    found.push(path("flags", name, Some((&clause.name, i))));
                }
            }
        }
    }
    if found.is_empty() {
        if out
            .cmds
            .iter()
            .any(|c| c.flags.iter().any(|f| f.name == name))
            || crate::route::scoped(out, "flags", name)
        {
            found.push(path("flags", name, None));
        } else if out
            .cmds
            .iter()
            .any(|c| c.args.iter().any(|a| a.name == name))
            || crate::route::scoped(out, "args", name)
        {
            found.push(path("args", name, None));
        }
    }
    found
}

pub(super) fn native(
    error: &UsageErr,
    out: &ParseOutput,
    fields: &[ExplainOccurrence],
) -> ExplainDiagnostic {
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
        MissingGroup { group, members } => {
            let mut item = issue("missing_group", "error", error);
            item.group = Some(group.clone());
            item.members = out
                .cmds
                .iter()
                .rev()
                .flat_map(|c| &c.groups)
                .find(|g| g.name == *group)
                .map(|g| g.members.clone())
                .unwrap_or_else(|| {
                    members
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                });
            return item;
        }
        UnknownEnv { prefix, names } => {
            let mut item = issue("unknown_env", "error", error);
            item.prefix = Some(prefix.clone());
            item.names = names.clone();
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
            let is_superseded = |idx: usize, f: &ExplainOccurrence| -> bool {
                if clause_prefix(&f.path).is_some()
                    || f.path.first().and_then(Value::as_str) != Some("flags")
                {
                    return false;
                }
                if f.owner.is_none() && out.overridden_flags.contains_key(name) {
                    return true;
                }
                let scalar_override = out.cmd.args_override_self
                    && out
                        .available_flags
                        .values()
                        .find(|fl| fl.name == *name)
                        .is_some_and(|fl| !fl.var && !fl.arg.as_ref().is_some_and(|a| a.var));
                scalar_override && fields[idx + 1..].iter().any(|later| same_field(later, f))
            };
            let matches: Vec<&ExplainOccurrence> = fields
                .iter()
                .enumerate()
                .filter(|(idx, f)| {
                    !is_superseded(*idx, f)
                        && f.value.as_deref() == Some(value.as_str())
                        && f.path.last().is_some_and(|k| k == &key)
                })
                .map(|(_, f)| f)
                .collect();
            let err_ord = out
                .errors
                .iter()
                .filter(|e| matches!(e, InvalidValue { name: n, value: v, .. } if n == name && v == value))
                .position(|e| std::ptr::eq(e, error))
                .unwrap_or(0);
            if matches.len() == 1 {
                locate(&mut item, matches[0]);
            } else if matches.len() > 1 {
                let mut distinct: Vec<&ExplainOccurrence> = Vec::new();
                for m in &matches {
                    if !distinct.iter().any(|seen| same_field(seen, m)) {
                        distinct.push(m);
                    }
                }
                if distinct.len() == 1 {
                    let chosen = matches.get(err_ord).copied().unwrap_or(matches[0]);
                    locate(&mut item, chosen);
                } else if let Some(chosen) = distinct.get(err_ord) {
                    locate(&mut item, chosen);
                }
            } else {
                // Value came from env, default, default_if, or bare default_missing.
                let resolved = resolve_invalid_value_paths(out, name, value);
                if let Some(target_path) = resolved.get(err_ord).or_else(|| resolved.first()) {
                    if let Some(bare) = fields
                        .iter()
                        .find(|f| f.path == *target_path && f.value.is_none())
                    {
                        locate(&mut item, bare);
                        item.value = Some(value.clone());
                    } else {
                        item.path = Some(target_path.clone());
                        item.value = Some(value.clone());
                    }
                } else {
                    item.value = Some(value.clone());
                }
            }
            return item;
        }
        _ => ("usage", None),
    };
    let mut item = issue(code, "error", error);
    if let Some(target) = target {
        item.path = Some(target.clone());
        let matches = fields
            .iter()
            .filter(|f| f.path == target)
            .collect::<Vec<_>>();
        if let DuplicateFlag(name) = error {
            if matches.len() >= 2 {
                let dup_ord = out
                    .errors
                    .iter()
                    .filter(|e| {
                        matches!(e, DuplicateFlag(n) if n == name)
                            && native_path(e, out, fields, "flags", name) == target
                    })
                    .position(|e| std::ptr::eq(e, error))
                    .unwrap_or(0);
                let chosen = matches
                    .get(1 + dup_ord)
                    .or_else(|| matches.last())
                    .copied()
                    .unwrap();
                locate(&mut item, chosen);
            } else if matches.len() == 1 {
                locate(&mut item, matches[0]);
            }
        } else if matches.len() == 1 {
            locate(&mut item, matches[0]);
        } else {
            item.tokens = matches
                .iter()
                .flat_map(|f| f.tokens.iter().copied())
                .collect();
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

fn owner_command<'a>(
    tree: Option<&'a CommandTree>,
    selected: &'a Command,
    owner: Option<&[String]>,
) -> Option<&'a Command> {
    match owner {
        None => Some(selected),
        Some(path) if path == selected.path.words() => Some(selected),
        Some(path) => tree.and_then(|t| t.commands.iter().find(|c| c.path.words() == path)),
    }
}

fn flag_matches_selector(flag: &SpecFlag, selector: &str) -> bool {
    if let Some(long) = selector.strip_prefix("--") {
        flag.long.iter().any(|l| l == long)
            || flag.hidden_aliases.iter().any(|l| l == long)
            || flag.name == long
    } else if let Some(short) = selector.strip_prefix('-') {
        let mut chars = short.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => flag.short.contains(&c) || flag.hidden_short_aliases.contains(&c),
            _ => false,
        }
    } else {
        flag.name == selector || flag.long.iter().any(|l| l == selector)
    }
}

fn mutually_overrides(a: &SpecFlag, b: &SpecFlag) -> bool {
    a.overrides.iter().any(|s| flag_matches_selector(b, s))
        || b.overrides.iter().any(|s| flag_matches_selector(a, s))
}

fn clause_prefix(path: &[Value]) -> Option<(&str, u64)> {
    match path {
        [scope, name, row, _, _] if scope == "clauses" => Some((name.as_str()?, row.as_u64()?)),
        _ => None,
    }
}

/// Explicit references identify rows needing lookup even if other fields failed.
pub(super) fn lookups(cmd: &Command, fields: &[ExplainOccurrence]) -> Vec<crate::route::Pending> {
    fields
        .iter()
        .filter_map(|field| {
            let p = param(cmd, &field.path)?;
            if p.task_types.is_empty() || field.owner.is_some() {
                return None;
            }
            let row = if p.clause {
                Some((
                    field.path[1].as_str()?.to_owned(),
                    field.path[2].as_u64()? as usize,
                ))
            } else {
                None
            };
            Some(crate::route::Pending::Field {
                row,
                section: if field.path[field.path.len() - 2] == "flags" {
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
pub(super) fn repetitions(
    tree: Option<&CommandTree>,
    cmd: &Command,
    fields: &[ExplainOccurrence],
) -> Vec<ExplainDiagnostic> {
    fields
        .iter()
        .filter_map(|field| {
            let owner_cmd = owner_command(tree, cmd, field.owner.as_deref())?;
            let p = param(owner_cmd, &field.path)?;
            if field.occurrence == 0 || !matches!(p.kind, ParamKind::Switch | ParamKind::Valued) {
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
    tree: Option<&CommandTree>,
    cmd: &Command,
    out: &usage::parse::ParseOutput,
    fields: &[ExplainOccurrence],
) -> Vec<ExplainDiagnostic> {
    let mut implicit = Vec::new();
    let mut add = |section: &str, name: &str, row, value: &ParseValue| {
        let target = path(section, name, row);
        let owner = if row.is_none() && param(cmd, &target).is_none() {
            // Find the nearest ancestor declaring this parameter (for non-global ancestor defaults/env).
            cmd.usage
                .ancestors
                .iter()
                .rev()
                .find(|anc| {
                    if section == "flags" {
                        anc.flags.iter().any(|f| f.name == name)
                    } else {
                        anc.args.iter().any(|a| a.name == name)
                    }
                })
                .map(|anc| anc.path.words().to_vec())
        } else {
            None
        };
        if fields.iter().any(|f| f.path == target && f.owner == owner) {
            return;
        }
        let values = match value {
            ParseValue::String(raw) => std::slice::from_ref(raw),
            ParseValue::MultiString(values) => values.as_slice(),
            _ => return,
        };
        for (idx, raw) in values.iter().enumerate() {
            implicit.push(ExplainOccurrence {
                path: target.clone(),
                value: Some(raw.clone()),
                owner: owner.clone(),
                occurrence: idx,
                tokens: Vec::new(),
            });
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
    types(tree, cmd, &implicit, Some(out))
}

/// Apply script conversions even when Usage already reported a missing sibling.
pub(super) fn types(
    tree: Option<&CommandTree>,
    cmd: &Command,
    fields: &[ExplainOccurrence],
    parsed: Option<&ParseOutput>,
) -> Vec<ExplainDiagnostic> {
    let mut issues = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        let Some(owner_cmd) = owner_command(tree, cmd, field.owner.as_deref()) else {
            continue;
        };
        let Some(p) = param(owner_cmd, &field.path) else {
            continue;
        };
        if !p.task_types.is_empty() || matches!(p.kind, ParamKind::Count | ParamKind::Switch) {
            continue;
        }
        // Self-override applies to command-level scalar valued flags when their declaring
        // command enables `args_override_self`. Clause flags are always strict in Usage.
        if owner_cmd.usage.args_override_self
            && !p.clause
            && p.kind == ParamKind::Valued
            && fields[index + 1..].iter().any(|f| same_field(f, field))
        {
            continue;
        }
        // Cross-flag `overrides`: skip occurrences superseded by a later mutually overriding flag
        // in the same scope, or recorded in Usage's `overridden_flags`.
        if let Some(ParamUsage::Flag(this_flag)) = &p.usage {
            let overridden_by_later = fields[index + 1..].iter().any(|later| {
                if later.owner != field.owner
                    || clause_prefix(&later.path) != clause_prefix(&field.path)
                {
                    return false;
                }
                let Some(later_cmd) = owner_command(tree, cmd, later.owner.as_deref()) else {
                    return false;
                };
                let Some(later_param) = param(later_cmd, &later.path) else {
                    return false;
                };
                matches!(&later_param.usage, Some(ParamUsage::Flag(other)) if mutually_overrides(this_flag, other))
            });
            let overridden_in_parse = !p.clause
                && field.owner.is_none()
                && parsed.is_some_and(|out| out.overridden_flags.contains_key(&p.usage_name));
            if overridden_by_later || overridden_in_parse {
                continue;
            }
        }
        let raw = match field.value.as_deref() {
            Some(raw) => raw,
            None => match &p.usage {
                Some(ParamUsage::Flag(flag)) => match flag.default_missing.as_deref() {
                    Some(dm) => dm,
                    None => continue,
                },
                _ => continue,
            },
        };
        if let Err(why) = value_from_text(raw, &p.ty) {
            let mut item = issue("invalid_type", "error", why);
            locate(&mut item, field);
            item.value = Some(raw.to_string());
            item.expected = Some(p.ty.as_str().to_string());
            issues.push(item);
        }
    }
    issues
}
