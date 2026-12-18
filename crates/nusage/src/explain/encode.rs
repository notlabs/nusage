//! Spell explicit occurrences for Usage to parse and validate.

use super::fields::{Field, Parameter, declarations};
use super::{Occurrence, diagnostics, occurrences::Evidence};
use nusage_model::{Command, CommandTree, identifier};
use serde_json::{Value, json};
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

fn flag_word(flag: &SpecFlag, value: &str) -> Result<String, &'static str> {
    let name = if let Some(long) = flag.long.first() {
        format!("--{long}")
    } else if let Some(short) = flag.short.first() {
        format!("-{short}")
    } else {
        return Err("The flag has no public spelling");
    };
    if flag.arg.is_some() {
        // An attached value preserves both an explicit empty string and a
        // literal that would otherwise be read as a flag or separator.
        return Ok(format!("{name}={value}"));
    }
    if flag.count {
        return (value == "1")
            .then_some(name)
            .ok_or("Supply one occurrence with value 1 for each count");
    }
    match value {
        "true" => Ok(name),
        "false" => match &flag.negate {
            Some(negate) => Ok(negate.clone()),
            None if flag.bool_value && !flag.long.is_empty() => Ok(format!("{name}=false")),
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
    args: BTreeMap<usize, Vec<(usize, &'a str)>>,
}

#[derive(Default)]
pub(super) struct Words {
    pub argv: Vec<String>,
    /// Bare words before a clause separator that Usage might read as flags.
    unquoted: BTreeMap<usize, usize>,
}

impl Words {
    /// Locate refused words even when Usage stopped before binding that row.
    pub fn collisions(&self, report: &Value, fields: &[Value]) -> Vec<Value> {
        if self.unquoted.is_empty() {
            return vec![];
        }
        let injected = report["injected"].as_array();
        report["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .filter(|t| !injected.is_some_and(|indices| indices.contains(&t["index"])))
            .enumerate()
            .filter_map(|(word, t)| {
                let field = &fields[*self.unquoted.get(&word)?];
                let flag = t["roles"].as_array()?.iter().any(|r| {
                    matches!(r["kind"].as_str(), Some("flag" | "builtin" | "refused"))
                        || (r["kind"] == "unknown_flag" && r["bound_as"].is_null())
                });
                if !flag || t["text"] != field["value"] {
                    return None;
                }
                let mut issue = diagnostics::issue(
                    "unrepresentable",
                    "error",
                    "Usage reads this word as a flag. A -- would hide the next clause separator",
                );
                diagnostics::locate(&mut issue, field);
                issue["tokens"] = json!([t["index"]]);
                Some(issue)
            })
            .collect()
    }
}

#[derive(Default)]
struct Emitter<'a> {
    evidence: Evidence,
    errors: Vec<Value>,
    words: Words,
    // Usage removes command words before it collects variadic flag values.
    // The last such flag can still consume a positional on a child.
    active: Option<(usize, &'a SpecArg)>,
    dont_delimit_trailing: bool,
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
        errors: &mut Vec<Value>,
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
            let mut issue = json!({
                "path": super::occurrences::path("args", &arg.name, row),
                "code": code, "severity": "error", "message": message, "tokens": [],
            });
            if cmd.path.words() != selected {
                issue["owner"] = json!(cmd.path.words());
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
            out.words.argv.extend(self.flags);
        }
        let mut separated = false;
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
            } else {
                out.words.argv.push("--".into());
                separated = true;
            }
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
                // An explicit -- would also quote every following clause separator.
                // Leave flag-like values bare here: Usage decides whether they bind
                // as positionals, including unknown flags and negative numbers.
                let flag_like = !automatic && value.starts_with('-') && value != "-";
                let needs_separator = arg.double_dash == Dash::Required
                    || value == "--"
                    || (delimiter.is_some() && arg.double_dash != Dash::Automatic)
                    || (!before_separator && flag_like)
                    || Some(value) == separator;
                if !separated && needs_separator && arg.double_dash != Dash::Preserve {
                    if before_separator {
                        out.error(
                            field,
                            "unrepresentable",
                            "A literal -- or separator would hide the next clause boundary",
                        );
                        continue;
                    }
                    out.words.argv.push("--".into());
                    separated = true;
                }
                if before_separator && flag_like {
                    out.words.unquoted.insert(out.words.argv.len(), field);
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

pub(super) fn encode(
    tree: &CommandTree,
    cmd: &Command,
    fields: &[Occurrence],
) -> (Vec<Value>, Result<Words, Vec<Value>>) {
    let declarations = declarations(cmd);
    let clause = cmd.clause.as_ref().map(|name| identifier(name).key);
    let path = cmd.path.words();
    let mut levels: Vec<Group> = (0..=path.len()).map(|_| Group::default()).collect();
    let mut rows: Vec<Group> = Vec::new();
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
            if row > rows.len() {
                out.error(
                    i,
                    "invalid_row",
                    "Supply consecutive clause rows starting at zero",
                );
                continue;
            }
            if row == rows.len() {
                rows.push(Group::default());
            }
            &mut rows[row]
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
        if field.value.contains('\0') {
            out.error(i, "invalid_word", "An argument cannot contain NUL");
            continue;
        }
        match declaration.param {
            Parameter::Flag(flag) => match flag_word(flag, &field.value) {
                Ok(word) => {
                    if let Some(delimiter) = flag.arg.as_ref().and_then(|a| a.delimiter)
                        && field.value.contains(delimiter)
                    {
                        out.split_value(i, delimiter);
                    }
                    group.trailing_variadic_flag =
                        flag.arg.as_ref().filter(|a| a.var).map(|a| (i, a));
                    group.flags.push(word);
                }
                Err(message) => out.error(i, "invalid_flag", message),
            },
            Parameter::Arg(_) | Parameter::Forward => {
                if owner != path
                    && matches!(declaration.param, Parameter::Arg(a) if a.sigil.is_none())
                {
                    out.error(
                        i,
                        "unrepresentable",
                        "An ordinary positional stops Usage from selecting the child command",
                    );
                }
                group
                    .args
                    .entry(ordinal)
                    .or_default()
                    .push((i, &field.value));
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
            out.words.argv.push(word.clone());
        }
    }
    if let Some(name) = cmd.clause.as_deref() {
        let count = rows.len();
        for (i, row) in rows.into_iter().enumerate() {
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
    let fields = serde_json::from_value::<Vec<Occurrence>>(json!([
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
