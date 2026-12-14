//! Extract JJ's command before user aliases are added.
//! JJ itself evaluates the registered completers at Tab time, with the original words and repository.
use clap_complete::{ArgValueCandidates, ArgValueCompleter};
use clap_spec::SpecComplete;

// Clap's Fish protocol prints one value and an optional tab-separated description.
// Usage expects a colon separator and escaped literal colons. No Fish shell runs.
const COMPLETE: &str = "COMPLETE=fish jj -- {{ words | shell_join }} | sed 's/:/\\\\:/g; s/\t/:/'";

fn main() -> std::process::ExitCode {
    clap_spec::main_with(jj_cli::commands::default_app(), |arg| {
        (arg.get::<ArgValueCandidates>().is_some() || arg.get::<ArgValueCompleter>().is_some())
            .then(|| {
                SpecComplete::new(arg.get_id().as_str())
                    .run(COMPLETE)
                    .descriptions(true)
            })
    })
}
