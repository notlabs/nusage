# Did the checker fail or did the check fail?

A caller that can't tell failures apart does the wrong thing with them.
It hides review findings in an error handler, asks the user to fix input that was fine, or carries on after a crash with no data.

**Rule:** return `Err` only for a failure the command declared and its caller can act on.
An answer the caller asked for is `Ok`, even when the news is bad, and anything undeclared stops the script.

## One command, three outcomes

The [review test][] wraps a program that reviews a file.
Its declaration names one failure for exit code 2 and gives the shape of its data.

```kdl
nusage-error "ValidationFailed" code=2 channel="stdout" framing="json" {
    schema file="schemas/validation.err.schema.json"
}
```

| Exit | Program prints | Caller gets | Why |
| --- | --- | --- | --- |
| 0 | `{"verdict":"fail","findings":["drift detected"]}` | `Ok` | The review worked. The findings are its answer |
| 2 | `{"field":"owner","message":"required"}` | `Err` with `ValidationFailed` | The caller can fix the `owner` field |
| 2 | `{"unexpected":123}` | The script stops | The data doesn't match, so there is no field to fix |

The last row is why the exit code alone isn't enough.
Trusting it would report a broken program as bad user input.

`nus explain` follows the same rule.
Asked about an invalid call, it succeeds and reports `valid: false`, because the explanation is what was asked for.

## What the caller has to handle

A Nu `match` with no matching arm returns nothing and doesn't fail, so an unhandled error looks like a success with no data.
Because the errors are declared, the [static checker][] knows which ones each `match` must cover.

An arm receives only what the arms before it left over.
`item.nu` declares `NotFound` and `Forbidden`.
The script below handles `NotFound`, so only `Forbidden` can reach its callers and that is all it declares.

```nu
#NUSAGE nusage-error "Forbidden"
match (./item.nu $usage.args.id) {
  {_tag: "Err", error: {_tag: "NotFound"}} => { {_tag: "Ok", value: null} }
  $rest => $rest
}
```

Two mistakes are possible here.
Asking the script to declare `NotFound` as well would make its callers handle an error that can't happen.
Losing track of `$rest` would let `Forbidden` escape without a report.
The checker avoids both by treating the two directions differently.
An arm is assumed to receive anything its pattern might match, and to use up only what it always matches.
A guard or a test on `data` can fail, so such an arm uses up nothing.

## A missing requirement is not an `Err`

`nusage-require "credential:github" env="GH_TOKEN"` says what a script needs before it starts.
If the variable isn't set, the script exits with 2, as it does for a missing argument, and a script that calls it stops.
The calling code couldn't do anything useful with an `Err`.
The person running it has to set the variable.
They can find out in advance, because `nus plan` lists the requirements of every script that would be called.

The check covers only whether the variable exists.
An expired token still gets through, so a script that wants its callers to handle that has to declare an error for it.

The README lists the [exit codes and declarations][].

[review test]: ../../../../crates/nusage/tests/typed_errors.rs "binary_typed_errors_and_static_checks_end_to_end"
[static checker]: ../../../../crates/nusage-nu/src/plan/errors.rs
[exit codes and declarations]: ../../../../README.md#errors-and-requirements
