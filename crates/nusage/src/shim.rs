//! Each exported command binds `$usage` and runs its script with the caller's pipeline input.
//! Nested calls share one `$mise` binding per invocation when a script needs task context. [`crate::calls`] defines local commands before `run` parses the calling script.

use std::path::Path;

use nusage_model::{Command, CommandTree};
use nusage_nu::{CommandName, Def, Item, Module, Params, SyntaxError, Type};

use nusage_spec::Texts;

use crate::calls::{self, Paths};
use crate::common::{Target, attr_usage_alias, doc_of, nu_params, usage_attrs};

/// The module for a command tree, with `run` paths relative to `base`.
pub fn module(tree: &CommandTree, base: &Path) -> Result<Module, SyntaxError> {
    let items = tree
        .commands
        .iter()
        .filter(|command| command.exported())
        .map(|command| def(command, base).map(Item::Def))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Module {
        preamble: vec![attr_usage_alias()?],
        items,
    })
}

fn def(command: &Command, base: &Path) -> Result<Def, SyntaxError> {
    if command.execution.script().is_none() {
        return Err(SyntaxError(format!(
            "`{}` is an external command; the shim target only wraps scripts",
            command.path
        )));
    }
    let name = if command.path.is_root() {
        "main".to_string()
    } else {
        command.path.to_string()
    };
    let params = command
        .positionals
        .iter()
        .chain(command.flags.iter())
        .map(|param| nu_params(param, Target::Script))
        .collect::<Result<Vec<_>, _>>()?
        .concat();
    let io = match (command.input.as_ref(), command.result_type()) {
        (Some(_), Some(output)) => Some((
            Type::new(command.input_type().as_str())?,
            Type::new(output.as_str())?,
        )),
        (Some(_), None) => Some((Type::new(command.input_type().as_str())?, Type::new("any")?)),
        (None, Some(output)) => Some((Type::new("nothing")?, Type::new(output.as_str())?)),
        (None, None) => None,
    };
    let body = calls::script_body(command, Paths::From(base), &Texts::new())
        .map_err(|err| SyntaxError(err.to_string()))?;
    Ok(Def {
        export: true,
        doc: doc_of(command),
        attrs: usage_attrs(command)?,
        name: CommandName::new(name)?,
        params: Params::new(params)?,
        io,
        body,
    })
}
