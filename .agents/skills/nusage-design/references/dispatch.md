# What stays the same when a handler moves?

Add a subcommand to a Usage declaration and it can appear in help, parse correctly and exit successfully without doing any work.
If the script branches on the command name, someone has to remember to add the matching branch.
Can we catch a missing implementation before the first call?

## Which name identifies the operation?

In the [layout test][], `s` is an alias for `show`. A caller types `s 41 --env dev`.
First the handler is an exported `show` in `mod.nu`.
Then it moves to `show.nu`, where its name is `main`. Both versions receive the same record.

```nu
{cmd: [show], args: {id: 41}, flags: {env: dev}}
```

The caller wrote `s`, Usage selected `show`, and Nu may end up calling `main`.
`$usage.cmd` names the operation, `show`.
Someone reading the plan to find the code needs the new file and entry point.

## What can we check statically?

The useful guarantee is that each invocable command resolves to exactly one implementation.
Resolving command paths against Nu exports makes a missing or ambiguous handler visible before execution.
A grouping command needs none.
A mounted subtree can delegate to one handler while retaining each descendant's canonical path.
Several ordinary Nu handlers can call the same private helper.

Usage has already selected the operation.
How much code the handlers share is a separate decision.

The test gives the process a `PATH` containing only Nu.
Both layouts have to work for someone who has never installed [[Mise]].

## Where does the caller's input begin?

In the [direct file test][], `mod.nu db seed ""` and `db/seed.nu ""` have the same effective argument vector and [[binding]].
Only the first caller typed `db seed`.
For the second, nusage inferred those words from the path.
That makes `prefix_len` one word for the first call and three for the second.
An editor that offers to change the subcommand needs to know which part of the call came from the filename.

[Mise]: mise.md "Who owns the run?"
[binding]: binding.md "How can two calls agree on every value and disagree on validity?"

[layout test]: ../../../../crates/nusage/tests/layouts.rs

[direct file test]: ../../../../crates/nusage/tests/draft_conformance.rs
