# How can two calls agree on every value and disagree on validity?

Suppose an editor opens `pack --zip` and shows `tar` in the format field.
Should Save include that value?
In the [pack example][], `--format` defaults to `tar` and Usage allows only one of `--format` and `--zip`.

```sh
pack --zip               # accepted
pack --format tar --zip  # rejected
```

The first call gives the handler `{format: tar, zip: true}` in `$usage.flags`.
Saving both fields as explicit flags produces the second call. It never reaches the handler.

The group is also required. Why does `pack` on its own succeed?
The default satisfies the requirement without competing with an explicit choice.
Setting `NUSAGE_GROUP_FORMAT=tar` in the environment does compete with `--zip`.

Usage checks the group while it can still tell who supplied what.
If a generated Nu signature filled in the default first, both calls would look like `{format: tar, zip: true}`.
What could a validator inspect to distinguish them?

Filling in a default is non-injective. Two different inputs can give the same result.
The same thing happens when an [Effect Schema decoder supplies a missing key][].
We can still tell whether the effective format is `tar`.

## What replay can promise

Suppose we save `$usage` and pass it to `nus plan --args-json`.
In a [variant of pack][] the allowed formats are `tar` and `zip`.
Replay can reject `{format: bad}` by inspecting the value alone.
In the group example, the record says nothing about who supplied `tar`.
Reading today's environment or turning every field back into an explicit flag invents an answer.

An editable draft and a bound record are two [[representations]] of a call with different purposes.
A user who left a default alone may want tomorrow's default.
Someone who explicitly chose today's value may want it pinned.
[Saving occurrences][] in `draft.fields` preserves that choice.
For `pack --zip` the only field to save is `--zip`, even when the editor displays `tar`.

[representations]: representations.md "What belongs in the shared representation?"

[pack example]: ../../../../crates/nusage/tests/interpret.rs
[Effect Schema decoder supplies a missing key]: https://github.com/Effect-TS/effect/blob/main/packages/effect/SCHEMA.md#decoding-defaults
[Saving occurrences]: ../../../../crates/nusage/tests/draft_conformance.rs

[variant of pack]: ../../../../crates/nusage/fixtures/variadic-choices/script.nu
