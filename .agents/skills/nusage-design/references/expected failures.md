# Did the checker fail or did the check fail?

The [review command](../../../../crates/nusage/tests/typed_errors.rs) exits successfully and prints this.

```json
{"verdict":"fail","findings":["drift detected"]}
```

The caller asked for a review and got one. The findings belong in `Ok`.
Now the same checker exits with code 2 and prints a different record.

```json
{"field":"owner","message":"required"}
```

The command declares code 2 with `nusage-error "ValidationFailed"` and a schema for the payload.
This time the caller gets an `Err` identifying a field it can correct.

Suppose the checker exits with the same code and prints `{"unexpected":123}`.
What field could a recovery branch highlight?
The wrapper raises a defect because it can't deliver the failure the branch was promised.
Matching the exit code alone would let a broken producer masquerade as bad user input.

## What did we ask for?

A successful `nus explain` can report `valid: false` on exactly the input the command would reject.
The explanation is the answer. It can even tell us which checks are still pending.

The distinction also matters when checking Nu code.
A match that silently drops `Err` can make a broken invocation look like a successful pipeline with no data.
The [static checker](../../../../crates/nusage-nu/src/plan/errors.rs) knows which alternatives a caller has to handle or propagate because the command declared them.
