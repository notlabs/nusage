//! Ask Usage which declaration the original words select before resolving host facts.

use std::collections::BTreeSet;
use std::path::Path;

use nusage_model::{CommandTree, model_with_context};
use nusage_spec::{
    Assembled, CommandPath, DependencyKind, Diagnostic, ProviderKind, SpecContext, Texts,
    declare_in,
};
use usage::parse::{ParseOutput, ParseValue, Parser, TokenRole};

/// Keep supplied outputs separate until Usage requests a mount for these words.
pub(crate) struct Route {
    pub assembled: Assembled,
    pub argv: Vec<String>,
    facts: SpecContext,
    live: bool,
}

impl Route {
    /// Only invocation needs this view. Generation still sees the authored completers.
    pub fn for_binding(mut self) -> Self {
        prepare_choices(&mut self.assembled, self.live);
        self
    }

    pub fn parser(&self) -> Parser<'_> {
        if self.live {
            Parser::new(&self.assembled.spec)
        } else {
            self.facts.offline_parser(&self.assembled.spec)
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

/// A sibling script supplies Nu suggestions. Leave every other choice to Usage.
/// Match on the declaration so inherited, hidden and parent-only flags keep their meaning.
pub(crate) fn prepare_choices(assembled: &mut Assembled, live: bool) {
    let siblings: BTreeSet<_> = assembled.providers.iter().map(|p| p.key()).collect();
    for (path, header) in &assembled.headers {
        let Some(cmd) = path
            .words()
            .iter()
            .try_fold(&mut assembled.spec.cmd, |cmd, word| {
                cmd.subcommands.get_mut(word)
            })
        else {
            continue;
        };
        let prepare = |kind, name: &str, choices: &mut Option<usage::SpecChoices>| {
            let Some(choices) = choices else { return };
            if siblings.contains(&(path, kind, name)) {
                // Even help can run a non-strict provider to list its values.
                choices.run = None;
                choices.strict = false;
            } else if live && let Some(dir) = header.path.parent() {
                resolve_relative_choices(choices, dir);
            }
        };
        for arg in cmd
            .args
            .iter_mut()
            .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.args))
        {
            prepare(ProviderKind::Arg, &arg.name, &mut arg.choices);
        }
        for flag in cmd
            .flags
            .iter_mut()
            .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.flags))
        {
            if let Some(arg) = &mut flag.arg {
                prepare(ProviderKind::Flag, &flag.name, &mut arg.choices);
            }
        }
    }
}

/// Resolve a relative validator beside the script declaring it, retaining its shell arguments.
fn resolve_relative_choices(choices: &mut usage::SpecChoices, dir: &Path) {
    let Some(run) = choices.run() else { return };
    let rel = run.split_whitespace().next().unwrap_or_default();
    if !rel.starts_with("./") && !rel.starts_with("../") {
        return;
    }
    let path = dir.join(rel);
    let abs = std::path::absolute(&path).unwrap_or(path);
    if abs.is_file() && crate::calls::is_nusage_script(&abs) {
        let first = nusage_nu::word(&abs.to_string_lossy());
        choices.run = Some(run.replacen(rel, &first, 1));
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
            selected = probe(&assembled.spec, &argv, &facts);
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
fn probe(spec: &usage::Spec, argv: &[String], facts: &SpecContext) -> CommandPath {
    fn defer(cmd: &mut usage::SpecCommand) {
        cmd.mounts.clear();
        for child in cmd.subcommands.values_mut() {
            defer(child);
        }
    }
    let mut local = spec.clone();
    defer(&mut local.cmd);
    match facts.offline_parser(&local).explain_refused(argv) {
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

/// A backing script and a direct invocation use the same tree and implicit command path.
pub(crate) fn script_tree(
    script: &Path,
    facts: &SpecContext,
    draft: Option<&[String]>,
) -> Result<
    (
        CommandTree,
        CommandPath,
        std::collections::BTreeMap<CommandPath, nusage_spec::Header>,
    ),
    Diagnostic,
> {
    let (root, prefix) = crate::calls::place_in_tree(script)?;
    let texts = Texts::new();
    let assembled = if let Some(command) = draft {
        let selected = if command.is_empty() {
            prefix.clone()
        } else {
            CommandPath(command.to_vec())
        };
        let mut assembled = nusage_spec::declare_for_record(&root, &texts, facts, &selected)?;
        prepare_choices(&mut assembled, false);
        assembled
    } else {
        declare_in(&root, &texts, facts)?
    };
    let tree = model_with_context(&assembled, Some(facts))?;
    Ok((tree, prefix, assembled.headers))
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
    let mut assembled = nusage_spec::declare_for_record(root, texts, facts, path)?;
    if let Some(missing) = assembled
        .unresolved
        .iter()
        .find(|d| path.words().starts_with(d.command.words()))
    {
        return Err(missing.diagnostic());
    }
    prepare_choices(&mut assembled, false);
    let tree = model_with_context(&assembled, Some(facts))?;
    Ok((assembled, tree))
}

fn validator(arg: &usage::SpecArg) -> Option<&usage::SpecChoices> {
    arg.choices
        .as_ref()
        .filter(|c| c.strict && c.run().is_some())
}

/// Deferred checks keep the source field through planning and explanation.
/// A provider check is distinct from an unsuccessful validation.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Pending {
    Mount(String),
    Field {
        row: Option<(String, usize)>,
        section: &'static str,
        key: String,
        lookup: bool,
    },
}

impl Pending {
    fn field(row: Option<(&str, usize)>, section: &'static str, key: &str, lookup: bool) -> Self {
        Self::Field {
            row: row.map(|(name, i)| (name.to_owned(), i)),
            section,
            key: key.to_owned(),
            lookup,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Mount(message) => message.clone(),
            Self::Field {
                row,
                section,
                key,
                lookup,
            } => {
                let scope = row
                    .as_ref()
                    .map(|(name, i)| format!("clauses.{name}.{i}."))
                    .unwrap_or_default();
                if *lookup {
                    format!(
                        "task type conversion for $usage.{scope}{section}.{key} requires a live provider"
                    )
                } else {
                    format!(
                        "dynamic choices for $usage.{scope}{section}.{key} require a live provider"
                    )
                }
            }
        }
    }
}

pub(crate) fn scoped(out: &ParseOutput, section: &str, name: &str) -> bool {
    out.cmd.clause.as_ref().is_some_and(|c| match section {
        "args" => c.args.iter().any(|a| a.name == name),
        _ => c.flags.iter().any(|f| f.name == name),
    })
}

/// Usage checks each occurrence, even a value replaced by a later word.
/// Its bindings retain both the exact declaration and the values after delimiter splitting.
pub(crate) fn pending_argv(out: &ParseOutput) -> Vec<Pending> {
    let mut pending = BTreeSet::new();
    let clause = out
        .cmd
        .clause
        .as_ref()
        .map(|c| nusage_model::identifier(&c.name).key);
    let mut row = 0;
    let mut check = |row: usize,
                     section: &'static str,
                     name: &str,
                     arg: Option<&usage::SpecArg>,
                     values: &[String]| {
        if let Some(choices) = arg.and_then(validator)
            && values.iter().any(|value| !choices.matches(value))
        {
            let key = nusage_model::identifier(name).key;
            let instance = clause
                .as_deref()
                .filter(|_| scoped(out, section, name))
                .map(|c| (c, row));
            pending.insert(Pending::field(instance, section, &key, false));
        }
    };
    for (idx, token) in out.tokens.iter().enumerate() {
        for (role_idx, role) in token.roles.iter().enumerate() {
            match role {
                TokenRole::Value { flag, values, .. } => {
                    check(row, "flags", &flag.name, flag.arg.as_ref(), values)
                }
                TokenRole::Arg { arg, values } | TokenRole::Sigil { arg, values, .. } => {
                    check(row, "args", &arg.name, Some(arg), values);
                }
                TokenRole::Flag {
                    flag,
                    negated: false,
                    ..
                } if flag.default_missing.is_some() => {
                    if let Some(default_missing) = flag.default_missing.as_deref() {
                        let has_attached_value = token.roles[role_idx + 1..].iter().any(|r| {
                            matches!(
                                r,
                                TokenRole::Value {
                                    flag: vf,
                                    attached: true,
                                    ..
                                } if vf.name == flag.name
                            )
                        });
                        let has_detached_next_value = out.tokens.get(idx + 1).is_some_and(|next| {
                            next.roles.iter().any(|r| {
                                matches!(
                                    r,
                                    TokenRole::Value {
                                        flag: vf,
                                        attached: false,
                                        ..
                                    } if vf.name == flag.name
                                )
                            })
                        });
                        let bound_default_missing =
                            out.flag_origins.get(flag).is_some_and(|origins| {
                                origins.contains(&usage::parse::ValueOrigin::DefaultMissing)
                            });
                        if !has_attached_value && !has_detached_next_value && bound_default_missing
                        {
                            check(
                                row,
                                "flags",
                                &flag.name,
                                flag.arg.as_ref(),
                                &[default_missing.to_owned()],
                            );
                        }
                    }
                }
                TokenRole::ClauseSeparator { .. } => row += 1,
                _ => {}
            }
        }
    }
    for (flag, origins) in &out.flag_origins {
        if !scoped(out, "flags", &flag.name)
            && origins.contains(&usage::parse::ValueOrigin::DefaultMissing)
            && let Some(default_missing) = flag.default_missing.as_deref()
        {
            check(
                0,
                "flags",
                &flag.name,
                flag.arg.as_ref(),
                &[default_missing.to_owned()],
            );
        }
    }
    // Defaults and environment values need no token to be bound.
    fn strings(value: &ParseValue) -> &[String] {
        match value {
            ParseValue::String(s) => std::slice::from_ref(s),
            ParseValue::MultiString(v) => v,
            _ => &[],
        }
    }
    for (arg, value) in &out.args {
        check(0, "args", &arg.name, Some(arg), strings(value));
    }
    for (flag, value) in &out.flags {
        check(0, "flags", &flag.name, flag.arg.as_ref(), strings(value));
    }
    for flags in out.clause_flags.values() {
        for (i, instance) in flags.iter().enumerate() {
            for (flag, v) in instance {
                check(i, "flags", &flag.name, flag.arg.as_ref(), strings(v));
            }
        }
    }
    pending.into_iter().collect()
}

/// A saved record can only establish facts about the values it retains.
pub(crate) fn pending(
    command: &nusage_model::Command,
    record: &serde_json::Map<String, serde_json::Value>,
    argv_checks: Option<&[Pending]>,
) -> Vec<Pending> {
    use nusage_model::identifier;
    let mut pending = argv_checks.unwrap_or_default().to_vec();
    let mut check = |row: Option<(&str, usize)>,
                     section: &'static str,
                     key: &str,
                     arg: Option<&usage::SpecArg>,
                     task: bool,
                     value: Option<&serde_json::Value>| {
        let Some(value) = value else {
            return;
        };
        if value.is_null() || value.as_array().is_some_and(Vec::is_empty) {
            return;
        }
        if task {
            pending.push(Pending::field(row, section, key, true));
        }
        if argv_checks.is_none()
            && let Some(choices) = arg.and_then(validator)
        {
            // Usage accepts declared values and aliases before consulting run=.
            let accepted = |v: &serde_json::Value| v.as_str().is_some_and(|s| choices.matches(s));
            if !value
                .as_array()
                .map_or_else(|| accepted(value), |items| items.iter().all(accepted))
            {
                pending.push(Pending::field(row, section, key, false));
            }
        }
    };
    for (section, params) in [("args", &command.positionals), ("flags", &command.flags)] {
        for param in params {
            if param.clause {
                let Some(name) = command.clause.as_deref() else {
                    continue;
                };
                let key = identifier(name).key;
                if let Some(rows) = record
                    .get("clauses")
                    .and_then(|v| v.get(&key))
                    .and_then(|v| v.as_array())
                {
                    for (i, row) in rows.iter().enumerate() {
                        check(
                            Some((&key, i)),
                            section,
                            &param.key,
                            param.argument(),
                            !param.task_types.is_empty(),
                            row[section].get(&param.key),
                        );
                    }
                }
            } else {
                check(
                    None,
                    section,
                    &param.key,
                    param.argument(),
                    !param.task_types.is_empty(),
                    record.get(section).and_then(|v| v.get(&param.key)),
                );
            }
        }
    }
    if argv_checks.is_some() {
        return pending;
    }
    // These are bound by Usage even though they have no Nu signature parameter.
    let parents = &command.usage.ancestors;
    for arg in parents.iter().flat_map(|parent| &parent.args) {
        let key = identifier(&arg.name).key;
        check(
            None,
            "args",
            &key,
            Some(arg),
            false,
            record.get("args").and_then(|v| v.get(&key)),
        );
    }
    for flag in parents
        .iter()
        .flat_map(|parent| &parent.flags)
        .chain(&command.usage.hidden_flags)
    {
        check(
            None,
            "flags",
            &identifier(&flag.name).key,
            flag.arg.as_ref(),
            false,
            record
                .get("flags")
                .and_then(|v| v.get(identifier(&flag.name).key)),
        );
    }
    pending
}
