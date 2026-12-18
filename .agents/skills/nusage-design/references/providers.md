# When does an answer require running code?

Tab completion offers `dev`, `staging` and `prod`.
Should an offline editor block `db migrate outside`?
Treating suggestions as the only allowed values would prevent a valid migration.
Treating every dynamic choice as a suggestion would let invalid calls through.

## What does `choices run` refer to?

In the [migration example][], `choices run="./targets.nu"` resolves to the sibling Nu command `db targets`.
It supplies completions. A caller can name a target it didn't suggest.
In the [provider tests][], a different script uses `choices run` to run a shell command that lists the allowed values of `--target`.
For that script `--target outside` fails validation.

Now add a completer to a sibling command. Could `--target outside` suddenly succeed?
It could if we skipped validation whenever the tree contained a completer.
The declaring command and parameter together identify which provider applies.
Even a hidden flag or a parent flag consumed before a subcommand can still need validation.

## Who can settle the question?

A search can return a useful sample.
An exact lookup can resolve one ID to a typed record or explain why it can't.
An offline reader can check the declared interface without having permission to run either operation.
The [lookup and search example][] gives them separate markers so even a helpful speculative call is visible.

Where a live check is still needed, `explain` leaves `valid` and `usage` null and identifies the pending check.
A strict plan can't certify that invocation.
For an omitted optional input with no default there may be nothing to check.

Suppose `local` is also a declared literal choice.
Can we accept `--target outside --target=local` offline?
The final [[binding]] contains a known literal. Usage can still reject the earlier occurrence.
Even knowing the right validator doesn't help if we wait until the occurrence has disappeared.

## What can two rows share?

In the [lookup test][] each row names an item and gives it a strength that defaults to `1.0`.
The caller applies `a` twice, then `b`, and supplies `--also a` through the same provider.

```sh
select.nu --also a a --strength 0.6 a --strength 0.8 b
```

Here are the IDs and strengths of the three rows.

```nu
[{id: a, strength: 1.0}, {id: a, strength: 0.6}, {id: b, strength: 0.8}]
```

In one call the provider sees two IDs. The handler gets three rows and a flag.
Sharing the lookup gives all three uses of `a` the same answer.
Sharing the row would lose a strength. Which row would we blame for a bad edit?
That's why the [[representations]] used by the editor carry positions as well as values.

[binding]: binding.md "How can two calls agree on every value and disagree on validity?"
[representations]: representations.md "What belongs in the shared representation?"

[migration example]: ../../../../crates/nusage/fixtures/subcommands/mycli/db/migrate.nu
[provider tests]: ../../../../crates/nusage/tests/providers.rs
[lookup and search example]: ../../../../crates/nusage/tests/interpret.rs
[lookup test]: ../../../../crates/nusage/tests/interpret.rs
