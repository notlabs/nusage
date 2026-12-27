# nusage

Typed Nushell commands from usage-annotated scripts, and typed wrappers from the usage specs of binaries and services.
The command is `nus`, and so is the shebang, `#!/usr/bin/env nus`. Early development.

- `crates/`: `nus` and its crates; `nus --help` for the CLI, with its commands grouped by what they are for, and each crate's documentation, `cargo doc --workspace --no-deps`, for what it is.
- `effect/`: [`@notlabs/nusage`](effect/README.md), the typed Effect client: scripts as TypeScript functions, and forms for tasks.
- `mergiraf/`: Mergiraf, the structural merge tool `jj resolve` runs here, built with patches that teach it Nushell.

## Install

Add this to your project's `mise.toml`.
Use a prerelease for the commands and Nushell plugin described here.
Mise selects the newest eligible build for your platform.

```toml
[tools]
"github:notlabs/nusage" = [
  { version = "latest", version_prefix = "v", prerelease = "true", os = ["linux/x64"] },
  { version = "latest", version_prefix = "linux-arm64/v", prerelease = "true", os = ["linux/arm64"] },
  { version = "latest", version_prefix = "macos-arm64/v", prerelease = "true", os = ["macos/arm64"] },
  { version = "latest", version_prefix = "macos-x64/v", prerelease = "true", os = ["macos/x64"] },
  { version = "latest", version_prefix = "windows-x64/v", prerelease = "true", os = ["windows/x64"] },
]
```

`nus` also needs `nu` and `usage`.
Add both with the versions in [`share/nusage.toml`](share/nusage.toml), because the plugin only loads in the Nushell version it was built for.

Run `mise install`, then `mise exec -- nus --help` to check the installation.
To use the optional [Nushell plugin](#nushell-plugin), run `mise exec -- nus plugin register`.

## Scripts

`nus script.nu` runs a script in the `nu` on PATH, with `$usage` bound from its arguments.
Built-in commands and aliases take precedence over names in the current directory. Use an explicit path such as `nus ./parse` to run a same-named script.
A script that calls another, `./other.nu ...`, calls a typed Nushell command defined for it, so the other script runs in the same Nushell and returns its value.
An `exit` in the called script ends the caller too, even with `exit 0`, unless you run it in a separate process with `^./other.nu`.
Direct execution, generated Nu commands and calls between scripts bind the same record with `cmd`, `args`, `flags` and, when declared, `clauses`.
For example, `--env` on the CLI and `--env_` in Nu both bind `$usage.flags.env`.
An argument and a flag named `id` bind `$usage.args.id` and `$usage.flags.id` independently.
Calling an exported implementation directly in Nu leaves the caller responsible for the record.

Usage parses the original CLI arguments.
Generated commands check required parameters, static choices, list bounds and groups in Nu before calling the implementation.
Explicit values take precedence over environment values, then declared defaults.
A default can satisfy a required group, while only supplied values (including environment values) count toward exclusivity.
Nu represents a repeated flag as a list and a counted flag as an integer.
For a presence-only switch, Usage 7.6 treats `--flag=false` as present. Native Nu treats it like omission.
Omit a switch to leave it unset. Use its declared negation to turn off a default, or pass an explicit boolean when the declaration has `bool_value=#true`.

### Nushell's own command line

`nus nu` takes the arguments of `nu`, and runs what they name with nusage: a command, `nus nu -c '...'`, or a script file, `nus nu script.nu ...`.
Either may have a `#USAGE` header, without a shebang, and then has `$usage`, `$mise` and its declared input, output and errors.
Nushell's flags go before the command or the script and apply as they do to `nu`, such as `-n`, `-I`, `--stdin` or `--config`. The words after it are its own arguments, with an optional `--` between.
A script asks for nusage by a `#USAGE` or `#NUSAGE` header, `#MISE extends`, a `.usage.kdl` sidecar or a `#!/usr/bin/env nus` first line, which a command may have too; in a Mise task, reading `$mise` is enough.
Typed calls of other scripts and Mise tasks need one of these, and anything else runs in Nushell exactly as `nu` runs it: a `main` reads its arguments by its own signature, and `$in` needs `--stdin`.
A prompt, `--help`, `--version` and the rest are Nushell's too, except [`--lsp`](#editors) among Nushell's own flags.

An inline Mise task is such a command:

```toml
[tasks.greet]
shell = "nus nu -n -c"
run = '''
#USAGE flag "--target <name>" default="world"
$"hello ($usage.flags.target) from ($mise.task.name)"
'''
```

Without `-n`, `shell = "nus nu -c"` has Nushell load what `nu -c` loads, its registered plugins among them.

### Repeated clauses

```nu
#USAGE clause "loras" {
#USAGE     arg "<lora>"
#USAGE     flag (float)"--strength <strength>" default="1.0"
#USAGE }
$usage.clauses.loras | each {|row| [$row.args.lora $row.flags.strength] }
```

In this implicit clause, scoped flags precede the item they modify.
The words `a --strength 0.6 a --strength 0.8 b` produce `[[a 1.0] [a 0.6] [b 0.8]]`.
Generated Nu commands take one list of rows, for example `[{args: {lora: a}} {args: {lora: a}, flags: {strength: 0.6}}]`.
Move callers of the old flat clause fields to these rows. A flat record cannot recover the pairings.
An `unknown` row origin in `nus explain` means Usage supplied no evidence for that value's source.

### Validation and replay

Use the CLI for rules that need the original invocation.
Generation reports unsupported conditional relationships, per-occurrence bounds on nested lists, `validate` expressions and strict shell-backed `choices run=`.
Sibling Nu completion providers remain completions.

`nus plan --args-json` accepts a saved record and checks its command, fields, types, required values and static choices.
Omitted fields use unconditional defaults without consulting the environment.
Supply the effective value for a field with a conditional default.
The record carries effective values only.
It cannot establish which flags were supplied or how many times they occurred.
Use `nus plan script.nu -- ...` to have Usage check the original arguments.
Planning does not execute `choices run=`.

### Errors and requirements

A script can declare the errors its callers should handle and what it needs before it starts.

```nu
#!/usr/bin/env nus
#USAGE arg "<id>"
#NUSAGE nusage-error ("record<id: string>")"NotFound"
#NUSAGE nusage-error "Forbidden"
#NUSAGE nusage-require "env:CATALOG_TOKEN" secret=#true help="a catalog token"
match $usage.args.id {
  "a1" => { {_tag: "Ok", value: {title: "Lamp"}} }
  "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: null}} }
  $id => { {_tag: "Err", error: {_tag: "NotFound", data: {id: $id}}} }
}
```

Save this as `item.nu`.
A script that calls it handles each error with `match` or declares it for its own callers.

```nu
#!/usr/bin/env nus
#USAGE arg "<id>"
#NUSAGE nusage-error "Forbidden"
match (./item.nu $usage.args.id) {
  {_tag: "Err", error: {_tag: "NotFound"}} => { {_tag: "Ok", value: null} }
  $rest => $rest
}
```

Each arm sees only what earlier arms left, so `$rest` is `Ok` or `Forbidden`.
Without the `Forbidden` declaration, `nus check` reports that it escapes.

Other programs tell the outcomes apart by exit code.

| `nus item.nu` | Exit | Output |
| --- | --- | --- |
| `a1` | 0 | The value inside `Ok`, on stdout |
| `nope` | 3 | `{"_tag":"Err","error":{"_tag":"NotFound","data":{"id":"nope"}}}` on stderr |
| No `<id>`, or `CATALOG_TOKEN` is not set | 2 | What to supply, on stderr |
| A program it runs fails, and it doesn't catch that | The program's | What the program printed, on stderr |
| Fails in another way it doesn't declare | 1 | Nushell's error, on stderr |

A requirement with `env=`, or one written `env:NAME`, is checked after the arguments and before the script runs.
A script called by another is checked when it is called, and the caller fails with exit 1.
The variable only has to exist. nusage doesn't check that a credential works.
Other requirements, such as `tool:git`, are not checked when the script runs.

Read a secret from `$env`, as in `$env.CATALOG_TOKEN`.
A Mise task lists its secrets in `#MISE secrets=[…]`, or in `mise.toml` if it is defined there. Mise supplies them and stops when it can't, so the script needs no `nusage-require` for them.
A script that also runs without Mise marks the requirement with `secret=#true` instead.

A parameter with a secret as its `env=` is an error, because other users of the machine can list the values of parameters while a script runs.
`nus` takes these variables for secrets: a key in `#MISE secrets=[…]`, one marked `secret=#true`, and one that `#MISE env=` composes from a secret, encrypts with age or marks `redact = true`.
A script can't show the secrets that a task gets in `mise.toml`.
`nus check` asks Mise for them if a parameter reads a variable, and without Mise it skips this.
A parameter can take a variable that is only required, as with `nusage-require "env:REGION"`.

`nus plan` lists every requirement, including those of called scripts, without running the script.
Pass `--capability env:CATALOG_TOKEN` to mark one as supplied.
The plan of a Mise task, as in `nus plan --mise deploy`, counts the secrets Mise grants it as supplied.
The plan of the same script as a file doesn't.

### Inspect an invocation

Use `nus model` to discover declarations and `nus explain` to preview an ordered list of arguments.
For example, run these from the repository root in Nu.

```nu
let script = "crates/nusage/fixtures/variadic-choices/script.nu"
nus explain $script -- a | from json | select valid origins.flags.format usage.flags.format
nus explain $script -- a --format tar | from json | select valid origins.flags.format usage.flags.format
```

Both bind `tar`.
The first origin is `default` and the second is `argv` with the value's token index.
The report keeps the full `argv` and Usage's ordered `tokens`, including repeated flags and the `--` separator.
Skip `prefix_len` words to recover the caller's arguments after the program name and any command path implied by the file.
Keep this evidence separate from the record passed to a handler.
The report can contain sensitive arguments and environment values.

A successful `explain` process can describe invalid input.
Check `valid`, `errors` and `refused` before using `usage`.
An unresolved check alone leaves `valid` and `usage` null.
An independent error makes `valid` false even when other checks are pending.
Help and version requests set `builtin` and have no handler record.

`nus model script.nu | from nuon` shows each parameter's Usage declaration alongside its Nu type and completer.
A flag's `usage.required` governs its presence and `usage.arg.required` governs its value.
Read `usage.arg.choices.strict` to distinguish a closed set from suggestions.
Positionals carry `choices` directly under `usage`.
A synthetic forwarding parameter has no declaration.

`nus model --json` also gives JSON Schemas for other languages to take their types from.
`json_schema` describes the JSON a parameter takes, and `must_supply` says that a call has to give it.
`default_words` has its default as the words a caller would write, one an occurrence.
Choices are compared as text, so `choice_words` has the word to write for each value of its `enum`.
A command's `json_output` describes what it prints as JSON, with the flags that ask for it in `fields` and those that ask for another output in `excludes`, and each declared error and input has its own.
A duration is an integer of nanoseconds and a file size one of bytes, each marked with `x-nu`. A date is an RFC 3339 string.
The [Effect client](effect/README.md) is generated from these.

The `model`, `explain`, `plan`, `inspect` and `observe` reports carry a `schema_version`, which changes when a reader of the last version could misread the next.

A command's `usage.groups` includes inherited groups.
Hidden flags remain in `usage.hidden_flags`.
Look in `usage.ancestors` for parameters accepted before the subcommand, grouped by declaring path.
Usage resolves the actual invocation, including defaults and environment values.

Generated commands that need `$mise` call `nus mise-context` on PATH once per exported invocation.
Nested scripts share that binding.
The [Mise fixture](crates/nusage/tests/mise/mise.toml) shows the required exports.
Task values stay out of generated files.
Without a task context, `nus plan` leaves `$mise` open and substitutes known arguments into the residual script.

A script's spec is its `#USAGE` header, or the hidden `.<filename>.usage.kdl` beside it when present.
`include` paths resolve against that file, and `mount` adds the spec its command prints.
Type annotations such as `arg (int)"<n>"` are kept from the header and the sidecar, not from included or mounted specs, where the value stays a string.

`nus inspect script.nu | from json` gives the calls the analyzer resolves and its findings without running the script, as `crates/nusage/schemas/inspection.schema.json` describes.
Syntax and type errors from Nushell's parser are in `syntax_errors`. It succeeds whatever it finds, so use `nus check` to fail on an error.
It takes a `--context` file, or `--context-json`, as `nus model` does.

### Edit and resume a draft

Start with raw arguments or pass an ordered list of explicit fields to `nus explain`.
This example corrects a bad integer, saves the new branch and inspects its plan.

```nu
let script = "crates/nusage/fixtures/minimal/script.nu"
let context = '{"usage_env":{}}'
let preview = (nus explain --context-json $context $script -- Ada --times 4.8 | from json)
$preview.diagnostics | select code path tokens value expected
let edit = ($preview.draft | update fields.1.value "2" | to json -r)
let branch = (nus explain --context-json $context --draft-json $edit $script | from json)
$branch.draft | to json -r | save draft.json
nus plan --context-json $context --draft draft.json $script | from json | get call.bound_arguments
```

For a new draft, supply `{"command":[],"fields":[{"path":["args","name"],"value":"Ada"}]}`.
Paths use binding keys such as `pet_id`.
The second row's strength has path `["clauses","loras",1,"flags","strength"]`.
Row, occurrence and token indices start at zero.
An optional `owner` command path identifies a parameter on an ancestor.
Omit an absent field, keep an explicit blank as `""`, and supply one `"1"` per count.
Use `"true"` or `"false"` for switches.
A presence-only switch cannot express explicit off.
Usage decides how repeated scalar flags bind, with a diagnostic for the repeat.

`draft.fields` keeps the supplied order and literal values, including rejected edits.
`occurrences` follows the parsed words, which may put named flags before positionals.
`diagnostics` includes a code, severity, message and the available field and token evidence.
An empty token list means there is no associated word.
An unrepresentable edit can have `argv: null`.
For example, a positional that would prevent selection of a child command gets a diagnostic on the parent field.
When a native error identifies a clause but leaves the row ambiguous, its path stops at the clause name.
For raw input with no editable draft, keep the original words.
The draft's `id`, `parent` and `contract` support branching and detect a changed declaration.
After a change, inspect the new model before submitting fresh fields.
The caller supplies the target and current facts on each use and owns storage and access control.
Explicit inputs may contain secrets.

Use `usage_env` in the context to supply the complete environment for Usage defaults.
An empty object isolates argument binding and omission retains ambient defaults.
This is separate from Mise's execution environment.
Supply a task snapshot for offline task discovery.
The report's `dependencies` lists declared relationships and `origins` records observed sources.
Missing mount outputs and live lookups appear in `pending`.

### Preview wrappers and observe a run

For a Usage KDL file, `nus explain` also accepts `--overlay`, `--http` and `--protocol`.
Wrapper mode checks the typed arguments and leaves `usage` null because there is no script binding.
Compare `original_argv` with `argv` and `injected` for wrapper-selected output flags.
Preview honors selectors from arguments and the environment. It skips injection for help, version and conflicting options.
Explicit selector flags remain editable. For `nusage-args`, preview matches effective flag values after aliases and overrides.
All token indices address the effective `argv`, including its prefix and injected words.
The optional `result` describes declared output alternatives, decoders, framing, schemas and errors.
`selected` identifies the requested or default output and `automatic` describes available structured selection.
Inspection never invokes a decoder.

`nus observe --draft draft.json script.nu` **runs** the script after rechecking the fields.
Use `nus observe --mise TASK -- ...` for one literal task name or alias. Mise runs its dependencies. Task patterns and additional roots are rejected.
Both observation modes accept `--draft-json` as well as `--draft`. A supplied `--context` or `--context-json` applies to draft validation only.
For a Mise draft, observation accounts for the first `--` consumed by `mise run`. It refuses to launch if Mise would bypass task validation for help or give a file different arguments from its Usage binding.
Raw observation passes the original words through to Mise.
The child inherits stdin and the live environment.
The JSON Lines stream carries a `started` event, base64 `stdout` and `stderr` chunks with cumulative byte counts per stream, then `finished` with exit status and any process failure.
A spawn failure emits only `finished`.
On Unix the child group gets the foreground terminal for interactive reads. Keyboard Ctrl-C goes to that group. A program can handle or ignore it, and the observer reports the program's actual exit status.
For supervised cancellation, use `--timeout-ms` or send SIGINT or SIGTERM directly to the `nus observe` process. On Unix the group gets a brief chance to handle the signal before a forced stop.
On Windows, both this and ending the `nus observe` process stop everything that the script started at once.
If the event reader stalls, cancellation still stops the group. The reader must resume to receive the remaining events.
When the script ends by itself, the programs that it left running keep running. If one still holds the script's output, the observer reads on for at most `--drain-ms`.
If a detached process keeps a pipe open after cancellation, `finished.failure.output_incomplete` is true.
The observer preserves each stream's bytes and leaves interpretation to the consumer.

### Trace scripts and requests

`nus` can send an [OpenTelemetry](https://opentelemetry.io/) trace of each script it runs.
Name a collector to turn that on:

```nu
$env.OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318"
nus sync.nu
```

A trace has these spans:

| Span | Name | Attributes |
| --- | --- | --- |
| The command that ran | The command in the Usage contract, such as `tool sync` | `process.exit.code`, `error.type` |
| A request of a [generated HTTP client](#generated-http-clients) | The method and the route, such as `GET /pets/{petId}` | `http.request.method`, `url.template`, `server.address`, `server.port`, `http.response.status_code`, `error.type` |
| A step in `with-span` | The name you give it | `error.type` |

The values of arguments and flags, the environment, headers, bodies, the filled path, the query and the text of errors are never in a span.
The names of steps are, so keep secrets out of them.

Use `with-span` in a script for any other step that you want to see:

```nu
let changes = with-span "jj log" { jj log --no-graph }
```

It returns what the step returns, and works the same with tracing off.
A stream arrives once the step has ended, so do not put a step around output that you want to follow.
A module can use `with-span` only if the script that loads it does so too.

The trace goes on across programs.
A script adds to the trace in `TRACEPARENT`, which Mise sets for its tasks when its own tracing is on.
Programs that the script starts get that variable, so a nested `mise run` or `nus` script is in the same trace.
Generated HTTP clients send it as the `traceparent` header, also when tracing is off.
Set `OTEL_PROPAGATORS=none` to leave it out.

These standard variables have an effect:

| Variable | What it sets |
| --- | --- |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | The collector. Without one, nothing is recorded |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf`, the default, `http/json` or `grpc` |
| `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_COMPRESSION` | What the collector asks for |
| `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES` | What the trace is from, `nus` by default |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Which traces to record |
| `OTEL_SDK_DISABLED=true`, `OTEL_TRACES_EXPORTER=none` | Turns tracing off |

`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` and the other names with `TRACES` work too.

Tracing never changes the result, the output, the errors or the exit code of a script.
It does change its process id: `nus` stays beside the script until that ends, and passes on the signals it gets.
The trace is sent when the script ends, which takes one second at most, or 0.2 seconds after a signal.
If the collector does not answer in that time or refuses the trace, the trace is lost without a message.
Set `OTEL_LOG_LEVEL=debug` to see why.
When a script starts others and one of them waits in vain, the rest of them do not wait again for a minute.

A script that another one calls as a Nushell command, such as `./load.nu`, has no span of its own.
Its requests and steps are in the span of the command that calls it.
Nor does a script or command that `nus nu` hands to Nushell as it is, because nothing in it is for nusage.
There is no `with-span` in those either. A first line `#!/usr/bin/env nus` gives them both.

### Provider resolution

For scripts, `check`, `inspect`, `model`, `prelude`, `parse`, `explain`, `plan` and editor requests use local declarations and explicitly supplied facts.
`model` lists missing facts in `unresolved` with the owning command and source.
A check of the whole tree reports incomplete branches.
Parsing or planning a local command works even when a sibling needs a Mise template.
`plan --strict` reports unsupported work when a supplied value needs live task conversion or dynamic choice validation.

Pass `--context-json` with `templates`, `task_types` or `mount_outputs` to supply those facts.
For example, `nus explain --context-json '{"mount_outputs":{"list-tasks":"cmd build"}}' tool.nu -- build` supplies the output of `mount run="list-tasks"`.
Usage keys each output by the exact `run` string and requires all nested outputs inside a supplied spec.
Live execution lets Usage resolve mounts along the selected path with its prefix flags.
Whole-tree generation and `nus spec` can run providers.

A typed reference such as `#USAGE arg (assets:item)"<item>"` uses a trusted Nu module supplied by the task or context.
Export `lookup [id: string]: nothing -> record<id: string, title: string>` to resolve an ID or raise an error.
Live calls share the result for each distinct ID within a provider while retaining duplicate occurrences.
Existing `parse` converters still work.
An optional `search [prefix: string]: nothing -> list<record<id: string, title: string>>` supplies suggestions via `nus search assets:item prefix | from nuon`.
Searching can return a partial page. Only lookup establishes membership.

### Mise tasks

`nus model`, `nus explain` and `nus plan` accept public task names and aliases.
They query Mise for live task metadata. Pass `--context task.json` with saved `mise tasks info -J` output for offline inspection.
Supply `task_types` and `mount_outputs` in an explicit context alongside `task` when needed.
A file or directory of the same name comes first, unless the command has `--mise`.
A dependencies-only task can bind successfully while its execution graph remains outside static analysis.

In a `nus` script or a shell with `nus activate nu`, a single `mise run` can return structured data directly.
For a catalog declaring a selectable YAML output, use `mise run catalog | where kind == setting`.
The wrapper respects explicit formats, asks Usage to check any added selector and lets Mise run the graph once.
Untyped tasks, text outputs, paths of scripts and multi-task invocations pass through. Use `^mise run` for raw output.
Like Mise itself, `mise run` trusts the project it runs a task of, except in paranoid mode.
Commands that run no task, such as `nus check` and `nus plan`, don't, unless `MISE_YES=1` tells Mise to.

When Mise can't say what a task declares, for example because there is no such task, `mise run` prints a line about it to stderr and returns text.
The task runs as it does in plain Mise, whose errors and questions come through.

When a call gives no result, it fails and `$err.details.code` says why:

| Code | Meaning |
| --- | --- |
| `nus::exit::23` | The run failed with exit code 23. `$err.msg` is what it printed to stderr, which also shows while it runs |
| `nus::mise::skipped` | Mise skipped the task, for example because its outputs are up to date |
| `nus::mise::no_output` | The task printed nothing |
| `nus::mise::unreadable` | The output can't be read, and Mise also ran other tasks |

- Mise prints the stdout of a task and its dependencies together.
  Mixed JSON, NUON or XML can't be read, which is an error.
  **Mixed YAML, TOML or rows can be read, so the result silently includes the dependency's data.**
  A task that prints nothing also returns what its dependency printed.
  Let the dependency print to stderr, or give it `silent = "stdout"`.
  If the dependencies already ran, `mise run --skip-deps` runs only the task itself.
  For YAML and TOML, a declared schema with `"additionalProperties": false` turns the mix into an error.
- A skipped task with `cache = { enabled = true }`, which is experimental in Mise, returns the result of its last run.
- `$err.details.code | parse "nus::exit::{code}"` reads the exit code.
  A `nus` script that leaves a failed run uncaught exits with that code.
- At a prompt, the task keeps the terminal for its colors and progress bars.
  A failed run is then Nushell's own error, with `$err.exit_code`.
  A task with declared errors can't keep the terminal, because its error arrives on stderr.

### Subcommands

For static `cmd` declarations, export a Nu definition for each invocable path.
Usage resolves aliases and defaults before the handler receives its record.

```nu
#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" { alias "s"; arg (int)"<id>" }
#USAGE cmd "list"

export def show [usage] { $usage.args.id + 1 }
export def list [usage] { [1 2 3] }
```

Save this as `items.nu`.
Both `nus items.nu s 41` and `use items.nu; items show {args: {id: 41}}` return `42`.
To split the module, move the header and `list` to `items/mod.nu`, replace the `show` definition there with `export use show.nu`, and put `export def main [usage] { $usage.args.id + 1 }` in `items/show.nu`.
The same arguments work with `nus items/mod.nu s 41`.

Use `export def main [usage]` for an invocable root and `export def "repo list" [usage]` for a nested command.
A group with `subcommand_required #true` needs no handler of its own.
Share logic through private `def` helpers.
Commands supplied by a mount can share the mounting command's handler.

`nus check items.nu` or `nus check items` checks coverage, signatures and fields such as `$usage.args.id` before execution.
It follows immutable aliases such as `let args = $usage.args` and points to `typo` in `$args.typo`.
`nus lsp` completes the selected export's fields and navigates between a `cmd` name or alias and its Nu definition, including a re-exported `main`.
When migrating a top-level `if` or `match $usage.cmd` over static commands, move each branch into its corresponding export.
Single-command scripts can still use `$usage` at the top level.

## Generated CLI commands

`nus generate jj.usage.kdl --out jj.nu` writes a typed Nushell command for each command in the spec.
Call them as you would call the CLI:

| Call | What runs |
| --- | --- |
| `jj log -r @-`, `jj log -r [main @]` | A repeatable flag takes one value or a list |
| `jj st`, `jj b l` | Every alias in the spec, with the flags and types of the full name |
| `jj --version`, `jj my-alias` | The real `jj`, for a word that the module doesn't define |

- Give a repeatable flag one list.
  Nushell keeps only the last value of a flag given twice, which `nus check` reports.
- A flag whose value is optional takes `true` for no value: `git push --force-with-lease true origin`.
  Without it, Nushell takes `origin` for the value. `nus check` reports that when the CLI itself needs a `=`, and such a flag given twice.
- Quote `true`, `false` and `null` in a list, as in `jj describe -m [a "true"]`.
  With one of them in it, or a variable that doesn't exist, the list is text to Nushell. `nus check` reports that.
- When several commands claim an alias, Usage's rule decides: a command's name first, then the first command that declares the alias.
- Only a CLI with subcommands passes unknown words on. Its text output isn't decoded.
- `nus check` reports a misspelled command, such as `jj stauts`, in a script.
  Write `^jj` to call a command that the spec doesn't have.
- When a command with decoded output fails, the caught error's `msg` is what the CLI printed to stderr.
  Its `details.code` has the exit code, as in `nus::exit::23`.
  A `nus` script that doesn't catch it exits with that code, and plain `nu` exits with 1.
  At a prompt, the CLI keeps the terminal instead, and the error is Nushell's own.
- A text command keeps the terminal for its colors, pager and prompts, so its error text is shown but not caught.
  The same goes for JSON Lines without a schema, which are decoded as they arrive.

## Binary completions

`nus generate tool.usage.kdl --overlay tool.overlay.kdl --out tool.nu` writes `tool.completions.kdl` beside the module when a parameter uses Usage's completer.
Move both files together. The KDL contains the assembled spec, including the overlays.
Generating to stdout embeds the spec in the module. Single-value static choices are built in.
Dynamic and list completions use `usage` on PATH.
Providers run in the current directory, so a mounted command such as `mise run` sees the project's tasks and their arguments.
To pass flags through to a child command, spread its arguments, as in `mise run build ...[--release]`.

## Packages

A package is a program with the Nushell module that types it, released for Mise's `packslip:` backend.
Install one in place of the program.

```toml
[tools]
"packslip:github.com/notlabs/nusage/jj" = { version = "0.48.0", prerelease = true, minimum_release_age = "0s" }
```

This installs jj 0.48.0 from jj's own release, and the module made for that version.
A script that `nus` runs then has the typed commands without an import: `jj log` returns a table, and `^jj log` prints text as before.
An activated Nushell has them too.

A package of an upstream program has versions such as `0.48.0-2`, the second release of the package for 0.48.0.
With `prerelease = true`, `0.48.0` is the newest of them.
Without `minimum_release_age = "0s"`, Mise passes over releases from the last 24 hours.

The package of Git has the module alone, and types the `git` that is already on `PATH`.
Mise warns when that is older than 2.36.

```toml
[tools]
"packslip:github.com/notlabs/nusage/git" = { version = "2.56", prerelease = true, minimum_release_age = "0s" }
```

`ls-remote`, `log`, `status`, `diff`, `branch`, `tag`, `for-each-ref`, `ls-tree`, `worktree list`, `stash list` and `config list` return tables, and `ls-files` a list of paths.
`config list` needs Git 2.46.
`git ls-remote --tags --refs upstream | get name` is a list of the tags in a remote.
Other commands return their text, and most still have their options checked.

- An option that prints something else, such as `git log --oneline`, needs `^git`. So does a command from outside Git, such as `^git lfs`. `nus check` reports both.
- An option before the command, as in `git -C dir status`, gets you the text. Use `cd` first to get the table.
- Nushell drops a bare `--`, so quote it: `git log "--" README.md`. Without the quotes, `git checkout -- main` switches to a branch named `main`.
- Nushell expands an unquoted pattern among the operands, as in `git add *.md`, and one in an interpolated string too. Write `git add ($"($dir)/*.md")` to leave the pattern to Git.
- An option's value goes to Git as you wrote it, such as the pattern in `--exclude *.log`. That goes for `~` too: write `--file $"($nu.home-dir)/message"`. Quote a value that is `true`, `false` or `null`, in a list too. A count is a number, so `1_000` is 1000.
- Quotes inside a word stay in it, and what is in parentheses there runs. Write `--message "fix:a (b)"` for `--message fix:"a (b)"`.
- Nushell counts a switch once, so `git clean -ff` needs `^git`.
- Options reach Git before the operands, in the order that Git lists them. Where another order matters, as in `git grep --not -e a`, use `^git`.
- A name or message that isn't UTF-8 has `�` for the bytes that aren't.

`nus check` reports the unquoted `--`, the interpolated pattern, the `~/` in an option's value, the quotes inside a word, the list that is text and the repeated switch. Run it on a script before you use it.

Mise runs the `choices run=…` of a task before it puts the project's tools on `PATH`.
Start such a command with `mise exec --`, as in `choices run="mise exec -- nus tags.nu"`.

`nus` finds a module by its command.
It looks along `PATH`, passing over Mise's shims and wrappers and scripts whose first line names `nus` as the interpreter.
If the first program left is from a package, the module is the one that the package's Packslip manifest declares as a resource of the kind `nu-module` with the name of the command.
Any other program, including a `nu` or `sh` script, hides the package's module.
A package without a program types whichever one of that name is on `PATH`, unless another package has both.
`NUS_MODULES` names a module by its path and comes before the installed ones, for example to try one that isn't released: `$env.NUS_MODULES = "{jj: '/path/to/jj.nu'}"`.

Suppose the package's `greet hello [sun moon]` runs `^greet 'sun,moon'` and returns a record with a `message` field.
Put this `greet` script in the first folder on `PATH`.
The module still types the call, and `^greet` runs the script with `sun,moon` bound to `name` by its `#USAGE`.
Before calling `greet hello` itself, the script drops that first folder so `^greet` runs the packaged program instead of starting the script again.

```nu
#!/usr/bin/env nus
#USAGE arg "<name>"
$env.PATH = ($env.PATH | skip 1)
let reply = greet hello [$usage.args.name]
$"wrapped ($reply.message)"
```

The folders in `packages/` are the packages of this repository.
To add one, make a folder with a `pack` task that calls `packages/pack.nu` with the module and one of three things: a script, the repository that releases the program, or the version that a program its users already have must be.
`mise run //packages/jj:pack` writes to `packages/jj/dist` what would be released.
Every day `.github/workflows/packages.yml` packs each for the newest release of its program, and releases those that changed.

## Spec extractors

`nus extract` converts API schemas and live endpoints into canonical Usage specs, protocol sidecars, overlays and Draft 2020-12 JSON Schemas:

- `nus extract openapi <file|--url ...> -o <dir>` writes `.usage.kdl`, `.http.kdl`, overlays and schemas (pass `--typed-errors` for non-2xx error contracts).
  For a client of some operations only, pass `--path /pets` for those at or below a path, or `--tag pets` for those with a tag.
  Repeat either for more. Together they take what matches both.
  Supply a fallback login with `--auth bearer`, `--auth basic`, `--auth header:X-Key` or `--auth query:api_key`.
  Repeat `--auth` for a login with several schemes.
- `nus extract graphql <file|--url ...> -o <dir>` writes `.usage.kdl`, `.graphql.kdl`, overlay and schemas from SDL, introspection JSON or a live endpoint.
- `nus extract openrpc <file|--url ...> -o <dir>` writes `.usage.kdl`, `.rpc.kdl`, overlays and schemas from OpenRPC 1.x or Chrome DevTools Protocol descriptors.
- `nus extract mcp <snapshot|--from-json ...|--command ...|--url ...|--webmcp ...> -o <dir>` writes `.usage.kdl`, `.mcp.kdl`, overlay and schemas.
- `nus extract proto <descriptor.binpb|--url ...> -o <dir>` writes `.usage.kdl`, `.grpc.kdl`, `descriptors.binpb`, overlay and schemas from a `FileDescriptorSet` or live gRPC Server Reflection.

Pass the extracted `.usage.kdl` and sidecar to `nus generate <name>.usage.kdl --protocol <name>.<ext>.kdl --out <name>.nu` to build the typed Nushell wrapper module.
Standalone `openapi-usage`, `graphql-usage`, `openrpc-usage`, `mcp-usage` and `proto-usage` binaries remain available as thin wrappers over the same library entrypoints.

### Generated HTTP clients

Generated OpenAPI, GraphQL and JSON-RPC clients that send requests over HTTP read these settings from the environment.
Each name starts with the service in upper case, as `PETSTORE_URL` does for `petstore`.

| Variable | What it sets |
| --- | --- |
| `<SERVICE>_URL` | Where the service is, instead of the address in the schema |
| `<SERVICE>_TOKEN` | The bearer token or API key |
| `<SERVICE>_USER`, `<SERVICE>_PASSWORD` | Basic authentication |
| `<SERVICE>_TIMEOUT` | How long a request may take, `30sec` by default |

A `-` in the name of the service becomes `_`, so `pet-store` has `PET_STORE_URL`.

An OpenAPI operation inherits the document's `security` unless it declares its own.
An operation with its own `security: []` sends no login, even with `--auth` and the variables set.
With `security: [{}, {bearerAuth: []}]` it sends a bearer token when available, whichever entry comes first.
The extractor selects the first nonempty entry it supports in full and warns when it skips alternatives.
It uses `--auth` if the document has no login, has an empty top-level `security` list or offers no fully supported login for the operation.
Without `--auth`, it keeps the supported schemes from the first entry it can use and warns about unsupported or conflicting schemes.

The client sends each available credential for the selected login.
Bearer and API key schemes share one token per service.
For Basic authentication, setting only the user sends an empty password.
When several schemes use the same header, the first available credential in the mapping wins.

With the HTTP mapping, `nus generate` and `nus explain` read requirements from the sibling overlay unless you supply overlays of your own.
The mapping says how to send a login and the overlay says whether it is required.
For example, `nus explain --http pets.http.kdl pets.usage.kdl -- list` shows the login and any required variables.
For a script that calls the client, `nus plan --spec pets.usage.kdl script.nu` reads the mapping and requirements beside the spec.

The time limit runs from connecting to the last byte of the answer.
It is a Nushell duration such as `2min`, or a number of seconds.
Set a longer one for a large answer, or `0sec` for no limit:

```nu
with-env {PETSTORE_TIMEOUT: 10min} { petstore list-pets }
```

A request that gets no complete answer in that time, or loses its connection, is an error.
The error names the request and says why it failed.
The URL in an error shows query parameter names and hides their values, the login and the fragment, as in `GraphQL POST https://***@api.example.com/graphql?key=*** answered 401`.
The client leaves out request headers but includes the service's own error message, which may repeat values it received.
An OpenAPI client hides the token and password in error messages and preserves the response body for typed errors.

An OpenAPI client checks a JSON body against its schema before sending anything.
This needs neither `nus` nor its plugin.
The error names the field and what the schema allows, and never the value, because a body can hold a password:

```nu
{disabled: "maybe"} | firewall patch-rule 1
# the body does not match its schema, so nothing was sent
# `disabled` must be one of "no", "yes"
```

A field that the schema says nothing about is sent, with a hint on stderr in case it is a typing error.
`additionalProperties` and `patternProperties` count too: where they forbid the field or ask for another type, it is refused.
Records nested in an alternative of `anyOf` or `oneOf` get no hints.
`help firewall patch-rule` lists the fields of the body, with their types and allowed values.

The check refuses only what is certainly wrong.
It reads types, required fields, `enum`, `const`, the limits of numbers, the lengths of text and lists, and `pattern`.
In `anyOf` and `oneOf`, one fitting alternative is enough.
Everything else in a schema, such as `format`, `not` or `uniqueItems`, is left to the service.
A required field that is `readOnly` may be missing, because the service sets it.
This goes by name: with one `readOnly` field `id` in the schema, no other `id` in it is required either.
Bytes are sent unchecked.
Nushell's `http` takes them for types such as `application/merge-patch+json`, but not for `application/json`.

OpenAPI requests can be part of a trace.
See [Trace scripts and requests](#trace-scripts-and-requests).

## Nushell plugin

The [prereleases recommended above](#install) ship `nus` and `nu_plugin_nus` together, and each platform has its own series of releases.
Those for Linux `x86_64` are named like `v0.3.0`. The others have the platform in front, as in `windows-x64/v0.3.0`: `linux-arm64`, `macos-arm64`, `macos-x64` or `windows-x64`.
[`share/nusage.toml`](share/nusage.toml) has the Mise entry that installs the newest version built for the platform.
It leaves prereleases out. To get them too, set `nusage_prerelease = "true"` in the `[vars]` of the config that includes it.
Mise holds a new version back for 24 hours. To get it at once, add `github:notlabs/nusage` to Mise's `minimum_release_age_excludes` setting.
A `-dev` prerelease is always built for Linux `x86_64`, and for the others only when a change in it was made for that platform, so their newest one can be older.
Register the companion plugin with Nushell after installation:

```sh
nus plugin register
```

`nus plugin register` locates `nu_plugin_nus` beside `nus` (or on `PATH`) and runs `nu --no-config-file -c 'plugin add ...'`.
Pass `--dry-run` (or `--print`) to inspect the command without modifying a registry, `--plugin-config <file>` to target a specific Nushell plugin registry file, or `--path <file>` to point at an explicit plugin binary.
Activate the registered plugin in a Nushell session with `plugin use nus`.

A script can load a plugin with `plugin use --plugin-config <file> <name>` inside a command.
`nus check` reads the signatures from that file.

## Merging Usage specs

`nus merge-kdl previous.kdl regenerated.kdl edited.kdl --out merged.kdl` merges two edits of the same spec.
Keep the previous generated version as the common ancestor.
Generate the new version into a separate file. Without `--out` the result goes to stdout.
Ambiguous changes leave the destination untouched.

With `nus` on PATH, registering `[merge-tools.kdl]` (`program = "nus"`, `merge-args = ["merge-kdl", "$base", "$left", "$right", "--out", "$output"]`) in JJ config enables `jj resolve --tool kdl tool.usage.kdl`.
The merger reads KDL syntax only.
Run `nus generate` on the merged spec to check its interface and refresh the derived files.

## Editors

`nus lsp` is Nushell's language server with nusage's view of a script: `$usage` and its type, and each call of another script held to that script's header.
In a project that includes `share/nusage.toml`, `nu` is `nus nu`, which serves `nus lsp` when asked for `nu --lsp`, so an editor that starts `nu` through mise gets it; that `nus` is the release mise installs, so it needs one that has `nus nu`.
Elsewhere, after `mise dot apply`, `MISE_ENV=nus-lsp` in the editor's environment does the same, and `MISE_ENV=nus-lsp,nus-kakehashi` adds [kakehashi](https://github.com/atusy/kakehashi), which highlights a script's header as KDL.
A project with its own `[wrappers.nu]` keeps nusage's server with `command = "nus"` and `args = ["nu"]`.

## Interactive Nushell

`nus activate nu` takes the place of `mise activate nu`:

```nu
nus activate nu | save --force ($nu.default-config-dir | path join nus.nu)
# in config.nu:
use ($nu.default-config-dir | path join nus.nu)
```

The file is the same for every nusage and every machine; in a checkout of this repository, `mise dot apply` links it into place with an autoloaded file that uses it, leaving `config.nu` alone.
Before each prompt, the environment mise resolves for the directory and `MISE_ENV` becomes an overlay, and the typed commands of its packages another, so leaving a project takes away everything they set; `$env.MISE_ENV = null` leaves an environment.
What is set at the prompt stays across directories, though a `PATH` set there hides mise's for the rest of the session, and `mise shell` works as it does with mise's own activation.
Take a variable away with `$env.NAME = null`, not `hide-env`, which Nushell undoes at the next change of environment.
A shell that starts with mise's environment already set has it taken out first; a script and `nu --mcp` keep the environment they started with.

## Development

The root includes `share/nusage.toml` for tool pins and the `nu` wrapper.
To upgrade Usage, set `vars.nusage_usage_version` there and run `mise run usage:sync`.
The root tests run `mise run usage:sync --check` to verify the CLI, source corpus and both Cargo lockfiles against that release.
External CLI specs and overlays live colocated inside their owning `bri` slices rather than in a central catalog.
The built `target/install/bin/nus` is on the development PATH; `//:build` refreshes it.

Link the development plugin with `mise plugins link nusage-graph ./graph/plugin`.
The first `mise tasks ls --all` refuses once while writing the graph.
Run it again to list the tasks.
Run `mise run //:build` to install the local binaries, then `mise install --monorepo` for the remaining tools.
The build runs `cargo build --workspace --locked` once and copies the workspace's binary artifacts from Cargo's JSON messages into `target/install/bin`, including Nushell plugins.
Mise tracks the Cargo workspace inputs and installed binaries so an unchanged build is skipped.
The local binaries are build products on PATH; `[deps.nus]` refreshes them through `//:build`.
The user-facing `share/nusage.toml` still installs the released tool. Run tasks normally:

```sh
mise run //crates/nusage-spec:check
```

Run the pipeline locally with `mise run ci` before pushing.
The first run is cold; reruns reuse the container and its warm tool and Cargo caches.

The environment plugin discovers `//graph/...:provider` tasks, runs them under Nu, and projects their records into ignored crate task fragments and `.mise/conf.d/_projects.toml`.
A changed project graph is written and the command refuses with `project graph changed; run the command again`; the next command reads it.
Mise caches the hook's result against provider input records in its env cache.
This needs a session key, supplied automatically by `mise activate` and inside `mise exec` and tasks.
A bare shell without activation recomputes the graph on every command.
Set `MISE_ENV_CACHE=0` to force a recompute; the plugin has no cache of its own.
`//graph:check` validates provider JSON Lines against the output contract through `nus validate` after the tool is built.

Each crate's check runs its tests, Clippy and documentation checks, with transitive Cargo inputs; the `nusage` crate's also holds `nus` to the fixtures.
`mise run //...:check` checks every project; `//:build` installs the distributed binaries.

Mr Boxington manages build targets under the ignored `.cache/mbx-targets` directory.
The repository's discovery exclusions, `target` among them, keep build artifacts out of the project graph.

Infrastructure tests are co-located `*_test.nu` suites run by Nutest; each config root owns its test task and declares its inputs:

```sh
mise run //:test
```

`//graph:test`, included in the root check, tests the affected-selection matrix in isolated JJ workspaces with independent Git baselines.
It inspects `--affected-json` and forgets each workspace and removes its temporary directory after success or failure.
