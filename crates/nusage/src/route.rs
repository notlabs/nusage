//! Ask Usage which declaration the original words select before resolving host facts.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use nusage_model::{CommandTree, model_with_context};
use nusage_spec::{
    Assembled, CommandPath, DependencyKind, Diagnostic, ProviderKind, SpecContext, Texts,
    declare_in, declare_inline_script, declare_script, run_mount_command,
    sanitize_mount_kdl_for_usage,
};
use usage::parse::{ParseOutput, ParseValue, Parser, TokenBinding, TokenRole};

/// Outcome of routing argv through Usage while lazily capturing live mounts.
pub(crate) enum RouteExplain {
    Parsed(Box<ParseOutput>),
    MissingMount(String),
    Help(String),
    Rejected(String),
}

/// Keep supplied outputs separate until Usage requests a mount for these words.
pub(crate) struct Route {
    pub assembled: Assembled,
    pub argv: Vec<String>,
    facts: SpecContext,
    resolved_mounts: BTreeMap<String, String>,
    explained: bool,
    live: bool,
}

impl Route {
    /// Only invocation needs this view. Generation still sees the authored completers.
    pub fn for_binding(mut self) -> Self {
        prepare_choices(&mut self.assembled, self.live);
        self
    }

    /// Prevent live `mount` commands from running while inspecting a script's shadows.
    pub(crate) fn offline_mounts(&mut self) {
        self.live = false;
    }

    pub fn parser(&self) -> Parser<'_> {
        if self.live {
            Parser::new(&self.assembled.spec)
        } else {
            self.facts.offline_parser(&self.assembled.spec)
        }
    }

    /// Reject cyclic supplied mount graphs before handing them to Usage.
    pub fn check_supplied_mount_cycles(&self) -> Result<(), Diagnostic> {
        self.assembled
            .check_supplied_mount_cycles(&self.facts.mount_outputs)
    }

    /// Parse argv with Usage, lazily capturing live mount KDL (with prefix global flags) so mounted KDL type annotations and `nusage-*` metadata survive routing without running any mount more than once or expanding unselected sibling mounts.
    pub fn explain(&mut self) -> Result<RouteExplain, Diagnostic> {
        self.explain_inner(false)
    }

    fn explain_inner(&mut self, without_running_choices: bool) -> Result<RouteExplain, Diagnostic> {
        let result = if !spec_has_mounts(&self.assembled.spec.cmd) {
            let mut parser = if self.live {
                Parser::new(&self.assembled.spec)
            } else {
                self.facts.offline_parser(&self.assembled.spec)
            };
            if without_running_choices {
                parser = parser.without_running_commands();
            }
            self.resolved_mounts.clear();
            self.explained = true;
            parser.explain(&self.argv)
        } else {
            let file = self.assembled.headers[&CommandPath::root()].path.clone();
            let mut raw_mounts: BTreeMap<String, String> = BTreeMap::new();
            let mut nested_by_run: HashMap<String, Vec<(CommandPath, String)>> = HashMap::new();
            let mut resolved_runs: BTreeSet<String> = BTreeSet::new();
            let mut usage_mounts: HashMap<String, String> = HashMap::new();
            loop {
                let mut parser =
                    Parser::new(&self.assembled.spec).with_mount_outputs(usage_mounts.clone());
                if !self.live {
                    parser = parser.without_running_commands();
                    if let Some(env) = &self.facts.usage_env {
                        parser = parser.with_env(env.clone().into_iter().collect());
                    }
                } else if without_running_choices {
                    parser = parser.without_running_commands();
                }
                let result = parser.explain(&self.argv);
                if let Err(err) = &result
                    && let Some(usage::error::UsageErr::MissingMountOutput(run)) =
                        err.downcast_ref::<usage::error::UsageErr>()
                {
                    let run = run.clone();
                    if raw_mounts.contains_key(&run) {
                        return Err(Diagnostic::new(
                            &file,
                            format!("cyclic mount: {run} -> {run}"),
                        ));
                    }
                    let raw_kdl = if self.live {
                        let prefix = prefix_global_flags_for_run(
                            &self.assembled.spec,
                            &usage_mounts,
                            &self.argv,
                            &run,
                        );
                        run_mount_command(&run, &prefix).map_err(|why| {
                            Diagnostic::new(&file, format!("mount `{run}`: {why}"))
                        })?
                    } else {
                        let Some(supplied) = self.facts.mount_outputs.get(&run) else {
                            self.resolved_mounts = raw_mounts;
                            self.explained = true;
                            break result;
                        };
                        supplied.clone()
                    };
                    raw_mounts.insert(run.clone(), raw_kdl.clone());
                    resolved_runs.insert(run.clone());
                    self.assembled.check_supplied_mount_cycles(&raw_mounts)?;
                    let keep_child = self.live.then_some(&resolved_runs);
                    let (usage_kdl, nested) =
                        sanitize_mount_kdl_for_usage(&file, &run, &raw_kdl, keep_child)?;
                    nested_by_run.insert(run.clone(), nested);
                    usage_mounts.insert(run, usage_kdl);
                    if self.live {
                        refresh_parent_usage_mounts(
                            &file,
                            &raw_mounts,
                            &nested_by_run,
                            &resolved_runs,
                            &mut usage_mounts,
                        )?;
                    }
                    continue;
                }
                if self.live {
                    let reached = match &result {
                        Ok(parsed) => command_path(parsed),
                        Err(_) => {
                            probe_with_mounts(&self.assembled.spec, &usage_mounts, &self.argv)
                        }
                    };
                    if let Some((target_path, child_run)) = find_reached_deferred_mount(
                        &self.assembled.spec.cmd,
                        &nested_by_run,
                        &resolved_runs,
                        &reached,
                    ) {
                        let prefix = prefix_global_flags_at_path(
                            &self.assembled.spec,
                            &usage_mounts,
                            &self.argv,
                            &target_path,
                        );
                        let raw_kdl = run_mount_command(&child_run, &prefix).map_err(|why| {
                            Diagnostic::new(&file, format!("mount `{child_run}`: {why}"))
                        })?;
                        raw_mounts.insert(child_run.clone(), raw_kdl.clone());
                        resolved_runs.insert(child_run.clone());
                        self.assembled.check_supplied_mount_cycles(&raw_mounts)?;
                        let (usage_kdl, nested) = sanitize_mount_kdl_for_usage(
                            &file,
                            &child_run,
                            &raw_kdl,
                            Some(&resolved_runs),
                        )?;
                        nested_by_run.insert(child_run.clone(), nested);
                        usage_mounts.insert(child_run, usage_kdl);
                        refresh_parent_usage_mounts(
                            &file,
                            &raw_mounts,
                            &nested_by_run,
                            &resolved_runs,
                            &mut usage_mounts,
                        )?;
                        continue;
                    }
                }
                self.resolved_mounts = raw_mounts;
                self.explained = true;
                break result;
            }
        };
        Ok(match result {
            Ok(parsed) => RouteExplain::Parsed(Box::new(parsed)),
            Err(err) => {
                if let Some(usage_err) = err.downcast_ref::<usage::error::UsageErr>() {
                    match usage_err {
                        usage::error::UsageErr::MissingMountOutput(run) => {
                            return Ok(RouteExplain::MissingMount(run.clone()));
                        }
                        usage::error::UsageErr::Help(_) | usage::error::UsageErr::Version(_) => {
                            return Ok(RouteExplain::Help(err.to_string()));
                        }
                        _ => {}
                    }
                }
                RouteExplain::Rejected(err.to_string())
            }
        })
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
        let mounts = if self.explained {
            &self.resolved_mounts
        } else {
            &self.facts.mount_outputs
        };
        self.assembled
            .apply_route_with_mounts(&parsed.cmds, mounts)?;
        model_with_context(&self.assembled, Some(&self.facts))
    }

    /// Resolve only the providers reached by a nested command's literal prefix.
    /// The remaining arguments belong to Nu, so they may be absent from this partial parse.
    pub fn shadows(
        &mut self,
        texts: &Texts,
        views: &mut Vec<nusage_model::HandlerView>,
    ) -> Result<CommandTree, Diagnostic> {
        if self
            .assembled
            .unresolved
            .iter()
            .any(|d| d.kind == DependencyKind::Mount)
        {
            match self.explain_inner(true)? {
                RouteExplain::Parsed(parsed) => {
                    self.assembled
                        .apply_route_with_mounts(&parsed.cmds, &self.resolved_mounts)?;
                }
                RouteExplain::MissingMount(run) => {
                    return Err(self.missing_mount(&run));
                }
                RouteExplain::Help(msg) | RouteExplain::Rejected(msg) => {
                    return Err(Diagnostic::new(
                        &self.assembled.headers[&CommandPath::root()].path,
                        msg,
                    ));
                }
            }
        }
        nusage_model::model_with_handlers(&self.assembled, Some(&self.facts), texts, views)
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
    let mut host = crate::mise_host::Resolver::default();
    select_with_host(root, path, args, texts, explicit, live, &mut host)
}

/// [`select`], reusing a shared [`crate::mise_host::Resolver`] across route and nested call resolution.
pub(crate) fn select_with_host(
    root: &Path,
    path: &CommandPath,
    args: &[String],
    texts: &Texts,
    explicit: Option<&SpecContext>,
    live: bool,
    host: &mut crate::mise_host::Resolver,
) -> Result<Route, Diagnostic> {
    select_with(root, path, args, explicit, live, host, |facts| {
        declare_in(root, texts, facts)
    })
}

/// [`select_with_host`] for a live script file run on its own, a shebang or none.
pub(crate) fn select_script(
    script: &Path,
    args: &[String],
    texts: &Texts,
    host: &mut crate::mise_host::Resolver,
) -> Result<Route, Diagnostic> {
    select_with(
        script,
        &CommandPath::root(),
        args,
        None,
        true,
        host,
        |facts| declare_script(script, texts, facts),
    )
}

/// [`select`] for an inline Nushell script anchored at `base_dir`.
pub(crate) fn select_inline(
    source: &str,
    base_dir: &Path,
    args: &[String],
    explicit: Option<&SpecContext>,
    live: bool,
) -> Result<Route, Diagnostic> {
    let mut host = crate::mise_host::Resolver::default();
    select_with(
        base_dir,
        &CommandPath::root(),
        args,
        explicit,
        live,
        &mut host,
        |facts| declare_inline_script(source, base_dir, facts),
    )
}

fn select_with(
    root: &Path,
    path: &CommandPath,
    args: &[String],
    explicit: Option<&SpecContext>,
    live: bool,
    host: &mut crate::mise_host::Resolver,
    declare: impl Fn(&SpecContext) -> Result<Assembled, Diagnostic>,
) -> Result<Route, Diagnostic> {
    let live = live && explicit.is_none();
    let mut facts = explicit.cloned().unwrap_or_default();
    let mounts = std::mem::take(&mut facts.mount_outputs);
    let mut selected = path.clone();
    loop {
        let assembled = declare(&facts)?;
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
            if supply(root, &assembled, &selected, &mut facts, live, host)? {
                continue;
            }
            selected = probe(&assembled.spec, &argv, &facts);
            if supply(root, &assembled, &selected, &mut facts, live, host)? {
                continue;
            }
        }
        facts.mount_outputs = mounts;
        return Ok(Route {
            assembled,
            argv,
            facts,
            resolved_mounts: BTreeMap::new(),
            explained: false,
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

fn spec_has_mounts(cmd: &usage::SpecCommand) -> bool {
    !cmd.mounts.is_empty() || cmd.subcommands.values().any(spec_has_mounts)
}

fn refresh_parent_usage_mounts(
    file: &Path,
    raw_mounts: &BTreeMap<String, String>,
    nested_by_run: &HashMap<String, Vec<(CommandPath, String)>>,
    resolved_runs: &BTreeSet<String>,
    usage_mounts: &mut HashMap<String, String>,
) -> Result<(), Diagnostic> {
    for (parent_run, nested) in nested_by_run {
        if nested
            .iter()
            .any(|(p, r)| !p.is_root() && resolved_runs.contains(r))
            && let Some(raw) = raw_mounts.get(parent_run)
        {
            let (updated, _) =
                sanitize_mount_kdl_for_usage(file, parent_run, raw, Some(resolved_runs))?;
            usage_mounts.insert(parent_run.clone(), updated);
        }
    }
    Ok(())
}

fn find_reached_deferred_mount(
    root: &usage::SpecCommand,
    nested_by_run: &HashMap<String, Vec<(CommandPath, String)>>,
    resolved_runs: &BTreeSet<String>,
    reached: &CommandPath,
) -> Option<(CommandPath, String)> {
    fn walk_cmd(
        cmd: &usage::SpecCommand,
        path: &CommandPath,
        nested_by_run: &HashMap<String, Vec<(CommandPath, String)>>,
        resolved_runs: &BTreeSet<String>,
        reached: &CommandPath,
    ) -> Option<(CommandPath, String)> {
        for mount in &cmd.mounts {
            if let Some(found) = walk_run(&mount.run, path, nested_by_run, resolved_runs, reached) {
                return Some(found);
            }
        }
        for (name, sub) in &cmd.subcommands {
            if let Some(found) = walk_cmd(
                sub,
                &path.child(name),
                nested_by_run,
                resolved_runs,
                reached,
            ) {
                return Some(found);
            }
        }
        None
    }
    fn walk_run(
        run: &str,
        mount_path: &CommandPath,
        nested_by_run: &HashMap<String, Vec<(CommandPath, String)>>,
        resolved_runs: &BTreeSet<String>,
        reached: &CommandPath,
    ) -> Option<(CommandPath, String)> {
        let nested = nested_by_run.get(run)?;
        for (rel_path, child_run) in nested {
            let target = rel_path
                .words()
                .iter()
                .fold(mount_path.clone(), |p, w| p.child(w));
            if !rel_path.is_root()
                && !resolved_runs.contains(child_run)
                && reached.words().starts_with(target.words())
            {
                return Some((target, child_run.clone()));
            }
            if resolved_runs.contains(child_run)
                && let Some(found) =
                    walk_run(child_run, &target, nested_by_run, resolved_runs, reached)
            {
                return Some(found);
            }
        }
        None
    }
    walk_cmd(
        root,
        &CommandPath::root(),
        nested_by_run,
        resolved_runs,
        reached,
    )
}

fn probe_with_mounts(
    spec: &usage::Spec,
    usage_mounts: &HashMap<String, String>,
    argv: &[String],
) -> CommandPath {
    match Parser::new(spec)
        .without_running_commands()
        .with_mount_outputs(usage_mounts.clone())
        .explain_refused(argv)
    {
        Ok(out) => command_path(&out),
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

fn find_mount_path(cmd: &usage::SpecCommand, path: &CommandPath, run: &str) -> Option<CommandPath> {
    if cmd.mounts.iter().any(|m| m.run == run) {
        return Some(path.clone());
    }
    for (name, sub) in &cmd.subcommands {
        if let Some(found) = find_mount_path(sub, &path.child(name), run) {
            return Some(found);
        }
    }
    None
}

fn prefix_global_flags_for_run(
    spec: &usage::Spec,
    usage_mounts: &HashMap<String, String>,
    argv: &[String],
    run: &str,
) -> Vec<String> {
    let target =
        find_mount_path(&spec.cmd, &CommandPath::root(), run).unwrap_or_else(CommandPath::root);
    prefix_global_flags_at_path(spec, usage_mounts, argv, &target)
}

fn prefix_global_flags_at_path(
    spec: &usage::Spec,
    usage_mounts: &HashMap<String, String>,
    argv: &[String],
    target: &CommandPath,
) -> Vec<String> {
    fn clear_unresolved(cmd: &mut usage::SpecCommand, resolved: &HashMap<String, String>) {
        cmd.mounts.retain(|m| resolved.contains_key(&m.run));
        for sub in cmd.subcommands.values_mut() {
            clear_unresolved(sub, resolved);
        }
    }
    let mut local = spec.clone();
    clear_unresolved(&mut local.cmd, usage_mounts);
    let tokens: Vec<TokenBinding> = match Parser::new(&local)
        .without_running_commands()
        .with_mount_outputs(usage_mounts.clone())
        .explain_refused(argv)
    {
        Ok(out) => out.tokens,
        Err(tokens) => tokens,
    };
    let mut current_path: Vec<String> = Vec::new();
    let mut prefix: Vec<(std::sync::Arc<usage::SpecFlag>, Vec<String>)> = Vec::new();
    for token in tokens {
        let mut entered_cmd = None;
        let mut global_flag = None;
        let mut detached_value_for = None;
        for role in &token.roles {
            match role {
                TokenRole::Command { name } => entered_cmd = Some(name.clone()),
                TokenRole::Flag { flag, .. } if flag.global => {
                    global_flag = Some(std::sync::Arc::clone(flag));
                }
                TokenRole::Value {
                    flag,
                    attached: false,
                    ..
                } if flag.global => {
                    detached_value_for = Some(std::sync::Arc::clone(flag));
                }
                _ => {}
            }
        }
        if let Some(name) = entered_cmd {
            current_path.push(name);
            if current_path.as_slice() == target.words() {
                break;
            }
            prefix.clear();
            continue;
        }
        if let Some(flag) = global_flag {
            prefix.retain(|(prev, _)| {
                !flag.overrides.iter().any(|sel| {
                    prev.name == sel.trim_start_matches('-')
                        || prev.long.iter().any(|l| sel == &format!("--{l}"))
                        || prev.short.iter().any(|s| sel == &format!("-{s}"))
                })
            });
            prefix.push((flag, vec![token.word]));
        } else if let Some(flag) = detached_value_for
            && let Some((last_flag, words)) = prefix.last_mut()
            && last_flag.name == flag.name
        {
            words.push(token.word);
        }
    }
    prefix.into_iter().flat_map(|(_, words)| words).collect()
}

/// A backing script and a direct invocation use the same tree and implicit command path.
pub(crate) fn script_tree(
    script: &Path,
    facts: &SpecContext,
    draft: Option<&[String]>,
) -> Result<(CommandTree, CommandPath), Diagnostic> {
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
    Ok((model_with_context(&assembled, Some(facts))?, prefix))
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
    for role in out.tokens.iter().flat_map(|t| &t.roles) {
        match role {
            TokenRole::Value { flag, values, .. } => {
                check(row, "flags", &flag.name, flag.arg.as_ref(), values)
            }
            TokenRole::Arg { arg, values } | TokenRole::Sigil { arg, values, .. } => {
                check(row, "args", &arg.name, Some(arg), values);
            }
            TokenRole::ClauseSeparator { .. } => row += 1,
            _ => {}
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
