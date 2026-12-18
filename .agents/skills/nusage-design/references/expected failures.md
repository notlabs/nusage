# Did the checker fail or did the check fail?

When a review fails, should the caller display the findings, ask for a missing field or report a broken checker?
Those are three different recovery paths. The [review command][] exercises all three.

## What did the checker promise?

On exit 0 the checker promises a verdict and findings.

```json
{"verdict":"fail","findings":["drift detected"]}
```

The caller asked for a review and got one. The findings belong in `Ok`.
Sending this result to an error handler could hide the very findings the caller wanted.

On exit 2 the command declares `nusage-error "ValidationFailed"` and a schema for the payload.

```json
{"field":"owner","message":"required"}
```

This time the caller gets an `Err` identifying a field it can correct.

Suppose the checker exits with the same code and prints `{"unexpected":123}`.
What field could a recovery branch highlight?
The wrapper raises a defect because it can't deliver the failure the branch was promised.
Matching the exit code alone would let a broken producer masquerade as bad user input.

## What about an invalid invocation?

A successful `nus explain` can report `valid: false` on exactly the input the command would reject.
The explanation is the answer. It can even tell us which checks are still pending.

The distinction also matters when checking Nu code.
A match that silently drops `Err` can make a broken invocation look like a successful pipeline with no data.
The [static checker][] knows which alternatives a caller has to handle or propagate because the command declared them.

[review command]: ../../../../crates/nusage/tests/typed_errors.rs
[static checker]: ../../../../crates/nusage-nu/src/plan/errors.rs
