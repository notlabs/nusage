/** Runs a script as the function a generated module declares: `nusage-effect` writes the definitions. */
import { Data, Effect, Result, Schema, Stream } from "effect"
import { Base64 } from "effect/encoding"
import { type Fields, toDraft, type Values } from "./Field.ts"
import { Nus, NusFailure, OutOfDate, rejected, type Target } from "./Nus.ts"
import type { Draft, ObserveEvent } from "./reports/index.ts"

export type Framing = "text" | "json" | "jsonl"

/** The error classes of a script, each under the tag the script declares. */
export type Errors = { readonly [tag: string]: Schema.Decoder<{ readonly _tag: string }> }

export interface Definition<Output, E extends Errors> extends Fields {
  readonly target: Target
  /** The flags that ask for the output, for a script that prints another by default. */
  readonly selects?: ReadonlyArray<Draft.Occurrence> | undefined
  readonly output: { readonly framing: Framing; readonly schema: Schema.Decoder<Output> }
  /** How standard input is written, for a script that declares one. */
  readonly input?: Framing | undefined
  readonly errors: E
}

/**
 * The script crashed or was killed, or broke its own header. No caller can act on that, so it
 * is a defect.
 */
export class ScriptCrash extends Data.TaggedError("ScriptCrash")<{
  readonly script: string
  readonly exitCode: number
  readonly signal: number | null
  readonly stderr: string
}> {
  override get message() {
    const how = this.signal === null ? `exited with ${this.exitCode}` : `was killed by signal ${this.signal}`
    return [`${this.script} ${how}`, this.stderr.trim()].filter((part) => part !== "").join("\n")
  }
}

type Finished = Extract<ObserveEvent.ObserveEvent, { readonly event: "finished" }>
type Chunk = Extract<ObserveEvent.ObserveEvent, { readonly base64: string }>

interface Run {
  readonly stdout: Array<Chunk>
  readonly stderr: Array<Chunk>
  finished: Finished | undefined
}

const text = (chunks: ReadonlyArray<Chunk>) => {
  const decoder = new TextDecoder()
  return chunks.map(({ base64 }) => decoder.decode(Result.getOrThrow(Base64.decode(base64)), { stream: true })).join("") +
    decoder.decode()
}

const lines = (text: string) => text.split("\n").filter((line) => line.trim() !== "")

const encode = (framing: Framing, input: Schema.Json) => {
  if (framing === "text") return String(input)
  return framing === "jsonl" && Array.isArray(input)
    ? input.map((line) => JSON.stringify(line)).join("\n")
    : JSON.stringify(input)
}

const parse = (framing: Framing, output: string): unknown => {
  if (framing === "text") return output
  return framing === "jsonl" ? lines(output).map((line) => JSON.parse(line)) : JSON.parse(output)
}

/** The declared error a script ended with, which nus prints after whatever the script wrote. */
const declaredError = (stderr: string): { readonly _tag: string; readonly data?: unknown } | undefined => {
  for (const line of lines(stderr).reverse()) {
    try {
      const value = JSON.parse(line)
      if (value?._tag === "Err" && typeof value.error?._tag === "string") return value.error
    } catch {
      // Not every line on stderr is nus's.
    }
  }
  return undefined
}

export const make = <Output, E extends Errors>(definition: Definition<Output, E>) => {
  const { errors, input: inputFraming, output, selects = [], target } = definition
  const script = "task" in target ? target.task : String(target.script).split("/").at(-1)!
  const name = [script, ...definition.command].join(" ")
  const outOfDate = (what: string) =>
    new NusFailure({
      reason: new OutOfDate({ message: `${name} ${what}. Generate its module again with nusage-effect.` })
    })
  const decode = Schema.decodeUnknownEffect(output.schema)

  return Effect.fn(name)(function*(args: Values = {}, input?: Schema.Json) {
    const nus = yield* Nus
    const draft = toDraft(definition, args)
    const { finished, ...run } = yield* nus.observe(
      target,
      { draft: { ...draft, fields: [...selects, ...draft.fields] } },
      input === undefined || inputFraming === undefined ? {} : { stdin: encode(inputFraming, input) }
    ).pipe(Stream.runFold((): Run => ({ stdout: [], stderr: [], finished: undefined }), (run, event) => {
      if (event.event === "finished") run.finished = event
      else if (event.event !== "started") run[event.event].push(event)
      return run
    }))
    const stderr = text(run.stderr)
    const crash = Effect.suspend(() =>
      Effect.die(
        new ScriptCrash({ script: name, exitCode: finished?.exit_code ?? 1, signal: finished?.signal ?? null, stderr })
      )
    )

    const failure = finished?.failure
    if (failure?.kind === "validation" || failure?.kind === "spawn" || failure?.kind === "observe") {
      return yield* rejected(failure.message)
    }
    if (failure?.kind === "typed_error") {
      const error = declaredError(stderr)
      if (error === undefined) return yield* crash
      const schema = Object.hasOwn(errors, error._tag) ? errors[error._tag] : undefined
      if (schema === undefined) return yield* outOfDate(`failed with ${error._tag}, which its module does not declare`)
      return yield* Schema.decodeUnknownEffect(schema)(error).pipe(
        Effect.mapError(({ message }) => outOfDate(`failed with another ${error._tag} than its module declares: ${message}`)),
        Effect.flatMap((error) => Effect.fail(error as E[keyof E]["Type"]))
      )
    }
    if (finished?.reason === "exited" && finished.exit_code === 2) return yield* rejected(stderr)
    if (finished?.reason !== "exited" || finished.exit_code !== 0) return yield* crash

    const printed = text(run.stdout)
    const value = yield* Effect.try({
      try: () => parse(output.framing, printed),
      catch: () => outOfDate(`did not print ${output.framing}`)
    })
    return yield* Effect.mapError(
      decode(value),
      ({ message }) => outOfDate(`printed another value than its module declares: ${message}`)
    )
  })
}
