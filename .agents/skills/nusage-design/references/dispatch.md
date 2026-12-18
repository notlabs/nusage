# What stays the same when a handler moves?

In the [layout test](../../../../crates/nusage/tests/layouts.rs), `s 41 --env dev` calls `show`.
First the handler is an exported `show` in `mod.nu`.
Then it moves to `show.nu`, where its name is `main`. Both versions receive the same record.

```nu
{cmd: [show], args: {id: 41}, flags: {env: dev}}
```

The caller wrote `s`, Usage selected `show`, and Nu may end up calling `main`.
Only one of those names belongs in `$usage.cmd`.
Someone reading the plan to find the code, on the other hand, needs the new file and entry point.

## Why does dispatch need a declaration?

When a script branches on the selected subcommand, the declaration and the branch each describe which commands exist.
Adding a command can leave a perfectly good parser attached to a handler that quietly does nothing.

The useful guarantee is that each invocable command resolves to exactly one implementation.
Resolving command paths against Nu exports makes a missing or ambiguous handler visible before execution.
A grouping command needs none.
A mounted subtree can delegate to one handler while retaining each descendant's canonical path.
Several ordinary Nu handlers can call the same private helper.

Usage has already selected the operation.
How much code the handlers share is a separate decision.

The test gives the process a `PATH` containing only Nu. That's part of the argument.
If reorganizing a Nu module suddenly requires [[Mise]] to explain it, we've learned something about where dispatch ended up.

[Mise]: mise.md "Who owns the run?"
