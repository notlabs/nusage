//! Bind canonical Usage paths to Nu exports once, before any consumer runs.

use std::borrow::Cow;
use std::collections::BTreeMap;

use nu_protocol::ast::PathMember;
use nu_protocol::{CompareTypes, Type};
use nusage_nu::Handler;
use nusage_spec::{Assembled, CommandPath, Diagnostic, MissingHandler, Source, Texts, command_at};

use crate::{Command, Execution, NuType, Param, nu_type};

/// A resolved Nu export and the argument type derived for its Usage path.
#[derive(Clone, Debug)]
pub struct HandlerView {
    pub command: CommandPath,
    pub declaration: Option<Declaration>,
    pub handler: Handler,
    pub ty: Type,
}

/// UTF-8 byte ranges of the original KDL tokens in the declaring source.
#[derive(Clone, Debug)]
pub struct Declaration {
    pub file: std::path::PathBuf,
    pub name: std::ops::Range<usize>,
    pub aliases: Vec<std::ops::Range<usize>>,
}

impl HandlerView {
    /// Resolve a literal path through the columns of Nu's parameter type.
    pub fn field_type<'a>(&'a self, path: &'a [PathMember]) -> Option<Cow<'a, Type>> {
        self.ty.follow_cell_path(path)
    }
}

pub(super) fn resolve(
    assembled: &Assembled,
    commands: &mut [Command],
    texts: &Texts,
    views: &mut Vec<HandlerView>,
) -> Result<(), Diagnostic> {
    let Source::Scripts { bodies, modules } = &assembled.source else {
        return Ok(());
    };
    for command in commands.iter_mut() {
        if assembled.is_group(&command.path) {
            command.execution = Execution::Group;
        }
    }
    let mut invalid = None;
    for (base, source) in modules {
        let file = &bodies[base];
        let exports = nusage_nu::handlers_with_texts(file, source, texts)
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
                let mut diagnostic = Diagnostic::new(
                    file,
                    format!(
                        "missing handler `{name}`: define `export def {} [usage] {{ ... }}`{hint}",
                        nusage_nu::word(&name)
                    ),
                );
                let declared = assembled.headers.get(&owner).and_then(|header| {
                    Some((header.path.clone(), header.declaration_span.clone()?))
                });
                diagnostic.missing_handler = Some(Box::new(MissingHandler { name, declared }));
                return Err(diagnostic);
            };
            if let Some(other) = used.insert(name.clone(), owner.clone())
                && other != owner
            {
                return Err(Diagnostic::new(
                    file,
                    format!("ambiguous Usage paths for handler `{name}`"),
                ));
            }
            let ty = nu_type(&NuType(usage_type(command)))
                .map_err(|why| Diagnostic::new(&handler.file, why))?;
            let view = HandlerView {
                declaration: assembled.headers.get(&owner).and_then(|header| {
                    Some(Declaration {
                        file: header.path.clone(),
                        name: header.declaration_span.clone()?,
                        aliases: header.alias_spans.clone(),
                    })
                }),
                command: owner,
                handler: handler.clone(),
                ty,
            };
            let incomplete = assembled.unresolved.iter().any(|need| {
                command.path.words().starts_with(need.command.words())
                    && need.kind == nusage_spec::DependencyKind::Template
            });
            if invalid.is_none()
                && !incomplete
                && let Err(mut diagnostic) = check_fields(command, &view)
            {
                if let Some(span) = &diagnostic.span {
                    diagnostic.line = Some(handler.line_at(span.start));
                }
                invalid = Some(diagnostic);
            }
            if view.command == command.path {
                views.push(view);
            }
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
    invalid.map_or(Ok(()), Err)
}

fn check_fields(command: &Command, view: &HandlerView) -> Result<(), Diagnostic> {
    let handler = &view.handler;
    let actual = &view.ty;
    if !actual.is_assignable_to(&handler.parameter) {
        let mut error = Diagnostic::new(
            &handler.file,
            format!(
                "handler `{}` expects `{}` but Usage supplies `{actual}`",
                handler.definition, handler.parameter
            ),
        );
        error.span = Some(handler.parameter_span.clone());
        return Err(error);
    }
    for (field, span) in handler.fields.iter().zip(&handler.field_spans) {
        let valid = view.field_type(&field.members).is_some()
            || (command.usage.external_subcommand
                && matches!(field.members.as_slice(), [PathMember::String { val, .. }] if val == "external"));
        if !valid {
            let mut error = Diagnostic::new(
                &handler.file,
                format!(
                    "handler `{}` reads undeclared field `$usage.{}`",
                    handler.definition,
                    field.to_column_name()
                ),
            );
            error.span = Some(span.clone());
            return Err(error);
        }
    }
    Ok(())
}

impl Param {
    /// A public call supplies a reference by ID. The handler receives its resolved value.
    pub fn script_input(&self) -> Cow<'_, Self> {
        if self.task_types.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut input = self.clone();
        input.ty = NuType("string".into());
        Cow::Owned(input)
    }
}

fn fields(params: &[Param], clause: bool, ty: fn(&Param) -> String) -> String {
    params
        .iter()
        .filter(|param| param.clause == clause)
        .map(|param| format!("{}: {}", param.key, ty(param)))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Command {
    /// The bound arguments and flags of one occurrence of this command's clause.
    pub fn clause_row_type(&self) -> String {
        self.row_type(Param::bound_type)
    }

    /// The caller's row after defaults, before any provider is invoked.
    pub fn clause_input_type(&self) -> String {
        self.row_type(|param| param.script_input().bound_type())
    }

    fn row_type(&self, ty: fn(&Param) -> String) -> String {
        format!(
            "record<args: record<{}>, flags: record<{}>>",
            fields(&self.positionals, true, ty),
            fields(&self.flags, true, ty)
        )
    }
}

/// The type of the `$usage` record the command's script sees: every declared name is there, an absent value `null` unless a default applies.
pub fn usage_type(command: &Command) -> String {
    let clauses = command
        .clause
        .as_deref()
        .map(|name| {
            format!(
                ", clauses: record<{}: list<{}>>",
                crate::identifier(name).key,
                command.clause_row_type()
            )
        })
        .unwrap_or_default();
    let external = if command.usage.external_subcommand {
        ", external: list<string>"
    } else {
        ""
    };
    format!(
        "record<cmd: list<string>, args: record<{}>, flags: record<{}>{clauses}{external}>",
        fields(&command.positionals, false, Param::bound_type),
        fields(&command.flags, false, Param::bound_type)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_record_handler_param_and_includes_external_in_usage_type() {
        let dir = std::env::temp_dir().join(format!("nusage-dispatch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let bad = dir.join("bad.nu");
        std::fs::write(
            &bad,
            "#!/usr/bin/env nus\n#USAGE cmd \"go\" { arg \"<x>\" }\nexport def go [usage: int] { $usage }\n",
        )
        .unwrap();
        let assembled = nusage_spec::assemble(&bad).unwrap();
        assert!(crate::model(&assembled).is_err());

        let ext = dir.join("ext.nu");
        std::fs::write(
            &ext,
            "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"proxy\" { external_subcommand #true }\nexport def proxy [usage: record<cmd: list<string>, args: record<>, flags: record<>, external: list<string>>] { $usage.external }\n",
        )
        .unwrap();
        let assembled = nusage_spec::assemble(&ext).unwrap();
        let mut views = Vec::new();
        let tree = crate::model_with_handlers(&assembled, None, &Texts::new(), &mut views).unwrap();
        let proxy = tree
            .commands
            .iter()
            .find(|c| c.path.words() == ["proxy"])
            .unwrap();
        assert!(usage_type(proxy).contains("external: list<string>"));

        // check_fields itself rejects non-record parameter types rather than skipping them.
        let mut bad_view = views.pop().unwrap();
        bad_view.handler.parameter = Type::Int;
        let err = check_fields(proxy, &bad_view).unwrap_err();
        assert!(err.message.contains("expects `int`"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
