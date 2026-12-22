//! Observed dependencies and declared selectors, without evaluating conditions.
//! Usage remains responsible for deciding whether a constraint applies.

use super::fields::{Parameter, declarations};
use super::occurrences::path;
use nusage_model::{Command, Completer};
use serde::Serialize;
use serde_json::Value;
use usage::SpecComplete;
use usage::parse::ParseOutput;

/// One declared relationship, provider, mount, validator, or group edge on an explained command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExplainDependency {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
}

impl ExplainDependency {
    fn field(
        kind: &str,
        target: Vec<Value>,
        owner: Option<Vec<String>>,
        source: Option<String>,
    ) -> Self {
        Self {
            kind: kind.to_string(),
            path: Some(target),
            owner,
            source,
            group: None,
            members: Vec::new(),
        }
    }
}

pub(super) fn for_command(
    cmd: &Command,
    out: &ParseOutput,
    extra_mounts: &[String],
    spec_completers: &std::collections::BTreeMap<String, SpecComplete>,
) -> Vec<ExplainDependency> {
    let mut edges = vec![];
    for field in declarations(cmd) {
        let clause = cmd.clause.as_deref().filter(|_| field.clause);
        let rows = clause.map_or(1, |name| out.clauses.get(name).map_or(0, Vec::len));
        let owner = (field.owner != cmd.path.words()).then(|| field.owner.to_vec());
        for row in 0..rows {
            let target = path(field.section, &field.key, clause.map(|name| (name, row)));
            let mut edge = |kind: &str, input: Option<&str>| {
                edges.push(ExplainDependency::field(
                    kind,
                    target.clone(),
                    owner.clone(),
                    input.map(str::to_string),
                ));
            };
            selectors(&field.param, out, spec_completers, &mut edge);
            if let Some(param) = field.model {
                for provider in &param.task_types {
                    edge("task", Some(&provider.task));
                }
                if let Some(Completer::Command(provider_path)) = &param.completer {
                    edge("completer", Some(&provider_path.to_string()));
                }
            }
        }
    }
    for group in &cmd.usage.groups {
        edges.push(ExplainDependency {
            kind: "group".to_string(),
            path: None,
            owner: None,
            source: None,
            group: Some(group.name.clone()),
            members: group.members.clone(),
        });
    }
    let mut seen_mounts = std::collections::BTreeSet::new();
    for run in out
        .cmds
        .iter()
        .flat_map(|c| c.mounts.iter().map(|m| m.run.as_str()))
        .chain(extra_mounts.iter().map(String::as_str))
    {
        if seen_mounts.insert(run.to_string()) {
            edges.push(ExplainDependency {
                kind: "mount".to_string(),
                path: None,
                owner: None,
                source: Some(run.to_string()),
                group: None,
                members: Vec::new(),
            });
        }
    }
    edges
}

fn completer_edges(complete: &SpecComplete, edge: &mut impl FnMut(&str, Option<&str>)) {
    if let Some(run) = complete.run.as_deref() {
        edge("complete_run", Some(run));
    }
    if let Some(delegate) = complete.delegate.as_deref() {
        edge("complete_delegate", Some(delegate));
    }
    if let Some(ty) = complete.type_.as_deref() {
        edge("complete_type", Some(ty));
    }
}

// Keep selectors in Usage's vocabulary, including short names and parent flags.
fn selectors(
    parameter: &Parameter,
    out: &ParseOutput,
    spec_completers: &std::collections::BTreeMap<String, SpecComplete>,
    edge: &mut impl FnMut(&str, Option<&str>),
) {
    // SpecArg and SpecFlag expose the same fields without a shared trait.
    macro_rules! common {
        ($p:ident) => {
            for name in $p
                .env
                .iter()
                .chain(&$p.env_fallback)
                .chain(&$p.deprecated_env)
            {
                edge("env", Some(name));
            }
            for (kind, selectors) in [
                ("required_if", &$p.required_if),
                ("required_unless", &$p.required_unless),
                ("required_unless_all", &$p.required_unless_all),
                ("requires", &$p.requires),
                ("conflicts", &$p.conflicts),
            ] {
                for selector in selectors {
                    edge(kind, Some(selector));
                }
            }
            for rule in $p.required_if_eq.iter().chain(&$p.required_if_eq_all) {
                edge("required_if_eq", Some(&rule.selector));
            }
        };
    }
    let arg = match parameter {
        Parameter::Flag(f) => {
            common!(f);
            for selector in &f.overrides {
                edge("overrides", Some(selector));
            }
            if f.exclusive {
                edge("exclusive", None);
            }
            for rule in &f.default_if {
                edge("default_if", Some(&rule.selector));
            }
            for rule in &f.requires_if {
                edge("requires_if", Some(&rule.requires));
            }
            f.arg.as_ref()
        }
        Parameter::Arg(a) => {
            common!(a);
            Some(*a)
        }
        Parameter::Forward => return,
    };
    if let Some(arg) = arg {
        if let Some(expr) = arg.validate.as_deref() {
            edge("validate", Some(expr));
        }
        if let Some(choices) = arg.choices.as_ref()
            && let Some(run) = choices.run()
        {
            if choices.strict {
                edge("choices_run", Some(run));
            } else {
                edge("complete_run", Some(run));
            }
        }
        if let Some(complete) = arg.complete.as_ref() {
            completer_edges(complete, edge);
        } else {
            let key = arg.name.to_lowercase();
            let from_cmd = out.cmds.iter().rev().find_map(|c| c.complete.get(&key));
            let from_spec = (!out.cmd.mounted)
                .then(|| spec_completers.get(&key))
                .flatten();
            if let Some(complete) = from_spec.or(from_cmd) {
                completer_edges(complete, edge);
            }
        }
    }
}
