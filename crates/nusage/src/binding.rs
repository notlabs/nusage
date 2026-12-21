//! One projection of a command to `$usage`, for concrete values and generated Nu expressions.

pub(crate) mod declarations;
mod generated;
pub(crate) use generated::{clause_checks, clause_param, script_bindings, script_params};

use nu_protocol::{CompareTypes, Record, Span, Value};
use nusage_model::{Command, NuType, Param, ParamKind, ParamUsage, identifier, nu_type};
use nusage_nu::Expr;
use serde_json::{Map, Value as Json};

type Fields<T> = Vec<(String, T)>;

pub(crate) fn usage_json(
    script: &std::path::Path,
    record: &Value,
) -> Result<Map<String, Json>, nusage_spec::Diagnostic> {
    let json = nusage_plugin::value::to_json(record)
        .map_err(|err| nusage_spec::Diagnostic::new(script, err.to_string()))?;
    let Json::Object(fields) = json else {
        unreachable!("script bindings are records")
    };
    Ok(fields)
}

pub(crate) struct Usage<T> {
    cmd: Vec<String>,
    pub args: Fields<T>,
    pub flags: Fields<T>,
    pub clause: Option<(String, T)>,
    pub external: Option<Vec<String>>,
}

impl<T> Usage<T> {
    pub fn bind<E>(
        command: &Command,
        arg: impl FnMut(&Param) -> Result<T, E>,
        flag: impl FnMut(&Param) -> Result<T, E>,
    ) -> Result<Self, E> {
        fn fields<T, E>(
            params: &[Param],
            mut bind: impl FnMut(&Param) -> Result<T, E>,
        ) -> Result<Fields<T>, E> {
            params
                .iter()
                .filter(|p| !p.clause)
                .map(|p| Ok((p.key.clone(), bind(p)?)))
                .collect()
        }
        Ok(Self {
            cmd: command.path.words().to_vec(),
            args: fields(&command.positionals, arg)?,
            flags: fields(&command.flags, flag)?,
            clause: None,
            external: None,
        })
    }

    fn finish(self, literal: impl Fn(Value) -> T, record: impl Fn(Fields<T>) -> T) -> T {
        let words = |words: Vec<String>| {
            let span = Span::unknown();
            literal(Value::list(
                words.into_iter().map(|s| Value::string(s, span)).collect(),
                span,
            ))
        };
        let mut fields = vec![
            ("cmd".into(), words(self.cmd)),
            ("args".into(), record(self.args)),
            ("flags".into(), record(self.flags)),
        ];
        if let Some(clause) = self.clause {
            fields.push(("clauses".into(), record(vec![clause])));
        }
        if let Some(external) = self.external {
            fields.push(("external".into(), words(external)));
        }
        record(fields)
    }
}

impl Usage<Expr> {
    pub fn expression(self) -> Expr {
        self.finish(Expr::Literal, Expr::Record)
    }
}

impl Usage<Value> {
    /// Only the outer list repeats.
    /// Both sections follow the same declaration and conversion rules as ordinary arguments and flags.
    pub fn row(
        command: &Command,
        mut bind: impl FnMut(&str, &Param) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let span = Span::unknown();
        let mut row = Record::new();
        for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
            let mut fields = Record::new();
            for param in params.iter().filter(|p| p.clause) {
                fields.push(param.key.clone(), bind(section, param)?);
            }
            row.push(section, Value::record(fields, span));
        }
        Ok(Value::record(row, span))
    }

    pub fn value(self) -> Value {
        self.finish(std::convert::identity, |fields| {
            Value::record(Record::from_iter(fields), Span::unknown())
        })
    }
}

/// Read a saved invocation without rebuilding argv or consulting the planner's environment.
pub(crate) fn from_json(command: &Command, input: Map<String, Json>) -> Result<Value, String> {
    let span = Span::unknown();
    let mut args = Map::new();
    let mut flags = Map::new();
    let mut clauses = Map::new();
    let mut external = None;
    if input.keys().any(|key| {
        matches!(
            key.as_str(),
            "args" | "flags" | "cmd" | "external" | "clauses"
        )
    }) {
        for (key, value) in input {
            match (key.as_str(), value) {
                ("cmd", _) => {} // Already resolved to this exact command by the planner.
                ("args", Json::Object(map)) => args = map,
                ("flags", Json::Object(map)) => flags = map,
                ("clauses", Json::Object(map)) => clauses = map,
                ("args" | "flags", _) => return Err(format!("expected a record in $usage.{key}")),
                ("external", words) if command.usage.external_subcommand => {
                    external = Some(
                        serde_json::from_value(words)
                            .map_err(|_| "expected a list of strings in $usage.external")?,
                    );
                }
                _ => return Err(format!("unknown field $usage.{key}")),
            }
        }
    } else {
        // Flat bindings are unambiguous only when one section owns the key.
        for (key, value) in input {
            let arg = command.positionals.iter().any(|p| p.key == key);
            let flag = command.flags.iter().any(|p| p.key == key);
            match (arg, flag) {
                (true, false) => args.insert(key, value),
                (false, true) => flags.insert(key, value),
                (true, true) => {
                    return Err(format!("ambiguous binding `{key}`, use args and flags"));
                }
                _ => return Err(format!("unknown binding `{key}`")),
            };
        }
    }

    let mut record = Usage::bind(
        command,
        |param| bind_field("args", param, args.remove(&param.key)),
        |param| bind_field("flags", param, flags.remove(&param.key)),
    )?;
    // Usage can also bind non-global parameters on the way to a subcommand.
    let ancestors = &command.usage.ancestors;
    for (name, value) in args {
        if !ancestors
            .iter()
            .flat_map(|a| &a.args)
            .any(|a| identifier(&a.name).key == name)
        {
            return Err(format!("unknown argument $usage.args.{name}"));
        }
        record
            .args
            .push((name, nusage_plugin::value::from_json(value, span)));
    }
    for (name, value) in flags {
        if !ancestors
            .iter()
            .flat_map(|a| &a.flags)
            .chain(&command.usage.hidden_flags)
            .any(|f| identifier(&f.name).key == name)
        {
            return Err(format!("unknown flag $usage.flags.{name}"));
        }
        record
            .flags
            .push((name, nusage_plugin::value::from_json(value, span)));
    }
    if let Some(name) = &command.clause {
        let key = identifier(name).key;
        let rows = match clauses.remove(&key) {
            None => Vec::new(),
            Some(Json::Array(items)) => items,
            _ => return Err(format!("expected a list in $usage.clauses.{key}")),
        };
        if rows.is_empty()
            && command
                .usage
                .clause
                .as_ref()
                .is_some_and(|c| c.separator.is_some())
        {
            return Err(format!("expected at least one row in $usage.clauses.{key}"));
        }
        let mut restored = Vec::with_capacity(rows.len());
        for (i, row) in rows.into_iter().enumerate() {
            let path = format!("clauses.{key}.{i}");
            let Json::Object(mut row) = row else {
                return Err(format!("expected a record in $usage.{path}"));
            };
            let value = Usage::row(command, |section, p| {
                let supplied = row
                    .get_mut(section)
                    .and_then(|v| v.as_object_mut())
                    .and_then(|m| m.remove(&p.key));
                bind_field(&format!("{path}.{section}"), p, supplied)
            })?;
            for (section, value) in row {
                if !matches!(section.as_str(), "args" | "flags") {
                    return Err(format!("unknown field $usage.{path}.{section}"));
                }
                let Json::Object(fields) = value else {
                    return Err(format!("expected a record in $usage.{path}.{section}"));
                };
                if let Some(field) = fields.keys().next() {
                    return Err(format!("unknown field $usage.{path}.{section}.{field}"));
                }
            }
            restored.push(value);
        }
        record.clause = Some((key, Value::list(restored, span)));
    }
    if let Some(key) = clauses.keys().next() {
        return Err(format!("unknown clause $usage.clauses.{key}"));
    }
    record.external = external;
    Ok(record.value())
}

fn bind_field(section: &str, param: &Param, supplied: Option<Json>) -> Result<Value, String> {
    let field = format!("$usage.{section}.{}", param.key);
    let span = Span::unknown();
    let ty = nu_type(&NuType(param.bound_type()))?;
    let value = match supplied {
        Some(value) => nusage_plugin::value::decode_binding(value, &ty)
            .map_err(|why| format!("invalid {field}: {why}"))?,
        None if matches!(&param.usage, Some(ParamUsage::Flag(f)) if !f.default_if.is_empty()) => {
            return Err(format!(
                "supply the bound value of {field}, its conditional default needs the original arguments"
            ));
        }
        None if param.required() && !param.has_declared_default() => {
            return Err(format!("missing required {field}"));
        }
        None => param.default.clone().unwrap_or_else(|| match param.kind {
            ParamKind::Switch => Value::bool(false, span),
            ParamKind::Rest => Value::list(vec![], span),
            _ => Value::nothing(span),
        }),
    };
    if !value.is_assignable_to(&ty) {
        return Err(format!(
            "invalid {field}: expected {ty}, got {}",
            value.get_type()
        ));
    }
    if value.is_nothing() {
        return Ok(value);
    }
    if param.kind == ParamKind::Count && value.as_int().is_ok_and(|n| n < param.minimum_count()) {
        return Err(format!("invalid count for {field}"));
    }
    let values = if param.is_list() {
        let items = value.as_list().map_err(|e| e.to_string())?;
        if (param.required() || !items.is_empty()) && items.len() < param.minimum_items()
            || param.list_bounds().1.is_some_and(|max| items.len() > max)
        {
            return Err(format!("invalid number of values for {field}"));
        }
        items
    } else {
        std::slice::from_ref(&value)
    };
    if let Some(choices) = param.static_choices() {
        let accepted = param.choice_values(choices, false);
        for item in values {
            let valid = match item {
                Value::String { val, .. } => choices.matches(val),
                _ => accepted.contains(item),
            };
            if !valid {
                return Err(format!(
                    "invalid choice for {field}: expected one of {:?}",
                    choices.choices
                ));
            }
        }
    }
    Ok(value)
}
