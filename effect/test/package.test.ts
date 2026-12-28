import { assert, describe, it } from "@effect/vitest"
import { NodeServices } from "@effect/platform-node"
import { Effect, FileSystem } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { join } from "node:path"
import { Reports } from "@notlabs/nusage"
import { command, scripts } from "./support.ts"

const here = join(import.meta.dirname, "..")

describe("the archive of a release", () => {
  it.live("works where it is installed", () =>
    Effect.gen(function*() {
      const fs = yield* FileSystem.FileSystem
      const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
      const run = (cwd: string, program: string, ...args: ReadonlyArray<string>) =>
        spawner.string(ChildProcess.make(program, args, { cwd, stdin: "ignore" }), { includeStderr: true })

      const project = yield* fs.makeTempDirectoryScoped()
      const archive = join(project, "client.tgz")
      yield* run(here, "pnpm", "pack", "--out", archive)

      // As a package manager lays it out, beside the peers this checkout has.
      const installed = join(project, "node_modules/@notlabs/nusage")
      yield* fs.makeDirectory(installed, { recursive: true })
      yield* run(project, "tar", "-xzf", archive, "-C", installed, "--strip-components=1")
      yield* fs.symlink(join(here, "node_modules/effect"), join(project, "node_modules/effect"))
      yield* fs.symlink(join(here, "node_modules/@effect"), join(project, "node_modules/@effect"))
      yield* fs.writeFileString(join(project, "package.json"), JSON.stringify({ type: "module" }))
      yield* fs.copyFile(join(scripts, "lookup.nu"), join(project, "lookup.nu"))

      const { bin } = JSON.parse(yield* fs.readFileString(join(installed, "package.json")))
      yield* run(project, process.execPath, join(installed, bin["nusage-effect"]), "generate", "lookup.nu", "--out", ".", "--nus", command)
      yield* fs.writeFileString(
        join(project, "call.ts"),
        `import { NodeServices } from "@effect/platform-node"
import { Nus } from "@notlabs/nusage"
import { Model } from "@notlabs/nusage/reports"
import { Effect, Layer } from "effect"
import { lookup } from "./lookup.ts"
const layer = Nus.layer({ command: ${JSON.stringify(command)} }).pipe(Layer.provide(NodeServices.layer))
const { id } = await Effect.runPromise(Effect.provide(lookup({ id: "a1" }), layer))
console.log(id, Model.schemaVersion)
`
      )
      assert.strictEqual((yield* run(project, process.execPath, "call.ts")).trim(), `a1 ${Reports.Model.schemaVersion}`)
    }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)))
})
