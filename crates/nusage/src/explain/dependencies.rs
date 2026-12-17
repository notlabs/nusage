//! Observed dependencies and declared selectors, without evaluating conditions.
//! Usage remains responsible for deciding whether a constraint applies.
use super::occurrences::path;
use nusage_model::{Command, ParamUsage};
use serde_json::{Value, json};
use usage::parse::ParseOutput;

pub(super) fn for_command(cmd: &Command, out: &ParseOutput) -> Vec<Value> {
    let mut edges = vec![];
    for (section, params) in [("args", &cmd.positionals), ("flags", &cmd.flags)] {
        for p in params {
            let Some(declaration) = &p.usage else {
                continue;
            };
            let rows = if p.clause {
                cmd.clause
                    .as_ref()
                    .and_then(|c| out.clauses.get(c))
                    .map_or(0, Vec::len)
            } else {
                1
            };
            for row in 0..rows {
                let target = path(
                    section,
                    &p.usage_name,
                    cmd.clause
                        .as_deref()
                        .filter(|_| p.clause)
                        .map(|name| (name, row)),
                );
                let mut edge = |kind: &str, input: &str| {
                    edges.push(json!({"path":target,"kind":kind,"source":input}))
                };
                // Keep selectors in Usage's vocabulary, including short names
                // and parent flags. An edge is not a validation verdict.
                let (env, fallback, required, equals, all, requires, conflicts) = match declaration
                {
                    ParamUsage::Flag(f) => {
                        for rule in &f.default_if {
                            edge("default_if", &rule.selector);
                        }
                        for rule in &f.requires_if {
                            edge("requires_if", &rule.requires);
                        }
                        for selector in f.required_unless.iter().chain(&f.required_unless_all) {
                            edge("required_unless", selector);
                        }
                        (
                            &f.env,
                            &f.env_fallback,
                            &f.required_if,
                            &f.required_if_eq,
                            &f.required_if_eq_all,
                            &f.requires,
                            &f.conflicts,
                        )
                    }
                    ParamUsage::Arg(a) => (
                        &a.env,
                        &a.env_fallback,
                        &a.required_if,
                        &a.required_if_eq,
                        &a.required_if_eq_all,
                        &a.requires,
                        &a.conflicts,
                    ),
                };
                for name in env.iter().chain(fallback) {
                    edge("env", name);
                }
                for selector in required {
                    edge("required_if", selector);
                }
                for rule in equals.iter().chain(all) {
                    edge("required_if_eq", &rule.selector);
                }
                for selector in requires {
                    edge("requires", selector);
                }
                for selector in conflicts {
                    edge("conflicts", selector);
                }
                for provider in &p.task_types {
                    edge("task", &provider.task);
                }
                if let Some(choices) = p.argument().and_then(|a| a.choices.as_ref())
                    && choices.strict
                    && let Some(run) = choices.run()
                {
                    edge("choices_run", run);
                }
            }
        }
    }
    for group in &cmd.usage.groups {
        edges.push(json!({"kind":"group","group":group.name,"members":group.members}));
    }
    edges
}
