# What stays the same when a handler moves?

A subcommand can appear in help, parse its arguments and exit 0 without doing anything.
That happens when a script branches on the command name and nobody adds the new branch.
The caller sees success, so the mistake can go unnoticed for a long time.

**Rule:** give every command that can be called exactly one exported handler, and name the command by what Usage selected, not by what the caller typed or where the code is.

## Three names for one command

The [layout test][] declares `show` with the alias `s`.

```kdl
cmd "show" {
    alias "s"
    arg (int)"<id>"
    flag "--env <env>" required=#true { choices "dev" "prod" }
}
```

A caller runs `s 41 --env dev`.
The handler starts as an exported `show` in `mod.nu`, then moves to its own file, `show.nu`, where Nu calls it `main`.
The caller typed `s`, Usage selected `show`, and Nu may run `main`.
Both layouts still receive the same record, and `$usage.cmd` is `[show]` in each.

```nu
{cmd: [show], args: {id: 41}, flags: {env: dev}}
```

Only the plan changes. It names the new file and `main`, so a reader can find the code.
The test runs both layouts with only Nu on `PATH`, because neither may depend on [[Mise]].

## What `nus check` can prove

`nus check` matches each command path to an exported Nu definition, so a missing or ambiguous handler is reported before anyone calls it.

- A group that only holds subcommands needs no handler.
- A mounted subtree can use one handler for all its commands.
  Each keeps its own path in `$usage.cmd`.
- Handlers can share private helpers.
  How much code they share has nothing to do with which command was selected.

## Which words did the caller type?

In the [direct file test][], `mod.nu db seed ""` and `db/seed.nu ""` select the same command with the same [[binding]].
In the second call nobody typed `db seed`. nusage took those words from the file's path.

`prefix_len` records how many leading words don't belong to the caller: one for the first call, the program name, and three for the second.
An editor needs it so that it doesn't offer to edit `db seed` when those words came from a filename.

[Mise]: mise.md "Who owns the run?"
[binding]: binding.md "How can two calls agree on every value and disagree on validity?"

[layout test]: ../../../../crates/nusage/tests/layouts.rs "moving_an_aliased_handler_preserves_its_binding_without_mise"
[direct file test]: ../../../../crates/nusage/tests/draft_conformance.rs "direct_files_keep_their_injected_prefix_and_distinguish_omission_from_empty"
