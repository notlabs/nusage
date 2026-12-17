//! Lower script bindings to native Nu. Check presence before applying defaults.

use nusage_model::{Command, Completer, Param, ParamKind, ParamUsage, identifier};
use nusage_nu::{CommandName, Expr, Ident, Param as NuParam, Stmt, SyntaxError, Type, Value, nuon};

use super::Usage;
use crate::common::{Target, nu_params, param_value};

fn late_default(command: &Command, param: &Param) -> bool {
    !command.usage.groups.is_empty() || !param.env_names().is_empty()
}

pub(crate) fn script_params(
    command: &Command,
    target: Target,
) -> Result<Vec<NuParam>, SyntaxError> {
    let mut params = Vec::from_iter(clause_param(command)?);
    for param in command
        .positionals
        .iter()
        .chain(&command.flags)
        .filter(|p| !p.clause)
    {
        let mut signature = nu_params(&param.script_input(), target)?;
        if late_default(command, param) {
            match &mut signature[0] {
                NuParam::Positional {
                    optional, default, ..
                } => {
                    *optional |= default.is_some() || !param.env_names().is_empty();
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
        ParamKind::Switch => match &param.negate {
            Some(no) => format!("(${var} or ${})", no.replace('-', "_")),
            None => format!("${var}"),
        },
        ParamKind::Rest => format!("((${var} | length) > 0)"),
        _ => format!("(${var} != null)"),
    }
}

fn given(param: &Param) -> String {
    let supplied = explicit(param);
    match environment(param) {
        Some(env) => format!("({supplied} or {env} != null)"),
        None => supplied,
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

fn field(command: &Command, param: &Param) -> Result<Expr, SyntaxError> {
    let ordinary = param_value(param)?;
    if !late_default(command, param) && param.kind != ParamKind::Rest {
        return Ok(ordinary);
    }
    let env = environment(param);
    if env.is_none() && (param.default.is_none() || param.kind == ParamKind::Switch) {
        return Ok(ordinary);
    }
    let mut fallback = param
        .default
        .as_ref()
        .map(nuon)
        .unwrap_or_else(|| match param.kind {
            ParamKind::Rest => "[]".into(),
            ParamKind::Switch => "false".into(),
            _ => "null".into(),
        });
    if let Some(env) = env {
        let value = env_value(param, &env);
        fallback = format!("(if {env} != null {{ {value} }} else {{ {fallback} }})");
    }
    let mut supplied = format!("${}", param.var);
    if let Some(no) = &param.negate {
        supplied = format!("(not ${})", no.replace('-', "_"));
    }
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

fn matches_selector(param: &Param, selector: &str) -> bool {
    match &param.usage {
        Some(ParamUsage::Arg(arg)) => arg.name == selector,
        Some(ParamUsage::Flag(flag)) => {
            flag.negate.as_deref() == Some(selector)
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

fn group_checks(command: &Command, body: &mut Vec<Stmt>) -> Result<(), SyntaxError> {
    for group in &command.usage.groups {
        let name = &group.name;
        let mut members = Vec::new();
        for selector in &group.members {
            let param = command.positionals.iter().chain(&command.flags)
                .find(|p| !p.clause && matches_selector(p, selector))
                .ok_or_else(|| SyntaxError(format!(
                    "group `{name}` refers to `{selector}` outside the Nu signature, use the Usage CLI"
                )))?;
            if !members.contains(&param) {
                members.push(param);
            }
        }
        let supplied = members
            .iter()
            .map(|p| given(p))
            .collect::<Vec<_>>()
            .join(" ");
        if !group.multiple {
            body.push(reject(
                format!("([{supplied}] | where {{|given| $given}} | length) > 1"),
                format!("only one member of group `{name}` may be given"),
            ));
        }
        if group.required && !members.iter().any(|p| p.has_declared_default()) {
            body.push(reject(
                format!("true not-in [{supplied}]"),
                format!("a member of group `{name}` is required"),
            ));
        }
    }
    Ok(())
}

fn value_checks(body: &mut Vec<Stmt>, param: &Param, section: &str) {
    let value = format!("$usage.{section}.{}", param.key);
    if param.kind == ParamKind::Count {
        body.push(reject(
            format!("{value} < {}", param.minimum_count()),
            format!("invalid count for {value}"),
        ));
    }
    if param.is_list() {
        let min = param.minimum_items();
        if min > 0 {
            let nonempty = if param.required() {
                String::new()
            } else {
                format!("({value} | length) > 0 and ")
            };
            body.push(reject(
                format!("{nonempty}({value} | length) < {min}"),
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

/// Usage has no entry point for validating relationships on already-typed parameters.
/// Leave those contracts to its parser, with a diagnostic.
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
    let conditional = match param.usage.as_ref()? {
        ParamUsage::Arg(a) => {
            !a.conflicts.is_empty()
                || !a.requires.is_empty()
                || !a.required_if.is_empty()
                || !a.required_if_eq.is_empty()
                || !a.required_if_eq_all.is_empty()
                || !a.required_unless.is_empty()
                || !a.required_unless_all.is_empty()
        }
        ParamUsage::Flag(f) => {
            if f.var
                && f.arg
                    .iter()
                    .any(|a| a.var && (a.var_min.is_some() || a.var_max.is_some()))
            {
                return Some("per-occurrence value bounds");
            }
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
    };
    conditional.then_some("conditional parameter rules")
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

/// Nu 0.117's parameter check with a default does not reliably inspect every
/// list element. Materialize and type-check each completed row before effects.
/// Binary wrappers still forward the original rows to preserve omission.
pub(crate) fn clause_checks(command: &Command) -> Result<Vec<Stmt>, SyntaxError> {
    let Some(clause) = &command.usage.clause else {
        return Ok(vec![]);
    };
    let var = identifier(&clause.name).var;
    let mut body = vec![statement(format!("let __nus_input: list<record> = ${var}"))];
    if clause.separator.is_some() {
        body.push(reject(
            format!("(${var} | is-empty)"),
            format!("expected at least one row in {var}"),
        ));
    }
    let mut row = vec![
        statement("let row: record = $in".into()),
        check_fields("row", ["args", "flags"].map(Value::test_string).to_vec()),
    ];
    let mut sections = Vec::new();
    let mut checks = Vec::new();
    for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
        row.push(statement(format!(
            "let {section}: record = (if \"{section}\" in $row {{ $row.{section} }} else {{ {{}} }})"
        )));
        let members = params.iter().filter(|p| p.clause);
        let keys = members
            .clone()
            .map(|p| Value::test_string(&p.key))
            .collect();
        row.push(check_fields(section, keys));
        let mut fields = Vec::new();
        for param in members {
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
            let mut fallback =
                param
                    .default
                    .as_ref()
                    .map(nuon)
                    .unwrap_or_else(|| match param.kind {
                        ParamKind::Switch => "false".into(),
                        ParamKind::Count => "0".into(),
                        ParamKind::Rest | ParamKind::Repeated => "[]".into(),
                        _ => "null".into(),
                    });
            if let Some(env) = env {
                let value = env_value(param, &env);
                fallback = format!("(if {env} != null {{ {value} }} else {{ {fallback} }})");
            }
            let bound = format!("(if {present} {{ ${section}.{key} }} else {{ {fallback} }})");
            fields.push((param.key.clone(), Expr::Raw(bound)));
            value_checks(&mut checks, param, section);
        }
        sections.push((section.into(), Expr::Record(fields)));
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
    let mut body = clause_checks(command)?;
    group_checks(command, &mut body)?;
    for param in command.positionals.iter().chain(&command.flags) {
        if let Some(reason) = needs_argv(param) {
            return Err(SyntaxError(format!(
                "`{}` uses {reason}. Use the Usage CLI to validate the original arguments",
                param.usage_name
            )));
        }
        if !param.clause
            && param.required()
            && !param.has_declared_default()
            && !param.is_list()
            && (param.kind != ParamKind::Required || !param.env_names().is_empty())
        {
            body.push(reject(
                format!("not {}", given(param)),
                format!("missing required parameter `{}`", param.usage_name),
            ));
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
            value_checks(&mut body, param, section);
        }
    }
    body.extend(
        crate::interpret::task_resolutions(command)
            .into_iter()
            .map(statement),
    );
    Ok(body)
}
