# When can a known result replace its computation?

Suppose the planner knows that `$usage.args.subject` is `"hello"`. What can it substitute here?

```nu
("oops" | into int; $usage.args.subject)
```

Replacing the field access with `"hello"` leaves the conversion in place.
Replacing the whole expression with `"hello"` turns a failure into a success.
There's no write or network request to warn us that something observable might disappear.

Partial evaluation runs the parts of a program for which we have enough information and leaves a residual program for the rest.
The [replay tests](../../../../crates/nusage/tests/interpret.rs) run that program.
The conversion still has to fail, even though its value is unused.

## Whose arithmetic is it?

```nu
if 1 == 1.0 { "ok" | save mark.txt }
```

Deciding equality here also decides whether a file gets written.
Rust can distinguish the two variants of a Nu value perfectly well.
Nu considers the numbers equal.
The file is a witness to which semantics the [planner](../../../../crates/nusage-nu/src/plan/residualize.rs) used.

## What did supplying a credential settle?

The [plan test](../../../../crates/nusage/tests/plan.rs) describes `gh pr list` with two declarations.

```kdl
nusage-require "credential:github" env="GH_TOKEN"
nusage-effect "observe" authority="network"
```

Supplying the credential closes the plan. It still includes a network observation.
We know the caller can supply what the operation needs.
We haven't learned which pull requests exist. And a network request could still fail.
Which failures can the caller handle? That's a question about [[expected failures]].

[expected failures]: <expected failures.md> "Did the checker fail or did the check fail?"
