# What should change between two runs?

After moving a handler from `mod.nu` to `show.nu`, a test of the command's output can pass while the plan still points to the old file.
Comparing entire plans for equality would actually reward that mistake.

## Which differences do we expect?

The [layout test][] calls `s 41 --env dev` in both layouts. The alias `s` still selects `show`.
Only the location of the implementation has changed.

| What the plan reports | Before | After |
| --- | --- | --- |
| Bound arguments | `{cmd: [show], args: {id: 41}, flags: {env: dev}}` | Same record |
| Script | `mod.nu` | `show.nu` |
| Nu entry point | `show` | `main` |

That gives the test one `expected` record and a different `(file, entrypoint)` pair for each layout.

```rust
assert_eq!(&report.call.bound_arguments, expected.as_object().unwrap());
assert_eq!(Path::new(&report.script), root.join(file));
assert_eq!(report.entrypoint, entrypoint);
```

Invariance is a property of the binding under this particular transformation.
Metamorphic testing uses a relationship like this between executions to expose a mistake.

## What else can we vary?

Sometimes changing something apparently irrelevant makes for a particularly revealing test.
The [provider tests][] add a completer to a sibling command.
Why would that let the original command accept a previously invalid target?

The [[Mise]] case runs the experiment in reverse. Keep the helper and change the public task.
Which identity belongs in the plan now?

[Mise]: mise.md "Who owns the run?"

[layout test]: ../../../../crates/nusage/tests/layouts.rs
[provider tests]: ../../../../crates/nusage/tests/providers.rs
