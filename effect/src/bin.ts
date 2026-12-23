#!/usr/bin/env node
import { NodeRuntime, NodeServices } from "@effect/platform-node"
import { Console, Data, Effect, FileSystem, Option, Path } from "effect"
import { Argument, Command, Flag } from "effect/cli"
import { readFileSync } from "node:fs"
import { modules } from "./generate.ts"
import { Nus } from "./Nus.ts"

const { version } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"))

class Stale extends Data.TaggedError("Stale")<{ readonly message: string }> {}

const generate = Command.make("generate", {
  scripts: Argument.String("script").pipe(
    Argument.withDescription("A script, or a directory of scripts with a mod.nu"),
    Argument.variadic()
  ),
  tasks: Flag.String("task").pipe(
    Flag.withDescription("A public Mise task; repeat it for several"),
    Flag.atLeast(0)
  ),
  out: Flag.String("out").pipe(Flag.withDescription("Directory to write a module per target to")),
  check: Flag.Boolean("check").pipe(
    Flag.withDescription("Write nothing, and fail when a module is missing or out of date"),
    Flag.withDefault(false)
  ),
  nus: Flag.String("nus").pipe(Flag.withDescription("The nus to run, if not the one in PATH"), Flag.optional)
}, Effect.fn(function*({ check, nus, out, scripts, tasks }) {
  const fs = yield* FileSystem.FileSystem
  const path = yield* Path.Path
  const written = yield* modules({ scripts, tasks, out }).pipe(
    Effect.provide(Nus.layer({ command: Option.getOrUndefined(nus) }))
  )
  const stale = yield* Effect.filter(written, ({ file, source }) =>
    fs.readFileString(path.join(out, file)).pipe(
      // Git checks a module out with CRLF on Windows, unless it is told not to.
      Effect.map((present) => present.replaceAll("\r\n", "\n") !== source),
      Effect.catch(() => Effect.succeed(true))
    ))
  if (check) {
    if (stale.length === 0) return
    const files = stale.map(({ file }) => path.join(out, file)).join(", ")
    return yield* new Stale({ message: `out of date: ${files}\nRun the same command without --check.` })
  }
  yield* fs.makeDirectory(out, { recursive: true })
  yield* Effect.forEach(stale, ({ file, source }) => fs.writeFileString(path.join(out, file), source))
  yield* Effect.forEach(written, ({ file }) => Console.log(path.join(out, file)))
})).pipe(
  Command.withDescription("Write a typed function for each command of the scripts and tasks"),
  Command.withExamples([{
    command: "nusage-effect generate scripts/lookup.nu --out src/scripts",
    description: "Write src/scripts/lookup.ts, which exports lookup"
  }])
)

Command.make("nusage-effect").pipe(
  Command.withDescription("Typed Effect functions from Nushell scripts"),
  Command.withSubcommands([generate]),
  Command.run({ version }),
  Effect.provide(NodeServices.layer),
  NodeRuntime.runMain
)
