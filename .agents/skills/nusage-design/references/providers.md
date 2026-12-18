# When does an answer require running code?

In `db migrate outside`, the sibling command `db targets` can suggest a target.
The caller is free to name one it didn't suggest.
In another script, a dynamic Usage choice can reject exactly that value.
Both declarations can involve `choices run`. The difference is what the reference resolves to.

An especially revealing edit is to add a completer to an unrelated sibling.
If that makes an invalid call elsewhere in the tree succeed, the implementation has answered a question about a particular parameter with a fact about the whole tree.
The declaring command and parameter together identify which provider applies.
That also explains why a hidden flag or a parent flag consumed before a subcommand can still matter.

## Who can settle the question?

A search can return a useful sample.
An exact lookup can resolve one ID to a typed record or explain why it can't.
An offline reader can check the declared interface without having permission to run either operation.
The [lookup and search example](../../../../crates/nusage/tests/interpret.rs) gives them separate markers so even a helpful speculative call is visible.

Where a live check is still needed, `explain` leaves `valid` and `usage` null and identifies the pending check.
A strict plan can't certify that invocation.
For an omitted optional input with no default there may be nothing to check.

One subtle case in the [provider tests](../../../../crates/nusage/tests/providers.rs) is `--target outside --target=local`.
The final [[binding]] contains a known literal. Usage can still reject the earlier occurrence.
Even knowing the right validator doesn't help if we wait until the occurrence has disappeared.

[binding]: binding.md "How can two calls agree on every value and disagree on validity?"
