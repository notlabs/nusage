# What should change between two runs?

A test that checks only a command's output can pass while the plan points to a file that no longer has the code.
A test that expects the whole plan to stay the same passes too, and fails once the bug is fixed.

**Rule:** change one thing, then say which results must stay the same and which must change.
Check both.

Testing the relationship between two runs is called metamorphic testing.
It helps when you can't easily write down the one correct result, but you do know how it should respond to a change.

## Moving a handler

The [layout test][] moves the code for `show` from `mod.nu` to `show.nu`, then calls `s 41 --env dev` in both versions.
[[Dispatch]] explains the names.

| What the plan reports | Before | After | Expected |
| --- | --- | --- | --- |
| Bound arguments | `{cmd: [show], args: {id: 41}, flags: {env: dev}}` | The same | Stays |
| Script | `mod.nu` | `show.nu` | Changes |
| Nu entry point | `show` | `main` | Changes |

The test keeps one `expected` record for both layouts and a separate file and entry point for each.

```rust
assert_eq!(&report.call.bound_arguments, expected.as_object().unwrap());
assert_eq!(Path::new(&report.script), root.join(file));
assert_eq!(report.entrypoint, entrypoint);
```

## Other changes worth making

| Change | Must stay the same | Must change |
| --- | --- | --- |
| Add a completer to a sibling command, in the [provider tests][] | Which values this command accepts | Nothing here |
| Keep the helper and ask for another [[Mise]] task | The code that would run | The task the plan belongs to |
| Plan a script with other arguments, in the [plan tests][] | The effects it lists | The bound arguments |

The first looks irrelevant, which makes it a good test.
It fails if one command's completer can switch off another's check.

When something else already knows the right answer, compare with that instead of writing expected results by hand.
The [static checker][] tests run thousands of `match` arms through Nushell's own matcher.

[Dispatch]: dispatch.md "What stays the same when a handler moves?"
[Mise]: mise.md "Who owns the run?"

[layout test]: ../../../../crates/nusage/tests/layouts.rs "moving_an_aliased_handler_preserves_its_binding_without_mise"
[provider tests]: ../../../../crates/nusage/tests/providers.rs "a_sibling_completer_leaves_other_commands_validation_intact"
[plan tests]: ../../../../crates/nusage/tests/plan.rs "plan_routes_usage_args_discovers_kdl_effects_and_matches_schema"
[static checker]: ../../../../crates/nusage-nu/src/plan/errors.rs "arms_receive_every_outcome_nushell_can_give_them"
