//! Extract JJ's command with the aliases JJ defines, before those of the user are added.
//! JJ itself evaluates the registered completers at Tab time, with the original words and repository.
use clap_complete::{ArgValueCandidates, ArgValueCompleter};
use clap_spec::SpecComplete;

// Clap's Fish protocol prints one value and an optional tab-separated description.
// Usage expects a colon separator and escaped literal colons. No Fish shell runs.
const COMPLETE: &str = "COMPLETE=fish jj -- {{ words | shell_join }} | sed 's/:/\\\\:/g; s/\t/:/'";

fn main() -> std::process::ExitCode {
    let mut app = jj_cli::commands::default_app();
    // `jj st` is not in the Clap command: JJ's default config says `aliases.st = ["status"]`.
    for (alias, command) in default_aliases() {
        if app.find_subcommand(&alias).is_none() && app.find_subcommand(&command).is_some() {
            app = app.mut_subcommand(command, |command| command.visible_alias(alias));
        }
    }
    clap_spec::main_with(app, |arg| {
        (arg.get::<ArgValueCandidates>().is_some() || arg.get::<ArgValueCompleter>().is_some())
            .then(|| {
                SpecComplete::new(arg.get_id().as_str())
                    .run(COMPLETE)
                    .descriptions(true)
            })
    })
}

/// Each alias in JJ's built-in config that stands for one word, with that word.
/// Only the built-in layers are read, since a spec is shared and a user's aliases are not.
/// An alias with arguments is more than another name for a command, so it stays JJ's to expand.
fn default_aliases() -> Vec<(String, String)> {
    jj_cli::config::default_config_layers()
        .iter()
        .filter_map(|layer| layer.look_up_table("aliases").ok()?)
        .flat_map(|aliases| aliases.iter())
        .filter_map(|(alias, words)| {
            let words = words.as_array()?;
            let command = words.get(0).filter(|_| words.len() == 1)?.as_str()?;
            Some((alias.to_string(), command.to_string()))
        })
        .collect()
}
