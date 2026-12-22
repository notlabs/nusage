# What changes just because someone is watching?

`nus observe` runs a script and reports its output as a stream of events.
Watching a job must not change how it ends.
If it does, a job you cancelled keeps running, or you are told it was interrupted when it finished normally.

**Rule:** stopping the job must never wait for whoever reads the events, and the exit status reported is the one the program returned.

## A reader that stops reading

A client starts a job with a timeout, reads the first event and then stops reading.
The pipe between them fills, and the observer blocks while writing the next event.
If the same step also had to enforce the timeout, each side would wait for the other and the job would never stop.

The [full pipe test][] recreates this with a script that writes 2 MiB and then sleeps.
It checks that the child process is gone **before** it reads the rest of the events.
Reading first would empty the pipe, let the observer continue and hide the bug.

## Two ways to interrupt

On Unix the observer [lends the terminal][] to the job so that it can ask questions interactively.
That decides who receives an interrupt.

| Interrupt | Who receives it | What happens |
| --- | --- | --- |
| Ctrl-C in the terminal | The job | It can handle the signal and exit normally. The observer reports that status |
| `SIGINT` or `SIGTERM` sent to `nus observe` | The observer | It stops the job's whole process group |

A client that has to be sure the job stops should signal the observer or set a timeout.

[full pipe test]: ../../../../crates/nusage/tests/observe.rs "a_full_event_pipe_does_not_delay_process_group_cancellation"
[lends the terminal]: ../../../../crates/nusage/src/observe/terminal.rs
