# What does a closed plan promise?

`nus plan` reads a script without running it and lists what it can do and what it needs.
People review that list and then run the script.
If the list leaves out a file write, they approved something they didn't see.

**Rule:** report what the source shows for every call, and call a plan `closed` only when nothing in it is unknown.
When a check can't tell, the answer is `unsupported`, not a shorter list.

## Every branch counts

```nu
if $usage.flags.live { http get $url } else { rm $usage.args.file }
```

The plan lists both the request and the removal, whatever the arguments are.
It doesn't work out which branch a call takes.
Doing that means running Nu's rules a second time in Rust, and each difference between the two drops an effect from the plan.

## What counts as unknown

| The script has | The plan is |
| --- | --- |
| `^mystery --flag`, which no catalog describes | `unsupported`, because it could do anything |
| `each $env.FN` | `unsupported`, because the closure isn't in the call |
| `$env.TOKEN` in one branch | `open` until the variable is supplied |
| Only commands whose effects are known | `closed` |

The [audit tests][] have a case for each.

`update name $env.FN` isn't in the table: the plan takes the value for data.
`update` also accepts a closure, but an environment variable of a process is text.
Only a Nushell that runs the script inside itself could put a closure there.

## What a run executes

A plan covers the part of a script that its runner executes.

| Run as | What runs |
| --- | --- |
| `nus script.nu`, or `run script.nu` in Nu | `main` alone, or the top level if `run` finds no `main` |
| `nus script.nu show`, with a `show` handler | the script's `export-env`, then `show` |
| `nu script.nu` | the top level, then `main` or a `main show` that the arguments select |

`run` finds no `main` if the top level starts a pipeline with `$in`.
The plan asks Nushell's parser which of the two it is.

## Closed is not harmless

The [requirements test][] plans `gh pr list` with these declarations.

```kdl
nusage-require "credential:github" env="GH_TOKEN"
nusage-effect "observe" authority="network"
```

Until the planner is told that the credential is available, the plan is `open`.
After that it is `closed`.

The plan still lists the network call, and that call can still fail.
Only a plan that is `closed` and lists no effects is `pure`.
A plan also doesn't look into the values it gets: a supplied input or `$mise` can lack a field the script reads.
Which failures a caller can handle is covered in [[expected failures]].

[expected failures]: <expected failures.md> "Did the checker fail or did the check fail?"

[audit tests]: ../../../../crates/nusage-nu/src/plan/analyze.rs "what_cannot_be_bounded_is_unsupported"
[requirements test]: ../../../../crates/nusage/tests/plan.rs "requirement_discharge_closes_analysis_without_erasing_external_effects"
