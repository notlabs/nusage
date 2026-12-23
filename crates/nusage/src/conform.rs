//! Whether a generated module carries what its spec shows, as usage reads the spec: the oracle is usage's own view of a command, not the model that wrote the module, so this holds the generator to usage rather than to itself.
//! Every command usage shows is a definition with the spec's positionals, flags and completers, named as the generator names them, with its description once.

use std::collections::BTreeMap;
use std::path::Path;

use nusage_model::identifier;
use nusage_nu::{Decl, SyntaxError, can_alias, signatures};
use nusage_spec::{Assembled, CommandPath, Source};
use usage::{Spec, SpecArg, SpecCommand, SpecFlag};

use crate::common::restates;

/// The findings for `module`, the text of the module written for `assembled` as `<name>.nu` in `dir`: empty when it conforms.
pub fn conform(
    assembled: &Assembled,
    name: &str,
    module: &str,
    dir: Option<&Path>,
) -> Result<Vec<String>, SyntaxError> {
    let decls: BTreeMap<String, Decl> = signatures(name, module, dir)?
        .into_iter()
        .map(|decl| (decl.name.clone(), decl))
        .collect();
    let mut findings = Vec::new();
    let providers: Vec<Vec<String>> = assembled
        .providers
        .iter()
        .map(|provider| provider.provider.words().to_vec())
        .collect();
    let checker = Checker {
        spec: &assembled.spec,
        assembled,
        binary: matches!(assembled.source, Source::Binary),
        providers,
        decls: &decls,
    };
    checker.command(&assembled.spec.cmd, &[], &[], &[Vec::new()], &mut findings);
    Ok(findings)
}

struct Checker<'a> {
    spec: &'a Spec,
    /// For the `nusage-args` usage does not read.
    assembled: &'a Assembled,
    binary: bool,
    /// The scripts other scripts name as completion providers: completion calls them with the word to complete and nothing else, so they take no flags.
    providers: Vec<Vec<String>>,
    decls: &'a BTreeMap<String, Decl>,
}

/// What a positional or a flag's value should look like in the definition.
struct Expected {
    name: String,
    completer: bool,
}

impl Checker<'_> {
    fn command(
        &self,
        cmd: &SpecCommand,
        ancestors: &[&SpecCommand],
        words: &[String],
        spellings: &[Vec<String>],
        findings: &mut Vec<String>,
    ) {
        let chain: Vec<&SpecCommand> = ancestors.iter().copied().chain([cmd]).collect();
        let name = |words: &[String]| {
            if words.is_empty() {
                "main".to_string()
            } else if self.binary {
                format!("{} {}", self.spec.bin, words.join(" "))
            } else {
                words.join(" ")
            }
        };
        let def = name(words);
        if !self.assembled.is_group(&CommandPath(words.to_vec())) {
            match self.decls.get(&def) {
                Some(decl) => {
                    self.definition(cmd, &chain, words, &def, decl, findings);
                    for alias in spellings.iter().map(|words| name(words)) {
                        match self.decls.get(&alias) {
                            _ if alias == def => {}
                            Some(found) if found.same_signature(decl) => {}
                            Some(_) => findings.push(format!(
                                "`{alias}`: the spec has it as an alias of `{def}`, whose parameters differ"
                            )),
                            None if !can_alias(&alias) => {}
                            None => findings.push(format!("`{alias}`: no alias of `{def}`")),
                        }
                    }
                }
                None => findings.push(format!("`{def}`: no definition")),
            }
        }
        for (name, sub) in &cmd.subcommands {
            if sub.hide {
                continue;
            }
            // Usage says which command a word selects, so an alias that another command
            // answers to is not one of this command's names.
            let aliases = sub
                .aliases
                .iter()
                .chain(&sub.hidden_aliases)
                .filter(|alias| {
                    cmd.find_subcommand(alias)
                        .is_some_and(|found| found.name == *name)
                });
            let choices: Vec<&String> = std::iter::once(name).chain(aliases).collect();
            let spellings: Vec<Vec<String>> = spellings
                .iter()
                .flat_map(|start| {
                    choices
                        .iter()
                        .map(move |word| [start.as_slice(), &[(*word).clone()]].concat())
                })
                .collect();
            let mut words = words.to_vec();
            words.push(name.clone());
            self.command(sub, &chain, &words, &spellings, findings);
        }
    }

    fn definition(
        &self,
        cmd: &SpecCommand,
        chain: &[&SpecCommand],
        words: &[String],
        def: &str,
        decl: &Decl,
        findings: &mut Vec<String>,
    ) {
        let provider = self.providers.iter().any(|path| path == words);
        let mut note = |what: String| findings.push(format!("`{def}`: {what}"));

        // Flags: what usage accepts here, less the hidden, the builtin and the output
        // selectors, which the wrapper passes itself: a `select`, and the flags an output's
        // `nusage-args` name.
        let outputs = usage::effective_outputs_ref(self.spec, chain.iter().copied());
        let path = CommandPath(words.to_vec());
        let named: Vec<String> = outputs
            .iter()
            .filter_map(|output| self.assembled.output_args(&path, &output.name))
            .flatten()
            .filter_map(|word| nusage_spec::flag_word(word))
            .map(str::to_string)
            .collect();
        let selectors: Vec<String> = outputs
            .iter()
            .filter_map(|output| output.select.clone())
            .chain(usage::effective_select_ref(self.spec, chain))
            .map(|select| select.trim_start_matches('-').to_string())
            .collect();
        let selects = |flag: &SpecFlag| {
            let matches_name = |name: &str| {
                flag.name == name
                    || flag
                        .long
                        .iter()
                        .chain(&flag.hidden_aliases)
                        .any(|long| long == name)
                    || (name.chars().count() == 1
                        && flag
                            .short
                            .iter()
                            .chain(&flag.hidden_short_aliases)
                            .any(|&short| short == name.chars().next().unwrap()))
            };
            selectors.iter().any(|name| matches_name(name))
                || named.iter().any(|name| matches_name(name))
        };
        // A root that selects a command hands the binary what it does not define. Its own
        // flags are among that: only a global one means the same after a command.
        let forwards = self.binary
            && words.is_empty()
            && decl.forwards
            && (cmd.external_subcommand || cmd.subcommands.values().any(|sub| !sub.hide));
        if decl.forwards && !forwards {
            note("takes words the spec does not declare".to_string());
        }
        let mut expected_flags: Vec<(String, Option<char>, bool, bool)> = Vec::new();
        let mut taken_vars: std::collections::HashSet<String> = std::collections::HashSet::new();
        let available = if provider {
            Vec::new()
        } else {
            usage::available_flags(chain)
        };
        for flag in &available {
            if flag.hide
                || flag.builtin
                || (forwards && !flag.global)
                || (self.binary && selects(flag))
                || cmd
                    .clause
                    .as_ref()
                    .is_some_and(|c| c.flags.iter().any(|f| f.name == flag.name))
            {
                continue;
            }
            taken_vars.insert(nusage_model::flag_variable(
                flag.long.first().map(String::as_str),
                &flag.name,
            ));
            let long = crate::common::nu_flag_name(flag);
            let completer = flag
                .arg
                .as_ref()
                .is_some_and(|arg| self.completes(cmd, arg));
            expected_flags.push((
                long,
                flag.short.first().copied(),
                flag.arg.is_some()
                    || flag.count
                    || (!self.binary && nusage_model::Param::flag_needs_tristate_bool_value(flag)),
                completer,
            ));
            if let Some(negate) = &flag.negate {
                expected_flags.push((
                    negate.trim_start_matches('-').to_string(),
                    None,
                    false,
                    false,
                ));
            }
        }

        // A clause contributes one ordered list of rows, including its scoped flags.
        let mut required = Vec::new();
        let mut optional = Vec::new();
        let mut rest: Option<Expected> = None;
        if let Some(clause) = &cmd.clause {
            optional.push(Expected {
                name: identifier(&clause.name).var,
                completer: false,
            });
        }
        let has_exclusive = !self.binary
            && available.iter().any(|flag| {
                !flag.hide
                    && !flag.builtin
                    && flag.exclusive
                    && !cmd
                        .clause
                        .as_ref()
                        .is_some_and(|c| c.flags.iter().any(|f| f.name == flag.name))
            });
        for arg in &cmd.args {
            let expected = Expected {
                name: nusage_model::disambiguate_var(&identifier(&arg.name).var, &mut taken_vars),
                completer: self.completes(cmd, arg),
            };
            if arg.var {
                // A definition has one rest parameter; a later variadic rides on it.
                if rest.is_none() {
                    rest = Some(expected);
                }
            } else if arg.required
                && (self.binary
                    || (!has_exclusive
                        && arg.env_names().next().is_none()
                        && arg.required_unless.is_empty()
                        && arg.required_unless_all.is_empty()))
            {
                required.push(expected);
            } else {
                optional.push(expected);
            }
        }
        // A mount has no fixed signature to copy. Its arguments must be
        // accepted and completed even when no project was present at build time.
        if self.binary && !cmd.mounts.is_empty() && cmd.args.is_empty() && cmd.clause.is_none() {
            rest = Some(Expected {
                name: nusage_model::disambiguate_var("args", &mut taken_vars),
                completer: true,
            });
        }
        for (kind, expected, found) in [
            ("required", &required, &decl.required),
            ("optional", &optional, &decl.optional),
        ] {
            let names = |list: &[Expected]| list.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
            let found_names: Vec<String> = found.iter().map(|arg| arg.name.clone()).collect();
            if names(expected) != found_names {
                note(format!(
                    "{kind} positionals are {found_names:?}, the spec has {:?}",
                    names(expected)
                ));
                continue;
            }
            for (expected, found) in expected.iter().zip(found) {
                if expected.completer != found.completer {
                    note(format!(
                        "positional `{}`: completer: the module {}, the spec {}",
                        expected.name,
                        has(found.completer),
                        has(expected.completer)
                    ));
                }
            }
        }
        match (&rest, &decl.rest) {
            (None, None) => {}
            (None, Some(_)) if forwards => {}
            (Some(expected), Some(found)) => {
                if expected.name != found.name {
                    note(format!(
                        "the rest parameter is `{}`, the spec has `{}`",
                        found.name, expected.name
                    ));
                } else if expected.completer != found.completer {
                    note(format!(
                        "rest parameter `{}`: completer: the module {}, the spec {}",
                        expected.name,
                        has(found.completer),
                        has(expected.completer)
                    ));
                }
            }
            (Some(expected), None) => note(format!("no rest parameter for `{}`", expected.name)),
            (None, Some(found)) => note(format!(
                "rest parameter `{}` is not in the spec",
                found.name
            )),
        }
        for (long, short, takes_value, completer) in &expected_flags {
            let Some(found) = decl.flags.iter().find(|flag| &flag.long == long) else {
                note(format!("no flag `--{long}`"));
                continue;
            };
            if found.short != *short {
                note(format!(
                    "`--{long}` has short {:?}, the spec has {:?}",
                    found.short, short
                ));
            }
            if found.takes_value != *takes_value {
                note(format!(
                    "`--{long}` {} a value, the spec {}",
                    takes(found.takes_value),
                    takes(*takes_value)
                ));
            }
            if found.completer != *completer {
                note(format!(
                    "`--{long}`: completer: the module {}, the spec {}",
                    has(found.completer),
                    has(*completer)
                ));
            }
        }
        for found in &decl.flags {
            if !expected_flags.iter().any(|(long, ..)| long == &found.long) {
                note(format!("flag `--{}` is not in the spec", found.long));
            }
        }

        // The description: the spec's, once.
        if let Some(about) = &cmd.help {
            let about = about.trim();
            if decl.description != about {
                note(format!(
                    "the description is {:?}, the spec's is {about:?}",
                    decl.description
                ));
            }
        }
        let extra = decl
            .extra_description
            .split("\n\n")
            .next()
            .unwrap_or_default();
        if !decl.description.is_empty() && restates(extra, &decl.description) {
            note("the description is repeated".to_string());
        }
    }

    /// Whether the definition completes the value: for a binary, whatever usage completes and declared choices; for a script, its choices, since a `complete` node's bare type completes nothing there.
    fn completes(&self, cmd: &SpecCommand, arg: &SpecArg) -> bool {
        let choices = arg
            .choices
            .as_ref()
            .is_some_and(|choices| choices.run.is_some() || !choices.choices.is_empty());
        choices || (self.binary && self.spec.completer(cmd, arg).is_some())
    }
}

fn has(completer: bool) -> &'static str {
    if completer { "has one" } else { "has none" }
}

fn takes(value: bool) -> &'static str {
    if value { "takes" } else { "takes no" }
}
