# What belongs in the shared representation?

The interpreter has a Nu value in hand.
The generator has an expression that will produce one later.
Both know the command path, the field names and where each field belongs in `$usage`.
That's the part [`Usage<T>`](../../../../crates/nusage/src/binding.rs) expresses once.
Choosing `Value` or `Expr` leaves each side free to do the work that actually differs.

The interesting limit is the first consumer for whom that structure would lose information.

## The same text can have different types

The [typed replay test](../../../../crates/nusage/tests/typed_replay.rs) passes the very same timestamp as a label and as a datetime.
After a trip through JSON the label still has to be a string.
No improvement in date recognition could make that decision. The declaration can.

For [[Mise]] task results, the [Nushell dialect](../../../../crates/nushell-schema/src/lib.rs) lets the schema carry the same kind of information.
An integer with `"x-nu": {"type":"datetime","unit":"sec"}` can represent seconds since the epoch.
A count of zero and the start of 1970 can travel as exactly the same JSON number.

## A draft can exist before a value does

The [duplicate row example](../../../../crates/nusage/tests/explain.rs) lets the caller use the same item twice with different strengths.

```text
--strength 0.6 a --strength oops a
```

“Invalid strength for `a`” leaves the editor guessing which row to highlight.
The second row's field path settles that. The token position lets a terminal underline `oops`.
The literal lets the caller reopen the draft and correct it.

There's also a missing required flag. It has a field path and no token at all.
Both errors are useful before a typed record can exist.

[Mise]: mise.md "Who owns the run?"
