# How can two calls agree on every value and disagree on validity?

In the [pack example](../../../../crates/nusage/tests/interpret.rs), `--format` defaults to `tar` and belongs to a required, mutually exclusive group with `--zip`.

```sh
pack --zip
pack --format tar --zip
```

If we kept only the effective flags, both calls would give us `{format: tar, zip: true}`.
Usage accepts the first and rejects the second.
Supplying `tar` through the declared environment variable also creates a conflict with `--zip`.
Yet `pack` on its own succeeds.
The default counts towards satisfying the group without competing with an explicit choice.

That's why Usage gets to decide while it can still tell who supplied what.
Once a generated Nu signature has filled in a default, even a perfect implementation of the group rule is too late.
There's no function of that record alone that can give both answers.

This loss of injectivity matters for some questions and is harmless for others.
We can still tell whether the effective format is `tar`.
The same distinction arises when an [Effect Schema decoder supplies a missing key](https://github.com/Effect-TS/effect/blob/main/packages/effect/SCHEMA.md#decoding-defaults).

## What replay can promise

A bound record still contains enough information to reject an out-of-range literal choice or a malformed second row.
It says nothing about who supplied `tar`.
Reading today's environment or turning every field back into an explicit flag invents an answer.

An editable draft and a bound record are two [[representations]] of a call with different purposes.
A user who left a default alone may want tomorrow's default.
Someone who explicitly chose today's value may want it pinned.
[Saving occurrences](../../../../crates/nusage/tests/draft_conformance.rs) keeps that choice open.
Serializing the handler's record would quietly make it for them.

[representations]: representations.md "What belongs in the shared representation?"
