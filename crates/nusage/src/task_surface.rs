//! Combine the public task contract with annotations on its backing nusage script.
//! Describing a task and binding its arguments do not require a statically analyzable body.

use std::path::{Path, PathBuf};

use crate::explain::{ExplainReport, TaskIdentity};
use crate::{
    Diagnostic, MiseContext, MiseTaskContext, SpecContext,
    task::{self, TaskUsage},
};
use nusage_model::{CommandPath, CommandTree};
use serde_json::Value;

pub(crate) struct Surface {
    task: MiseTaskContext,
    script: Option<PathBuf>,
    facts: SpecContext,
    identity: TaskIdentity,
}

/// Declare a backing script within its owning `mod.nu` tree, preserving ancestor globals, KDL type annotations, and sibling providers.
/// `None` for a file in the directory of a tree that is not one of its commands, such as a Bash script: it takes nothing from the tree.
pub(crate) fn backing_declarations(
    script: &Path,
    facts: &SpecContext,
) -> Result<Option<(nusage_spec::Assembled, CommandPath)>, Diagnostic> {
    let (root, prefix) = crate::calls::place_in_tree(script)?;
    // `version` and `version.nu` have one path, and only the second is a command.
    if !prefix.is_root() && script.extension().is_none_or(|ext| ext != "nu") {
        return Ok(None);
    }
    let mut assembled = nusage_spec::declare_in(&root, &nusage_spec::Texts::new(), facts)?;
    // Only nus gives a script the errors and input of the commands above it. One that another program runs has its own.
    if std::fs::read_to_string(script)
        .is_ok_and(|source| crate::calls::names_other_program(&source))
    {
        let own = |path: &CommandPath| path.words().starts_with(prefix.words());
        assembled.errors.retain(|path, _| own(path));
        assembled.inputs.retain(|path, _| own(path));
    }
    Ok(assembled
        .headers
        .contains_key(&prefix)
        .then_some((assembled, prefix)))
}

impl Surface {
    pub fn resolve(
        target: &Path,
        supplied: Option<&MiseContext>,
    ) -> Result<Option<Self>, Diagnostic> {
        let cwd =
            std::env::current_dir().map_err(|why| Diagnostic::new(target, why.to_string()))?;
        Self::resolve_in(target, supplied, &cwd)
    }

    pub fn resolve_in(
        target: &Path,
        supplied: Option<&MiseContext>,
        cwd: &Path,
    ) -> Result<Option<Self>, Diagnostic> {
        Self::resolve_in_env(target, supplied, cwd, None)
    }

    pub fn resolve_in_env(
        target: &Path,
        supplied: Option<&MiseContext>,
        cwd: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Option<Self>, Diagnostic> {
        // Keep file and directory lookup local, including typos in script and spec paths.
        let name = target.to_string_lossy();
        if target.exists()
            || (!name.starts_with("//")
                && (target.components().count() > 1
                    || name.ends_with(".nu")
                    || name.ends_with(".kdl")))
        {
            return Ok(None);
        }
        Self::named_in_env(target, supplied, cwd, env).map(Some)
    }

    /// The task a report is of: one asked for with `--mise`, or one named where no file or directory is.
    pub fn target(
        target: &Path,
        mise: bool,
        supplied: Option<&MiseContext>,
    ) -> Result<Option<Self>, Diagnostic> {
        if mise {
            Self::named(target, supplied).map(Some)
        } else {
            Self::resolve(target, supplied)
        }
    }

    /// An explicit task name takes precedence over files in the caller's directory.
    pub fn named(target: &Path, supplied: Option<&MiseContext>) -> Result<Self, Diagnostic> {
        let cwd =
            std::env::current_dir().map_err(|why| Diagnostic::new(target, why.to_string()))?;
        Self::named_in_env(target, supplied, &cwd, None)
    }

    pub fn named_in_env(
        target: &Path,
        supplied: Option<&MiseContext>,
        cwd: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Self, Diagnostic> {
        let root = supplied
            .and_then(|ctx| ctx.workspace_root.as_deref())
            .unwrap_or(cwd);
        let task = task::resolve_in_env(target, supplied, root, env)?;
        Self::from_task_in_env(target, task, supplied, root, env)
    }

    pub fn from_task_in_env(
        target: &Path,
        task: MiseTaskContext,
        supplied: Option<&MiseContext>,
        root: &Path,
        env: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<Self, Diagnostic> {
        let file = task::backing(&task, root);
        let identity = TaskIdentity {
            requested: target.to_path_buf(),
            name: task.name.clone(),
            aliases: task.aliases.clone(),
            file: file.clone(),
        };
        let mut facts = supplied.map(MiseContext::spec_context).unwrap_or_default();
        if facts.usage_env.is_none()
            && let Some(vars) = env
        {
            facts.usage_env = Some(vars.clone());
        }
        let script = if let Some(path) = file {
            let source = std::fs::read_to_string(&path)
                .map_err(|err| Diagnostic::new(&path, format!("cannot read task file: {err}")))?;
            if crate::calls::names_nusage(&source) || crate::calls::has_script_parent(&path) {
                task::supply_template(&mut facts, &task, &path, &source);
                Some(path)
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            task,
            script,
            facts,
            identity,
        })
    }

    fn script_contract(&self) -> Option<&Path> {
        self.script
            .as_deref()
            .filter(|_| self.task.usage_spec.is_none())
    }

    pub fn tree(&self, draft: Option<&[String]>) -> Result<(CommandTree, CommandPath), Diagnostic> {
        if let Some(script) = self.script_contract() {
            return crate::route::script_tree(script, &self.facts, draft);
        }
        let backing = self
            .script
            .as_deref()
            .map(|path| backing_declarations(path, &self.facts))
            .transpose()?
            .flatten();
        let tree = TaskUsage::new(&self.task, &[])?.model(&self.facts, backing)?;
        Ok((tree, CommandPath::root()))
    }

    pub fn model_value(self) -> Result<Value, Diagnostic> {
        let target = Path::new(&self.task.name);
        let (mut tree, prefix) = self.tree(None)?;
        // The encoder needs ancestors but the task only exposes its own subtree.
        tree.commands
            .retain(|c| c.path.words().starts_with(prefix.words()));
        tree.unresolved.retain(|need| {
            need.command.words().starts_with(prefix.words())
                || prefix.words().starts_with(need.command.words())
        });
        let mut document = tree.document(target, self.script.is_some())?;
        document["task"] = serde_json::to_value(&self.identity).map_err(|err| {
            Diagnostic::new(target, format!("task identity does not serialize: {err}"))
        })?;
        Ok(document)
    }

    pub fn model(self, as_json: bool) -> Result<String, Diagnostic> {
        let target = self.task.name.clone();
        let document = self.model_value()?;
        if as_json {
            serde_json::to_string_pretty(&document).map_err(|err| {
                Diagnostic::new(
                    Path::new(&target),
                    format!("the model does not serialize: {err}"),
                )
            })
        } else {
            Ok(nusage_nu::nuon(&crate::nu_value(document)))
        }
    }

    pub fn explain(self, args: &[String]) -> Result<ExplainReport, Diagnostic> {
        let mut report = if let Some(script) = self.script_contract() {
            crate::explain::script(script, args, &self.facts)?
        } else {
            let usage = TaskUsage::new(&self.task, args)?;
            crate::explain::task(&usage, &self.facts, self.script.as_deref())?
        };
        if let Err(why) = task::single_task(args) {
            let mut issue = crate::explain::diagnostics::issue("multiple_tasks", "error", why);
            issue.command = report.command.clone();
            let prefix = report.prefix_len.unwrap_or(1);
            issue.tokens = args
                .iter()
                .enumerate()
                .filter_map(|(i, word)| (word == ":::").then_some(prefix + i))
                .collect();
            report.errors.push(why.to_string());
            report.diagnostics.push(issue);
            report.valid = Some(false);
            report.usage = None;
        }
        report.task = Some(self.identity);
        Ok(report)
    }
}

impl TaskUsage {
    pub(crate) fn model(
        &self,
        facts: &SpecContext,
        backing: Option<(nusage_spec::Assembled, CommandPath)>,
    ) -> Result<nusage_model::CommandTree, Diagnostic> {
        let target = Path::new(&self.spec.name);
        let mut assembled = nusage_spec::Assembled::from_resolved_spec(target, self.spec.clone());
        // The public parameter list belongs to Mise. Look up types at their declaration,
        // without replacing the task's effective defaults, choices or output selectors.
        let mut deferred = Vec::new();
        if let Some((script, prefix)) = backing {
            merge_backing_subtree(&mut assembled, script, &prefix, &mut deferred)?;
            crate::route::prepare_choices(&mut assembled, false);
        }
        assembled.apply_supplied(facts, None)?;
        for need in deferred {
            if !assembled.unresolved.contains(&need) {
                assembled.unresolved.push(need);
            }
        }
        nusage_model::task_model(&assembled, facts)
    }
}

/// Normalize sibling completion providers on a task's hydrated Usage spec before parsing, matching [`crate::route::prepare_choices`] for direct scripts.
pub(crate) fn normalize_sibling_choices(
    spec: &mut usage::Spec,
    backing: &(nusage_spec::Assembled, CommandPath),
) {
    let (script, prefix) = backing;
    for provider in &script.providers {
        let Some(consumer) = rebase_provider_consumer(provider, prefix) else {
            continue;
        };
        let Some(cmd) = consumer
            .words()
            .iter()
            .try_fold(&mut spec.cmd, |cmd, word| cmd.subcommands.get_mut(word))
        else {
            continue;
        };
        let clear = |choices: &mut Option<usage::SpecChoices>| {
            if let Some(choices) = choices {
                choices.run = None;
                choices.strict = false;
            }
        };
        match provider.kind {
            nusage_spec::ProviderKind::Arg => {
                for arg in cmd
                    .args
                    .iter_mut()
                    .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.args))
                {
                    if arg.name == provider.param {
                        clear(&mut arg.choices);
                    }
                }
            }
            nusage_spec::ProviderKind::Flag => {
                for flag in cmd
                    .flags
                    .iter_mut()
                    .chain(cmd.clause.iter_mut().flat_map(|c| &mut c.flags))
                {
                    if flag.name == provider.param
                        && let Some(arg) = &mut flag.arg
                    {
                        clear(&mut arg.choices);
                    }
                }
            }
        }
    }
}

fn rebase_provider_consumer(
    provider: &nusage_spec::Provider,
    prefix: &CommandPath,
) -> Option<CommandPath> {
    rebase_path(&provider.consumer, prefix).or_else(|| {
        (provider.kind == nusage_spec::ProviderKind::Flag
            && prefix.words().starts_with(provider.consumer.words()))
        .then(CommandPath::root)
    })
}

fn rebase_path(path: &CommandPath, prefix: &CommandPath) -> Option<CommandPath> {
    path.words()
        .strip_prefix(prefix.words())
        .map(|tail| CommandPath(tail.to_vec()))
}

fn merge_backing_subtree(
    target: &mut nusage_spec::Assembled,
    script: nusage_spec::Assembled,
    prefix: &CommandPath,
    deferred: &mut Vec<nusage_spec::Dependency>,
) -> Result<(), Diagnostic> {
    let mut ancestor_nodes = Vec::new();
    for depth in 0..prefix.words().len() {
        let anc = CommandPath(prefix.words()[..depth].to_vec());
        if let Some(header) = script.headers.get(&anc) {
            for node in &header.nodes {
                if matches!(node.name.as_str(), "flag" | "output") {
                    ancestor_nodes.push(node.clone());
                }
            }
        }
    }
    if let Some(effect) = script.effect(prefix) {
        target.effects.insert(CommandPath::root(), effect);
    }
    let inherited_reqs = script.requirements(prefix);
    if !inherited_reqs.is_empty() {
        target
            .requirements
            .insert(CommandPath::root(), inherited_reqs);
    }
    if let Some(input) = script.input(prefix) {
        target.inputs.insert(CommandPath::root(), input);
    }
    let inherited_errors = script.errors(prefix)?;
    if !inherited_errors.is_empty() {
        target.errors.insert(CommandPath::root(), inherited_errors);
    }
    for (path, header) in script.headers {
        if let Some(rebased) = rebase_path(&path, prefix) {
            target.headers.insert(rebased, header);
        }
    }
    if !ancestor_nodes.is_empty()
        && let Some(root_header) = target.headers.get_mut(&CommandPath::root())
    {
        // Nearest ancestor wins, while the script's own header keeps highest precedence.
        for node in ancestor_nodes.into_iter().rev() {
            let duplicate = root_header
                .nodes
                .iter()
                .any(|existing| existing.name == node.name && existing.first == node.first);
            if !duplicate {
                root_header.nodes.push(node);
            }
        }
    }
    for (path, effect) in script.effects {
        if let Some(rebased) = rebase_path(&path, prefix)
            && !rebased.is_root()
        {
            target.effects.insert(rebased, effect);
        }
    }
    for (path, reqs) in script.requirements {
        if let Some(rebased) = rebase_path(&path, prefix)
            && !rebased.is_root()
        {
            target.requirements.insert(rebased, reqs);
        }
    }
    for (path, input) in script.inputs {
        if let Some(rebased) = rebase_path(&path, prefix)
            && !rebased.is_root()
        {
            target.inputs.insert(rebased, input);
        }
    }
    for (path, errors) in script.errors {
        // Without a wire matcher, as in the script: the envelope it prints names the error.
        if let Some(rebased) = rebase_path(&path, prefix)
            && !rebased.is_root()
        {
            target.errors.insert(rebased, errors);
        }
    }
    for (path, args) in script.output_args {
        if let Some(rebased) = rebase_path(&path, prefix) {
            target.output_args.insert(rebased, args);
        }
    }
    for provider in script.providers {
        if let Some(consumer) = rebase_provider_consumer(&provider, prefix) {
            let prov = rebase_path(&provider.provider, prefix).unwrap_or(provider.provider);
            target.providers.push(nusage_spec::Provider {
                consumer,
                kind: provider.kind,
                param: provider.param,
                provider: prov,
            });
        }
    }
    for mut need in script.unresolved {
        if let Some(rebased) = rebase_path(&need.command, prefix) {
            need.command = rebased;
            deferred.push(need);
        } else if prefix.words().starts_with(need.command.words()) {
            need.command = CommandPath::root();
            deferred.push(need);
        }
    }
    Ok(())
}
