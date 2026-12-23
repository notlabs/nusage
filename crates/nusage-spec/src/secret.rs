//! A secret reaches a script as a variable, which its Mise task alone is given, and the script reads it from `$env`.
//!
//! A parameter with that variable as its `env=` would copy the value into `$usage`, which Nushell is given on its command line.
//! Every user of the machine can list that, so a header that declares one is refused.
//!
//! ```nu
//! #MISE secrets=["GH_TOKEN"]
//! http get --headers {Authorization: $"Bearer ($env.GH_TOKEN)"} $url
//! ```
//!
//! A script that runs outside Mise says so itself, with `#NUSAGE nusage-require "env:GH_TOKEN" secret=#true`.
//!
//! A task in `mise.toml` has its secrets there, where the header can't show them.
//! A host that asks Mise for them reads the answer with [`TaskSecrets`], and finds the parameters they reach with [`Assembled::env_parameters`].

use std::collections::{BTreeMap, BTreeSet};

use usage::{SpecArg, SpecCommand, SpecFlag};

use crate::header::{Header, HeaderNode, mise_directives};
use crate::require::{CommandRequirements, effective_requirements};
use crate::{Assembled, CommandPath, Diagnostic};

/// The variables a script's Mise task puts a secret in: the keys in `secrets`, and each `env` value that is one.
pub(crate) fn granted(source: &str) -> BTreeSet<String> {
    let Some((task, _)) = mise_directives(source) else {
        return BTreeSet::new();
    };
    let listed = task
        .get("secrets")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str().map(str::to_string));
    let composed = task
        .get("env")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(_, value)| is_secret(value))
        .map(|(name, _)| name.clone());
    listed.chain(composed).collect()
}

/// Whether Mise keeps an `env` value out of the task's output: one composed from a secret, encrypted with age or marked `redact`.
fn is_secret(value: &toml::Value) -> bool {
    let composed = |value: &toml::Value| {
        value
            .as_str()
            .is_some_and(|text| secret_references(text).next().is_some())
    };
    let age = value.get("age");
    let redact = value
        .get("redact")
        .or_else(|| age?.get("redact"))
        .and_then(toml::Value::as_bool);
    composed(value) || value.get("value").is_some_and(composed) || redact.unwrap_or(age.is_some())
}

/// The keys that an `env` value refers to, each as `{{ secrets.KEY }}`.
fn secret_references(text: &str) -> impl Iterator<Item = &str> {
    text.split("{{").skip(1).filter_map(|reference| {
        reference
            .trim_start()
            .strip_prefix("secrets.")?
            .split(|c: char| c == '}' || c.is_whitespace())
            .next()
    })
}

/// The variables that hold secrets in a Mise task, as `mise tasks info --json` and `mise tasks ls --json` have them.
///
/// Mise's `secrets` has the keys that the task lists, and also each key that one of its `env` values refers to.
/// The task gets the variable composed from such a key.
/// It gets the key itself only if it lists that too, and the JSON doesn't say whether it does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskSecrets {
    /// The variables that the task gets.
    pub supplied: BTreeSet<String>,
    /// The keys that the task may get, as an `env` value refers to them.
    pub unclear: BTreeSet<String>,
}

impl TaskSecrets {
    /// Read the task's `secrets` and its `env`, which has a `NAME=value` for each variable, before Mise expands the value.
    pub fn new(secrets: &[String], env: &[String]) -> Self {
        // The last value of a variable is the one the task gets.
        let values: BTreeMap<&str, &str> = env
            .iter()
            .filter_map(|variable| variable.split_once('='))
            .collect();
        let mut supplied: BTreeSet<String> = secrets.iter().cloned().collect();
        let mut unclear = BTreeSet::new();
        let mut composed = BTreeSet::new();
        for (name, value) in values {
            for key in secret_references(value) {
                unclear.extend(supplied.take(key));
                composed.insert(name.to_string());
            }
        }
        unclear.retain(|key| !composed.contains(key));
        supplied.extend(composed);
        Self { supplied, unclear }
    }

    /// Whether the variable has a secret in it, or may have one.
    pub fn may_hold(&self, variable: &str) -> bool {
        self.supplied.contains(variable) || self.unclear.contains(variable)
    }

    pub fn is_empty(&self) -> bool {
        self.supplied.is_empty() && self.unclear.is_empty()
    }
}

/// A flag or argument that takes its value from a variable when the call leaves it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvParameter {
    /// The command that declares it.
    pub command: CommandPath,
    /// How usage writes it, such as `--key <key>`.
    pub usage: String,
    /// The variables it reads.
    pub variables: Vec<String>,
    /// Whether the commands below take it too.
    global: bool,
}

impl EnvParameter {
    /// Whether a run of the script at `path` can give the parameter a value.
    pub fn reaches(&self, path: &CommandPath) -> bool {
        self.command.words().starts_with(path.words())
            || (self.global && path.words().starts_with(self.command.words()))
    }
}

/// The parameters of `cmd`, and of the commands below it, that read a variable.
fn env_parameters(cmd: &SpecCommand, path: &CommandPath, found: &mut Vec<EnvParameter>) {
    let of_arg = |arg: &SpecArg| -> Vec<String> {
        let names = arg.env.iter().chain(&arg.env_fallback);
        names.chain(&arg.deprecated_env).cloned().collect()
    };
    let of_flag = |flag: &SpecFlag| -> Vec<String> {
        let names = flag.env.iter().chain(&flag.env_fallback);
        names
            .chain(&flag.deprecated_env)
            .cloned()
            .chain(flag.arg.as_ref().map(of_arg).unwrap_or_default())
            .collect()
    };
    let clause = cmd.clause.as_ref();
    let args = cmd
        .args
        .iter()
        .chain(clause.into_iter().flat_map(|c| &c.args))
        .map(|arg| (&arg.usage, of_arg(arg), false));
    let flags = cmd
        .flags
        .iter()
        .chain(clause.into_iter().flat_map(|c| &c.flags))
        .map(|flag| (&flag.usage, of_flag(flag), flag.global));
    found.extend(
        args.chain(flags)
            .filter(|(_, variables, _)| !variables.is_empty())
            .map(|(usage, variables, global)| EnvParameter {
                command: path.clone(),
                usage: usage.clone(),
                variables,
                global,
            }),
    );
    for (name, child) in &cmd.subcommands {
        env_parameters(child, &path.child(name), found);
    }
}

impl Assembled {
    /// The parameters of every command that read a variable.
    pub fn env_parameters(&self) -> Vec<EnvParameter> {
        let mut found = Vec::new();
        env_parameters(&self.spec.cmd, &CommandPath::root(), &mut found);
        found
    }

    /// Why `parameter` can't take its value from `variable`, in which Mise gives a secret to `tasks`.
    pub fn refuse_granted(
        &self,
        parameter: &EnvParameter,
        variable: &str,
        tasks: &[&str],
    ) -> Diagnostic {
        refusal(parameter, variable, tasks, &self.headers)
    }
}

/// Refuse a parameter of `cmd`, or of a command below it, that takes its value from a variable with a secret in it.
/// That is one in `granted`, or one that a requirement in effect there marks `secret`.
pub(crate) fn refuse_parameters(
    cmd: &SpecCommand,
    path: &CommandPath,
    granted: &BTreeSet<String>,
    requirements: &CommandRequirements,
    headers: &BTreeMap<CommandPath, Header>,
) -> Result<(), Diagnostic> {
    let mut parameters = Vec::new();
    env_parameters(cmd, path, &mut parameters);
    for parameter in &parameters {
        let required = effective_requirements(requirements, &parameter.command);
        let is_secret = |name: &str| {
            granted.contains(name)
                || required
                    .iter()
                    .any(|required| required.secret && required.variable() == Some(name))
        };
        if let Some(variable) = parameter.variables.iter().find(|name| is_secret(name)) {
            return Err(refusal(parameter, variable, &[], headers));
        }
    }
    Ok(())
}

fn refusal(
    parameter: &EnvParameter,
    variable: &str,
    tasks: &[&str],
    headers: &BTreeMap<CommandPath, Header>,
) -> Diagnostic {
    let EnvParameter {
        command: path,
        usage,
        ..
    } = parameter;
    let header = (0..=path.words().len())
        .rev()
        .find_map(|depth| headers.get(&CommandPath(path.words()[..depth].to_vec())));
    let command = if path.is_root() {
        String::new()
    } else {
        format!("`{path}`: ")
    };
    let from = if tasks.is_empty() {
        String::new()
    } else {
        format!(", which Mise grants to `{}`", tasks.join("`, `"))
    };
    let diagnostic = Diagnostic::new(
        header.map_or_else(Default::default, |header| header.path.clone()),
        format!(
            "{command}`{usage}` takes the secret in `{variable}`{from}, and other users of the machine can list the values of parameters while a script runs. Remove its `env` and read `$env.{variable}`"
        ),
    );
    match header.and_then(|header| line_naming(&header.nodes, variable)) {
        Some(line) => diagnostic.at_line(line),
        None => diagnostic,
    }
}

fn line_naming(nodes: &[HeaderNode], variable: &str) -> Option<usize> {
    let quoted = format!("\"{variable}\"");
    nodes.iter().find_map(|node| match node.name.as_str() {
        "arg" | "flag" => node.text.contains(&quoted).then_some(node.line),
        "clause" => line_naming(&node.members, variable),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Texts, read_header_in};
    use std::path::PathBuf;

    fn read(header: &str) -> Result<(), Diagnostic> {
        let script = PathBuf::from("deploy.nu");
        let source = format!("#!/usr/bin/env nus\n{header}\n$env.KEY\n");
        read_header_in(&script, &Texts::from([(script.clone(), source)])).map(|_| ())
    }

    #[test]
    fn a_parameter_does_not_take_a_secret() {
        let flag = "#USAGE flag \"--key <k>\" env=\"KEY\"";
        for (secret, line) in [
            ("#MISE secrets=[\"OTHER\", \"KEY\"]", 3),
            (
                "#MISE env={KEY=\"postgres://app:{{ secrets.PASSWORD }}@db\"}",
                3,
            ),
            (
                "#MISE env={KEY={value=\"{{ secrets.PASSWORD }}@db\", tools=true}}",
                3,
            ),
            ("#MISE env={KEY={age=\"YWdl\"}}", 3),
            ("#MISE env={KEY={required=\"Set KEY\", redact=true}}", 3),
            ("#MISE env.KEY.age={value=\"YWdl\", redact=true}", 3),
            ("#NUSAGE nusage-require \"env:KEY\" secret=#true", 3),
            ("#NUSAGE nusage-require \"db\" env=\"KEY\" secret=#true", 3),
        ] {
            let why = read(&format!("{secret}\n{flag}")).unwrap_err();
            assert_eq!(why.line, Some(line), "{secret}: {why}");
            let why = why.to_string();
            assert!(why.contains("--key") && why.contains("$env.KEY"), "{why}");
            // The parameter is what is wrong: without it, or its variable, the secret is fine.
            read(secret).unwrap();
            read(&format!("{secret}\n#USAGE flag \"--key <k>\"")).unwrap();
        }
        read(flag).unwrap();
        for plain in [
            "#MISE env={KEY=\"plain\"}",
            "#MISE env={KEY={required=\"Set KEY\"}}",
            "#MISE env={KEY={age=\"YWdl\", redact=false}}",
            "#NUSAGE nusage-require \"env:KEY\"",
            "#NUSAGE nusage-require \"credential:db\" env=\"KEY\"",
        ] {
            read(&format!("{plain}\n{flag}")).unwrap();
        }
    }

    #[test]
    fn a_task_gets_what_it_lists_and_what_it_composes() {
        let read = |secrets: &[&str], env: &[&str]| {
            let owned = |items: &[&str]| -> Vec<String> {
                items.iter().map(|item| item.to_string()).collect()
            };
            let read = TaskSecrets::new(&owned(secrets), &owned(env));
            let names = |set: BTreeSet<String>| set.into_iter().collect::<Vec<_>>().join(" ");
            (names(read.supplied), names(read.unclear))
        };
        for (secrets, env, supplied, unclear) in [
            (&["A", "B"][..], &["PLAIN=x", "Q (required)"][..], "A B", ""),
            (&["A", "P"], &["DB=app:{{ secrets.P }}@db"], "A DB", "P"),
            (
                &["P", "Q"],
                &["DB={{secrets.P}}:{{ secrets.Q }}"],
                "DB",
                "P Q",
            ),
            (&["P"], &["P={{ secrets.P }}"], "P", ""),
            // Mise drops a value that a later one replaces.
            (&["A"], &["DB={{ secrets.A }}", "DB=plain"], "A", ""),
        ] {
            assert_eq!(
                read(secrets, env),
                (supplied.to_string(), unclear.to_string()),
                "{secrets:?} {env:?}"
            );
        }
    }

    #[test]
    fn it_is_refused_wherever_the_parameter_is() {
        let secret = "#MISE secrets=[\"KEY\"]";
        for (parameters, line) in [
            ("#USAGE arg \"<key>\" env=\"KEY\"", 3),
            (
                "#USAGE flag \"--key <k>\" env=\"NEW\" deprecated_env=\"KEY\"",
                3,
            ),
            (
                "#USAGE clause \"each\" {\n#USAGE     arg \"<n>\"\n#USAGE     flag \"--key <k>\" env=\"KEY\"\n#USAGE }",
                5,
            ),
            (
                "#USAGE cmd \"up\" {\n#USAGE     flag \"--key <k>\" env=\"KEY\"\n#USAGE }",
                4,
            ),
        ] {
            let why = read(&format!("{secret}\n{parameters}")).unwrap_err();
            assert_eq!(why.line, Some(line), "{parameters}: {why}");
        }
    }

    #[test]
    fn a_group_holds_its_commands_to_the_secrets_it_requires() {
        let dir = std::env::temp_dir().join(format!("nusage-spec-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("mod.nu"),
            "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#NUSAGE nusage-require \"env:KEY\" secret=#true\n",
        )
        .unwrap();
        let up = dir.join("up.nu");
        std::fs::write(
            &up,
            "#!/usr/bin/env nus\n#USAGE flag \"--key <k>\" env=\"KEY\"\n$usage.flags.key\n",
        )
        .unwrap();
        let why = crate::assemble(&dir).unwrap_err();
        assert_eq!((why.path, why.line), (up, Some(2)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
