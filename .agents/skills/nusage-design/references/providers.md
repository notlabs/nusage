# When does an answer require running code?

A list of values can be a suggestion or a limit.
Treat a suggestion as a limit and a valid migration is refused.
Treat a limit as a suggestion and a typo reaches production.
Often nobody can tell which it is without running code, and an editor working offline must not run it.

**Rule:** the declaration of that one parameter decides whether its values are a limit.
When only running code can settle it, say that the check is pending instead of guessing.

## Two meanings of `choices run`

| Declaration | What it names | `outside`, which isn't listed |
| --- | --- | --- |
| `arg "<target>" { choices run="./targets.nu" }` | A sibling Nu command that suggests values | Accepted |
| `flag "--target <target>" { choices run="echo dev" }` | A shell command that prints the allowed values | Rejected |

The first is the [migration example][]. The second comes from the [provider tests][].

A command tree can contain both.
Deciding once for the whole tree would let a completer on one command switch off the check on another. nusage therefore looks at the command that declares the parameter, including hidden flags and flags given before the subcommand.

## What can be said offline

`nus explain` runs neither command.
For `--target outside` it leaves `valid` and `usage` null and lists the check as pending, and `nus plan --strict` fails.
If the flag is left out and has no default, there is nothing to check.

The final value isn't always enough. Suppose `local` is also a fixed choice.

```sh
tool.nu --target outside --target=local
```

The [[binding]] keeps `local`, which is known to be valid.
Usage checks every value given, so the live command still rejects `outside`.
An answer based on the final value alone would be wrong, so the check stays pending.

## Looking up one item

A script can also declare that an argument names an item, such as `demo:item`.
Its module then offers two functions.

- `search` returns suggestions and may leave some out.
- `lookup` turns one ID into a record or fails. Only `lookup` can say whether an item exists.

The [lookup and search test][] makes each function leave a marker file, so it notices if checking a call offline runs either one.

In the [shared lookup test][] each row names an item and may give it a strength.
The default is `1.0`.

```sh
select.nu --also a a --strength 0.6 a --strength 0.8 b
```

This gives three rows: `a` at `1.0`, `a` at `0.6` and `b` at `0.8`.
`lookup` runs once for `a` and once for `b`, and every use of `a` gets the same record.
The rows themselves can't be merged, because the two uses of `a` have different strengths.
An editor also has to say which `a` is wrong, so the [[representations]] it uses keep positions as well as values.

[binding]: binding.md "How can two calls agree on every value and disagree on validity?"
[representations]: representations.md "What belongs in the shared representation?"

[migration example]: ../../../../crates/nusage/fixtures/subcommands/mycli/db/migrate.nu
[provider tests]: ../../../../crates/nusage/tests/providers.rs
[lookup and search test]: ../../../../crates/nusage/tests/interpret.rs "task_lookup_and_search_are_separate_and_offline_checks_do_not_execute_either"
[shared lookup test]: ../../../../crates/nusage/tests/interpret.rs "task_lookup_shares_results_across_clause_rows_flags_and_generated_calls"
