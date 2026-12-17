//! Reading usage declarations, and assembling them into one spec.
//!
//! A script declares its interface in `#USAGE` comment lines at the top of the file, in usage's own KDL; a binary is described by a `.usage.kdl` spec file. usage parses either into a [`usage::Spec`] and discards KDL type annotations; this crate keeps them, and keeps each node's text, because the generated module carries both.
//! Nothing here knows that Nushell exists beyond the file extension and the `mod.nu` layout.
//!
//! The entry points are [`read_header`] for one script and [`assemble`] for a script, a tree or a spec file; [`assemble_with`] merges overlays onto a spec file first, and [`assemble_http`] reads the HTTP mapping beside a spec that describes a service rather than a binary.
//! A spec's `nusage-args` hold what usage's grammar cannot, the words that ask for an output, and are taken out before usage reads it.

mod args;
pub mod effect;
mod error;
pub mod errors;
mod header;
pub mod http;
pub mod input;
mod merge;
pub mod mise;
mod overlay;
pub mod protocol;
pub mod require;
mod tree;

pub use args::{NODE as ARGS_NODE, OutputArgs, flag_word};
pub use effect::{CommandEffects, EffectKind, EffectSpec, NODE as EFFECT_NODE};
pub use error::Diagnostic;
pub use errors::{CommandErrors, ErrorChannel, ErrorMatcher, ErrorSpec, NODE as ERROR_NODE};
pub use header::{
    Header, HeaderNode, ScriptHeader, Texts, own_output_type, read_header, read_header_in,
    read_header_with_context, read_subcommand_header, script_mise_extends,
};
pub use input::{
    CommandInputs, ENCODE as INPUT_ENCODE_NODE, InputSpec, NODE as INPUT_NODE,
    VIA as INPUT_VIA_NODE,
};
pub use merge::merge_kdl;
pub use mise::{SpecContext, SuppliedTaskType, SuppliedTemplate};
pub use require::{CommandRequirements, NODE as REQUIRE_NODE, RequirementSpec};
pub use tree::{
    Assembled, CommandPath, Dependency, DependencyKind, Provider, ProviderKind, Source, assemble,
    assemble_directory, assemble_http, assemble_in, assemble_in_with_context, assemble_protocol,
    assemble_text, assemble_with, assemble_with_context, command_at, declare_for_record,
    declare_in, is_task_type_name, task_type_refs,
};
