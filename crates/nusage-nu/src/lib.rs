//! A small model of the Nushell a generator writes, the one printer that writes it, and what Nushell's parser says of a module or a script ([`check_module`], [`script_calls`]).
//!
//! The model covers what a module needs: a preamble, `def`s with attributes, typed parameters, an output type and a body of a few statements, and verbatim blocks.
//! The constructors carry the invariants the printer relies on; whether the result is Nushell is for Nushell to say, and [`check_module`] asks its parser.
//! The printer is a set of genco templates, one per shape of output.
//! Values are Nushell's own `Value`, written by its `nuon` crate; words are quoted by Nushell's own rule from `nu-utils`.

mod calls;
mod check;
mod entry;
mod literal;
pub mod plan;
mod printer;
mod syntax;

pub use calls::{ScriptCall, Word, script_calls, script_calls_with_lib_dirs};
pub use check::{
    Decl, DeclArg, DeclFlag, Handler, ScriptBindings, ScriptCheckError, TaskExports,
    UsageCheckFields, can_alias, check_module, check_script_syntax, handlers, handlers_with_texts,
    main_takes_arg, reserved_variable, script_bindings, script_bindings_at,
    script_bindings_at_with_lib_dirs, signatures, task_exports,
};
pub use entry::{ScriptEntry, script_entry_at};
pub use literal::{Value, check_default, default_text, nuon, try_default_text, try_nuon};
pub use printer::{one_line, print, print_line};
pub use syntax::*;
