import { assert, describe, it } from "@effect/vitest"
import { NodeServices } from "@effect/platform-node"
import { Effect, FileSystem, Path, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { delimiter, join } from "node:path"
import { pathToFileURL } from "node:url"
import { Nus } from "@notlabs/nusage"
import { CannotGenerate, modules } from "@notlabs/nusage/generate"
import { command, layer, scripts } from "./support.ts"

const here = join(import.meta.dirname, "..")

const run = Effect.fnUntraced(function*(program: string, args: ReadonlyArray<string>) {
  const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
  const child = yield* spawner.spawn(ChildProcess.make(program, args, { cwd: here, stdin: "ignore" }))
  const [output, code] = yield* Effect.all(
    [Stream.mkString(Stream.decodeText(child.all)), child.exitCode],
    { concurrency: "unbounded" }
  )
  return { output, code: Number(code) }
}, Effect.scoped)

const cli = (...args: ReadonlyArray<string>) => run(process.execPath, ["src/bin.ts", "generate", "--nus", command, ...args])

/** A script of the tests, without the lines that match. */
const without = Effect.fnUntraced(function*(directory: string, name: string, removed?: RegExp) {
  const fs = yield* FileSystem.FileSystem
  const text = yield* fs.readFileString(join(scripts, "lookup.nu"))
  const lines = text.split("\n")
  const kept = removed === undefined ? lines : lines.filter((line) => !removed.test(line))
  if (removed !== undefined) assert.isBelow(kept.length, lines.length)
  yield* fs.writeFileString(join(directory, `${name}.nu`), kept.join("\n"))
  return join(directory, `${name}.nu`)
})

describe("nusage-effect generate", () => {
  it.live("breaks the build of a caller whose flag or error the script no longer has", () =>
    Effect.gen(function*() {
      const fs = yield* FileSystem.FileSystem
      // Inside the package, so the modules import it by name as an installed one is.
      const directory = yield* fs.makeTempDirectoryScoped({ directory: join(here, "test"), prefix: ".callers-" })
      const written = yield* modules({
        out: directory,
        scripts: [
          yield* without(directory, "whole"),
          yield* without(directory, "flagless", /--times/),
          yield* without(directory, "errorless", /NotFound/)
        ]
      })
      yield* Effect.forEach(written, ({ file, source }) => fs.writeFileString(join(directory, file), source))
      yield* Effect.forEach(["whole", "flagless", "errorless"], (name) =>
        fs.writeFileString(
          join(directory, `calls-${name}.ts`),
          `import { Effect } from "effect"
import { ${name} } from "./${name}.ts"
export const call = ${name}({ id: "a1", times: 2 }).pipe(
  Effect.map(({ id }) => id),
  Effect.catchTag("NotFound", ({ data }) => Effect.succeed(data.id))
)
`
        ))
      yield* fs.writeFileString(
        join(directory, "tsconfig.json"),
        JSON.stringify({
          extends: "../../tsconfig.json",
          files: ["calls-whole.ts", "calls-flagless.ts", "calls-errorless.ts"],
          include: []
        })
      )

      const { code, output } = yield* run(process.execPath, [join(here, "node_modules/typescript/bin/tsc"), "-p", directory, "--pretty", "false"])
      assert.notStrictEqual(code, 0)
      const errors = output.split("\n").filter((line) => line.includes("error TS"))
      const files = errors.map((line) => /([\w-]+)\.ts\(/.exec(line)?.[1])
      assert.sameMembers([...new Set(files)], ["calls-flagless", "calls-errorless"], output)
      assert.include(errors.find((line) => line.includes("calls-flagless")), "times")
      assert.include(errors.find((line) => line.includes("calls-errorless")), "NotFound")
    }).pipe(Effect.scoped, Effect.provide(layer())))

  it.live("writes modules, and with --check only says which are out of date", () =>
    Effect.gen(function*() {
      const fs = yield* FileSystem.FileSystem
      const directory = yield* fs.makeTempDirectoryScoped()
      const script = yield* without(directory, "lookup")
      const target = [script, "--out", directory] as const

      const missing = yield* cli(...target, "--check")
      assert.notStrictEqual(missing.code, 0)
      assert.include(missing.output, "lookup.ts")
      assert.isFalse(yield* fs.exists(join(directory, "lookup.ts")))

      assert.strictEqual((yield* cli(...target)).code, 0)
      assert.deepInclude(yield* cli(...target, "--check"), { code: 0 })

      // As Git checks both out on Windows.
      for (const file of [script, join(directory, "lookup.ts")]) {
        const text = yield* fs.readFileString(file)
        yield* fs.writeFileString(file, text.replace(/\r?\n/g, "\r\n"))
      }
      assert.deepInclude(yield* cli(...target, "--check"), { code: 0 })

      yield* without(directory, "lookup", /--times/)
      const stale = yield* cli(...target, "--check")
      assert.notStrictEqual(stale.code, 0)
      assert.include(stale.output, "out of date")
    }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)))

  it.live("refuses what it cannot type", () =>
    Effect.gen(function*() {
      const fs = yield* FileSystem.FileSystem
      const directory = yield* fs.makeTempDirectoryScoped()
      const script = join(directory, "since.nu")
      yield* fs.writeFileString(
        script,
        `#!/usr/bin/env nus
#NUSAGE nusage-input ("record<since: datetime>")"range" framing="json" required=#true
$in.since
`
      )
      const failure = yield* Effect.flip(modules({ scripts: [script], out: directory }))
      assert.instanceOf(failure, CannotGenerate)
      assert.include(failure.message, "record<since: datetime>")
    }).pipe(Effect.scoped, Effect.provide(layer())))

  // Only Windows has drives and shares. Elsewhere there is a relative path between any two files.
  it.live.runIf(process.platform === "win32")("refuses a script that no relative path leads to", () =>
    Effect.gen(function*() {
      const failure = yield* Effect.flip(modules({ scripts: [join(scripts, "lookup.nu")], out: "\\\\server\\share" }))
      assert.instanceOf(failure, CannotGenerate)
      assert.include(failure.message, "lookup.nu")
    }).pipe(Effect.provide(layer())))
})

describe("a Mise task", () => {
  it.live("is called as a script is, whatever its dependencies print and else has its name", () =>
    Effect.gen(function*() {
      const fs = yield* FileSystem.FileSystem
      const path = yield* Path.Path
      const directory = yield* Effect.flatMap(fs.makeTempDirectoryScoped(), fs.realPath)
      yield* fs.makeDirectory(path.join(directory, "mise-tasks"))
      // This project has no tools of its own, and the nu in PATH can be a shim that only this
      // repository has a version for.
      const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
      const nu = yield* spawner.string(ChildProcess.make("nu", ["-n", "-c", "$nu.current-exe"], { cwd: here, stdin: "ignore" }))
      yield* fs.writeFileString(
        path.join(directory, "mise.toml"),
        `[env]
_.path = [${JSON.stringify(path.dirname(nu.trim()))}]
[tasks."warm:up"]
run = "echo up"
[tasks."warm:down"]
run = "echo down"
`
      )
      const task = path.join(directory, "mise-tasks/greet")
      yield* fs.writeFileString(
        task,
        `#!/usr/bin/env nus
#MISE description="Greet someone"
#MISE depends=["warm:up", "warm:down"]
#USAGE arg "<name>"
#USAGE output ("record<greeting: string>")"json" framing="json" default=#true
#NUSAGE nusage-error ("record<name: string>")"Unknown"
if $usage.args.name == "nobody" {
    {_tag: "Err", error: {_tag: "Unknown", data: {name: "nobody"}}}
} else {
    {_tag: "Ok", value: {greeting: $"Hello, ($usage.args.name)"}}
}
`
      )
      yield* fs.chmod(task, 0o755)
      yield* fs.makeDirectory(path.join(directory, "greet"))
      yield* fs.writeFileString(path.join(directory, "greet/mod.nu"), "#!/usr/bin/env nus\n#USAGE about \"Not the task\"\n")

      const inProject = layer({
        cwd: directory,
        env: {
          MISE_TRUSTED_CONFIG_PATHS: directory,
          MISE_CEILING_PATHS: path.dirname(directory),
          MISE_CONFIG_DIR: path.join(directory, "config"),
          MISE_GLOBAL_CONFIG_FILE: path.join(directory, "config/mise.toml"),
          PATH: `${path.dirname(command)}${delimiter}${process.env["PATH"]}`
        }
      })
      const out = yield* fs.makeTempDirectoryScoped({ directory: path.join(here, "test"), prefix: ".callers-" })
      const [module] = yield* Effect.provide(modules({ tasks: ["greet"], out }), inProject)
      assert.strictEqual(module?.file, "greet.ts")
      yield* fs.writeFileString(path.join(out, "greet.ts"), module!.source)
      const { greet } = yield* Effect.promise(() => import(pathToFileURL(path.join(out, "greet.ts")).href))
      const call = (name: string): Effect.Effect<unknown, { readonly _tag: string; readonly data?: unknown }, Nus> => greet({ name })
      yield* Effect.gen(function*() {
        assert.deepStrictEqual(yield* call("Ada"), { greeting: "Hello, Ada" })
        const unknown = yield* Effect.flip(call("nobody"))
        assert.deepStrictEqual([unknown._tag, unknown.data], ["Unknown", { name: "nobody" }])
      }).pipe(Effect.provide(inProject))
    }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)))
})
