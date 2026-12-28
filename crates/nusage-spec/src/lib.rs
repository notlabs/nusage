//! Reading usage declarations, and assembling them into one spec.
//!
//! A script declares its interface in `#USAGE` comment lines at the top of the file, in usage's own KDL; a binary is described by a `.usage.kdl` spec file. usage parses either into a [`usage::Spec`] and discards KDL type annotations; this crate keeps them, and keeps each node's text, because the generated module carries both.
//! Nothing here knows that Nushell exists beyond the file extension and the `mod.nu` layout.
//!
//! [`assemble`] and its variants read a script, a tree or a spec file; [`read_header`] reads one script.
//! What usage's grammar cannot hold inside an `output`, nusage's own nodes, is taken out before usage reads the spec.

mod args;
pub mod effect;
pub mod emit;
mod error;
pub mod errors;
#[cfg(feature = "fetch")]
pub mod fetch;
pub mod forward;
mod header;
pub mod http;
pub mod input;
mod lines;
mod merge;
pub mod mise;
mod overlay;
pub mod protocol;
pub mod require;
pub mod schema_flag;
mod secret;
mod tree;

pub use args::{NODE as ARGS_NODE, OutputArgs, flag_word};
pub use effect::{CommandEffects, EffectKind, EffectSpec, NODE as EFFECT_NODE};
pub use error::{Diagnostic, MissingHandler};
pub use errors::{CommandErrors, ErrorChannel, ErrorMatcher, ErrorSpec, NODE as ERROR_NODE};
pub use header::{
    Header, HeaderNode, ScriptHeader, Texts, declares_usage, names_nusage, own_output_type,
    own_output_type_in, read_header, read_header_in, read_header_with_context,
    read_subcommand_header, script_mise_extends,
};
pub use input::{
    CommandInputs, ENCODE as INPUT_ENCODE_NODE, InputSpec, NODE as INPUT_NODE,
    VIA as INPUT_VIA_NODE,
};
pub use merge::merge_kdl;
pub use mise::{SpecContext, SuppliedTaskType, SuppliedTemplate};
pub use require::{CommandRequirements, NODE as REQUIRE_NODE, RequirementSpec};
pub use secret::{EnvParameter, TaskSecrets};
pub use tree::{
    Assembled, CommandPath, Dependency, DependencyKind, Provider, ProviderKind, Source, assemble,
    assemble_directory, assemble_http, assemble_in, assemble_in_with_context, assemble_protocol,
    assemble_text, assemble_with, assemble_with_context, command_at, declare_for_record,
    declare_in, declare_inline_script, declare_script, is_command_tree_in, is_task_type_name,
    run_mount_command, sanitize_mount_kdl_for_usage, task_type_refs,
};
