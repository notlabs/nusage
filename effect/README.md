# @notlabs/nusage

A typed [Effect](https://effect.website) client for `nus`.
Call a Nushell script as a TypeScript function with typed arguments, output and errors, or build a form for a task from what its header declares.

It needs `nus` on `PATH`, Node 22.19 or later, and Effect 4.

## Install

Every version of `nus` has an archive of the package. Take the one of the `nus` you run:

```sh
npm install https://github.com/notlabs/nusage/releases/download/client/v<version>/notlabs-nusage-<version>.tgz
npm install effect @effect/platform-node
```

A `nus` whose reports only say more than this client knows still works. One whose reports it would misread is a `VersionMismatch` that names it.

## Call a script

Take a script that declares its output and errors:

```nu
#!/usr/bin/env nus
#USAGE arg "<id>"
#USAGE output ("record<id: string>")"json" framing="json" default=#true
#NUSAGE nusage-error ("record<id: string>")"NotFound"
#NUSAGE nusage-error "Forbidden"
match $usage.args.id {
  "a1" => { {_tag: "Ok", value: {id: "a1"}} }
  "secret" => { {_tag: "Err", error: {_tag: "Forbidden", data: null}} }
  $id => { {_tag: "Err", error: {_tag: "NotFound", data: {id: $id}}} }
}
```

Generate a module from it:

```sh
npx nusage-effect generate scripts/lookup.nu --out src/scripts
```

`src/scripts/lookup.ts` then exports the function and a class for each error:

```ts
import { NodeRuntime, NodeServices } from "@effect/platform-node"
import { Nus } from "@notlabs/nusage"
import { Console, Effect, Layer } from "effect"
import { lookup } from "./scripts/lookup.ts"

lookup({ id: "a2" }).pipe(
  Effect.map(({ id }) => `found ${id}`),
  Effect.catchTag("NotFound", ({ data }) => Effect.succeed(`no ${data.id}`)),
  Effect.flatMap(Console.log),
  Effect.provide(Nus.layer().pipe(Layer.provide(NodeServices.layer))),
  NodeRuntime.runMain
)
```

| The script | The function |
| --- | --- |
| Exits with 0 | Succeeds with the decoded output |
| Fails with an error it declares | Fails with that error's class, by its tag |
| Does not take the arguments, or `nus` cannot run it | Fails with `NusFailure`, whose `reason` says why |
| Exits with 2, as `nus` does for arguments it refuses | The same |
| Crashes, or is killed | Dies with `ScriptCrash` |

Interrupting the function stops the script and what it started.
On Windows they are killed at once, without the time to clean up that a signal gives them elsewhere.

A duration is an Effect `Duration`, whichever unit its JSON Schema names. A file size is a number of bytes, and a date a string.

A script that reads declared input has a second parameter for it.
Give a directory with a `mod.nu` to get one module with a function for each command, and `--task <name>` for a Mise task.
Run the same command with `--check` in CI: it writes nothing, and fails when a script has changed since.
A module finds its script relative to itself, so keep the two in the same places when you compile or move them.

## Build a form

`Form.forTarget` gives a form for each command, with its fields in order. Each field has its `name` in the values, and in `param` its type, JSON Schema and Usage declaration, with the help text and choices.

```ts
import { Form } from "@notlabs/nusage"

const program = Effect.gen(function*() {
  const [form] = yield* Form.forTarget({ task: "deploy" })
  const checked = yield* Form.check(form!, { region: "eu", replicas: "three" })
  // checked.valid is false, and checked.issues names the field `replicas`
})
```

`nus explain` does the checking, so a form takes exactly what the command line does. `checked.draft` is what `Nus.plan` previews and `Nus.observe` runs.
`Form.initial` gives the default to fill a field in with. Text in a form is read as if typed on the command line, so `2024` can be a number. In a call to a generated function a string stays one.

## Read the reports

The `Nus` service has a method for each report: `model`, `explain`, `plan`, `inspect` and `observe`, which runs a script and streams its output.
Their types and schemas are under `Reports`, generated from the JSON Schemas in `crates/nusage/schemas`.

The options of a method are the flags of its command, generated from the Usage spec of `nus` itself:

```ts
nus.plan({ script: "deploy.nu" }, { args: ["eu"] }, { capability: ["env:DEPLOY_KEY"] })
```

Input that a script would refuse is a successful `explain` with `valid: false`, not a failure.
Drafts and contexts, which can hold secrets, reach `nus` in files only their owner can read, never on its command line. On Windows, whoever can read your temporary folder can read them. Words given as `args` and other options do appear there.
The arguments of a script that runs do too. A script reads its secrets from `$env`. A Mise task lists them in its `secrets`, and a script that runs without Mise declares each as `nusage-require "env:NAME" secret=#true`.

## Limits

- A script prints a duration as a JSON number. One of more than 2^53 nanoseconds, about 104 days, can come back a few nanoseconds off. As an argument it is exact.
- An integer beyond 2^53 is more than a JavaScript number holds exactly. A script that prints one fails with `OutOfDate`.
- A Mise task's dependencies print to the same output before it does. JSON is read from the last line then, but text and JSON lines come with what they printed, unless they have `silent = "stdout"`.
- TypeScript finds a flag the script no longer has only in arguments written out in the call. `nus` refuses it in any other.
- Where a script prints either a number or a duration, JSON does not tell which it is, so it decodes as the type its annotation names first.
- Standard input whose annotation has a duration, file size, date or binary has no JSON form in `nus`, and generating a module for it fails. Declare the input with a JSON Schema instead, which names the unit.
- A flag that is accepted only before a subcommand is not a parameter of that subcommand's function.

## Develop

The checks run the `nus` built from the same checkout:

```sh
mise run //effect:check
mise run //effect:generate   # after a change to a JSON Schema, a flag of nus or a test script
```
