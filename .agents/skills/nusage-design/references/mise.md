# Who owns the run?

Mise decides which tasks run, in what order and whether they need to run at all. nusage only reads the results.
When nusage guesses at Mise's part, a task runs twice, real rows are dropped as duplicates, or a failed task is reported as malformed YAML.

**Rule:** let Mise run the graph once, and decode only what the public task declares about its output.

## Two equal rows, one run

In the [catalog test][], `catalog` has no script of its own.
It passes the format on to a task that prints the rows.

```toml
[tasks.catalog]
usage = '''
flag "--format <format>" default="text"
output "text" default=#true
output "yaml" media_type="application/yaml"
select "--format"
'''
depends = [{ task = "rows", args = ["--format={{ usage.format }}"] }]
```

`rows` prints two settings with ID `7` and one style, so this returns `[7, 7]`.

```nu
mise run catalog | where kind == setting | get id
```

That could mean the task ran twice, or that two rows have the same ID.
The data can't settle it, so `rows` also appends one byte to a file each time it runs.
The test expects both `7`s and a single byte.

## What the declaration is for

`catalog` declares that `--format` can select YAML, so nusage asks for YAML and returns records.
A caller that asks for `--format text` gets text. nusage doesn't need a script it can analyse, and requiring one would rule out tasks like this.
A task that declares no output still runs and returns its text.
`^mise run` skips nusage entirely.

Mise has another field called `outputs`, which lists the files a task builds so that Mise can skip work that is up to date.
It says nothing about what the task prints.

## Which task was asked for?

[[Dispatch]] moves the code and keeps the command. Here two public tasks share one Nu helper.
Comparing their output can't catch a mix-up if their defaults happen to agree.
The [planner test][] therefore gives the planner one task's name with the other task's saved context, and expects a `context task mismatch` error.
Without that check, a default added to one task would later take effect in the other.

## Report the failure that came first

Two more tasks declare YAML and print `[`, which isn't valid YAML.

| Task | What happened | What the caller sees |
| --- | --- | --- |
| `malformed` | It succeeded and printed bad YAML | A YAML error |
| `failed` | It exited with 23 | The task's own error and Mise's exit status |

Decoding the output of `failed` would replace the useful error with a misleading one.
The test compares the status with `^mise run`, because Mise may not pass on the script's own exit code.

[Dispatch]: dispatch.md "What stays the same when a handler moves?"

[catalog test]: ../../../../crates/nusage/tests/mise_results.rs "mise_owns_execution_and_only_declared_results_are_decoded"
[planner test]: ../../../../crates/nusage/tests/plan.rs "external_mise_context_preserves_public_task_and_template_binding_separately_from_helper"
