/** The `nus` built from this checkout: every test runs it, and none replays what it once printed. */
import { NodeServices } from "@effect/platform-node"
import { Effect, Layer, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { join } from "node:path"
import { Nus, type Options } from "@notlabs/nusage"

export const command = join(import.meta.dirname, "../../target/install/bin/nus")
export const scripts = join(import.meta.dirname, "scripts")

export const layer = (options?: Options) =>
  Nus.layer({ command, ...options }).pipe(Layer.provideMerge(NodeServices.layer))

/** The same `nus`, with what it is started with recorded first. */
export const recording = (record: (command: ChildProcess.StandardCommand) => void) => {
  const spawner = Layer.effect(
    ChildProcessSpawner.ChildProcessSpawner,
    Effect.map(ChildProcessSpawner.ChildProcessSpawner, (real) =>
      ChildProcessSpawner.make((started) => {
        if (ChildProcess.isStandardCommand(started)) record(started)
        return real.spawn(started)
      }))
  )
  return Nus.layer({ command }).pipe(Layer.provide(spawner), Layer.provideMerge(NodeServices.layer))
}

/**
 * The same `nus` as another version of it would act: started with other arguments, or with each
 * JSON document it prints rewritten.
 */
export const altered = (alter: {
  readonly args?: (args: ReadonlyArray<string>) => ReadonlyArray<string>
  readonly report?: (report: any) => unknown
}) => {
  const spawner = Layer.effect(
    ChildProcessSpawner.ChildProcessSpawner,
    Effect.map(ChildProcessSpawner.ChildProcessSpawner, (real) =>
      ChildProcessSpawner.make((started) => {
        if (!ChildProcess.isStandardCommand(started)) return real.spawn(started)
        const args = started.args.map(String)
        // The version is asked for to name it, which every version answers.
        if (args[0] === "--version") return real.spawn(started)
        const { report } = alter
        return Effect.map(
          real.spawn(ChildProcess.make(started.command, alter.args?.(args) ?? args, started.options)),
          (handle) =>
            report === undefined ? handle : ChildProcessSpawner.makeHandle({
              ...handle,
              stdout: rewrite(handle.stdout, args[0] === "observe", report)
            })
        )
      }))
  )
  return Nus.layer({ command }).pipe(Layer.provide(spawner), Layer.provideMerge(NodeServices.layer))
}

const rewrite = <E>(stdout: Stream.Stream<Uint8Array, E>, lines: boolean, report: (report: any) => unknown) => {
  const text = stdout.pipe(Stream.decodeText())
  const documents = lines
    ? text.pipe(Stream.splitLines, Stream.filter((line) => line !== ""))
    : Stream.fromEffect(Stream.mkString(text)).pipe(Stream.filter((document) => document !== ""))
  return documents.pipe(
    Stream.map((document) => `${JSON.stringify(report(JSON.parse(document)))}\n`),
    Stream.encodeText
  )
}
