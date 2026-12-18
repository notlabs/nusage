# What should change between two runs?

Move a handler from `mod.nu` to `show.nu`.
Both implementations turn the same arguments into the same result.
Would that catch a planner that still points to the old file?

The [layout test](../../../../crates/nusage/tests/layouts.rs) runs both versions of `s 41 --env dev`.
Each has to satisfy all three assertions.

```rust
assert_eq!(&report.call.bound_arguments, expected.as_object().unwrap());
assert_eq!(Path::new(&report.script), root.join(file));
assert_eq!(report.entrypoint, entrypoint);
```

The expected binding stays fixed. The expected file and entry point move together.
Invariance is a property of the binding under this particular transformation.
Comparing entire plans for equality would reject the very update we wanted.

Metamorphic testing uses a relationship between executions to expose a mistake.
Sometimes changing something apparently irrelevant makes for a particularly revealing test.
The [provider tests](../../../../crates/nusage/tests/providers.rs) add a completer to a sibling command.
Why would that let the original command accept a previously invalid target?

The [[Mise]] case runs the experiment in reverse. Keep the helper and change the public task.
Which identity belongs in the plan now?

[Mise]: mise.md "Who owns the run?"
