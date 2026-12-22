# @notlabs/nusage

A typed [Effect](https://effect.website) client for `nus`.
Call a Nushell script as a TypeScript function with typed arguments, output and errors, or build a form for a task from what its header declares.

It needs `nus` on `PATH`, Node 22.19 or later, and Effect 4.

## Install

Every nusage release carries the package as an archive. Take the one of the `nus` you run:

```sh
npm install https://github.com/notlabs/nusage/releases/download/v<version>/notlabs-nusage-<version>.tgz
npm install effect @effect/platform-node
```

The two change together. A `nus` whose reports this client does not read is a `VersionMismatch` that names it.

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
| Crashes, or is killed | Dies with `ScriptCrash` |

Interrupting the function stops the script and what it started.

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

## Read the reports

The `Nus` service has a method for each report: `model`, `explain`, `plan`, `inspect` and `observe`, which runs a script and streams its output.
Their types and schemas are under `Reports`, generated from the JSON Schemas in `crates/nusage/schemas`.

Input that a script would refuse is a successful `explain` with `valid: false`, not a failure.
Drafts and contexts, which can hold secrets, reach `nus` in files only their owner can read, never on its command line. Words given as `args` do appear there.

## Limits

- Durations are nanoseconds and file sizes are bytes, both as numbers. JavaScript holds those exactly up to 2^53, which is about 104 days, and a larger one fails to decode.
- A parameter that takes JSON with a duration, file size, date or binary inside has no JSON form in `nus`, and generating a module for it fails.
- A flag that is accepted only before a subcommand is not a parameter of that subcommand's function.

## Develop

The checks run the `nus` built from the same checkout:

```sh
mise run //effect:check
mise run //effect:generate   # after a change to a JSON Schema or a test script
```
