//! Spell only the occurrences supplied by the caller. Usage still parses the
//! resulting words, including defaults, constraints and command selection.

use super::Occurrence;
use nusage_model::{Command, ParamUsage, identifier};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use usage::{SpecArg, SpecDoubleDashChoices as Dash, SpecFlag};

enum Parameter<'a> {
    Flag(&'a SpecFlag),
    Arg(&'a SpecArg),
    Forward,
}

impl Parameter<'_> {
    fn repeatable(&self) -> bool {
        match self {
            Self::Flag(flag) => {
                flag.count || flag.var || flag.arg.as_ref().is_some_and(|arg| arg.var)
            }
            Self::Arg(arg) => arg.var,
            Self::Forward => true,
        }
    }
}

struct Field<'a> {
    owner: &'a [String],
    clause: bool,
    section: &'static str,
    key: String,
    param: Parameter<'a>,
}

/// Keep parent-only parameters at their original depth. Inherited global
/// flags are available directly on the selected command.
fn declarations(cmd: &Command) -> Vec<Field<'_>> {
    let mut fields = Vec::new();
    for ancestor in &cmd.usage.ancestors {
        let owner = ancestor.path.words();
        for arg in &ancestor.args {
            fields.push(Field {
                owner,
                clause: false,
                section: "args",
                key: identifier(&arg.name).key,
                param: Parameter::Arg(arg),
            });
        }
        for flag in &ancestor.flags {
            fields.push(Field {
                owner,
                clause: false,
                section: "flags",
                key: identifier(&flag.name).key,
                param: Parameter::Flag(flag),
            });
        }
    }
    for param in cmd.positionals.iter().chain(&cmd.flags) {
        let (section, kind) = match &param.usage {
            Some(ParamUsage::Arg(arg)) => ("args", Parameter::Arg(arg)),
            Some(ParamUsage::Flag(flag)) => ("flags", Parameter::Flag(flag)),
            None => ("args", Parameter::Forward),
        };
        fields.push(Field {
            owner: cmd.path.words(),
            clause: param.clause,
            section,
            key: param.key.clone(),
            param: kind,
        });
    }
    fields
}

struct Target {
    ordinal: usize,
    row: Option<usize>,
}

fn resolve(
    declarations: &[Field],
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
    let mut candidates = declarations.iter().enumerate().filter(|(_, declaration)| {
        declaration.clause == row.is_some()
            && section == declaration.section
            && key == &declaration.key
            && field
                .owner
                .as_deref()
                .is_none_or(|owner| owner == declaration.owner)
    });
    let Some((ordinal, _)) = candidates.next() else {
        return Err(("unknown_field", "No such field on this command"));
    };
    if candidates.next().is_some() {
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

/// One command level or clause instance. Flag order is significant for
/// overrides. Positional order comes from the declaration.
#[derive(Default)]
struct Group<'a> {
    flags: Vec<String>,
    trailing_variadic_flag: bool,
    args: BTreeMap<usize, Vec<&'a str>>,
}

impl Group<'_> {
    /// A later positional must not silently fill an earlier slot. Also catch
    /// incomplete rows before two instances can collapse into a single row.
    fn check_positions(
        &self,
        cmd: &Command,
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
            errors.push(json!({
                "command": cmd.path.words(), "path": super::occurrences::path("args", &arg.name, row),
                "code": code, "severity": "error", "message": message, "tokens": [],
            }));
        }
    }

    fn write(self, argv: &mut Vec<String>, declarations: &[Field], separator: Option<&str>) {
        argv.extend(self.flags);
        // Even an attached --ids=x can consume subsequent positional words
        // when the argument of the flag (not the flag itself) is variadic.
        let mut separated = self.trailing_variadic_flag && !self.args.is_empty();
        if separated {
            argv.push("--".into());
        }
        let mut automatic = false;
        let mut args = self.args.into_iter().peekable();
        while let Some((index, values)) = args.next() {
            let Parameter::Arg(arg) = declarations[index].param else {
                argv.extend(values.into_iter().map(String::from));
                continue;
            };
            for value in values {
                if let Some(sigil) = &arg.sigil {
                    argv.push(format!("{sigil}{value}"));
                    continue;
                }
                let needs_separator = arg.double_dash == Dash::Required
                    || value == "--"
                    || (!automatic && value.starts_with('-') && value != "-")
                    || Some(value) == separator;
                if !separated && needs_separator && arg.double_dash != Dash::Preserve {
                    argv.push("--".into());
                    separated = true;
                }
                argv.push(value.to_owned());
                automatic |= arg.double_dash == Dash::Automatic;
            }
            if arg.var
                && args.peek().is_some()
                && let Some(end) = &arg.value_terminator
            {
                argv.push(end.clone());
            }
        }
    }
}

pub(super) fn encode(cmd: &Command, fields: &[Occurrence]) -> Result<Vec<String>, Vec<Value>> {
    let declarations = declarations(cmd);
    let clause = cmd.clause.as_ref().map(|name| identifier(name).key);
    let path = cmd.path.words();
    let mut levels: Vec<Group> = (0..=path.len()).map(|_| Group::default()).collect();
    let mut rows: Vec<Group> = Vec::new();
    let mut seen = HashMap::new();
    let mut errors = Vec::new();
    for field in fields {
        let target = resolve(&declarations, clause.as_deref(), field);
        let owner = match &target {
            Ok(t) => declarations[t.ordinal].owner,
            Err(_) => field.owner.as_deref().unwrap_or(path),
        };
        let occurrence = seen.entry((owner, &field.path)).or_insert(0usize);
        let index = *occurrence;
        *occurrence += 1;
        let mut error = |code: &str, message: &str| {
            let mut issue = json!({
                "code": code, "severity": "error", "message": message,
                "command": path, "path": field.path, "occurrence": index,
                "value": field.value, "tokens": [],
            });
            if owner != path {
                issue["owner"] = json!(owner);
            }
            errors.push(issue);
        };
        let Target { ordinal, row } = match target {
            Ok(t) => t,
            Err((code, message)) => {
                error(code, message);
                continue;
            }
        };
        let declaration = &declarations[ordinal];
        let group = if let Some(row) = row {
            if row > rows.len() {
                error(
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
        if !declaration.param.repeatable() && index > 0 {
            error("repeated_scalar", "This field accepts a single occurrence");
            continue;
        }
        if field.value.contains('\0') {
            error("invalid_word", "An argument cannot contain NUL");
            continue;
        }
        match declaration.param {
            Parameter::Flag(flag) => match flag_word(flag, &field.value) {
                Ok(word) => {
                    group.trailing_variadic_flag = flag.arg.as_ref().is_some_and(|arg| arg.var);
                    group.flags.push(word);
                }
                Err(message) => error("invalid_flag", message),
            },
            Parameter::Arg(_) | Parameter::Forward => {
                group.args.entry(ordinal).or_default().push(&field.value);
            }
        }
    }
    let separator = cmd
        .usage
        .clause
        .as_ref()
        .and_then(|c| c.separator.as_deref());
    levels[path.len()].check_positions(cmd, &declarations, None, false, &mut errors);
    if let Some(name) = cmd.clause.as_deref() {
        for (index, row) in rows.iter().enumerate() {
            let needs_boundary = index + 1 < rows.len() && separator.is_none();
            row.check_positions(
                cmd,
                &declarations,
                Some((name, index)),
                needs_boundary,
                &mut errors,
            );
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut argv = Vec::new();
    for (depth, level) in levels.into_iter().enumerate() {
        level.write(&mut argv, &declarations, None);
        if let Some(word) = path.get(depth) {
            argv.push(word.clone());
        }
    }
    for (i, row) in rows.into_iter().enumerate() {
        if i > 0
            && let Some(word) = separator
        {
            argv.push(word.to_owned());
        }
        row.write(&mut argv, &declarations, separator);
    }
    Ok(argv)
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
        encode(show, &fields).unwrap(),
        ["--project-id=a", "show", "--ids=a", "--ids=b", "--", "x"]
    );
}
