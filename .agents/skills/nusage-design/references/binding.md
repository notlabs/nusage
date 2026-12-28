# How can two calls agree on every value and disagree on validity?

`$usage` holds the final value of every field, but not who supplied it.
A tool that rebuilds a command from `$usage` can turn a call that worked into one that is rejected, and the user has no idea why.

**Rule:** check a call while its original arguments are still there, and save what the caller typed rather than the values it produced.

## The same values, a different answer

The [pack test][] declares a format with a default and a switch that takes its place.
The group requires one of the two and doesn't allow both.

```kdl
flag "--format <format>" default="tar" env="NUSAGE_GROUP_FORMAT"
flag "--zip"
group "source" "--format" "--zip" required=#true
```

| Call | Result | Why |
| --- | --- | --- |
| `pack` | Accepted | The default is enough to satisfy the group |
| `pack --zip` | Accepted | A default doesn't compete with a flag |
| `pack --format tar --zip` | Rejected | The caller chose both |
| `NUSAGE_GROUP_FORMAT=tar pack --zip` | Rejected | An environment value counts as a choice |

The second call gives the handler `{format: tar, zip: true}`.
The last two would give it the same record, so nothing that looks only at the record can tell them apart.
That is why Usage checks the group before defaults are filled in, and why a generated Nu command must not fill them in first.

An [Effect Schema decoder that supplies a missing key][] loses the same information.

## What to save

The record that the handler gets is not enough to repeat the call.
For the group above it is `{format: tar, zip: true}`, which can't show whether anyone chose `tar`.
Guessing from today's environment, or passing every field as a flag, would invent an answer.

So `nus explain` returns a draft.
[`draft.fields`][] lists only what the caller supplied.
For `pack --zip` that is `--zip`, even though the editor displays `tar`.
Someone who left the default alone gets tomorrow's default, and someone who typed `--format tar` keeps `tar`.
The draft and the record are two [[representations]] of one call, each with its own use.

[representations]: representations.md "What belongs in the shared representation?"

[pack test]: ../../../../crates/nusage/tests/interpret.rs "groups_distinguish_supplied_values_from_defaults_before_binding"
[Effect Schema decoder that supplies a missing key]: https://github.com/Effect-TS/effect/blob/main/packages/effect/SCHEMA.md#decoding-defaults
[`draft.fields`]: ../../../../crates/nusage/tests/draft_conformance.rs "saved_task_aliases_keep_scope_without_freezing_defaults_as_inputs"
