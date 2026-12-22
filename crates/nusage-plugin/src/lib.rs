//! What a Nushell plugin of nusage's shares, so that a plugin is its commands and nothing else.
//! A plugin here stands for a command line: a CLI's commands inside the interpreter rather than a process per call.
//! So the plugin's commands are the CLI's, by the same usage spec, and the spec is the one place the interface is declared: [`commands`] reads the spec into nusage's command model, and [`signature`] writes a command of it as the signature a plugin declares, named as the module's wrappers are named, `<bin> <command>`, with the same parameters, types and help.
//! A plugin registered under the CLI's name shadows the external of the same words, and a shell without the plugin runs the external where the plugin would answer.
//!
//! A plugin is the exception, not the pattern: one for nusage itself, and one for what only Rust reaches, as a library without a command line.
//! A binary or a service is a module, and its hot path is nusage's plugin serving the helpers the module calls.
//!
//! A command is written as a [`Run`] over its evaluated [`Args`] and a [`Context`], and [`Adapter`] registers it in the plugin.
//!
//! The rest is the boundary: [`value`] carries values across it as JSON and back, [`env()`] reads the caller's environment, [`serve`] runs the plugin, and [`test`] runs it in process for its tests.
//! The Nushell crates a plugin needs are re-exported, so a plugin depends on this crate and the version they are pinned to is pinned once.

pub use nu_plugin;
pub use nu_protocol;
pub use nusage_model::{Command, CommandTree, Param, ParamKind};
pub use nusage_spec::Diagnostic;

use nu_plugin::EngineInterface;
use nu_protocol::{LabeledError, Signature, SyntaxShape};

pub mod command;
pub mod value;

pub use command::{Adapter, Args, Context, Run};

/// The commands a usage spec declares, as the model every target of nusage's is handed.
/// `name` stands for the spec's file, and names the spec when it names itself in no `name` node; the spec of a CLI built with usage-rs is its `to_kdl()`.
/// Keeps the public Usage signature (including output-selector flags such as `--json`, `--residual`, `--decode`, and `--module`) because the plugin serves the CLI's own commands rather than a hidden-selector wrapper.
/// Keeps hidden commands for the same reason: the CLI hides from its help what only other programs call, and a module calls it here.
pub fn commands(name: &str, kdl: &str) -> Result<CommandTree, Diagnostic> {
    let mut assembled = nusage_spec::assemble_text(name, kdl)?;
    // The model leaves a binary's hidden commands out.
    let mut shown = vec![&mut assembled.spec.cmd];
    while let Some(command) = shown.pop() {
        command.hide = false;
        shown.extend(command.subcommands.values_mut());
    }
    nusage_model::task_model(&assembled, &nusage_spec::SpecContext::default())
}

/// The command at `words` under the root, `[]` for the root itself.
pub fn command<'a>(tree: &'a CommandTree, words: &[&str]) -> Option<&'a Command> {
    tree.commands.iter().find(|command| {
        command
            .path
            .words()
            .iter()
            .map(String::as_str)
            .eq(words.iter().copied())
    })
}

/// The command's name as the plugin declares it: the binary's for the root, else the binary and the command's path, as a module names a wrapper.
pub fn name(tree: &CommandTree, command: &Command) -> String {
    if command.path.is_root() {
        tree.bin.clone()
    } else {
        format!("{} {}", tree.bin, command.path)
    }
}

/// The command's signature: its positionals and flags with the types the spec declares, read as Nushell's parser reads a parameter of that type, and its help.
/// The input and output types are the command's to add, since usage declares what a command prints and not what a value of it is.
pub fn signature(tree: &CommandTree, command: &Command) -> Result<Signature, String> {
    let mut signature = Signature::build(name(tree, command));
    if let Some(about) = &command.about {
        signature = signature.description(about.clone());
    }
    if let Some(long) = &command.about_long {
        signature = signature.extra_description(long.clone());
    }
    for param in &command.positionals {
        let shape = shape(param)?;
        let doc = param.doc.clone().unwrap_or_default();
        signature = match param.kind {
            ParamKind::Required => signature.required(param.var.clone(), shape, doc),
            ParamKind::Optional => signature.optional(param.var.clone(), shape, doc),
            _ => signature.rest(&param.var, shape, doc),
        };
    }
    for param in &command.flags {
        let long = match param.nushell_long() {
            Some(long) => long,
            None => match param.short {
                Some(short) if param.usage_name.is_empty() => short.to_string(),
                Some(_) => param.usage_name.clone(),
                None => continue,
            },
        };
        let doc = param.doc.clone().unwrap_or_default();
        signature = match param.kind {
            ParamKind::Switch => signature.switch(&long, doc, param.short),
            ParamKind::Count => signature.named(&long, SyntaxShape::Int, doc, param.short),
            ParamKind::Repeated => signature.named(
                &long,
                SyntaxShape::List(Box::new(shape(param)?)),
                doc,
                param.short,
            ),
            _ => signature.named(&long, shape(param)?, doc, param.short),
        };
        if let Some(negate) = &param.negate {
            signature = signature.switch(negate.clone(), format!("Turn `--{long}` off"), None);
        }
    }
    Ok(signature)
}

/// Derive a plugin command's Nushell output type from its declared Usage `output` and `nusage-error` contracts.
///
/// - Commands with `nusage-error` variants use their `Result` union type.
/// - Single-contract outputs use their schema/annotated Nu type when declared, `any` for untyped structured formats (`json`/`jsonl`/`nuon`/etc.), and `string` for plain text.
/// - Multi-output commands return the simplified union of their declared contracts (`any` if any contract is `any`, else `oneof<...>`).
pub fn output_type(command: &Command) -> Result<nu_protocol::Type, String> {
    use nu_protocol::Type;
    if command.has_errors()
        && let Some(result_ty) = command.result_type()
    {
        return nu_type(result_ty.as_str());
    }
    let contracts = command.all_output_contracts()?;
    if contracts.is_empty() {
        return match &command.output {
            Some(ty) => nu_type(ty.as_str()),
            None if command.structured.is_some() => Ok(Type::Any),
            None => Ok(Type::String),
        };
    }
    let mut members: Vec<Type> = Vec::new();
    for contract in &contracts {
        let ty = if let Some(ty) = &contract.ty {
            nu_type(ty.as_str())?
        } else if contract.decoder.is_some() {
            Type::Any
        } else {
            Type::String
        };
        if ty == Type::Any {
            return Ok(Type::Any);
        }
        members.push(ty);
    }
    Ok(match members.len() {
        0 => Type::String,
        1 => members.remove(0),
        _ => Type::one_of(members),
    })
}

/// Derive a plugin command's Nushell pipeline input type from its declared `nusage-input` contract (`nothing` when none is declared).
pub fn input_type(command: &Command) -> Result<nu_protocol::Type, String> {
    if command.input.is_some() {
        nu_type(command.input_type().as_str())
    } else {
        Ok(nu_protocol::Type::Nothing)
    }
}

/// A type written as Nushell writes it, `table<name: string, size: filesize>`, read as the checker holds a value to it: for the input and output types a command adds to its signature.
pub fn nu_type(ty: &str) -> Result<nu_protocol::Type, String> {
    nusage_model::nu_type(&nusage_model::NuType(ty.to_string()))
}

/// What a command carries from its node of the spec: its name, its signature with the input and output types the command adds, and its help.
/// A command struct holds one and answers the trait's questions from it, so the spec is the only place the interface is written.
#[derive(Debug, Clone)]
pub struct Declared {
    pub name: String,
    pub signature: Signature,
    pub description: String,
    pub extra_description: String,
}

impl Declared {
    /// The command at `words` of the spec, with `io` as its input and output types; the output type is derived from the spec's declared `output` contracts when `io` names none.
    pub fn new(
        tree: &CommandTree,
        words: &[&str],
        io: Vec<(nu_protocol::Type, Option<nu_protocol::Type>)>,
    ) -> Result<Self, String> {
        let command =
            command(tree, words).ok_or_else(|| format!("the spec has no `{}`", words.join(" ")))?;
        let declared = output_type(command)?;
        let io = io
            .into_iter()
            .map(|(input, output)| (input, output.unwrap_or_else(|| declared.clone())))
            .collect();
        Ok(Declared {
            name: name(tree, command),
            signature: signature(tree, command)?.input_output_types(io),
            description: command.about.clone().unwrap_or_default(),
            extra_description: command.about_long.clone().unwrap_or_default(),
        })
    }

    /// The command at `words` of the spec, deriving both input and output types directly from its declared Usage contracts.
    pub fn from_spec(tree: &CommandTree, words: &[&str]) -> Result<Self, String> {
        let command =
            command(tree, words).ok_or_else(|| format!("the spec has no `{}`", words.join(" ")))?;
        let input = input_type(command)?;
        let output = output_type(command)?;
        Self::new(tree, words, vec![(input, Some(output))])
    }

    /// The same command, with integers for the values of `flags`.
    /// A spec written by usage-rs types no values, and Nushell reads an untyped one as a string.
    pub fn with_int_flags(mut self, flags: &[&str]) -> Result<Self, String> {
        for name in flags {
            let flag = self
                .signature
                .named
                .iter_mut()
                .find(|flag| flag.long == *name && flag.arg.is_some())
                .ok_or_else(|| format!("`{}` has no value flag `--{name}`", self.name))?;
            flag.arg = Some(SyntaxShape::Int);
        }
        Ok(self)
    }
}

fn shape(param: &Param) -> Result<SyntaxShape, String> {
    nusage_model::nu_shape(&param.ty).map_err(|err| format!("`{}`: {err}", param.usage_name))
}

/// The first of `names` the caller's environment sets, as text.
pub fn env(engine: &EngineInterface, names: &[&str]) -> Result<Option<String>, LabeledError> {
    for name in names {
        if let Some(value) = engine.get_env_var(*name)? {
            return Ok(Some(value.coerce_into_string()?));
        }
    }
    Ok(None)
}

/// Run the plugin: what a plugin's `main` is.
pub fn serve<P: nu_plugin::Plugin + Sync + 'static>(plugin: &P) {
    nu_plugin::serve_plugin(plugin, nu_plugin::MsgPackSerializer);
}

/// The plugin in process, for its tests: a Nushell engine with the plugin registered, which evaluates source against it.
#[cfg(feature = "test")]
// `ShellError` is Nushell's size, as every plugin's `Result` of it is.
#[allow(clippy::result_large_err)]
pub mod test {
    pub use nu_plugin_test_support::PluginTest;

    use nu_protocol::{ShellError, Span, Value};

    /// The engine with `plugin` registered under `name`, the name its binary would carry after `nu_plugin_`, in the process's working directory, which a command reads as the caller's.
    pub fn harness(
        name: &str,
        plugin: impl nu_plugin::Plugin + Send + 'static,
    ) -> Result<PluginTest, ShellError> {
        let mut test = PluginTest::new(name, plugin.into())?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        test.engine_state_mut().add_env_var(
            "PWD".into(),
            Value::string(cwd.to_string_lossy(), Span::test_data()),
        );
        Ok(test)
    }

    /// `source` evaluated to one value.
    pub fn value(test: &mut PluginTest, source: &str) -> Result<Value, ShellError> {
        test.eval(source)?.into_value(Span::test_data())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nu_protocol::Type;

    #[test]
    fn short_only_flags_are_preserved_in_plugin_signatures() {
        let kdl = r#"
name "demo"
bin "demo"
cmd "run" help="Run demo" {
    flag "-v" help="Verbose"
    flag "-n <count>" help="Count"
    flag "-d" count=#true help="Debug level"
    flag "-I <dir>" var=#true help="Include dirs"
    flag "-o --output <file>" help="Output path"
}
"#;
        let tree = commands("demo", kdl).unwrap();
        let cmd = command(&tree, &["run"]).unwrap();
        let sig = signature(&tree, cmd).unwrap();

        let by_short = |c: char| sig.named.iter().find(|f| f.short == Some(c));
        let v = by_short('v').expect("short-only switch `-v` must not be dropped");
        assert!(!v.long.is_empty());
        assert!(v.arg.is_none());

        let n = by_short('n').expect("short-only valued `-n` must not be dropped");
        assert!(!n.long.is_empty());
        assert!(n.arg.is_some());

        let d = by_short('d').expect("short-only count `-d` must not be dropped");
        assert_eq!(d.arg, Some(SyntaxShape::Int));

        let inc = by_short('I').expect("short-only repeated `-I` must not be dropped");
        assert!(matches!(inc.arg, Some(SyntaxShape::List(_))));

        let out = by_short('o').expect("long+short `-o --output` present");
        assert_eq!(out.long, "output");
    }

    #[test]
    fn hidden_commands_are_declared_at_every_depth() {
        let kdl = r#"
name "demo"
bin "demo"
cmd "internal" hide=#true {
    cmd "call"
    cmd "debug" hide=#true
}
"#;
        let tree = commands("demo", kdl).unwrap();
        for words in [&["internal", "call"][..], &["internal", "debug"]] {
            Declared::from_spec(&tree, words).unwrap();
        }
    }

    #[test]
    fn output_contracts_and_selector_flags_drive_plugin_signatures() {
        let kdl = r##"
name "demo"
bin "demo"

cmd "report" {
    flag "--residual" help="Print residual script"
    output "json" framing="json" media_type="application/json" default=#true {
        schema #"{"type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}}"#
    }
    output "text" framing="text" media_type="text/plain" select="--residual"
}

cmd "raw-json" {
    output "json" framing="json" media_type="application/json" default=#true
}

cmd "plain" {
    output "text" framing="text" media_type="text/plain" default=#true
}
"##;
        let tree = commands("demo", kdl).unwrap();

        let report = Declared::from_spec(&tree, &["report"]).unwrap();
        // Public selector flag `--residual` is preserved on the plugin command signature.
        assert!(
            report.signature.named.iter().any(|f| f.long == "residual"),
            "selector flag `--residual` must remain on plugin signature: {:?}",
            report.signature.named
        );
        // Output type is `oneof<record<ok: bool>, string>`.
        let report_out = &report.signature.input_output_types[0].1;
        assert!(
            matches!(report_out, Type::OneOf(_)),
            "expected OneOf for json+text outputs, got {report_out:?}"
        );

        let raw = Declared::from_spec(&tree, &["raw-json"]).unwrap();
        assert_eq!(raw.signature.input_output_types[0].1, Type::Any);

        let plain = Declared::from_spec(&tree, &["plain"]).unwrap();
        assert_eq!(plain.signature.input_output_types[0].1, Type::String);
    }
}
