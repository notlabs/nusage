# What belongs in the shared representation?

An editor can reject a perfectly valid command by checking it against the Nu signature we generated for that very command.
The difference comes down to who gets to choose the output format.

## Does this command have a JSON flag?

The binary accepts `tool ls -J a`. The flag `-J` is short for `--json`.
The [generated Nu signature][] leaves that flag out because the wrapper already selects JSON for decoding.
What would flipping that switch do?

Now reopen a [draft][] of the original binary call.
A reader using only the generated signature would reject `-J` or forget who supplied it.
The same declaration answers two questions. What can I ask the wrapper to do?
What did the caller ask the binary to do?

Suppose the caller wants to list an item named `--json`.
In the [wrapper round trip][], the caller writes `tool ls -- --json` and the binary sees `tool ls --json -- --json`.
The wrapper supplied the first `--json` to select an output format. The second is the name.
An editor that strips every `--json` to undo the wrapper's work would lose the only argument the caller supplied.

## Where does sharing work?

The interpreter has a Nu value in hand.
The generator has an expression that will produce one later.
Both know the command path, the field names and where each field belongs in `$usage`.
That's the part [`Usage<T>`][] expresses once.
Choosing `Value` or `Expr` leaves each side free to do the work that actually differs.

## Why can `from nuon` fail on a script that declares NUON?

The [callee][] returns a record with a datetime. Here are two ways to ask for that timestamp.

```nu
# Inside a nusage script
./callee.nu ana | get at | describe  # datetime

# At the Nu prompt in the same directory
^nus callee.nu ana | from nuon | get at  # fails on the rendered table
```

The [calling script][] receives a Nu value. The external caller receives stdout.
Once Nu displays a relative time like “2 years ago” in a table, no decoder can recover the original instant.
Adding `to nuon` to the callee would fix the pipe and break its promise to return a record inside Nu.

Even a successful schema check leaves this question open.
In the [JSON output test][], a record and its JSON encoding both pass.
The [interpreter][] serializes the record for validation and returns the original value.
When a [[Mise]] task promises JSON, can a caller actually parse its stdout?

## The same text can have different types

The [typed replay test][] passes the very same timestamp as a label and as a datetime.
After a trip through JSON the label still has to be a string.
No improvement in date recognition could make that decision. The declaration can.

For [[Mise]] task results, the [Nushell dialect][] lets the schema carry the same kind of information.
An integer with `"x-nu": {"type":"datetime","unit":"sec"}` can represent seconds since the epoch.
A count of zero and the start of 1970 can travel as exactly the same JSON number.

## A draft can exist before a value does

The [duplicate row example][] lets the caller use the same item twice with different strengths.
Each `--strength` belongs to the item that follows it.

```text
--strength 0.6 a --strength oops a
```

“Invalid strength for `a`” leaves the editor guessing which row to highlight.
The path `clauses.loras.1.flags.strength` identifies the second row.
The token position lets a terminal underline `oops`.
The literal lets the caller reopen the draft and correct it.

The command also requires `--pet-id`.
The missing flag has a field path, `flags.pet_id`, and no token at all.
Both errors are useful before a typed record can exist.

[Mise]: mise.md "Who owns the run?"

[generated Nu signature]: ../../../../crates/nusage/tests/model.rs
[draft]: ../../../../crates/nusage/tests/wrapper_preview.rs
[`Usage<T>`]: ../../../../crates/nusage/src/binding.rs
[typed replay test]: ../../../../crates/nusage/tests/typed_replay.rs
[Nushell dialect]: ../../../../crates/nushell-schema/src/lib.rs
[duplicate row example]: ../../../../crates/nusage/tests/explain.rs

[wrapper round trip]: ../../../../crates/nusage/tests/draft_conformance.rs

[callee]: ../../../../crates/nusage/fixtures/script-calls/callee.nu
[calling script]: ../../../../crates/nusage/fixtures/script-calls/script.nu
[JSON output test]: ../../../../crates/nusage/tests/interpret.rs
[interpreter]: ../../../../crates/nusage/src/interpret.rs
