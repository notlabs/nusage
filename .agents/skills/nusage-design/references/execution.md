# What changes just because someone is watching?

An observation client gives `nus observe` a timeout, stops reading events and waits for the job to exit.
If the observer is stuck writing the next event, who will stop the child?

Once the pipe fills, the observer needs the client to read.
The client needs the observer to act on the timeout.
Draining the pipe to inspect the result would break the deadlock and hide the bug.
The [full pipe test][] checks that the child is gone **before** the reader drains the pipe.

## Who received the interrupt?

On Unix, [lending the terminal][] lets the foreground child read interactively.
It also makes that group the recipient of terminal Ctrl-C.
The child can catch it and exit with an ordinary status.
A cancellation sent to the observer reaches a different process and gives it the opportunity to stop the group.
Pressing Ctrl-C and sending `SIGINT` to the observer can therefore give different results.

[full pipe test]: ../../../../crates/nusage/tests/observe.rs
[lending the terminal]: ../../../../crates/nusage/src/observe/terminal.rs
