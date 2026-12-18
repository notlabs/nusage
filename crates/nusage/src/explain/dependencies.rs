//! Observed dependencies and declared selectors, without evaluating conditions.
//! Usage remains responsible for deciding whether a constraint applies.
use super::fields::{Parameter, declarations};
use super::occurrences::path;
use nusage_model::Command;
use serde_json::{Value, json};
use usage::parse::ParseOutput;

pub(super) fn for_command(cmd: &Command, out: &ParseOutput) -> Vec<Value> {
    let mut edges = vec![];
    for field in declarations(cmd) {
        let clause = cmd.clause.as_deref().filter(|_| field.clause);
        let rows = clause.map_or(1, |name| out.clauses.get(name).map_or(0, Vec::len));
        for row in 0..rows {
            let target = path(field.section, &field.key, clause.map(|name| (name, row)));
            let mut edge = |kind: &str, input: &str| {
                let mut edge = json!({"path":target,"kind":kind,"source":input});
                if field.owner != cmd.path.words() {
                    edge["owner"] = json!(field.owner);
                }
                edges.push(edge);
            };
            selectors(&field.param, &mut edge);
            if let Some(param) = field.model {
                for provider in &param.task_types {
                    edge("task", &provider.task);
                }
            }
        }
    }
    for group in &cmd.usage.groups {
        edges.push(json!({"kind":"group","group":group.name,"members":group.members}));
    }
    edges
}

// Keep selectors in Usage's vocabulary, including short names and parent flags.
fn selectors(parameter: &Parameter, edge: &mut impl FnMut(&str, &str)) {
    // SpecArg and SpecFlag expose the same fields without a shared trait.
    macro_rules! common {
        ($p:ident) => {
            for name in $p
                .env
                .iter()
                .chain(&$p.env_fallback)
                .chain(&$p.deprecated_env)
            {
                edge("env", name);
            }
            for (kind, selectors) in [
                ("required_if", &$p.required_if),
                ("required_unless", &$p.required_unless),
                ("required_unless_all", &$p.required_unless_all),
                ("requires", &$p.requires),
                ("conflicts", &$p.conflicts),
            ] {
                for selector in selectors {
                    edge(kind, selector);
                }
            }
            for rule in $p.required_if_eq.iter().chain(&$p.required_if_eq_all) {
                edge("required_if_eq", &rule.selector);
            }
        };
    }
    let arg = match parameter {
        Parameter::Flag(f) => {
            common!(f);
            for rule in &f.default_if {
                edge("default_if", &rule.selector);
            }
            for rule in &f.requires_if {
                edge("requires_if", &rule.requires);
            }
            f.arg.as_ref()
        }
        Parameter::Arg(a) => {
            common!(a);
            Some(*a)
        }
        Parameter::Forward => return,
    };
    if let Some(choices) = arg.and_then(|a| a.choices.as_ref())
        && choices.strict
        && let Some(run) = choices.run()
    {
        edge("choices_run", run);
    }
}
