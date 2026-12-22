# What belongs in the shared representation?

nusage describes one command several times: as a Usage declaration, a Nu signature, a saved draft and a typed value.
They look interchangeable, and using one where another belongs loses data without an error.
A valid flag is rejected, an argument disappears or a date becomes text.

**Rule:** share the names and structure, which are the same everywhere.
Keep separate what each reader can't recover from the others: who supplied a word, where it was, and what type it has.

## A flag the generated command leaves out

`tool ls` accepts `-J`, short for `--json`. The [generated Nu command][] has no such flag.
It always passes `--json` itself, because it decodes the result.
An editor that used the generated signature to check `tool ls -J a` would reject a command that works.
The editor asks what the program accepts.
The generated command says what a Nu caller may choose.

The [draft test][] shows why it also matters who supplied a word.
The caller lists an item named `--json`.

| Step | Command |
| --- | --- |
| The caller writes | `tool ls -- --json` |
| nusage runs | `tool ls --json -- --json` |

nusage added the first `--json`. The second is the item's name.
Removing every `--json` to get back to the caller's command would delete the only argument they gave.
`nus explain` marks the words nusage added, and the draft leaves out exactly those.

## A value inside Nu, text outside

[callee.nu][] declares NUON output and returns a record with a datetime in `at`.
What a caller gets depends on where it is and on that declaration.

| Call | What the caller gets |
| --- | --- |
| `./callee.nu ana` in [another nusage script][] | The record, with `at` as a datetime |
| `^nus callee.nu ana` from any program | NUON text, which `from nuon` turns back into the same record |
| The same, if `callee.nu` declared no output | A table for people to read, where `at` may be “2 years ago” |

The exact time can't be recovered from the table.
So a script returns the plain value and declares its format, and nusage encodes the value once, when it leaves Nu.
The [JSON output test][] also covers a script that returns JSON text itself. nusage doesn't encode it a second time, and a script that calls it still gets a record.

A [[Mise]] task that isn't a nusage script has no such step.
If it declares JSON, it has to print JSON.

## The declaration supplies the type

JSON has no dates, so a saved call holds a date as a string.
The [typed replay test][] passes the same timestamp as a label and as a datetime.
After a round trip the label must still be a string and the datetime a datetime.
Recognising strings that look like dates would get the label wrong.
Only the declaration says which is which.

A schema can say the same about a number.
With `"x-nu": {"type":"datetime","unit":"sec"}` from the [Nushell dialect][], `0` is the start of 1970.
Without it, `0` is a count.

## What is shared

A script being run has a Nu value for each field.
A generated command has an expression that will produce it later.
Both use the same command path, field names and places in `$usage`.
[`Usage<T>`][] describes that part once, with `T` as `Value` or `Expr`.

## Errors before there is a value

A call can be wrong in several places before it has any typed value.
In the [duplicate row test][] each `--strength` belongs to the item after it, and `--pet-id` is required but missing.

```sh
mix.nu --strength 0.6 a --strength oops a
```

“Invalid strength for `a`” doesn't say which `a`. `nus explain` returns these instead.

| Error | Field path | Position |
| --- | --- | --- |
| `oops` is not a float | `clauses.loras.1.flags.strength` | The word `oops` |
| `--pet-id` is missing | `flags.pet_id` | None |

A form can highlight the field, a terminal can underline the word, and the caller can reopen the draft and correct it.

[Mise]: mise.md "Who owns the run?"

[generated Nu command]: ../../../../crates/nusage/tests/model.rs
[draft test]: ../../../../crates/nusage/tests/draft_conformance.rs "a_wrapper_reinjects_its_selector_and_keeps_a_literal_lookalike"
[callee.nu]: ../../../../crates/nusage/fixtures/script-calls/callee.nu
[another nusage script]: ../../../../crates/nusage/fixtures/script-calls/script.nu
[JSON output test]: ../../../../crates/nusage/tests/interpret.rs "schema_output_enforced_and_serialized_without_double_encoding_or_double_execution"
[typed replay test]: ../../../../crates/nusage/tests/typed_replay.rs "handlers_restore_declared_types_without_guessing_from_string_contents"
[Nushell dialect]: ../../../../crates/nushell-schema/src/lib.rs
[`Usage<T>`]: ../../../../crates/nusage/src/binding.rs
[duplicate row test]: ../../../../crates/nusage/tests/explain.rs "diagnose_missing_and_invalid_fields_without_losing_duplicate_rows"
