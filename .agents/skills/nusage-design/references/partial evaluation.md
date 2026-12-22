# When can a known result replace its computation?

`nus plan` works out as much of a script as it can and returns a smaller script that does the rest.
People review that plan and then run it.
If simplifying it removed an error or a file write, they approved something the script doesn't do.

**Rule:** replace an expression with its value only when nothing else about running it can be observed.
An error counts, not only a write.

## A failure is part of the result

The planner knows that `$usage.args.subject` is `abc`, and the [replay test][] asks it to plan this.

```nu
("oops" | into int; $usage.args.subject)
```

Nu converts `"oops"` to an integer first and fails, so the script never reaches `abc`.

| Plan | When it runs |
| --- | --- |
| `("oops" \| into int; "abc")` | Fails like the script does |
| `"abc"` | Succeeds, which is wrong |

Nothing here writes a file or calls the network, so looking only for side effects would miss it.

## Use Nu's own rules

```nu
if 1 == 1.0 { "ok" | save mark.txt }
```

In Rust an integer and a float are different values.
In Nu they are equal, so the script writes the file.
A [planner][] that used Rust's comparison would drop the write from the plan.
The [equality test][] runs the script and its plan and checks that both write it.

## What a closed plan promises

The [requirements test][] plans `gh pr list` with these declarations.

```kdl
nusage-require "credential:github" env="GH_TOKEN"
nusage-effect "observe" authority="network"
```

Until the planner is told that the credential is available, the plan is `open`.
After that it is `closed`.

Closed means that nothing the script declared is still missing.
The plan still lists the network call, and that call can still fail.
Which of its failures a caller can handle is covered in [[expected failures]].

[expected failures]: <expected failures.md> "Did the checker fail or did the check fail?"

[replay test]: ../../../../crates/nusage/tests/interpret.rs "replay_keeps_fallible_pipelines_even_without_a_write"
[planner]: ../../../../crates/nusage-nu/src/plan/residualize.rs
[equality test]: ../../../../crates/nusage/tests/interpret.rs "native_equality_controls_which_effects_survive"
[requirements test]: ../../../../crates/nusage/tests/plan.rs
