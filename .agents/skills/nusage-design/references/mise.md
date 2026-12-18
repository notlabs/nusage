# Who owns the run?

The [catalog task](../../../../crates/nusage/tests/mise_results.rs) has no script body.
It forwards a format to a dependency. There's enough information to make this work anyway.

```nu
mise run catalog | where kind == setting | get id
```

The public task declares how to select YAML. Nu already knows how to read it.
Mise knows how to run the graph and whether anything needs rebuilding.
Understanding a task's interface can be much cheaper than understanding its implementation.
Requiring a static plan here would exclude a perfectly usable command.

The result contains two copies of `7`. How many times did the task run?
The fixture answers with a separate execution marker.
It expects one mark and both copies of the data.
Deduplicating the rows would destroy evidence of a correct result while telling us nothing about execution.

## Can the helper tell us which task ran?

The [[dispatch]] example moves the code while keeping the public command the same.
Here we can do the reverse. Two public tasks can share a Nu helper.
If we give them different defaults, we might catch a mix-up by checking the output.
What if even their defaults agree?

The [planner test](../../../../crates/nusage/tests/plan.rs) changes only the task identity in a copy of the supplied context.
The planner still has to reject the mismatch.
Otherwise a default added to one task could quietly take effect in the other.

## How much can the adapter infer?

Mise task metadata has two places called `outputs`.
The task's build outputs help Mise decide whether work is fresh.
The selected command's `usage_spec.outputs` and `select` tell the adapter what the caller can ask for on stdout.
That's enough to offer structured data by default while honoring an explicit request for text.
An untyped task still works, and `^mise` gives us the raw invocation.

Two other tasks both print `[`.
One succeeds and owes us valid YAML, so a decoding error is exactly right. The other fails.
Reporting a YAML error there would hide the task failure.
The fixture compares the exit status and stderr with raw Mise because even the script's own exit code can differ from what a Mise caller sees.

[dispatch]: dispatch.md "What stays the same when a handler moves?"
