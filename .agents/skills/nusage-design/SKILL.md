---
name: nusage-design
description: Use when changing or reviewing how nusage binds arguments, finds handlers, generates commands, checks choices, plans, reports errors, or runs and observes scripts across Usage, Nushell and Mise.
---

# nusage design

An editor opens the command `pack --zip`, shows the default format `tar` and saves both fields.
The saved command is rejected, although the user changed nothing.
Usage knew that `tar` was only a default. The record the editor saved didn't say so.

Most nusage design bugs look like this one.
Usage parses a command, Nu runs it, Mise schedules it, and nusage explains, plans, replays and edits it.
Each of them knows something the others can't recover later, and the bug comes from asking the wrong one.

Each note below covers one such mistake.
It starts with what the mistake costs and a rule that avoids it, then works through a case from the tests.
Read the note for the part you are changing.

| When you change | Read | What goes wrong without it |
| --- | --- | --- |
| How arguments become `$usage`, or how calls are saved | [[Binding]] | Saving an unchanged command makes it invalid |
| How a subcommand finds its code | [[Dispatch]] | A command parses, exits 0 and does nothing |
| What the CLI, generated commands and editors share | [[Representations]] | An editor rejects a flag the program accepts |
| Choices, completions and lookups | [[Providers]] | A valid value is refused, or an invalid one is accepted |
| The planner, or what a plan replays | [[partial evaluation]] | The replay succeeds where the script fails |
| Errors, requirements and exit codes | [[expected failures]] | A broken program looks like bad user input |
| Mise tasks and their results | [[Mise]] | A failed task is reported as malformed YAML |
| `nus observe` and cancellation | [[Execution]] | A stuck reader keeps a cancelled job running |
| Tests for any of these | [[metamorphic testing]] | A test passes while the plan names the wrong file |

[Binding]: references/binding.md "How can two calls agree on every value and disagree on validity?"
[Dispatch]: references/dispatch.md "What stays the same when a handler moves?"
[Representations]: references/representations.md "What belongs in the shared representation?"
[Providers]: references/providers.md "When does an answer require running code?"
[partial evaluation]: <references/partial evaluation.md> "When can a known result replace its computation?"
[expected failures]: <references/expected failures.md> "Did the checker fail or did the check fail?"
[Mise]: references/mise.md "Who owns the run?"
[Execution]: references/execution.md "What changes just because someone is watching?"
[metamorphic testing]: <references/metamorphic testing.md> "What should change between two runs?"
