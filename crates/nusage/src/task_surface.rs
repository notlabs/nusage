//! Combine the public task contract with annotations on its backing nusage script.
//! Describing a task and binding its arguments do not require a statically analyzable body.
use std::path::{Path, PathBuf};

use crate::{
    Diagnostic, MiseContext, MiseTaskContext, SpecContext,
    task::{self, TaskUsage},
};
use serde_json::{Value, json};

pub(crate) struct Surface {
    task: MiseTaskContext,
    script: Option<PathBuf>,
    facts: SpecContext,
    identity: Value,
}

impl Surface {
    pub fn resolve(
        target: &Path,
        supplied: Option<&MiseContext>,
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
        Self::named(target, supplied).map(Some)
    }

    /// An explicit task name takes precedence over files in the caller's directory.
    pub fn named(target: &Path, supplied: Option<&MiseContext>) -> Result<Self, Diagnostic> {
        let cwd =
            std::env::current_dir().map_err(|why| Diagnostic::new(target, why.to_string()))?;
        let root = supplied
            .and_then(|ctx| ctx.workspace_root.as_deref())
            .unwrap_or(&cwd);
        let task = task::resolve(target, supplied, root)?;
        Self::from_task(target, task, supplied, root)
    }

    pub fn from_task(
        target: &Path,
        task: MiseTaskContext,
        supplied: Option<&MiseContext>,
        root: &Path,
    ) -> Result<Self, Diagnostic> {
        let file = task::backing(&task, root);
        let identity =
            json!({"requested":target, "name":task.name, "aliases":task.aliases, "file":file});
        let mut facts = supplied.map(MiseContext::spec_context).unwrap_or_default();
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

    pub fn tree(&self) -> Result<nusage_model::CommandTree, Diagnostic> {
        let script = self
            .script
            .as_deref()
            .map(|path| nusage_spec::declare_in(path, &nusage_spec::Texts::new(), &self.facts))
            .transpose()?;
        if self.task.usage_spec.is_none()
            && let Some(script) = &script
        {
            nusage_model::model_with_context(script, Some(&self.facts))
        } else {
            TaskUsage::new(&self.task, &[])?.model(&self.facts, script)
        }
    }

    pub fn model(self) -> Result<String, Diagnostic> {
        let target = Path::new(&self.task.name);
        let tree = self.tree()?;
        let mut document = serde_json::to_value(tree).map_err(|err| {
            Diagnostic::new(target, format!("the model does not serialize: {err}"))
        })?;
        document["task"] = self.identity;
        Ok(nusage_nu::nuon(&crate::nu_value(document)))
    }

    pub fn explain(self, args: &[String]) -> Result<Value, Diagnostic> {
        let mut report = if self.task.usage_spec.is_none()
            && let Some(script) = &self.script
        {
            crate::explain::script(script, args, &self.facts)?
        } else {
            let usage = TaskUsage::new(&self.task, args)?;
            crate::explain::task(&usage, &self.facts, self.script.as_deref())?
        };
        if let Err(why) = task::single_task(args) {
            let mut issue = crate::explain::diagnostics::issue("multiple_tasks", "error", why);
            issue["command"] = report["command"].clone();
            let prefix = report["prefix_len"].as_u64().unwrap_or(1) as usize;
            issue["tokens"] = json!(
                args.iter()
                    .enumerate()
                    .filter_map(|(i, word)| (word == ":::").then_some(prefix + i))
                    .collect::<Vec<_>>()
            );
            report["errors"].as_array_mut().unwrap().push(json!(why));
            report["diagnostics"].as_array_mut().unwrap().push(issue);
            report["valid"] = json!(false);
            report["usage"] = Value::Null;
        }
        report["task"] = self.identity;
        Ok(report)
    }
}

impl TaskUsage {
    pub(crate) fn model(
        &self,
        facts: &SpecContext,
        script: Option<nusage_spec::Assembled>,
    ) -> Result<nusage_model::CommandTree, Diagnostic> {
        let target = Path::new(&self.spec.name);
        let mut assembled = nusage_spec::Assembled::from_resolved_spec(target, self.spec.clone());
        // The public parameter list belongs to Mise. Look up types at their declaration,
        // without replacing the task's effective defaults, choices or output selectors.
        let mut deferred = Vec::new();
        if let Some(script) = script {
            assembled.headers.extend(script.headers);
            deferred = script.unresolved;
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
