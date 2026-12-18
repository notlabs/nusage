# When can a known result replace its computation?

If a script fails on the command line and succeeds when we replay its plan, which answer should we trust?
The planner can introduce that discrepancy just by substituting a value it knows with certainty.

## What has to happen before we get the value?

Suppose `$usage.args.subject` is `"hello"`.

```nu
("oops" | into int; $usage.args.subject)
```

Nu tries to convert `"oops"` to an integer before it reads the subject.
It never gets to `"hello"`.
Replacing the field access with `"hello"` leaves the conversion in place.
Replacing the whole expression with `"hello"` erases the failure.
There's no write or network request to warn us that something observable might disappear.

Partial evaluation simplifies what it can now and leaves a residual program to run later.
Here that program can contain `("oops" | into int; "hello")`.
The [replay tests][] check that the conversion still fails, even though its value is unused.

## Whose arithmetic is it?

```nu
if 1 == 1.0 { "ok" | save mark.txt }
```

Deciding equality here also decides whether a file gets written.
Rust can distinguish the two variants of a Nu value perfectly well.
Nu considers the numbers equal. The file is a witness to which semantics the [planner][] used.

## What did supplying a credential settle?

The [plan test][] describes `gh pr list` with two declarations.

```kdl
nusage-require "credential:github" env="GH_TOKEN"
nusage-effect "observe" authority="network"
```

Telling the planner that the credential is available closes the plan.
That means no requirements remain unsatisfied. The plan still includes a network observation.
We haven't learned which pull requests exist. The request could still fail.
Which failures can the caller handle? That's a question about [[expected failures]].

[expected failures]: <expected failures.md> "Did the checker fail or did the check fail?"

[replay tests]: ../../../../crates/nusage/tests/interpret.rs
[planner]: ../../../../crates/nusage-nu/src/plan/residualize.rs
[plan test]: ../../../../crates/nusage/tests/plan.rs
