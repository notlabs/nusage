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

use std::collections::{BTreeMap, BTreeSet};

use usage::{SpecArg, SpecCommand, SpecFlag};

use crate::header::{Header, HeaderNode, mise_directives};
use crate::require::{CommandRequirements, effective_requirements};
use crate::{CommandPath, Diagnostic};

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
        value.as_str().is_some_and(|text| {
            text.split("{{")
                .skip(1)
                .any(|reference| reference.trim_start().starts_with("secrets."))
        })
    };
    let age = value.get("age");
    let redact = value
        .get("redact")
        .or_else(|| age?.get("redact"))
        .and_then(toml::Value::as_bool);
    composed(value) || value.get("value").is_some_and(composed) || redact.unwrap_or(age.is_some())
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
    let mut secrets = granted.clone();
    secrets.extend(
        effective_requirements(requirements, path)
            .iter()
            .filter(|required| required.secret)
            .filter_map(|required| required.variable().map(str::to_string)),
    );
    let of_arg = |arg: &SpecArg| {
        let mut names = arg
            .env
            .iter()
            .chain(&arg.env_fallback)
            .chain(&arg.deprecated_env);
        names.find(|name| secrets.contains(*name)).cloned()
    };
    let of_flag = |flag: &SpecFlag| {
        let mut names = flag
            .env
            .iter()
            .chain(&flag.env_fallback)
            .chain(&flag.deprecated_env);
        names
            .find(|name| secrets.contains(*name))
            .cloned()
            .or_else(|| flag.arg.as_ref().and_then(of_arg))
    };
    let clause = cmd.clause.as_ref();
    let args = cmd
        .args
        .iter()
        .chain(clause.into_iter().flat_map(|c| &c.args));
    let flags = cmd
        .flags
        .iter()
        .chain(clause.into_iter().flat_map(|c| &c.flags));
    let found = args
        .filter_map(|arg| Some((arg.usage.as_str(), of_arg(arg)?)))
        .chain(flags.filter_map(|flag| Some((flag.usage.as_str(), of_flag(flag)?))))
        .next();
    if let Some((usage, variable)) = found {
        return Err(refusal(usage, &variable, path, headers));
    }
    for (name, child) in &cmd.subcommands {
        refuse_parameters(child, &path.child(name), granted, requirements, headers)?;
    }
    Ok(())
}

fn refusal(
    usage: &str,
    variable: &str,
    path: &CommandPath,
    headers: &BTreeMap<CommandPath, Header>,
) -> Diagnostic {
    let header = (0..=path.words().len())
        .rev()
        .find_map(|depth| headers.get(&CommandPath(path.words()[..depth].to_vec())));
    let command = if path.is_root() {
        String::new()
    } else {
        format!("`{path}`: ")
    };
    let diagnostic = Diagnostic::new(
        header.map_or_else(Default::default, |header| header.path.clone()),
        format!(
            "{command}`{usage}` takes the secret in `{variable}`, and other users of the machine can list the values of parameters while a script runs. Remove its `env` and read `$env.{variable}`"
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
