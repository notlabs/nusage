//! Declared fields and their command owners for draft encoding and dependency reports.

use nusage_model::{Command, ParamUsage, identifier};
use usage::{SpecArg, SpecFlag};

pub(super) enum Parameter<'a> {
    Flag(&'a SpecFlag),
    Arg(&'a SpecArg),
    Forward,
}

pub(super) struct Field<'a> {
    pub(super) owner: &'a [String],
    pub(super) clause: bool,
    pub(super) section: &'static str,
    pub(super) key: String,
    pub(super) param: Parameter<'a>,
    pub(super) model: Option<&'a nusage_model::Param>,
}

/// Keep parent-only parameters at their original depth.
/// Inherited global flags are available directly on the selected command.
pub(super) fn declarations(cmd: &Command) -> Vec<Field<'_>> {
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
                model: None,
            });
        }
        for flag in &ancestor.flags {
            fields.push(Field {
                owner,
                clause: false,
                section: "flags",
                key: identifier(&flag.name).key,
                param: Parameter::Flag(flag),
                model: None,
            });
        }
    }
    for flag in &cmd.usage.hidden_flags {
        fields.push(Field {
            owner: cmd.path.words(),
            clause: false,
            section: "flags",
            key: identifier(&flag.name).key,
            param: Parameter::Flag(flag),
            model: None,
        });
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
            model: Some(param),
        });
    }
    fields
}
