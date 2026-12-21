//! One projection of a command to `$usage`, for concrete values and generated Nu expressions.

mod generated;
pub(crate) use generated::{clause_checks, clause_param, script_bindings, script_params};

use nu_protocol::{CompareTypes, Record, Span, Value};
use nusage_model::{Command, NuType, Param, ParamKind, ParamUsage, identifier, nu_type};
use nusage_nu::Expr;
use serde_json::{Map, Value as Json};
use usage::{SpecArg, SpecChoices, SpecFlag, SpecGroup};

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
            external: command.usage.external_subcommand.then(Vec::new),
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

#[derive(Clone, Copy)]
enum BoundSpec<'a> {
    Arg(&'a SpecArg),
    Flag(&'a SpecFlag),
}

struct BoundEntry<'a> {
    section: &'static str,
    key: String,
    spec: BoundSpec<'a>,
    value: Value,
    active: bool,
    satisfied: bool,
    inherited_exclusive: bool,
}

impl<'a> BoundEntry<'a> {
    fn usage_name(&self) -> &'a str {
        match self.spec {
            BoundSpec::Arg(a) => &a.name,
            BoundSpec::Flag(f) => &f.name,
        }
    }

    fn matches_selector(&self, selector: &str) -> bool {
        match self.spec {
            BoundSpec::Arg(arg) => arg.name == selector,
            BoundSpec::Flag(flag) => {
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
        }
    }

    fn has_declared_default(&self) -> bool {
        match self.spec {
            BoundSpec::Arg(a) => !a.default.is_empty(),
            BoundSpec::Flag(f) => {
                !f.default.is_empty() || f.arg.iter().any(|a| !a.default.is_empty())
            }
        }
    }

    fn is_required(&self) -> bool {
        match self.spec {
            BoundSpec::Arg(a) => a.required,
            BoundSpec::Flag(f) => f.required,
        }
    }

    fn is_exclusive(&self) -> bool {
        matches!(self.spec, BoundSpec::Flag(f) if f.exclusive)
    }

    fn has_value(&self, expected: &str) -> bool {
        self.active && value_matches_text(&self.value, expected)
    }
}

fn json_is_active_flag(flag: &SpecFlag, raw: &Json) -> bool {
    match (&flag.arg, flag.count, flag.var) {
        (None, true, _) => {
            let def = if flag.var {
                flag.default.len() as i64
            } else {
                i64::from(
                    flag.default
                        .first()
                        .is_some_and(|s| Param::TRUE_FALLBACKS.contains(&s.as_str())),
                )
            };
            raw.as_i64().is_some_and(|n| n != def)
        }
        (None, false, _) => {
            let def_true = flag
                .default
                .first()
                .is_some_and(|s| Param::TRUE_FALLBACKS.contains(&s.as_str()));
            match raw.as_bool() {
                Some(b) if def_true => !b,
                Some(b) => b,
                None => false,
            }
        }
        (Some(arg), _, repeated) => {
            if raw.is_null() {
                return false;
            }
            if repeated || arg.var {
                return raw.as_array().is_some_and(|a| !a.is_empty());
            }
            true
        }
    }
}

fn has_exclusive_in_json(command: &Command, flags: &Map<String, Json>) -> bool {
    for param in command.flags.iter().filter(|p| !p.clause) {
        if let Some(ParamUsage::Flag(flag)) = &param.usage
            && flag.exclusive
            && let Some(raw) = flags.get(&param.key)
            && json_is_active_flag(flag, raw)
        {
            return true;
        }
    }
    for flag in command
        .usage
        .hidden_flags
        .iter()
        .chain(command.usage.ancestors.iter().flat_map(|a| &a.flags))
    {
        if flag.exclusive
            && let Some(raw) = flags.get(&identifier(&flag.name).key)
            && json_is_active_flag(flag, raw)
        {
            return true;
        }
    }
    false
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
                ("args" | "flags" | "clauses", _) => {
                    return Err(format!("expected a record in $usage.{key}"));
                }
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
        // Flat bindings are unambiguous only when one non-clause section owns the key.
        for (key, value) in input {
            let arg = command
                .positionals
                .iter()
                .any(|p| !p.clause && p.key == key);
            let flag = command.flags.iter().any(|p| !p.clause && p.key == key);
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

    let exclusive_present = has_exclusive_in_json(command, &flags);
    let mut supplied_args = std::collections::BTreeSet::new();
    let mut supplied_flags = std::collections::BTreeSet::new();

    let mut record = Usage::bind(
        command,
        |param| {
            let raw = args.remove(&param.key);
            if raw.is_some() {
                supplied_args.insert(param.key.clone());
            }
            bind_field("args", param, raw, exclusive_present)
        },
        |param| {
            let raw = flags.remove(&param.key);
            if raw.is_some() {
                supplied_flags.insert(param.key.clone());
            }
            bind_field("flags", param, raw, exclusive_present)
        },
    )?;

    let mut entries: Vec<BoundEntry<'_>> = Vec::new();
    for (param, (_, value)) in command
        .positionals
        .iter()
        .filter(|p| !p.clause)
        .zip(&record.args)
    {
        if let Some(ParamUsage::Arg(arg)) = &param.usage {
            let (active, satisfied) =
                param_activity(param, value, supplied_args.contains(&param.key));
            entries.push(BoundEntry {
                section: "args",
                key: param.key.clone(),
                spec: BoundSpec::Arg(arg),
                value: value.clone(),
                active,
                satisfied,
                inherited_exclusive: false,
            });
        }
    }
    for (param, (_, value)) in command
        .flags
        .iter()
        .filter(|p| !p.clause)
        .zip(&record.flags)
    {
        if let Some(ParamUsage::Flag(flag)) = &param.usage {
            let (active, satisfied) =
                param_activity(param, value, supplied_flags.contains(&param.key));
            entries.push(BoundEntry {
                section: "flags",
                key: param.key.clone(),
                spec: BoundSpec::Flag(flag),
                value: value.clone(),
                active,
                satisfied,
                inherited_exclusive: param.inherited && flag.exclusive,
            });
        }
    }

    // Usage can also bind non-global ancestor parameters and hidden flags on the way to a subcommand.
    let ancestors = &command.usage.ancestors;
    let ancestor_args: Vec<&SpecArg> = ancestors.iter().flat_map(|a| &a.args).collect();
    for (name, raw) in args {
        let Some(arg) = ancestor_args
            .iter()
            .copied()
            .find(|a| identifier(&a.name).key == name)
        else {
            return Err(format!("unknown argument $usage.args.{name}"));
        };
        let value = validate_spec_arg(&format!("$usage.args.{name}"), arg, raw, exclusive_present)?;
        let (active, satisfied) = spec_arg_activity(arg, &value);
        entries.push(BoundEntry {
            section: "args",
            key: name.clone(),
            spec: BoundSpec::Arg(arg),
            value: value.clone(),
            active,
            satisfied,
            inherited_exclusive: false,
        });
        record.args.push((name, value));
    }
    // Track unsupplied ancestor args for relationship/requirement checks without polluting `record.args`.
    for arg in ancestor_args {
        let key = identifier(&arg.name).key;
        if entries.iter().any(|e| e.section == "args" && e.key == key) {
            continue;
        }
        let has_default = !arg.default.is_empty();
        entries.push(BoundEntry {
            section: "args",
            key,
            spec: BoundSpec::Arg(arg),
            value: if arg.var {
                Value::list(Vec::new(), span)
            } else {
                Value::nothing(span)
            },
            active: false,
            satisfied: has_default,
            inherited_exclusive: false,
        });
    }

    let extra_flags: Vec<(&SpecFlag, bool)> = ancestors
        .iter()
        .flat_map(|a| a.flags.iter().map(|f| (f, true)))
        .chain(command.usage.hidden_flags.iter().map(|f| (f, false)))
        .collect();
    for (name, raw) in flags {
        let Some((flag, is_ancestor)) = extra_flags
            .iter()
            .copied()
            .find(|(f, _)| identifier(&f.name).key == name)
        else {
            return Err(format!("unknown flag $usage.flags.{name}"));
        };
        let value = validate_spec_flag(
            &format!("$usage.flags.{name}"),
            flag,
            raw,
            exclusive_present,
        )?;
        let (active, satisfied) = spec_flag_activity(flag, &value, true);
        entries.push(BoundEntry {
            section: "flags",
            key: name.clone(),
            spec: BoundSpec::Flag(flag),
            value: value.clone(),
            active,
            satisfied,
            inherited_exclusive: is_ancestor && flag.exclusive,
        });
        record.flags.push((name, value));
    }
    for (flag, is_ancestor) in extra_flags {
        let key = identifier(&flag.name).key;
        if entries.iter().any(|e| e.section == "flags" && e.key == key) {
            continue;
        }
        let has_default =
            !flag.default.is_empty() || flag.arg.iter().any(|a| !a.default.is_empty());
        entries.push(BoundEntry {
            section: "flags",
            key,
            spec: BoundSpec::Flag(flag),
            value: Value::nothing(span),
            active: false,
            satisfied: has_default,
            inherited_exclusive: is_ancestor && flag.exclusive,
        });
    }

    let mut has_clause_rows = false;
    if let Some(name) = &command.clause {
        let key = identifier(name).key;
        let rows = match clauses.remove(&key) {
            None => Vec::new(),
            Some(Json::Array(items)) => items,
            _ => return Err(format!("expected a list in $usage.clauses.{key}")),
        };
        if !exclusive_present
            && rows.is_empty()
            && command
                .usage
                .clause
                .as_ref()
                .is_some_and(|c| c.separator.is_some())
        {
            return Err(format!("expected at least one row in $usage.clauses.{key}"));
        }
        has_clause_rows = !rows.is_empty();
        let mut restored = Vec::with_capacity(rows.len());
        for (i, row) in rows.into_iter().enumerate() {
            let path = format!("clauses.{key}.{i}");
            let Json::Object(mut row) = row else {
                return Err(format!("expected a record in $usage.{path}"));
            };
            let mut row_supplied: std::collections::BTreeSet<(String, String)> =
                std::collections::BTreeSet::new();
            let value = Usage::row(command, |section, p| {
                let raw = row
                    .get_mut(section)
                    .and_then(|v| v.as_object_mut())
                    .and_then(|m| m.remove(&p.key));
                if raw.is_some() {
                    row_supplied.insert((section.to_string(), p.key.clone()));
                }
                bind_field(&format!("{path}.{section}"), p, raw, false)
            })?;
            let mut row_entries: Vec<BoundEntry<'_>> = Vec::new();
            if let Value::Record { val: row_rec, .. } = &value {
                for (section, params) in [("args", &command.positionals), ("flags", &command.flags)]
                {
                    let Some(Value::Record { val: sec_rec, .. }) = row_rec.get(section) else {
                        continue;
                    };
                    for p in params.iter().filter(|p| p.clause) {
                        let Some(val) = sec_rec.get(&p.key) else {
                            continue;
                        };
                        let Some(usage) = &p.usage else {
                            continue;
                        };
                        let (active, satisfied) = param_activity(
                            p,
                            val,
                            row_supplied.contains(&(section.to_string(), p.key.clone())),
                        );
                        let spec = match usage {
                            ParamUsage::Arg(a) => BoundSpec::Arg(a),
                            ParamUsage::Flag(f) => BoundSpec::Flag(f),
                        };
                        row_entries.push(BoundEntry {
                            section,
                            key: p.key.clone(),
                            spec,
                            value: val.clone(),
                            active,
                            satisfied,
                            inherited_exclusive: false,
                        });
                    }
                }
            }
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
            apply_default_if_provenance(&mut row_entries);
            check_relationships(&row_entries, &[], false, true, false)?;
            restored.push(value);
        }
        record.clause = Some((key, Value::list(restored, span)));
    }
    if let Some(key) = clauses.keys().next() {
        return Err(format!("unknown clause $usage.clauses.{key}"));
    }

    apply_default_if_provenance(&mut entries);
    check_relationships(
        &entries,
        &command.usage.groups,
        has_clause_rows,
        command.path.is_root(),
        exclusive_present,
    )?;

    record.external = external.or_else(|| command.usage.external_subcommand.then(Vec::new));
    Ok(record.value())
}

/// Values produced by a matching `default_if` rule are conditional defaults, not explicit user values.
/// Mark them inactive (while remaining satisfied) before relationship checks so `requires_if`, conflicts, and exclusive rules match Usage.
fn apply_default_if_provenance(entries: &mut [BoundEntry<'_>]) {
    let snapshot: Vec<(bool, Value)> = entries
        .iter()
        .map(|entry| (entry.active, entry.value.clone()))
        .collect();
    let mut from_default_if = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if !entry.active {
            continue;
        }
        let BoundSpec::Flag(flag) = entry.spec else {
            continue;
        };
        if flag.default_if.is_empty() {
            continue;
        }
        let matched = flag.default_if.iter().find(|cond| {
            entries
                .iter()
                .enumerate()
                .find(|(_, target)| target.matches_selector(&cond.selector))
                .is_some_and(|(t_idx, _)| {
                    let (t_active, ref t_val) = snapshot[t_idx];
                    t_active
                        && cond
                            .when
                            .as_deref()
                            .is_none_or(|expected| value_matches_text(t_val, expected))
                })
        });
        if let Some(cond) = matched
            && value_matches_text(&entry.value, &cond.value)
        {
            from_default_if.push(idx);
        }
    }
    for idx in from_default_if {
        entries[idx].active = false;
    }
}

fn param_activity(param: &Param, value: &Value, supplied: bool) -> (bool, bool) {
    match param.kind {
        ParamKind::Switch => {
            let def_true = matches!(&param.default, Some(Value::Bool { val: true, .. }));
            let actual = value.as_bool().unwrap_or(false);
            let is_bool_value = matches!(&param.usage, Some(ParamUsage::Flag(f)) if f.bool_value);
            let active = if def_true { !actual } else { actual };
            (
                active,
                active || param.has_declared_default() || (is_bool_value && supplied),
            )
        }
        ParamKind::Count => {
            let def = param
                .default
                .as_ref()
                .and_then(|v| v.as_int().ok())
                .unwrap_or(0);
            let actual = value.as_int().unwrap_or(0);
            let active = actual != def;
            (active, supplied || param.has_declared_default() || active)
        }
        ParamKind::Rest | ParamKind::Repeated => {
            let nonempty = value.as_list().is_ok_and(|l| !l.is_empty());
            let differs = param.default.as_ref() != Some(value);
            let active = nonempty && (!param.has_declared_default() || differs);
            (active, nonempty || param.has_declared_default())
        }
        ParamKind::Required | ParamKind::Optional | ParamKind::Valued => {
            if value.is_nothing() {
                return (false, false);
            }
            let differs = param.default.as_ref() != Some(value);
            let active = !param.has_declared_default() || differs;
            (active, true)
        }
    }
}

fn spec_arg_activity(arg: &SpecArg, value: &Value) -> (bool, bool) {
    let has_default = !arg.default.is_empty();
    if arg.var {
        let nonempty = value.as_list().is_ok_and(|l| !l.is_empty());
        return (nonempty, nonempty || has_default);
    }
    if value.is_nothing() {
        return (false, false);
    }
    let matches_default = has_default
        && arg.default.len() == 1
        && value_to_usage_text(value).is_ok_and(|s| s == arg.default[0]);
    (!matches_default, true)
}

fn spec_flag_activity(flag: &SpecFlag, value: &Value, supplied: bool) -> (bool, bool) {
    let has_default = !flag.default.is_empty() || flag.arg.iter().any(|a| !a.default.is_empty());
    match (&flag.arg, flag.count, flag.var) {
        (None, true, _) => {
            let def = if flag.var {
                flag.default.len() as i64
            } else {
                i64::from(
                    flag.default
                        .first()
                        .is_some_and(|s| Param::TRUE_FALLBACKS.contains(&s.as_str())),
                )
            };
            let actual = value.as_int().unwrap_or(0);
            let active = actual != def;
            (active, supplied || has_default || active)
        }
        (None, false, _) => {
            let def_true = flag
                .default
                .first()
                .is_some_and(|s| Param::TRUE_FALLBACKS.contains(&s.as_str()));
            let actual = value.as_bool().unwrap_or(false);
            let active = if def_true { !actual } else { actual };
            (
                active,
                active || has_default || (flag.bool_value && supplied),
            )
        }
        (Some(arg), _, repeated) => {
            if value.is_nothing() {
                return (false, false);
            }
            if repeated || arg.var {
                let nonempty = value.as_list().is_ok_and(|l| !l.is_empty());
                return (nonempty, nonempty || has_default);
            }
            let defaults = if flag.default.is_empty() {
                &arg.default
            } else {
                &flag.default
            };
            let matches_default =
                defaults.len() == 1 && value_to_usage_text(value).is_ok_and(|s| s == defaults[0]);
            (!matches_default, true)
        }
    }
}

fn check_relationships(
    entries: &[BoundEntry<'_>],
    groups: &[SpecGroup],
    has_clause_rows: bool,
    is_root: bool,
    exclusive_present: bool,
) -> Result<(), String> {
    let find_target = |selector: &str| entries.iter().find(|e| e.matches_selector(selector));

    // 1. Exclusive flags reject any companion active arg/flag/clause (or subcommand if ancestor-exclusive).
    for entry in entries {
        if !entry.is_exclusive() || !entry.active {
            continue;
        }
        if entry.inherited_exclusive && !is_root {
            return Err(format!(
                "`--{}` must be given on its own without a subcommand",
                entry.usage_name()
            ));
        }
        if let Some(other) = entries
            .iter()
            .find(|other| !std::ptr::eq(*other, entry) && other.active)
        {
            return Err(format!(
                "`--{}` must be given on its own, and `{}` was given too",
                entry.usage_name(),
                other.usage_name()
            ));
        }
        if has_clause_rows {
            return Err(format!(
                "`--{}` must be given on its own without clause rows",
                entry.usage_name()
            ));
        }
    }

    // 2. Mutual overrides cannot both be active in a bound invocation.
    for entry in entries {
        if !entry.active {
            continue;
        }
        if let BoundSpec::Flag(flag) = entry.spec {
            for sel in &flag.overrides {
                if let Some(other) = find_target(sel)
                    && !std::ptr::eq(other, entry)
                    && other.active
                {
                    return Err(format!(
                        "`{}` and `{}` override each other; only one may be active",
                        entry.usage_name(),
                        other.usage_name()
                    ));
                }
            }
        }
    }

    // 3. Pairwise conflicts (apply even when an exclusive flag is active).
    for entry in entries {
        if !entry.active {
            continue;
        }
        let conflicts = match entry.spec {
            BoundSpec::Arg(a) => &a.conflicts,
            BoundSpec::Flag(f) => &f.conflicts,
        };
        for sel in conflicts {
            if let Some(other) = find_target(sel)
                && other.active
            {
                return Err(format!("`{}` conflicts with `{sel}`", entry.usage_name()));
            }
        }
    }

    // 4. Groups (mutual exclusion runs always; group.required waived by exclusive_present).
    for group in groups {
        let mut active_members: Vec<&str> = Vec::new();
        let mut seen: Vec<(&str, &str)> = Vec::new();
        let mut any_satisfied = false;
        for selector in &group.members {
            let Some(target) = find_target(selector) else {
                continue;
            };
            let id = (target.section, target.key.as_str());
            if target.satisfied {
                any_satisfied = true;
            }
            if target.active && !seen.contains(&id) {
                seen.push(id);
                active_members.push(selector.as_str());
            }
        }
        if !group.multiple && active_members.len() > 1 {
            return Err(format!(
                "only one member of group `{}` may be given (got {} and {})",
                group.name, active_members[0], active_members[1]
            ));
        }
        if group.required && !exclusive_present && !any_satisfied {
            return Err(format!("a member of group `{}` is required", group.name));
        }
    }

    if exclusive_present {
        return Ok(());
    }

    // 5. Positive requirements (`required`, `requires`, `requires_if`, `required_if*`, `required_unless*`).
    for entry in entries {
        let (requires, req_if, req_if_eq, req_if_eq_all, req_unless, req_unless_all, reqs_if) =
            match entry.spec {
                BoundSpec::Arg(a) => (
                    a.requires.as_slice(),
                    a.required_if.as_slice(),
                    a.required_if_eq.as_slice(),
                    a.required_if_eq_all.as_slice(),
                    a.required_unless.as_slice(),
                    a.required_unless_all.as_slice(),
                    &[][..],
                ),
                BoundSpec::Flag(f) => (
                    f.requires.as_slice(),
                    f.required_if.as_slice(),
                    f.required_if_eq.as_slice(),
                    f.required_if_eq_all.as_slice(),
                    f.required_unless.as_slice(),
                    f.required_unless_all.as_slice(),
                    f.requires_if.as_slice(),
                ),
            };

        if entry.active {
            for sel in requires {
                let satisfied = find_target(sel).is_some_and(|t| t.satisfied);
                if !satisfied {
                    return Err(format!("`{}` requires `{sel}`", entry.usage_name()));
                }
            }
            for cond in reqs_if {
                if entry.has_value(&cond.value) {
                    let satisfied = find_target(&cond.requires).is_some_and(|t| t.satisfied);
                    if !satisfied {
                        return Err(format!(
                            "`{}` requires `{}` when set to `{}`",
                            entry.usage_name(),
                            cond.requires,
                            cond.value
                        ));
                    }
                }
            }
        }

        if entry.satisfied || entry.has_declared_default() {
            continue;
        }
        let required_if = req_if
            .iter()
            .any(|sel| find_target(sel).is_some_and(|t| t.active));
        let required_if_eq = req_if_eq
            .iter()
            .any(|c| find_target(&c.selector).is_some_and(|t| t.has_value(&c.value)));
        let required_if_eq_all = !req_if_eq_all.is_empty()
            && req_if_eq_all
                .iter()
                .all(|c| find_target(&c.selector).is_some_and(|t| t.has_value(&c.value)));
        let unless_any = req_unless
            .iter()
            .any(|sel| find_target(sel).is_some_and(|t| t.active));
        let unless_all = !req_unless_all.is_empty()
            && req_unless_all
                .iter()
                .all(|sel| find_target(sel).is_some_and(|t| t.active));
        let required_unless =
            !(unless_any || unless_all || (req_unless.is_empty() && req_unless_all.is_empty()));

        if entry.is_required()
            || required_if
            || required_if_eq
            || required_if_eq_all
            || required_unless
        {
            return Err(format!(
                "missing required $usage.{}.{}",
                entry.section, entry.key
            ));
        }
    }

    Ok(())
}

fn value_to_usage_text(item: &Value) -> Result<String, String> {
    match item {
        Value::String { val, .. } => Ok(val.clone()),
        Value::Int { val, .. } => Ok(val.to_string()),
        Value::Float { val, .. } => Ok(val.to_string()),
        Value::Bool { val, .. } => Ok(val.to_string()),
        Value::Date { val, .. } => Ok(val.to_rfc3339()),
        other => Ok(nusage_nu::nuon(other)),
    }
}

fn value_matches_text(value: &Value, expected: &str) -> bool {
    match value {
        Value::Bool { val, .. } => *val == Param::TRUE_FALLBACKS.contains(&expected),
        Value::Int { val, .. } => expected.parse::<i64>().map_or_else(
            |_| *val == i64::from(Param::TRUE_FALLBACKS.contains(&expected)),
            |n| *val == n,
        ),
        Value::Float { val, .. } => expected
            .parse::<f64>()
            .is_ok_and(|f| (*val - f).abs() < f64::EPSILON),
        Value::String { val, .. } => val == expected,
        Value::List { vals, .. } => vals.iter().any(|item| value_matches_text(item, expected)),
        other => value_to_usage_text(other).is_ok_and(|s| s == expected),
    }
}

fn check_validate(field: &str, arg: &SpecArg, values: &[Value]) -> Result<(), String> {
    let Some(expr) = arg.validate.as_deref() else {
        return Ok(());
    };
    let mut mini_arg = SpecArg::default();
    mini_arg.name = arg.name.clone();
    mini_arg.required = true;
    mini_arg.double_dash = usage::SpecDoubleDashChoices::Optional;
    mini_arg.validate = Some(expr.to_string());
    mini_arg.validate_error.clone_from(&arg.validate_error);
    let mut mini = usage::Spec::default();
    mini.cmd.args.push(mini_arg);
    for item in values {
        let raw = value_to_usage_text(item)?;
        let argv = [String::new(), "--".to_string(), raw];
        usage::Parser::new(&mini)
            .without_running_commands()
            .with_env(Default::default())
            .parse(&argv)
            .map_err(|err| format!("invalid {field}: {err}"))?;
    }
    Ok(())
}

fn check_spec_choices(field: &str, choices: &SpecChoices, values: &[Value]) -> Result<(), String> {
    if !choices.strict || choices.run.is_some() {
        return Ok(());
    }
    for item in values {
        let text = value_to_usage_text(item)?;
        if !choices.matches(&text) {
            return Err(format!(
                "invalid choice for {field}: expected one of {:?}",
                choices.choices
            ));
        }
    }
    Ok(())
}

fn validate_spec_arg(
    field: &str,
    arg: &SpecArg,
    supplied: Json,
    exclusive_present: bool,
) -> Result<Value, String> {
    let span = Span::unknown();
    let value = nusage_plugin::value::from_json(supplied, span);
    if value.is_nothing() {
        if !exclusive_present && arg.required && arg.default.is_empty() {
            return Err(format!("missing required {field}"));
        }
        return Ok(value);
    }
    let values = if arg.var {
        let items = value
            .as_list()
            .map_err(|_| format!("invalid {field}: expected list, got {}", value.get_type()))?;
        let min = arg
            .var_min
            .unwrap_or_default()
            .max(usize::from(arg.required));
        if (!exclusive_present && arg.required || !items.is_empty()) && items.len() < min
            || arg.var_max.is_some_and(|max| items.len() > max)
        {
            return Err(format!("invalid number of values for {field}"));
        }
        items
    } else {
        std::slice::from_ref(&value)
    };
    if let Some(choices) = &arg.choices {
        check_spec_choices(field, choices, values)?;
    }
    check_validate(field, arg, values)?;
    Ok(value)
}

fn validate_spec_flag(
    field: &str,
    flag: &SpecFlag,
    supplied: Json,
    exclusive_present: bool,
) -> Result<Value, String> {
    let span = Span::unknown();
    let value = nusage_plugin::value::from_json(supplied, span);
    match (&flag.arg, flag.count, flag.var) {
        (None, true, _) => {
            let n = value
                .as_int()
                .map_err(|_| format!("invalid {field}: expected int, got {}", value.get_type()))?;
            let min = if !exclusive_present
                && flag.required
                && flag.default.is_empty()
                && flag.env_names().next().is_none()
            {
                1
            } else {
                0
            };
            if n < min {
                return Err(format!("invalid count for {field}"));
            }
            Ok(value)
        }
        (None, false, _) => {
            if !matches!(value, Value::Bool { .. }) {
                return Err(format!(
                    "invalid {field}: expected bool, got {}",
                    value.get_type()
                ));
            }
            Ok(value)
        }
        (Some(arg), _, repeated) => {
            if value.is_nothing() {
                if !exclusive_present
                    && flag.required
                    && flag.default.is_empty()
                    && arg.default.is_empty()
                {
                    return Err(format!("missing required {field}"));
                }
                return Ok(value);
            }
            let values = if repeated || arg.var {
                let items = value.as_list().map_err(|_| {
                    format!("invalid {field}: expected list, got {}", value.get_type())
                })?;
                let (min_opt, max_opt) = if repeated {
                    if arg.var {
                        let min = match (flag.var_min, arg.var_min) {
                            (Some(f), Some(a)) => Some(f.saturating_mul(a)),
                            (Some(f), None) => Some(f),
                            (None, Some(a)) => Some(a),
                            (None, None) => None,
                        };
                        let max = match (flag.var_max, arg.var_max) {
                            (Some(f), Some(a)) => Some(f.saturating_mul(a)),
                            _ => None,
                        };
                        (min, max)
                    } else {
                        (flag.var_min.or(arg.var_min), flag.var_max.or(arg.var_max))
                    }
                } else {
                    (arg.var_min, arg.var_max)
                };
                let min = min_opt.unwrap_or_default().max(usize::from(flag.required));
                if (!exclusive_present && flag.required || !items.is_empty()) && items.len() < min
                    || max_opt.is_some_and(|max| items.len() > max)
                {
                    return Err(format!("invalid number of values for {field}"));
                }
                items
            } else {
                std::slice::from_ref(&value)
            };
            if let Some(choices) = &arg.choices {
                check_spec_choices(field, choices, values)?;
            }
            check_validate(field, arg, values)?;
            Ok(value)
        }
    }
}

fn bind_field(
    section: &str,
    param: &Param,
    supplied: Option<Json>,
    exclusive_present: bool,
) -> Result<Value, String> {
    let field = format!("$usage.{section}.{}", param.key);
    let span = Span::unknown();
    let ty = nu_type(&NuType(param.bound_type()))?;
    if exclusive_present && matches!(supplied, None | Some(Json::Null)) {
        return Ok(param.default.clone().unwrap_or_else(|| match param.kind {
            ParamKind::Switch => Value::bool(false, span),
            ParamKind::Count => Value::int(0, span),
            ParamKind::Rest | ParamKind::Repeated => Value::list(vec![], span),
            _ => Value::nothing(span),
        }));
    }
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
            ParamKind::Count => Value::int(0, span),
            ParamKind::Rest | ParamKind::Repeated => Value::list(vec![], span),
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
    if let Some(arg) = param.argument() {
        check_validate(&field, arg, values)?;
    }
    Ok(value)
}
