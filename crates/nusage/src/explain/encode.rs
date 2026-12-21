//! Spell explicit occurrences for Usage to parse and validate.

use super::diagnostics::{self, ExplainDiagnostic, FieldResolution};
use super::fields::{Field, Parameter, declarations};
use super::occurrences::{Evidence, ExplainOccurrence, Occurrence};
use super::{ExplainReport, ExplainTokenRole};
use nusage_model::{Command, CommandTree, ParamKind, identifier, value_from_text};
use std::collections::BTreeMap;
use usage::{SpecArg, SpecDoubleDashChoices as Dash, SpecFlag};

struct Target {
    ordinal: usize,
    row: Option<usize>,
}

fn resolve(
    declarations: &[Field],
    selected: &[String],
    clause: Option<&str>,
    field: &Occurrence,
) -> Result<Target, (&'static str, &'static str)> {
    let (row, section, key) = match field.path.as_slice() {
        [section, key] => (None, section, key),
        [head, name, row, section, key]
            if head == "clauses" && name.as_str().is_some() && name.as_str() == clause =>
        {
            let row = row
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(("invalid_row", "Expected a zero-based clause row index"))?;
            (Some(row), section, key)
        }
        _ => {
            return Err((
                "invalid_path",
                "Expected an argument, flag or indexed clause field",
            ));
        }
    };
    // Omitted owner means the selected command. Keep accepting a unique
    // ancestor-only parameter when there is no corresponding local one.
    let mut candidates = declarations
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, declaration)| {
            declaration.clause == row.is_some()
                && section == declaration.section
                && key == &declaration.key
                && field
                    .owner
                    .as_deref()
                    .is_none_or(|owner| owner == declaration.owner)
        });
    let Some((ordinal, first)) = candidates.next() else {
        return Err(("unknown_field", "No such field on this command"));
    };
    if let Some((_, other)) = candidates.next()
        && (first.owner != selected || other.owner == selected)
    {
        return Err(("ambiguous_field", "Select the declaring command with owner"));
    }
    Ok(Target { ordinal, row })
}

/// Returns `(word, is_bare_value_optional)`.
fn flag_word(flag: &SpecFlag, value: Option<&str>) -> Result<(String, bool), &'static str> {
    let name = if let Some(long) = flag.long.first() {
        format!("--{long}")
    } else if let Some(short) = flag.short.first() {
        format!("-{short}")
    } else {
        return Err("The flag has no public spelling");
    };
    if flag.arg.is_some() {
        return match value {
            // An attached value preserves both an explicit empty string and a
            // literal that would otherwise be read as a flag or separator.
            Some(value) => Ok((format!("{name}={value}"), false)),
            None if flag.value_optional || flag.default_missing.is_some() => Ok((name, true)),
            None => Err("Expected a value for this flag"),
        };
    }
    let Some(value) = value else {
        return if flag.count {
            Err("Supply one occurrence with value 1 for each count")
        } else {
            Err("Expected true or false")
        };
    };
    if flag.count {
        return (value == "1")
            .then_some((name, false))
            .ok_or("Supply one occurrence with value 1 for each count");
    }
    match value {
        "true" => Ok((name, false)),
        "false" => match &flag.negate {
            Some(negate) => Ok((negate.clone(), false)),
            None if flag.bool_value && !flag.long.is_empty() => {
                Ok((format!("{name}=false"), false))
            }
            None => Err("No explicit off spelling. Omit the switch to inherit its default"),
        },
        _ => Err("Expected true or false"),
    }
}

/// Keep flag order for overrides and use declared positional order within each group.
#[derive(Default)]
struct Group<'a> {
    flags: Vec<String>,
    trailing_variadic_flag: Option<(usize, &'a SpecArg)>,
    trailing_bare_flag: Option<(usize, &'a SpecFlag)>,
    args: BTreeMap<usize, Vec<(usize, &'a str)>>,
}

#[derive(Clone, Copy)]
enum UnquotedReason {
    BeforeClauseSeparator,
    PreservedDash,
}

#[derive(Default)]
pub(super) struct Words {
    pub argv: Vec<String>,
    /// Bare words that Usage might read as flags (before a clause separator or in `double_dash=preserve`).
    unquoted: BTreeMap<usize, (usize, UnquotedReason)>,
}

impl Words {
    /// Locate refused or flag-colliding bare words even when Usage stopped before binding.
    pub fn collisions(
        &self,
        report: &ExplainReport,
        fields: &[ExplainOccurrence],
    ) -> Vec<ExplainDiagnostic> {
        if self.unquoted.is_empty() {
            return vec![];
        }
        let injected = report.injected.as_deref();
        report
            .tokens
            .iter()
            .skip(1)
            .filter(|t| !injected.is_some_and(|indices| indices.contains(&t.index)))
            .enumerate()
            .filter_map(|(word, t)| {
                let &(field_idx, reason) = self.unquoted.get(&word)?;
                let field = &fields[field_idx];
                let flag = t.roles.iter().any(|r| {
                    matches!(
                        r,
                        ExplainTokenRole::Flag { .. }
                            | ExplainTokenRole::Builtin { .. }
                            | ExplainTokenRole::Refused { .. }
                            | ExplainTokenRole::UnknownFlag { bound_as: None }
                    )
                });
                if !flag || field.value.as_deref() != Some(t.text.as_str()) {
                    return None;
                }
                let message = match reason {
                    UnquotedReason::BeforeClauseSeparator => {
                        "Usage reads this word as a flag. A -- would hide the next clause separator"
                    }
                    UnquotedReason::PreservedDash => {
                        "Usage reads this word as a flag. This argument preserves -- as a value rather than a separator"
                    }
                };
                let mut issue = diagnostics::issue("unrepresentable", "error", message);
                diagnostics::locate(&mut issue, field);
                issue.tokens = vec![t.index];
                Some(issue)
            })
            .collect()
    }
}

#[derive(Default)]
struct Emitter<'a> {
    evidence: Evidence,
    errors: Vec<ExplainDiagnostic>,
    words: Words,
    // Usage removes command words before it collects variadic flag values.
    // The last such flag can still consume a positional on a child.
    active: Option<(usize, &'a SpecArg)>,
    active_bare: Option<(usize, &'a SpecFlag)>,
    dont_delimit_trailing: bool,
    separated: bool,
}

impl Emitter<'_> {
    fn error(&mut self, field: usize, code: &str, message: impl ToString) {
        let mut issue = diagnostics::issue(code, "error", message);
        diagnostics::locate(&mut issue, &self.evidence.fields[field]);
        self.errors.push(issue);
    }

    fn split_value(&mut self, field: usize, delimiter: char) {
        self.error(
            field,
            "delimiter",
            format!("Usage splits this field at {delimiter:?}. Supply one occurrence per value"),
        );
    }
}

impl<'a> Group<'a> {
    /// Detect positional gaps and incomplete rows that would merge instances.
    fn check_positions(
        &self,
        cmd: &Command,
        selected: &[String],
        declarations: &[Field],
        row: Option<(&str, usize)>,
        needs_boundary: bool,
        errors: &mut Vec<ExplainDiagnostic>,
    ) {
        let mut later = false;
        for (ordinal, declaration) in declarations.iter().enumerate().rev() {
            let Parameter::Arg(arg) = declaration.param else {
                continue;
            };
            if declaration.owner != cmd.path.words() || declaration.clause != row.is_some() {
                continue;
            }
            if self.args.contains_key(&ordinal) {
                if arg.sigil.is_none() {
                    later = arg.double_dash != Dash::Required;
                }
                continue;
            }
            // A final row containing just a flag can still be parsed. Leave
            // its required-argument errors to Usage, alongside other errors.
            let gap = later && arg.sigil.is_none() && !cmd.usage.allow_missing_positional;
            let empty = self.args.is_empty() && self.flags.is_empty();
            let (code, message) =
                if row.is_some() && arg.required && (gap || needs_boundary || empty) {
                    (
                        "missing_clause_arg",
                        format!("Missing required clause argument <{}>", arg.name),
                    )
                } else if gap {
                    (
                        "positional_gap",
                        format!("Cannot skip <{}> before the next positional", arg.name),
                    )
                } else {
                    continue;
                };
            let mut issue = diagnostics::issue(code, "error", message);
            issue.path = Some(super::occurrences::path("args", &arg.name, row));
            if cmd.path.words() != selected {
                issue.owner = Some(cmd.path.words().to_vec());
            }
            errors.push(issue);
        }
    }

    fn write(
        self,
        out: &mut Emitter<'a>,
        declarations: &[Field],
        separator: Option<&str>,
        before_separator: bool,
    ) {
        if !self.flags.is_empty() {
            out.active = self.trailing_variadic_flag;
            out.active_bare = self.trailing_bare_flag;
            out.words.argv.extend(self.flags);
        }
        if (!self.args.is_empty() || before_separator)
            && let Some((field, arg)) = out.active.take()
            && arg.var_max != Some(1)
        {
            if let Some(end) = &arg.value_terminator {
                out.words.argv.push(end.clone());
            } else if before_separator {
                out.error(
                    field,
                    "unrepresentable",
                    "A variadic flag needs a value terminator before the next clause separator",
                );
            } else if !out.separated {
                out.words.argv.push("--".into());
                out.separated = true;
            }
        }
        if !self.args.is_empty()
            && let Some((field, _flag)) = out.active_bare.take()
        {
            if before_separator {
                out.error(
                    field,
                    "unrepresentable",
                    "A bare optional-value flag before clause positionals needs a -- that would hide the next clause separator",
                );
            } else if !out.separated {
                out.words.argv.push("--".into());
                out.separated = true;
            }
        } else if before_separator {
            // Usage closes bare optional-value flags cleanly at a clause separator.
            out.active_bare = None;
        }
        let mut automatic = false;
        let mut args = self.args.into_iter().peekable();
        while let Some((index, values)) = args.next() {
            let Parameter::Arg(arg) = declarations[index].param else {
                out.words
                    .argv
                    .extend(values.into_iter().map(|(_, v)| v.to_owned()));
                continue;
            };
            for (field, value) in values {
                let delimiter = arg.delimiter.filter(|d| value.contains(*d));
                if let Some(d) = delimiter {
                    let can_escape = arg.sigil.is_none()
                        && !before_separator
                        && arg.double_dash != Dash::Preserve;
                    if !out.dont_delimit_trailing
                        || (arg.double_dash != Dash::Automatic && !can_escape)
                    {
                        out.split_value(field, d);
                        continue;
                    }
                }
                if let Some(sigil) = &arg.sigil {
                    out.words.argv.push(format!("{sigil}{value}"));
                    continue;
                }
                if before_separator && (Some(value) == separator || value == "--") {
                    out.error(
                        field,
                        "unrepresentable",
                        "A literal -- or separator would hide the next clause boundary",
                    );
                    continue;
                }
                // An explicit -- would also quote every following clause separator.
                // Leave flag-like values bare before a clause separator or in
                // double_dash=preserve and let Usage's token trace catch collisions.
                let flag_like = !automatic && value.starts_with('-') && value != "-";
                let needs_separator = arg.double_dash == Dash::Required
                    || value == "--"
                    || (delimiter.is_some() && arg.double_dash != Dash::Automatic)
                    || (!before_separator && flag_like)
                    || Some(value) == separator;
                if !out.separated && needs_separator && arg.double_dash != Dash::Preserve {
                    if before_separator {
                        out.error(
                            field,
                            "unrepresentable",
                            "A literal -- or separator would hide the next clause boundary",
                        );
                        continue;
                    }
                    out.words.argv.push("--".into());
                    out.separated = true;
                }
                if !out.separated && flag_like {
                    if arg.double_dash == Dash::Preserve && value == "--" {
                        // Usage keeps `--` as a value for `double_dash=preserve` and disables
                        // flag parsing for all following tokens.
                        out.separated = true;
                    } else if before_separator {
                        out.words.unquoted.insert(
                            out.words.argv.len(),
                            (field, UnquotedReason::BeforeClauseSeparator),
                        );
                    } else if arg.double_dash == Dash::Preserve {
                        out.words
                            .unquoted
                            .insert(out.words.argv.len(), (field, UnquotedReason::PreservedDash));
                    }
                }
                out.words.argv.push(value.to_owned());
                automatic |= arg.double_dash == Dash::Automatic;
            }
            if arg.var
                && args.peek().is_some()
                && let Some(end) = &arg.value_terminator
            {
                out.words.argv.push(end.clone());
            }
        }
    }
}

/// Evaluate field-level resolution status for a draft against a changed command contract.
pub(super) fn stale_resolutions(
    tree: &CommandTree,
    cmd: &Command,
    fields: &[Occurrence],
) -> Vec<FieldResolution> {
    let declarations = declarations(cmd);
    let clause = cmd.clause.as_ref().map(|name| identifier(name).key);
    let path = cmd.path.words();
    let mut evidence = Evidence::default();
    let mut results = Vec::with_capacity(fields.len());
    let mut clause_rows = std::collections::BTreeSet::new();
    let mut row_entries: Vec<(usize, usize)> = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let target = resolve(&declarations, path, clause.as_deref(), field);
        let owner = match &target {
            Ok(t) => declarations[t.ordinal].owner,
            Err(_) => field.owner.as_deref().unwrap_or(path),
        };
        let norm_owner = (owner != path).then(|| owner.to_vec());
        let occ = evidence.push(
            Occurrence {
                owner: norm_owner.clone(),
                ..field.clone()
            },
            None,
        );
        let (status, message) = match target {
            Err((code, msg)) => (code, Some(msg.to_string())),
            Ok(Target { ordinal, row }) => {
                if let Some(r) = row {
                    clause_rows.insert(r);
                    row_entries.push((i, r));
                }
                let decl = &declarations[ordinal];
                if field.value.as_deref().is_some_and(|v| v.contains('\0')) {
                    (
                        "invalid_word",
                        Some("An argument cannot contain NUL".into()),
                    )
                } else if occ > 0 && matches!(decl.param, Parameter::Arg(arg) if !arg.var) {
                    (
                        "repeated_scalar",
                        Some("This field accepts a single occurrence".into()),
                    )
                } else {
                    match decl.param {
                        Parameter::Flag(flag) => match flag_word(flag, field.value.as_deref()) {
                            Err(msg) => ("invalid_flag", Some(msg.to_string())),
                            Ok(_) => check_field_type(tree, cmd, decl, field),
                        },
                        Parameter::Arg(_) | Parameter::Forward => {
                            check_field_type(tree, cmd, decl, field)
                        }
                    }
                }
            }
        };
        results.push(FieldResolution {
            path: field.path.clone(),
            owner: norm_owner,
            value: field.value.clone(),
            occurrence: occ,
            status: status.to_string(),
            message,
        });
    }
    let first_missing = (0..).find(|k| !clause_rows.contains(k)).unwrap_or(0);
    for (idx, row) in row_entries {
        if row > first_missing && results[idx].status == "resolved" {
            results[idx].status = "invalid_row".to_string();
            results[idx].message = Some("Supply consecutive clause rows starting at zero".into());
        }
    }
    results
}

fn check_field_type(
    tree: &CommandTree,
    cmd: &Command,
    decl: &Field<'_>,
    field: &Occurrence,
) -> (&'static str, Option<String>) {
    let owner_cmd = if decl.owner == cmd.path.words() {
        Some(cmd)
    } else {
        tree.commands.iter().find(|c| c.path.words() == decl.owner)
    };
    let Some(param) = owner_cmd.and_then(|c| diagnostics::param(c, &field.path)) else {
        return ("resolved", None);
    };
    if !param.task_types.is_empty() || matches!(param.kind, ParamKind::Count | ParamKind::Switch) {
        return ("resolved", None);
    }
    let raw = match field.value.as_deref() {
        Some(raw) => raw,
        None => match decl.param {
            Parameter::Flag(flag) => match flag.default_missing.as_deref() {
                Some(dm) => dm,
                None => return ("resolved", None),
            },
            _ => return ("resolved", None),
        },
    };
    match value_from_text(raw, &param.ty) {
        Ok(_) => ("resolved", None),
        Err(why) => ("invalid_type", Some(why)),
    }
}

pub(super) fn encode(
    tree: &CommandTree,
    cmd: &Command,
    fields: &[Occurrence],
) -> (
    Vec<ExplainOccurrence>,
    Result<Words, Vec<ExplainDiagnostic>>,
) {
    let declarations = declarations(cmd);
    let clause = cmd.clause.as_ref().map(|name| identifier(name).key);
    let path = cmd.path.words();
    let mut levels: Vec<Group> = (0..=path.len()).map(|_| Group::default()).collect();
    let mut rows: BTreeMap<usize, (Group, Vec<usize>)> = BTreeMap::new();
    let mut out = Emitter::default();
    for (i, field) in fields.iter().enumerate() {
        let target = resolve(&declarations, path, clause.as_deref(), field);
        let owner = match &target {
            Ok(t) => declarations[t.ordinal].owner,
            Err(_) => field.owner.as_deref().unwrap_or(path),
        };
        let index = out.evidence.push(
            Occurrence {
                owner: (owner != path).then(|| owner.to_vec()),
                ..field.clone()
            },
            None,
        );
        let Target { ordinal, row } = match target {
            Ok(t) => t,
            Err((code, message)) => {
                out.error(i, code, message);
                continue;
            }
        };
        let declaration = &declarations[ordinal];
        let group = if let Some(row) = row {
            let entry = rows.entry(row).or_default();
            entry.1.push(i);
            &mut entry.0
        } else {
            &mut levels[owner.len()]
        };
        // Repeating a positional could fill another slot. A named flag is
        // unambiguous. Pass every occurrence through Usage's override policy.
        if index > 0 && matches!(declaration.param, Parameter::Arg(arg) if !arg.var) {
            out.error(
                i,
                "repeated_scalar",
                "This field accepts a single occurrence",
            );
            continue;
        }
        if field.value.as_deref().is_some_and(|v| v.contains('\0')) {
            out.error(i, "invalid_word", "An argument cannot contain NUL");
            continue;
        }
        match declaration.param {
            Parameter::Flag(flag) => match flag_word(flag, field.value.as_deref()) {
                Ok((word, is_bare)) => {
                    if let Some(raw) = field.value.as_deref()
                        && let Some(delimiter) = flag.arg.as_ref().and_then(|a| a.delimiter)
                        && raw.contains(delimiter)
                    {
                        out.split_value(i, delimiter);
                    }
                    group.trailing_variadic_flag = if is_bare {
                        None
                    } else {
                        flag.arg.as_ref().filter(|a| a.var).map(|a| (i, a))
                    };
                    group.trailing_bare_flag =
                        (is_bare && !flag.require_equals).then_some((i, flag));
                    group.flags.push(word);
                }
                Err(message) => out.error(i, "invalid_flag", message),
            },
            Parameter::Arg(_) | Parameter::Forward => {
                let Some(raw) = field.value.as_deref() else {
                    out.error(
                        i,
                        "invalid_word",
                        "Expected a string value for this argument",
                    );
                    continue;
                };
                if owner != path
                    && matches!(declaration.param, Parameter::Arg(a) if a.sigil.is_none())
                {
                    out.error(
                        i,
                        "unrepresentable",
                        "An ordinary positional stops Usage from selecting the child command",
                    );
                }
                group.args.entry(ordinal).or_default().push((i, raw));
            }
        }
    }
    // Validate that all supplied clause rows form a consecutive 0..N range regardless of input order.
    let first_missing = (0..).find(|k| !rows.contains_key(k)).unwrap_or(0);
    for (&row_idx, (_, field_indices)) in &rows {
        if row_idx > first_missing {
            for &field_idx in field_indices {
                out.error(
                    field_idx,
                    "invalid_row",
                    "Supply consecutive clause rows starting at zero",
                );
            }
        }
    }
    let separator = cmd
        .usage
        .clause
        .as_ref()
        .and_then(|c| c.separator.as_deref());
    for (depth, level) in levels.into_iter().enumerate() {
        let parent = tree
            .commands
            .iter()
            .find(|c| c.path.words() == &path[..depth])
            .expect("the command tree includes each ancestor");
        out.dont_delimit_trailing |= parent.usage.dont_delimit_trailing_values;
        level.check_positions(parent, path, &declarations, None, false, &mut out.errors);
        level.write(&mut out, &declarations, None, false);
        if let Some(word) = path.get(depth) {
            if let Some((i, _)) = out.active
                && !parent.usage.subcommand_precedence_over_arg
            {
                out.error(i, "unrepresentable", "The variadic flag would consume the command name. A -- here would disable command selection");
            }
            if let Some((i, _)) = out.active_bare.take()
                && !parent.usage.subcommand_precedence_over_arg
            {
                out.error(i, "unrepresentable", "The bare optional-value flag would consume the command name. A -- here would disable command selection");
            }
            out.words.argv.push(word.clone());
        }
    }
    if let Some(name) = cmd.clause.as_deref() {
        let count = rows.len();
        for (i, (_, (row, _))) in rows.into_iter().enumerate() {
            let more = i + 1 < count;
            if i > 0
                && let Some(word) = separator
            {
                out.words.argv.push(word.to_owned());
            }
            row.check_positions(
                cmd,
                path,
                &declarations,
                Some((name, i)),
                more && separator.is_none(),
                &mut out.errors,
            );
            row.write(
                &mut out,
                &declarations,
                separator,
                more && separator.is_some(),
            );
        }
    }
    let words = if out.errors.is_empty() {
        Ok(out.words)
    } else {
        Err(out.errors)
    };
    (out.evidence.fields, words)
}

#[test]
fn owner_and_canonical_keys_place_parent_flags_before_the_command() {
    let spec = nusage_spec::assemble_text(
        "demo",
        r#"
        flag "--project-id <project>"
        cmd "show" {
            flag "--ids <id>..."
            arg "<item>"
        }
    "#,
    )
    .unwrap();
    let model = nusage_model::model(&spec).unwrap();
    let show = model
        .commands
        .iter()
        .find(|c| c.path.words() == ["show"])
        .unwrap();
    let fields = serde_json::from_value::<Vec<Occurrence>>(serde_json::json!([
        {"path":["args","item"],"value":"x"},
        {"path":["flags","ids"],"value":"a"},
        {"path":["flags","ids"],"value":"b"},
        {"owner":[],"path":["flags","project_id"],"value":"a"}
    ]))
    .unwrap();
    assert_eq!(
        encode(&model, show, &fields).1.unwrap().argv,
        ["--project-id=a", "show", "--ids=a", "--ids=b", "--", "x"]
    );
}
