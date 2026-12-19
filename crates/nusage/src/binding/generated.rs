//! Lower script bindings to native Nu. Check presence before applying defaults.

use nusage_model::{Command, Completer, Param, ParamKind, ParamUsage, identifier, value_from_text};
use nusage_nu::{CommandName, Expr, Ident, Param as NuParam, Stmt, SyntaxError, Type, Value, nuon};

use super::Usage;
use crate::common::{Target, nu_params, param_value};

fn is_bool_value_switch(param: &Param) -> bool {
    param.kind == ParamKind::Switch
        && matches!(&param.usage, Some(ParamUsage::Flag(flag)) if flag.bool_value)
}

fn param_has_conditional_rules(param: &Param) -> bool {
    match param.usage.as_ref() {
        Some(ParamUsage::Arg(a)) => {
            !a.conflicts.is_empty()
                || !a.requires.is_empty()
                || !a.required_if.is_empty()
                || !a.required_if_eq.is_empty()
                || !a.required_if_eq_all.is_empty()
                || !a.required_unless.is_empty()
                || !a.required_unless_all.is_empty()
        }
        Some(ParamUsage::Flag(f)) => {
            f.exclusive
                || !f.conflicts.is_empty()
                || !f.requires.is_empty()
                || !f.required_if.is_empty()
                || !f.required_if_eq.is_empty()
                || !f.required_if_eq_all.is_empty()
                || !f.required_unless.is_empty()
                || !f.required_unless_all.is_empty()
                || !f.requires_if.is_empty()
                || !f.default_if.is_empty()
                || !f.overrides.is_empty()
        }
        None => false,
    }
}

fn has_conditional_rules(command: &Command) -> bool {
    command
        .positionals
        .iter()
        .chain(&command.flags)
        .filter(|p| !p.clause)
        .any(param_has_conditional_rules)
}

fn exclusive_flags(command: &Command) -> Vec<&Param> {
    command
        .flags
        .iter()
        .filter(|p| !p.clause && matches!(&p.usage, Some(ParamUsage::Flag(flag)) if flag.exclusive))
        .collect()
}

fn positional_has_unless(param: &Param) -> bool {
    matches!(
        &param.usage,
        Some(ParamUsage::Arg(arg))
            if !arg.required_unless.is_empty() || !arg.required_unless_all.is_empty()
    )
}

fn late_default(command: &Command, param: &Param) -> bool {
    !command.usage.groups.is_empty()
        || has_conditional_rules(command)
        || !param.env_names().is_empty()
        || is_bool_value_switch(param)
}

pub(crate) fn script_params(
    command: &Command,
    target: Target,
) -> Result<Vec<NuParam>, SyntaxError> {
    let mut params = Vec::from_iter(clause_param(command)?);
    let has_exclusive = !exclusive_flags(command).is_empty();
    for param in command
        .positionals
        .iter()
        .chain(&command.flags)
        .filter(|p| !p.clause)
    {
        let mut signature = nu_params(&param.script_input(), target)?;
        if is_bool_value_switch(param)
            && let NuParam::Flag { ty, default, .. } = &mut signature[0]
        {
            *ty = Some(Type::new("oneof<bool, nothing>")?);
            *default = None;
        }
        if late_default(command, param) || has_exclusive || positional_has_unless(param) {
            match &mut signature[0] {
                NuParam::Positional {
                    optional, default, ..
                } => {
                    *optional |= default.is_some()
                        || !param.env_names().is_empty()
                        || has_exclusive
                        || positional_has_unless(param);
                    *default = None;
                }
                NuParam::Flag { default, .. } => *default = None,
                NuParam::Rest { .. } => {}
            }
        }
        params.extend(signature);
    }
    Ok(params)
}

fn string(s: &str) -> String {
    nuon(&Value::test_string(s))
}

fn environment(param: &Param) -> Option<String> {
    let names = param.env_names();
    (!names.is_empty()).then(|| {
        let values = names
            .iter()
            .map(|name| format!("$env.{}?", string(name)))
            .collect::<Vec<_>>();
        format!("({})", values.join(" | default "))
    })
}

fn explicit(param: &Param) -> String {
    let var = &param.var;
    match param.kind {
        ParamKind::Switch if is_bool_value_switch(param) => match &param.negate {
            Some(no) => format!("(${var} != null or ${})", no.replace('-', "_")),
            None => format!("(${var} != null)"),
        },
        ParamKind::Switch => match &param.negate {
            Some(no) => format!("(${var} or ${})", no.replace('-', "_")),
            None => format!("${var}"),
        },
        ParamKind::Rest => format!("((${var} | length) > 0)"),
        _ => format!("(${var} != null)"),
    }
}

fn supplied_expr(param: &Param) -> String {
    let var = &param.var;
    if is_bool_value_switch(param) {
        return match &param.negate {
            Some(no) => format!(
                "(if ${} {{ false }} else {{ ${var} }})",
                no.replace('-', "_")
            ),
            None => format!("${var}"),
        };
    }
    match &param.negate {
        Some(no) => format!("(not ${})", no.replace('-', "_")),
        None => format!("${var}"),
    }
}

fn empty_expr(param: &Param) -> &'static str {
    match param.kind {
        ParamKind::Switch => "false",
        ParamKind::Count => "0",
        ParamKind::Rest | ParamKind::Repeated => "[]",
        _ => "null",
    }
}

fn env_value(param: &Param, env: &str) -> String {
    let mut value = format!("({env} | into string)");
    if matches!(param.kind, ParamKind::Switch | ParamKind::Count) {
        let truthy = nuon(&Value::test_list(
            Param::TRUE_FALLBACKS.map(Value::test_string).to_vec(),
        ));
        let on = format!("({value} in {truthy})");
        return if param.kind == ParamKind::Count {
            format!("({on} | into int)")
        } else {
            on
        };
    }
    if param.is_list() {
        value = match param.argument().and_then(|a| a.delimiter) {
            Some(c) => format!("({value} | split row -- {})", string(&c.to_string())),
            None => format!("[{value}]"),
        };
    }
    let ty = param.ty.as_str();
    if matches!(ty, "string" | "directory" | "path" | "glob") || !param.task_types.is_empty() {
        return value;
    }
    // At this boundary we still have the original spelling, e.g. `01`.
    let check = param
        .static_choices()
        .map(|choices| {
            let (invalid, allowed) = choice_test(param, choices, "$word", true);
            let msg = string(&format!(
                "invalid choice for {}, expected one of {allowed}",
                param.usage_name
            ));
            format!("if {invalid} {{ error make {{msg: {msg}}} }}; ")
        })
        .unwrap_or_default();
    let parse = if ty == "float" {
        "let parsed: number = ($word | from nuon); $parsed | into float".to_string()
    } else {
        format!("let parsed: {ty} = ($word | from nuon); $parsed")
    };
    if param.is_list() {
        format!("({value} | each {{|word| {check}{parse} }})")
    } else {
        format!("(do {{|word| {check}{parse} }} {value})")
    }
}

fn matches_selector(param: &Param, selector: &str) -> bool {
    match &param.usage {
        Some(ParamUsage::Arg(arg)) => arg.name == selector,
        Some(ParamUsage::Flag(flag)) => {
            flag.name == selector
                || flag.negate.as_deref() == Some(selector)
                || flag
                    .long
                    .iter()
                    .chain(&flag.hidden_aliases)
                    .any(|long| selector.strip_prefix("--") == Some(long))
                || flag
                    .short
                    .iter()
                    .chain(&flag.hidden_short_aliases)
                    .any(|short| selector == format!("-{short}"))
        }
        None => false,
    }
}

fn resolve_command_selector<'a>(
    command: &'a Command,
    selector: &str,
    rule: &str,
) -> Result<&'a Param, SyntaxError> {
    command
        .positionals
        .iter()
        .chain(&command.flags)
        .find(|p| !p.clause && matches_selector(p, selector))
        .ok_or_else(|| {
            SyntaxError(format!(
                "{rule} refers to `{selector}` outside the Nu signature, use the Usage CLI"
            ))
        })
}

fn overriding_peers<'a>(
    command: &'a Command,
    param: &'a Param,
) -> Result<Vec<&'a Param>, SyntaxError> {
    let mut peers = Vec::new();
    let Some(ParamUsage::Flag(flag)) = &param.usage else {
        return Ok(peers);
    };
    for selector in &flag.overrides {
        let other = resolve_command_selector(
            command,
            selector,
            &format!("`{}` overrides", param.usage_name),
        )?;
        if other != param && !peers.contains(&other) {
            peers.push(other);
        }
    }
    for other in command.flags.iter().filter(|p| !p.clause && *p != param) {
        if let Some(ParamUsage::Flag(of)) = &other.usage
            && of.overrides.iter().any(|s| matches_selector(param, s))
            && !peers.contains(&other)
        {
            peers.push(other);
        }
    }
    Ok(peers)
}

fn overridden_expr(command: &Command, param: &Param) -> Result<Option<String>, SyntaxError> {
    let peers = overriding_peers(command, param)?;
    if peers.is_empty() {
        return Ok(None);
    }
    let expr = peers
        .into_iter()
        .map(explicit)
        .collect::<Vec<_>>()
        .join(" or ");
    Ok(Some(format!("({expr})")))
}

fn effective_given(command: &Command, param: &Param) -> Result<String, SyntaxError> {
    let supplied = explicit(param);
    match (environment(param), overridden_expr(command, param)?) {
        (Some(env), Some(over)) => Ok(format!("({supplied} or ((not {over}) and {env} != null))")),
        (Some(env), None) => Ok(format!("({supplied} or {env} != null)")),
        (None, _) => Ok(supplied),
    }
}

fn explicit_value_expr(param: &Param) -> String {
    let supplied = supplied_expr(param);
    match environment(param) {
        Some(env) => {
            let ev = env_value(param, &env);
            format!("(if {} {{ {supplied} }} else {{ {ev} }})", explicit(param))
        }
        None => supplied,
    }
}

fn scalar_nuon(param: &Param, raw: &str) -> Option<String> {
    match param.kind {
        ParamKind::Switch => Some(nuon(&Value::test_bool(
            Param::TRUE_FALLBACKS.contains(&raw),
        ))),
        ParamKind::Count => {
            let n = raw
                .parse::<i64>()
                .unwrap_or_else(|_| i64::from(Param::TRUE_FALLBACKS.contains(&raw)));
            Some(nuon(&Value::test_int(n)))
        }
        _ if !param.task_types.is_empty() => Some(string(raw)),
        _ => value_from_text(raw, &param.ty).ok().map(|v| nuon(&v)),
    }
}

fn default_if_value_nuon(param: &Param, raw: &str) -> Result<String, SyntaxError> {
    if param.is_list() {
        let delimiter = param.argument().and_then(|a| a.delimiter);
        let pieces: Vec<&str> = match delimiter {
            Some(c) => raw.split(c).collect(),
            None => vec![raw],
        };
        let mut items = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let val = if !param.task_types.is_empty() {
                Value::test_string(piece)
            } else {
                value_from_text(piece, &param.ty).map_err(|why| {
                    SyntaxError(format!(
                        "`{}` default_if value {raw:?}: {why}",
                        param.usage_name
                    ))
                })?
            };
            items.push(val);
        }
        return Ok(nuon(&Value::test_list(items)));
    }
    scalar_nuon(param, raw).ok_or_else(|| {
        SyntaxError(format!(
            "`{}` default_if value {raw:?} does not match `{}`",
            param.usage_name,
            param.ty.as_str()
        ))
    })
}

fn has_explicit_value(
    command: &Command,
    param: &Param,
    raw_expected: &str,
) -> Result<String, SyntaxError> {
    let Some(expected) = scalar_nuon(param, raw_expected) else {
        return Ok("false".to_string());
    };
    let given = effective_given(command, param)?;
    let val = explicit_value_expr(param);
    if param.is_list() {
        Ok(format!("({given} and ({expected} in {val}))"))
    } else {
        Ok(format!("({given} and ({val} == {expected}))"))
    }
}

fn default_if_entries(
    command: &Command,
    param: &Param,
) -> Result<Vec<(String, String)>, SyntaxError> {
    let Some(ParamUsage::Flag(flag)) = &param.usage else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::with_capacity(flag.default_if.len());
    for cond in &flag.default_if {
        let target = resolve_command_selector(
            command,
            &cond.selector,
            &format!("`{}` default_if", param.usage_name),
        )?;
        let test = match &cond.when {
            Some(when) => has_explicit_value(command, target, when)?,
            None => effective_given(command, target)?,
        };
        let val = default_if_value_nuon(param, &cond.value)?;
        entries.push((test, val));
    }
    Ok(entries)
}

fn default_if_var(param: &Param) -> String {
    format!("__nus_dif_{}", param.var)
}

fn is_satisfied(command: &Command, param: &Param) -> Result<String, SyntaxError> {
    let overridden = overridden_expr(command, param)?;
    if param.has_declared_default() {
        return Ok(match overridden {
            Some(over) => format!("(not {over})"),
            None => "true".to_string(),
        });
    }
    let given = effective_given(command, param)?;
    let has_default_if =
        matches!(&param.usage, Some(ParamUsage::Flag(flag)) if !flag.default_if.is_empty());
    if has_default_if {
        let dif = format!("${}", default_if_var(param));
        return Ok(match overridden {
            Some(over) => format!("({given} or ((not {over}) and {dif}))"),
            None => format!("({given} or {dif})"),
        });
    }
    Ok(given)
}

fn field(command: &Command, param: &Param) -> Result<Expr, SyntaxError> {
    let ordinary = param_value(param)?;
    let env = environment(param);
    let overridden = overridden_expr(command, param)?;
    let default_ifs = default_if_entries(command, param)?;
    let bool_val = is_bool_value_switch(param);

    if !bool_val && !late_default(command, param) && param.kind != ParamKind::Rest {
        return Ok(ordinary);
    }
    if !bool_val
        && overridden.is_none()
        && env.is_none()
        && default_ifs.is_empty()
        && (param.default.is_none() || param.kind == ParamKind::Switch)
    {
        return Ok(ordinary);
    }

    let empty = empty_expr(param).to_string();
    let mut fallback = param
        .default
        .as_ref()
        .map(nuon)
        .unwrap_or_else(|| empty.clone());

    for (cond, val) in default_ifs.into_iter().rev() {
        fallback = format!("(if {cond} {{ {val} }} else {{ {fallback} }})");
    }
    if let Some(env) = env {
        let value = env_value(param, &env);
        fallback = format!("(if {env} != null {{ {value} }} else {{ {fallback} }})");
    }
    if let Some(over) = overridden {
        fallback = format!("(if {over} {{ {empty} }} else {{ {fallback} }})");
    }
    let supplied = supplied_expr(param);
    Ok(Expr::Raw(format!(
        "(if {} {{ {supplied} }} else {{ {fallback} }})",
        explicit(param)
    )))
}

fn reject(condition: String, message: String) -> Stmt {
    Stmt::Pipeline(vec![Expr::Raw(format!(
        "if {condition} {{ error make {{msg: {}}} }}",
        string(&message)
    ))])
}

fn guard_exclusive(cond: String, has_exclusive: bool) -> String {
    if has_exclusive {
        format!("(not $__nus_exclusive) and ({cond})")
    } else {
        cond
    }
}

fn group_checks(
    command: &Command,
    has_exclusive: bool,
    body: &mut Vec<Stmt>,
) -> Result<(), SyntaxError> {
    for group in &command.usage.groups {
        let name = &group.name;
        let mut members = Vec::new();
        for selector in &group.members {
            let param = resolve_command_selector(command, selector, &format!("group `{name}`"))?;
            if !members.contains(&param) {
                members.push(param);
            }
        }
        let supplied = members
            .iter()
            .map(|p| effective_given(command, p))
            .collect::<Result<Vec<_>, _>>()?
            .join(" ");
        if !group.multiple {
            body.push(reject(
                format!("([{supplied}] | where {{|given| $given}} | length) > 1"),
                format!("only one member of group `{name}` may be given"),
            ));
        }
        if group.required {
            let satisfied = members
                .iter()
                .map(|p| is_satisfied(command, p))
                .collect::<Result<Vec<_>, _>>()?;
            if !satisfied.iter().any(|s| s == "true") {
                let sat_list = satisfied.join(" ");
                body.push(reject(
                    guard_exclusive(format!("true not-in [{sat_list}]"), has_exclusive),
                    format!("a member of group `{name}` is required"),
                ));
            }
        }
    }
    Ok(())
}

fn value_checks(body: &mut Vec<Stmt>, param: &Param, section: &str, has_exclusive: bool) {
    let value = format!("$usage.{section}.{}", param.key);
    if param.kind == ParamKind::Count {
        let min = param.minimum_count();
        let cond = if min > 0 && has_exclusive {
            format!("(not $__nus_exclusive and {value} < {min}) or {value} < 0")
        } else {
            format!("{value} < {min}")
        };
        body.push(reject(cond, format!("invalid count for {value}")));
    }
    if param.is_list() {
        let min = param.minimum_items();
        if min > 0 {
            let cond = if param.required() {
                if has_exclusive {
                    format!(
                        "(not $__nus_exclusive and ({value} | length) < {min}) or (({value} | length) > 0 and ({value} | length) < {min})"
                    )
                } else {
                    format!("({value} | length) < {min}")
                }
            } else {
                format!("({value} | length) > 0 and ({value} | length) < {min}")
            };
            body.push(reject(
                cond,
                format!("too few values for {value} (minimum {min})"),
            ));
        }
        if let Some(max) = param.list_bounds().1 {
            body.push(reject(
                format!("({value} | length) > {max}"),
                format!("{value} accepts at most {max} values"),
            ));
        }
    }
    let Some(choices) = param.static_choices() else {
        return;
    };
    let item = if param.is_list() { "$item" } else { &value };
    let (invalid, allowed) = choice_test(param, choices, item, !param.task_types.is_empty());
    let condition = if param.is_list() {
        format!("({value} | any {{|item| {invalid}}})")
    } else {
        format!("{value} != null and {invalid}")
    };
    body.push(reject(
        condition,
        format!("invalid choice for {value}, expected one of {allowed}"),
    ));
}

fn choice_test(
    param: &Param,
    choices: &usage::SpecChoices,
    item: &str,
    raw: bool,
) -> (String, String) {
    let mut accepted = param.choice_values(choices, raw);
    let fold_case =
        choices.ignore_case && accepted.iter().all(|v| matches!(v, Value::String { .. }));
    if fold_case {
        for item in &mut accepted {
            if let Value::String { val, .. } = item {
                val.make_ascii_lowercase();
            }
        }
    }
    let allowed = nuon(&Value::test_list(accepted));
    let text = if fold_case {
        format!("({item} | str replace --all --regex '[A-Z]' {{ str lowercase }})")
    } else {
        item.to_string()
    };
    (format!("{text} not-in {allowed}"), allowed)
}

/// Only rules that truly require raw argv tokens or external evaluators stay off generated Nu.
fn needs_argv(param: &Param) -> Option<&'static str> {
    if let Some(arg) = param.argument() {
        if arg.validate.is_some() {
            return Some("validate");
        }
        if arg
            .choices
            .as_ref()
            .is_some_and(|c| c.strict && c.run.is_some())
            && !matches!(param.completer, Some(Completer::Command(_)))
        {
            return Some("dynamic choices");
        }
    }
    if let Some(ParamUsage::Flag(f)) = param.usage.as_ref()
        && f.var
        && f.arg
            .iter()
            .any(|a| a.var && (a.var_min.is_some() || a.var_max.is_some()))
    {
        return Some("per-occurrence value bounds");
    }
    None
}

/// Only the outer list repeats. Rows may omit members that have a fallback.
pub(crate) fn clause_param(command: &Command) -> Result<Option<NuParam>, SyntaxError> {
    let Some(name) = &command.clause else {
        return Ok(None);
    };
    let var = identifier(name).var;
    if command.flags.iter().any(|p| !p.clause && p.var == var) {
        return Err(SyntaxError(format!(
            "clause `{name}` and flag both bind `${var}`"
        )));
    }
    Ok(Some(NuParam::Positional {
        name: Ident::new(var)?,
        ty: Type::new("list<record>")?,
        optional: true,
        default: Some(Value::test_list(Vec::new())),
        completer: None,
        doc: Some(format!(
            "Ordered {name} rows: {}",
            command.clause_input_type()
        )),
    }))
}

fn statement(source: String) -> Stmt {
    Stmt::Pipeline(vec![Expr::Raw(source)])
}

fn check_fields(record: &str, fields: Vec<Value>) -> Stmt {
    let allowed = nuon(&Value::test_list(fields));
    reject(
        format!("(${record} | columns | any {{|key| $key not-in {allowed}}})"),
        format!("unknown clause field in {record}, expected {allowed}"),
    )
}

/// Nu 0.117 can skip list elements when checking a parameter with a default.
/// Check each completed row before effects.
/// Binary wrappers forward the original rows to preserve omission.
pub(crate) fn clause_checks(command: &Command) -> Result<Vec<Stmt>, SyntaxError> {
    clause_checks_with(command, false)
}

fn clause_checks_with(command: &Command, has_exclusive: bool) -> Result<Vec<Stmt>, SyntaxError> {
    let Some(clause) = &command.usage.clause else {
        return Ok(vec![]);
    };
    let var = identifier(&clause.name).var;
    let mut body = vec![statement(format!("let __nus_input: list<record> = ${var}"))];
    if clause.separator.is_some() {
        body.push(reject(
            guard_exclusive(format!("(${var} | is-empty)"), has_exclusive),
            format!("expected at least one row in {var}"),
        ));
    }
    let mut row = vec![
        statement("let row: record = $in".into()),
        check_fields("row", ["args", "flags"].map(Value::test_string).to_vec()),
    ];
    let clause_args: Vec<&Param> = command.positionals.iter().filter(|p| p.clause).collect();
    let clause_flags: Vec<&Param> = command.flags.iter().filter(|p| p.clause).collect();
    let clause_params: Vec<(&str, &Param)> = clause_args
        .iter()
        .map(|p| ("args", *p))
        .chain(clause_flags.iter().map(|p| ("flags", *p)))
        .collect();

    let resolve_clause_target =
        |selector: &str, rule: &str| -> Result<(&str, &Param), SyntaxError> {
            if let Some((sec, p)) = clause_params
                .iter()
                .find(|(_, p)| matches_selector(p, selector))
            {
                return Ok((*sec, *p));
            }
            Err(SyntaxError(format!(
                "{rule} refers to `{selector}` outside the clause signature, use the Usage CLI"
            )))
        };

    let clause_present = |section: &str, param: &Param| -> String {
        format!("({} in ${section})", string(&param.key))
    };
    let clause_given = |section: &str, param: &Param| -> String {
        let p = clause_present(section, param);
        if section == "flags"
            && let Some(env) = environment(param)
        {
            format!("({p} or {env} != null)")
        } else {
            p
        }
    };
    let clause_explicit_val = |section: &str, param: &Param| -> String {
        let key = string(&param.key);
        let raw = format!("${section}.{key}");
        if section == "flags"
            && let Some(env) = environment(param)
        {
            let ev = env_value(param, &env);
            format!(
                "(if {} {{ {raw} }} else {{ {ev} }})",
                clause_present(section, param)
            )
        } else {
            raw
        }
    };
    let clause_has_val = |section: &str, param: &Param, expected: &str| -> String {
        let Some(exp) = scalar_nuon(param, expected) else {
            return "false".to_string();
        };
        let g = clause_given(section, param);
        let v = clause_explicit_val(section, param);
        if param.is_list() {
            format!("({g} and ({exp} in {v}))")
        } else {
            format!("({g} and ({v} == {exp}))")
        }
    };

    let mut sections = Vec::new();
    let mut checks = Vec::new();
    for (section, params) in [("args", &clause_args), ("flags", &clause_flags)] {
        row.push(statement(format!(
            "let {section}: record = (if \"{section}\" in $row {{ $row.{section} }} else {{ {{}} }})"
        )));
        let keys = params.iter().map(|p| Value::test_string(&p.key)).collect();
        row.push(check_fields(section, keys));
        let mut fields = Vec::new();
        for &param in params {
            let key = string(&param.key);
            let present = format!("{key} in ${section}");
            let env = (section == "flags").then(|| environment(param)).flatten();
            if param.required() && !param.has_declared_default() {
                let absent = env
                    .as_ref()
                    .map(|name| format!(" and {name} == null"))
                    .unwrap_or_default();
                row.push(reject(
                    format!("not ({present}){absent}"),
                    format!("missing clause {section}.{}", param.key),
                ));
            }
            let mut fallback = param
                .default
                .as_ref()
                .map(nuon)
                .unwrap_or_else(|| empty_expr(param).to_string());
            if let Some(ParamUsage::Flag(flag)) = &param.usage {
                for cond in flag.default_if.iter().rev() {
                    let (osec, other) = resolve_clause_target(
                        &cond.selector,
                        &format!("clause `{}` default_if", param.usage_name),
                    )?;
                    let test = match &cond.when {
                        Some(when) => clause_has_val(osec, other, when),
                        None => clause_given(osec, other),
                    };
                    let val = default_if_value_nuon(param, &cond.value)?;
                    fallback = format!("(if {test} {{ {val} }} else {{ {fallback} }})");
                }
            }
            if let Some(env) = env {
                let value = env_value(param, &env);
                fallback = format!("(if {env} != null {{ {value} }} else {{ {fallback} }})");
            }
            let bound = format!("(if {present} {{ ${section}.{key} }} else {{ {fallback} }})");
            fields.push((param.key.clone(), Expr::Raw(bound)));
            value_checks(&mut checks, param, section, false);
        }
        sections.push((section.into(), Expr::Record(fields)));
    }

    // Clause-level conditional checks on raw row presence before defaults (after both `$args` and `$flags` are bound).
    for &(section, param) in &clause_params {
        let given = clause_given(section, param);
        let (
            conflicts,
            requires,
            req_if,
            req_if_eq,
            req_if_eq_all,
            req_unless,
            req_unless_all,
            reqs_if,
            overrides,
        ) = match param.usage.as_ref() {
            Some(ParamUsage::Arg(a)) => (
                a.conflicts.as_slice(),
                a.requires.as_slice(),
                a.required_if.as_slice(),
                a.required_if_eq.as_slice(),
                a.required_if_eq_all.as_slice(),
                a.required_unless.as_slice(),
                a.required_unless_all.as_slice(),
                &[][..],
                &[][..],
            ),
            Some(ParamUsage::Flag(f)) => (
                f.conflicts.as_slice(),
                f.requires.as_slice(),
                f.required_if.as_slice(),
                f.required_if_eq.as_slice(),
                f.required_if_eq_all.as_slice(),
                f.required_unless.as_slice(),
                f.required_unless_all.as_slice(),
                f.requires_if.as_slice(),
                f.overrides.as_slice(),
            ),
            None => continue,
        };
        for sel in overrides {
            let (osec, other) =
                resolve_clause_target(sel, &format!("clause `{}` overrides", param.usage_name))?;
            row.push(reject(
                format!(
                    "({} and {})",
                    clause_present(section, param),
                    clause_present(osec, other)
                ),
                format!(
                    "`{}` and `{}` override each other; pass only one in a clause row",
                    param.usage_name, other.usage_name
                ),
            ));
        }
        for sel in conflicts {
            let (osec, other) =
                resolve_clause_target(sel, &format!("clause `{}` conflicts", param.usage_name))?;
            row.push(reject(
                format!("({given} and {})", clause_given(osec, other)),
                format!("`{}` conflicts with `{sel}`", param.usage_name),
            ));
        }
        for sel in requires {
            let (osec, other) =
                resolve_clause_target(sel, &format!("clause `{}` requires", param.usage_name))?;
            if !other.has_declared_default() {
                row.push(reject(
                    format!("({given} and not {})", clause_given(osec, other)),
                    format!("`{}` requires `{}`", param.usage_name, other.usage_name),
                ));
            }
        }
        for cond in reqs_if {
            let (osec, other) = resolve_clause_target(
                &cond.requires,
                &format!("clause `{}` requires_if", param.usage_name),
            )?;
            if !other.has_declared_default() {
                row.push(reject(
                    format!(
                        "({} and not {})",
                        clause_has_val(section, param, &cond.value),
                        clause_given(osec, other)
                    ),
                    format!("`{}` requires `{}`", param.usage_name, other.usage_name),
                ));
            }
        }
        if !param.has_declared_default() {
            let mut triggers = Vec::new();
            for sel in req_if {
                let (osec, other) = resolve_clause_target(
                    sel,
                    &format!("clause `{}` required_if", param.usage_name),
                )?;
                triggers.push(clause_given(osec, other));
            }
            for cond in req_if_eq {
                let (osec, other) = resolve_clause_target(
                    &cond.selector,
                    &format!("clause `{}` required_if_eq", param.usage_name),
                )?;
                triggers.push(clause_has_val(osec, other, &cond.value));
            }
            if !req_if_eq_all.is_empty() {
                let mut all = Vec::new();
                for cond in req_if_eq_all {
                    let (osec, other) = resolve_clause_target(
                        &cond.selector,
                        &format!("clause `{}` required_if_eq_all", param.usage_name),
                    )?;
                    all.push(clause_has_val(osec, other, &cond.value));
                }
                triggers.push(format!("({})", all.join(" and ")));
            }
            if !req_unless.is_empty() || !req_unless_all.is_empty() {
                let mut waivers = Vec::new();
                for sel in req_unless {
                    let (osec, other) = resolve_clause_target(
                        sel,
                        &format!("clause `{}` required_unless", param.usage_name),
                    )?;
                    waivers.push(clause_given(osec, other));
                }
                if !req_unless_all.is_empty() {
                    let mut all = Vec::new();
                    for sel in req_unless_all {
                        let (osec, other) = resolve_clause_target(
                            sel,
                            &format!("clause `{}` required_unless_all", param.usage_name),
                        )?;
                        all.push(clause_given(osec, other));
                    }
                    waivers.push(format!("({})", all.join(" and ")));
                }
                triggers.push(format!("(not ({}))", waivers.join(" or ")));
            }
            if !triggers.is_empty() {
                row.push(reject(
                    format!("(({}) and not {given})", triggers.join(" or ")),
                    format!("missing clause {section}.{}", param.key),
                ));
            }
        }
    }
    row.push(Stmt::Let {
        name: Ident::new("usage")?,
        value: Expr::Record(sections),
    });
    row.push(statement(format!(
        "let checked: {} = $usage",
        command.clause_input_type()
    )));
    row.extend(checks);
    row.push(statement("$checked".into()));
    body.push(Stmt::Let {
        name: Ident::new("__nus_rows")?,
        value: Expr::Pipeline(vec![
            Expr::Var(Ident::new("__nus_input")?),
            Expr::Call {
                name: CommandName::new("each")?,
                args: vec![Expr::Block(row)],
            },
        ]),
    });
    Ok(body)
}

pub(crate) fn script_bindings(command: &Command) -> Result<Vec<Stmt>, SyntaxError> {
    for param in command.positionals.iter().chain(&command.flags) {
        if let Some(reason) = needs_argv(param) {
            return Err(SyntaxError(format!(
                "`{}` uses {reason}. Use the Usage CLI to validate the original arguments",
                param.usage_name
            )));
        }
    }

    let exclusives = exclusive_flags(command);
    let has_exclusive = !exclusives.is_empty();
    let mut body = Vec::new();

    // 1. Mutual overrides: reject when both overriding peers are passed explicitly on argv.
    let mut checked_override_pairs: Vec<(&str, &str)> = Vec::new();
    for flag in command.flags.iter().filter(|p| !p.clause) {
        for peer in overriding_peers(command, flag)? {
            let pair = if flag.usage_name <= peer.usage_name {
                (flag.usage_name.as_str(), peer.usage_name.as_str())
            } else {
                (peer.usage_name.as_str(), flag.usage_name.as_str())
            };
            if checked_override_pairs.contains(&pair) {
                continue;
            }
            checked_override_pairs.push(pair);
            body.push(reject(
                format!("({} and {})", explicit(flag), explicit(peer)),
                format!(
                    "`{}` and `{}` override each other; pass only one when calling from Nu",
                    flag.usage_name, peer.usage_name
                ),
            ));
        }
    }

    // 2. Exclusive flags: compute `$__nus_exclusive` before clause checks so exclusive flags
    //    waive required clauses and required positionals while still rejecting companions.
    if has_exclusive {
        let any_excl = exclusives
            .iter()
            .map(|p| effective_given(command, p))
            .collect::<Result<Vec<_>, _>>()?
            .join(" or ");
        body.push(statement(format!("let __nus_exclusive = ({any_excl})")));
    }

    body.extend(clause_checks_with(command, has_exclusive)?);

    // 3. Enforce exclusive companion rejection (runs even against other flags/args/clauses).
    for excl in &exclusives {
        let excl_given = effective_given(command, excl)?;
        if excl.inherited && !command.path.is_root() {
            body.push(reject(
                excl_given,
                format!(
                    "`--{}` must be given on its own, and `{}` was given too",
                    excl.usage_name, command.path
                ),
            ));
            continue;
        }
        let mut others = Vec::new();
        for other in command
            .positionals
            .iter()
            .chain(&command.flags)
            .filter(|p| !p.clause && *p != *excl)
        {
            others.push(effective_given(command, other)?);
        }
        if command.clause.is_some() {
            others.push("($__nus_rows | is-not-empty)".to_string());
        }
        if !others.is_empty() {
            body.push(reject(
                format!("({excl_given} and ({}))", others.join(" or ")),
                format!(
                    "`--{}` must be given on its own without other arguments or flags",
                    excl.usage_name
                ),
            ));
        }
    }

    // 4. Pairwise conflicts (run even when an exclusive flag is given, matching Usage).
    for param in command
        .positionals
        .iter()
        .chain(&command.flags)
        .filter(|p| !p.clause)
    {
        let conflicts: &[String] = match param.usage.as_ref() {
            Some(ParamUsage::Arg(a)) => &a.conflicts,
            Some(ParamUsage::Flag(f)) => &f.conflicts,
            None => &[],
        };
        if conflicts.is_empty() {
            continue;
        }
        let param_given = effective_given(command, param)?;
        for selector in conflicts {
            let other = resolve_command_selector(
                command,
                selector,
                &format!("`{}` conflicts", param.usage_name),
            )?;
            let other_given = effective_given(command, other)?;
            body.push(reject(
                format!("({param_given} and {other_given})"),
                format!("`{}` conflicts with `{selector}`", param.usage_name),
            ));
        }
    }

    // 5. Evaluate `default_if` match flags against argv+env only (before binding defaults).
    for param in command.flags.iter().filter(|p| !p.clause) {
        let entries = default_if_entries(command, param)?;
        if !entries.is_empty() {
            let any_match = entries
                .into_iter()
                .map(|(cond, _)| cond)
                .collect::<Vec<_>>()
                .join(" or ");
            body.push(statement(format!(
                "let {} = ({any_match})",
                default_if_var(param)
            )));
        }
    }

    // 6. Groups (mutually exclusive & required groups).
    group_checks(command, has_exclusive, &mut body)?;

    // 7. Positive requirements (`required`, `required_if`, `required_if_eq`, `required_if_eq_all`,
    //    `required_unless`, `required_unless_all`, `requires`, `requires_if`), waived by `$__nus_exclusive`.
    for param in command
        .positionals
        .iter()
        .chain(&command.flags)
        .filter(|p| !p.clause)
    {
        let (requires, req_if, req_if_eq, req_if_eq_all, req_unless, req_unless_all, reqs_if) =
            match param.usage.as_ref() {
                Some(ParamUsage::Arg(a)) => (
                    a.requires.as_slice(),
                    a.required_if.as_slice(),
                    a.required_if_eq.as_slice(),
                    a.required_if_eq_all.as_slice(),
                    a.required_unless.as_slice(),
                    a.required_unless_all.as_slice(),
                    &[][..],
                ),
                Some(ParamUsage::Flag(f)) => (
                    f.requires.as_slice(),
                    f.required_if.as_slice(),
                    f.required_if_eq.as_slice(),
                    f.required_if_eq_all.as_slice(),
                    f.required_unless.as_slice(),
                    f.required_unless_all.as_slice(),
                    f.requires_if.as_slice(),
                ),
                None => continue,
            };

        let param_given = effective_given(command, param)?;
        for selector in requires {
            let target = resolve_command_selector(
                command,
                selector,
                &format!("`{}` requires", param.usage_name),
            )?;
            let target_sat = is_satisfied(command, target)?;
            if target_sat != "true" {
                body.push(reject(
                    guard_exclusive(
                        format!("({param_given} and not {target_sat})"),
                        has_exclusive,
                    ),
                    format!("`{}` requires `{}`", param.usage_name, target.usage_name),
                ));
            }
        }
        for cond in reqs_if {
            let target = resolve_command_selector(
                command,
                &cond.requires,
                &format!("`{}` requires_if", param.usage_name),
            )?;
            let target_sat = is_satisfied(command, target)?;
            if target_sat != "true" {
                let matched = has_explicit_value(command, param, &cond.value)?;
                body.push(reject(
                    guard_exclusive(format!("({matched} and not {target_sat})"), has_exclusive),
                    format!("`{}` requires `{}`", param.usage_name, target.usage_name),
                ));
            }
        }

        let mut triggers = Vec::new();
        let positional_enforced_by_sig = param.kind == ParamKind::Required
            && param.env_names().is_empty()
            && !has_exclusive
            && !positional_has_unless(param);
        if param.required() && !param.is_list() && !positional_enforced_by_sig {
            triggers.push("true".to_string());
        }
        for sel in req_if {
            let target = resolve_command_selector(
                command,
                sel,
                &format!("`{}` required_if", param.usage_name),
            )?;
            triggers.push(effective_given(command, target)?);
        }
        for cond in req_if_eq {
            let target = resolve_command_selector(
                command,
                &cond.selector,
                &format!("`{}` required_if_eq", param.usage_name),
            )?;
            triggers.push(has_explicit_value(command, target, &cond.value)?);
        }
        if !req_if_eq_all.is_empty() {
            let mut all = Vec::new();
            for cond in req_if_eq_all {
                let target = resolve_command_selector(
                    command,
                    &cond.selector,
                    &format!("`{}` required_if_eq_all", param.usage_name),
                )?;
                all.push(has_explicit_value(command, target, &cond.value)?);
            }
            triggers.push(format!("({})", all.join(" and ")));
        }
        if !req_unless.is_empty() || !req_unless_all.is_empty() {
            let mut waivers = Vec::new();
            for sel in req_unless {
                let target = resolve_command_selector(
                    command,
                    sel,
                    &format!("`{}` required_unless", param.usage_name),
                )?;
                waivers.push(effective_given(command, target)?);
            }
            if !req_unless_all.is_empty() {
                let mut all = Vec::new();
                for sel in req_unless_all {
                    let target = resolve_command_selector(
                        command,
                        sel,
                        &format!("`{}` required_unless_all", param.usage_name),
                    )?;
                    all.push(effective_given(command, target)?);
                }
                waivers.push(format!("({})", all.join(" and ")));
            }
            triggers.push(format!("(not ({}))", waivers.join(" or ")));
        }
        if !triggers.is_empty() && !param.has_declared_default() {
            let sat = is_satisfied(command, param)?;
            if sat != "true" {
                let trigger = if triggers.iter().any(|t| t == "true") {
                    None
                } else {
                    Some(format!("({})", triggers.join(" or ")))
                };
                let mut cond = match trigger {
                    Some(t) => format!("({t} and not {sat})"),
                    None => format!("not {sat}"),
                };
                if let Some(over) = overridden_expr(command, param)? {
                    cond = format!("((not {over}) and ({cond}))");
                }
                body.push(reject(
                    guard_exclusive(cond, has_exclusive),
                    format!("missing required parameter `{}`", param.usage_name),
                ));
            }
        }
    }

    let bind = |p: &Param| field(command, p);
    let mut usage = Usage::bind(command, bind, bind)?;
    if let Some(name) = &command.clause {
        usage.clause = Some((identifier(name).key, Expr::Var(Ident::new("__nus_rows")?)));
    }
    body.push(Stmt::Let {
        name: Ident::new("usage")?,
        value: usage.expression(),
    });
    for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
        for param in params.iter().filter(|p| !p.clause) {
            value_checks(&mut body, param, section, has_exclusive);
        }
    }
    body.extend(
        crate::interpret::task_resolutions(command)
            .into_iter()
            .map(statement),
    );
    Ok(body)
}
