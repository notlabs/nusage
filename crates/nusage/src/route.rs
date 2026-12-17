//! Ask Usage which declaration the original words select before resolving host facts.

use std::path::Path;

use nusage_model::{CommandTree, model_with_context};
use nusage_spec::{
    Assembled, CommandPath, DependencyKind, Diagnostic, SpecContext, Texts, declare_in,
};
use usage::parse::{ParseOutput, Parser, TokenRole};

/// Keep supplied outputs separate until Usage requests a mount for these words.
pub(crate) struct Route {
    pub assembled: Assembled,
    pub argv: Vec<String>,
    facts: SpecContext,
    live: bool,
}

impl Route {
    pub fn parser(&self) -> Parser<'_> {
        let parser = Parser::new(&self.assembled.spec);
        if self.live {
            parser
        } else {
            parser
                .without_running_commands()
                .with_mount_outputs(self.facts.mount_outputs.clone().into_iter().collect())
        }
    }

    pub fn missing_mount(&self, run: &str) -> Diagnostic {
        self.assembled.unresolved.iter()
            .find(|d| d.kind == DependencyKind::Mount && d.name == run)
            .map(|d| d.diagnostic())
            .unwrap_or_else(|| Diagnostic::new(&self.assembled.headers[&CommandPath::root()].path,
                format!("unresolved nested mount `{run}`: Usage requires complete nested outputs for a supplied mount")))
    }

    pub fn model(&mut self, parsed: &ParseOutput) -> Result<CommandTree, Diagnostic> {
        let selected = command_path(parsed);
        if let Some(need) = self.assembled.unresolved.iter().find(|need| {
            need.kind != DependencyKind::Mount && selected.words().starts_with(need.command.words())
        }) {
            return Err(need.diagnostic());
        }
        self.assembled.apply_route(&parsed.cmds)?;
        model_with_context(&self.assembled, Some(&self.facts))
    }

    /// Resolve only the providers reached by a nested command's literal prefix.
    /// The remaining arguments belong to Nu, so they may be absent from this partial parse.
    pub fn shadows(&mut self, texts: &Texts) -> Result<CommandTree, Diagnostic> {
        if self
            .assembled
            .unresolved
            .iter()
            .any(|d| d.kind == DependencyKind::Mount)
        {
            match self.parser().without_running_commands().explain(&self.argv) {
                Ok(parsed) => self.assembled.apply_route(&parsed.cmds)?,
                Err(err) => {
                    if let Some(usage::error::UsageErr::MissingMountOutput(run)) =
                        err.downcast_ref()
                    {
                        return Err(self.missing_mount(run));
                    }
                    return Err(Diagnostic::new(
                        &self.assembled.headers[&CommandPath::root()].path,
                        err.to_string(),
                    ));
                }
            }
        }
        nusage_model::model_with_handlers(
            &self.assembled,
            Some(&self.facts),
            texts,
            &mut Vec::new(),
        )
    }
}

pub(crate) fn command_path(parsed: &ParseOutput) -> CommandPath {
    CommandPath(
        parsed
            .cmds
            .iter()
            .skip(1)
            .map(|cmd| cmd.name.clone())
            .collect(),
    )
}

/// Resolving a template may introduce further declarations, including task types.
/// Only Usage knows whether a word selects a child, an alias or the default.
pub(crate) fn select(
    root: &Path,
    path: &CommandPath,
    args: &[String],
    texts: &Texts,
    explicit: Option<&SpecContext>,
    live: bool,
) -> Result<Route, Diagnostic> {
    let live = live && explicit.is_none();
    let mut facts = explicit.cloned().unwrap_or_default();
    let mounts = std::mem::take(&mut facts.mount_outputs);
    let mut host = crate::mise_host::Resolver::default();
    let mut selected = path.clone();
    loop {
        let assembled = declare_in(root, texts, &facts)?;
        let mut argv = vec![assembled.spec.bin.clone()];
        argv.extend_from_slice(path.words());
        argv.extend_from_slice(args);
        if assembled
            .unresolved
            .iter()
            .any(|d| d.kind != DependencyKind::Mount)
        {
            // A direct path and its ancestors are already known. Resolve them
            // first, since their flags can change which words select commands.
            if supply(root, &assembled, &selected, &mut facts, live, &mut host)? {
                continue;
            }
            selected = probe(&assembled.spec, &argv);
            if supply(root, &assembled, &selected, &mut facts, live, &mut host)? {
                continue;
            }
        }
        facts.mount_outputs = mounts;
        return Ok(Route {
            assembled,
            argv,
            facts,
            live,
        });
    }
}

fn supply(
    root: &Path,
    assembled: &Assembled,
    path: &CommandPath,
    facts: &mut SpecContext,
    live: bool,
    host: &mut crate::mise_host::Resolver,
) -> Result<bool, Diagnostic> {
    let needs: Vec<_> = assembled
        .unresolved
        .iter()
        .filter(|d| d.kind != DependencyKind::Mount && path.words().starts_with(d.command.words()))
        .collect();
    let Some(first) = needs.first() else {
        return Ok(false);
    };
    if !live {
        return Err(first.diagnostic());
    }
    host.supply(root, facts, &needs)?;
    Ok(true)
}

/// Only probe authored host declarations.
/// The final parse owns mount timing, prefix flags, validation and the resulting command chain.
fn probe(spec: &usage::Spec, argv: &[String]) -> CommandPath {
    fn defer(cmd: &mut usage::SpecCommand) {
        cmd.mounts.clear();
        for child in cmd.subcommands.values_mut() {
            defer(child);
        }
    }
    let mut local = spec.clone();
    defer(&mut local.cmd);
    match Parser::new(&local)
        .without_running_commands()
        .with_mount_outputs(Default::default())
        .explain_refused(argv)
    {
        Ok(out) => command_path(&out),
        // A flag supplied by a template may be the refused word.
        // Keep every successful descent before it.
        Err(tokens) => CommandPath(
            tokens
                .into_iter()
                .flat_map(|t| t.roles)
                .filter_map(|role| match role {
                    TokenRole::Command { name } => Some(name),
                    _ => None,
                })
                .collect(),
        ),
    }
}

/// A saved record already names a canonical path, so no argv probe is needed.
pub(crate) fn bound(
    root: &Path,
    path: &CommandPath,
    texts: &Texts,
    explicit: Option<&SpecContext>,
) -> Result<(Assembled, CommandTree), Diagnostic> {
    let empty = SpecContext::default();
    let facts = explicit.unwrap_or(&empty);
    let assembled = nusage_spec::declare_for_record(root, texts, facts, path)?;
    if let Some(missing) = assembled
        .unresolved
        .iter()
        .find(|d| path.words().starts_with(d.command.words()))
    {
        return Err(missing.diagnostic());
    }
    let tree = model_with_context(&assembled, Some(facts))?;
    Ok((assembled, tree))
}

/// Record any live work a successful offline parse could not establish.
pub(crate) fn pending(
    command: &nusage_model::Command,
    record: &serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    use nusage_model::ParamUsage;
    let mut pending = Vec::new();
    for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
        for param in params {
            let Some(value) = record.get(section).and_then(|v| v.get(&param.key)) else {
                continue;
            };
            if value.is_null() || value.as_array().is_some_and(Vec::is_empty) {
                continue;
            }
            if !param.task_types.is_empty() {
                pending.push(format!(
                    "task type conversion for $usage.{section}.{} requires a live provider",
                    param.key
                ));
            }
            let arg = match &param.usage {
                Some(ParamUsage::Arg(arg)) => Some(&**arg),
                Some(ParamUsage::Flag(flag)) => flag.arg.as_ref(),
                None => None,
            };
            if arg
                .and_then(|a| a.choices.as_ref())
                .is_some_and(|c| c.strict && c.run.is_some())
            {
                pending.push(format!(
                    "dynamic choices for $usage.{section}.{} require a live provider",
                    param.key
                ));
            }
        }
    }
    pending
}
