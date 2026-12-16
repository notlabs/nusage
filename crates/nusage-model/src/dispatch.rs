//! Bind canonical Usage paths to Nu exports once, before any consumer runs.

use std::collections::BTreeMap;

use nu_protocol::{CompareTypes, Type};
use nusage_nu::Handler;
use nusage_spec::{Assembled, Diagnostic, Source, command_at};

use crate::{Command, Execution, NuType, Param, ParamKind, nu_type};

pub(super) fn resolve(assembled: &Assembled, commands: &mut [Command]) -> Result<(), Diagnostic> {
    let Source::Scripts { bodies, modules } = &assembled.source else {
        return Ok(());
    };
    for command in commands.iter_mut() {
        if assembled.is_group(&command.path) {
            command.execution = Execution::Group;
        }
    }
    for (base, source) in modules {
        let file = &bodies[base];
        let exports = nusage_nu::handlers(file, source)
            .map_err(|why| Diagnostic::new(file, why.to_string()))?;
        let mut used = BTreeMap::new();
        for command in commands
            .iter_mut()
            .filter(|cmd| bodies.get(&cmd.path) == Some(file))
        {
            if matches!(command.execution, Execution::Group) {
                continue;
            }
            // Mounted descendants delegate to their nearest authored command.
            // Their canonical path and bound arguments still reach that handler.
            let mut owner = command.path.clone();
            while owner != *base
                && command_at(&assembled.spec.cmd, &owner).is_some_and(|c| c.mounted)
            {
                owner.0.pop();
            }
            let relative = &owner.words()[base.words().len()..];
            let name = if relative.is_empty() {
                "main".into()
            } else {
                relative.join(" ")
            };
            let Some(handler) = exports.get(&name) else {
                let hint = if relative.is_empty() {
                    " or declare `subcommand_required #true`"
                } else {
                    ""
                };
                return Err(Diagnostic::new(
                    file,
                    format!(
                        "missing handler `{name}`: define `export def {} [usage] {{ ... }}`{hint}",
                        nusage_nu::word(&name)
                    ),
                ));
            };
            if let Some(other) = used.insert(name.clone(), owner.clone())
                && other != owner
            {
                return Err(Diagnostic::new(
                    file,
                    format!("ambiguous Usage paths for handler `{name}`"),
                ));
            }
            check_fields(command, handler)?;
            command.execution = Execution::Handler {
                script: handler.file.clone(),
                name: handler.definition.clone(),
            };
        }
        if let Some(name) = exports.keys().find(|name| !used.contains_key(*name)) {
            return Err(Diagnostic::new(
                file,
                format!(
                    "exported handler `{name}` has no invocable Usage command; use a private `def` for a helper"
                ),
            ));
        }
    }
    Ok(())
}

fn check_fields(command: &Command, handler: &Handler) -> Result<(), Diagnostic> {
    if let Type::Record(columns) = &handler.parameter
        && !columns.is_empty()
    {
        let actual = nu_type(&NuType(usage_type(command)))
            .map_err(|why| Diagnostic::new(&handler.file, why))?;
        if !actual.is_assignable_to(&handler.parameter) {
            return Err(Diagnostic::new(
                &handler.file,
                format!(
                    "handler `{}` expects `{}` but Usage supplies `{actual}`",
                    handler.definition, handler.parameter
                ),
            ));
        }
    }
    for field in &handler.fields {
        let Some(section) = field.first() else {
            continue;
        };
        let valid = match section.as_str() {
            "cmd" => true,
            "external" => command.usage.external_subcommand,
            "args" | "flags" => {
                let params = if section == "args" {
                    &command.positionals
                } else {
                    &command.flags
                };
                field
                    .get(1)
                    .is_none_or(|key| params.iter().any(|param| &param.key == key))
            }
            _ => false,
        };
        if !valid {
            return Err(Diagnostic::new(
                &handler.file,
                format!(
                    "handler `{}` reads undeclared field `$usage.{}`",
                    handler.definition,
                    field.join(".")
                ),
            ));
        }
    }
    Ok(())
}

/// The type of the `$usage` record the command's script sees: every declared name is there, an absent value `null` unless a default applies.
pub fn usage_type(command: &Command) -> String {
    let fields = |params: &[Param]| {
        params
            .iter()
            .map(|param| format!("{}: {}", param.key, param_type(param)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        "record<cmd: list<string>, args: record<{}>, flags: record<{}>>",
        fields(&command.positionals),
        fields(&command.flags)
    )
}

fn param_type(param: &Param) -> String {
    let ty = param.ty.as_str();
    let or_null = || {
        if param.default.is_some() {
            ty.to_string()
        } else {
            format!("oneof<{ty}, nothing>")
        }
    };
    match param.kind {
        ParamKind::Required => ty.to_string(),
        ParamKind::Optional | ParamKind::Valued => or_null(),
        ParamKind::Rest | ParamKind::Repeated => format!("list<{ty}>"),
        ParamKind::Switch => "bool".to_string(),
        ParamKind::Count => "int".to_string(),
    }
}
