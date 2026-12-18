# What changes just because someone is watching?

A wrapper can pass every byte through unchanged and still change what the command means.

## Who supplied this word?

In the [wrapper round trip](../../../../crates/nusage/tests/draft_conformance.rs), the effective invocation is `tool ls --json -- --json`.
The wrapper supplied the first `--json`. The caller supplied the second as literal data.
Removing the selector by spelling risks editing the user's input.
Saving both as user input risks injecting it again.

Even identical argument vectors can have different histories.
Calling `db/seed.nu` directly supplies the command prefix that the caller would otherwise type after `mod.nu`.
The [[binding]] is the same. The editable part of the call starts somewhere else.

## Who received the interrupt?

On Unix, [lending the terminal](../../../../crates/nusage/src/observe/terminal.rs) lets the foreground child read interactively.
It also makes that group the recipient of terminal Ctrl-C.
The child can catch it and exit with an ordinary status.
A cancellation sent to the observer reaches a different process and gives it the opportunity to stop the group.

There's a less obvious way to break cancellation.
A supervisor can stop reading events while it waits for the child to die.
If the observer is blocked writing the next event, each side is now waiting on the other.
The [full pipe test](../../../../crates/nusage/tests/observe.rs) asks whether the child is gone **before** the reader drains the pipe.
An assertion about the eventual exit status would miss the whole problem.

[binding]: binding.md "How can two calls agree on every value and disagree on validity?"
