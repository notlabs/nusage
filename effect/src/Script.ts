/** Runs a script as the function a generated module declares: `nusage-effect` writes the definitions. */
import { Data, Effect, Result, Schema, SchemaTransformation, Stream } from "effect"
import { Base64 } from "effect/encoding"
import { type Fields, float as floatText, toDraft, type Values } from "./Field.ts"
import { Nus, NusFailure, OutOfDate, rejected, type Target } from "./Nus.ts"
import type { Draft, ObserveEvent } from "./reports/index.ts"

export type Framing = "text" | "json" | "jsonl"

/** The error classes of a script, each under the tag the script declares. */
export type Errors = { readonly [tag: string]: Schema.Decoder<{ readonly _tag: string }> }

/** The units of the `x-nu` dialect. */
const nanosIn = {
  ns: 1n,
  us: 1_000n,
  ms: 1_000_000n,
  sec: 1_000_000_000n,
  min: 60_000_000_000n,
  hr: 3_600_000_000_000n,
  day: 86_400_000_000_000n,
  wk: 604_800_000_000_000n
}

/** A duration, which a script reads and prints as a number of the unit its JSON Schema names. */
export const duration = (unit: keyof typeof nanosIn) => {
  const size = nanosIn[unit]
  return Schema.Finite.pipe(
    Schema.decodeTo(
      Schema.DurationFromNanos,
      SchemaTransformation.transform({
        decode: (value: number) =>
          Number.isInteger(value) ? BigInt(value) * size : BigInt(Math.round(value * Number(size))),
        encode: (nanos: bigint) => nanos % size === 0n ? Number(nanos / size) : Number(nanos) / Number(size)
      })
    )
  )
}

// The way JSON has to write a number as it is given, which TypeScript does not declare yet.
const { rawJSON } = JSON as unknown as { readonly rawJSON: (text: string) => unknown }

/** A float on standard input, written `1.0`: Nushell reads `1` as an integer, and does not take one for a float. */
export const float = Schema.Unknown.pipe(
  Schema.decodeTo(
    Schema.Finite,
    SchemaTransformation.transform({
      decode: Number,
      encode: (value: number): unknown => Number.isFinite(value) ? rawJSON(floatText(value)) : value
    })
  )
)

export interface Definition<Output, Input, E extends Errors> extends Fields {
  readonly target: Target
  /** The flags that ask for the output, for a script that prints another by default. */
  readonly selects?: ReadonlyArray<Draft.Occurrence> | undefined
  readonly output: { readonly framing: Framing; readonly schema: Schema.Decoder<Output> }
  /** What standard input holds, for a script that declares one. */
  readonly input?: { readonly framing: Framing; readonly schema: Schema.Codec<Input, unknown> } | undefined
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

const print = (framing: Framing, input: unknown) => {
  if (framing === "text") return String(input)
  return framing === "jsonl" && Array.isArray(input)
    ? input.map((line) => JSON.stringify(line)).join("\n")
    : JSON.stringify(input)
}

const parse = (framing: Framing, output: string): unknown => {
  if (framing === "text") return output
  return framing === "jsonl" ? lines(output).map((line) => JSON.parse(line)) : JSON.parse(output)
}

/**
 * The declared error a script ended with, which nus prints last. It is on the line the script was
 * writing, if that had no end.
 */
const declaredError = (stderr: string): { readonly _tag: string; readonly data?: unknown } | undefined => {
  for (const line of lines(stderr).reverse()) {
    for (let at = line.indexOf(envelope); at >= 0; at = line.indexOf(envelope, at + 1)) {
      try {
        const { error } = JSON.parse(line.slice(at))
        if (typeof error?._tag === "string") return error
      } catch {
        // The script wrote the same.
      }
    }
  }
  return undefined
}
const envelope = `{"_tag":"Err","error":`

export const make = <Output, Input, E extends Errors>(definition: Definition<Output, Input, E>) => {
  const { errors, input: declared, output, selects = [], target } = definition
  const script = "task" in target ? target.task : String(target.script).split("/").at(-1)!
  const name = [script, ...definition.command].join(" ")
  const outOfDate = (what: string) =>
    new NusFailure({
      reason: new OutOfDate({
        message: `${name} ${what}. If the script has changed, generate its module again with nusage-effect.`
      })
    })
  const decode = Schema.decodeUnknownEffect(output.schema)
  // Which values it takes is for nus to check, which says where one is wrong.
  const encode = declared && ((input: Input) =>
    Schema.encodeEffect(declared.schema, { disableChecks: true })(input).pipe(
      Effect.mapBoth({
        onFailure: ({ message }) => rejected(message),
        onSuccess: (value) => ({ stdin: print(declared.framing, value) })
      })
    ))

  return Effect.fn(name)(function*(args: Values = {}, input?: Input) {
    const nus = yield* Nus
    const draft = toDraft(definition, args, "string")
    const { finished, ...run } = yield* nus.observe(
      target,
      { draft: { ...draft, fields: [...selects, ...draft.fields] } },
      input === undefined || encode === undefined ? {} : yield* encode(input)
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
    if (finished?.reason === "exited" && finished.exit_code === 2) {
      return yield* rejected(stderr.trim() || `${name} exited with 2`)
    }
    if (finished?.reason !== "exited" || finished.exit_code !== 0) return yield* crash

    const printed = text(run.stdout)
    const value = yield* Effect.try({
      try: () => {
        try {
          return parse(output.framing, printed)
        } catch (error) {
          // Mise puts what the tasks it depends on print before what the task does.
          const last = lines(printed).at(-1)
          if (!("task" in target) || output.framing !== "json" || last === undefined) throw error
          return parse(output.framing, last)
        }
      },
      catch: () => outOfDate(`did not print ${output.framing}`)
    })
    return yield* Effect.mapError(
      decode(value),
      ({ message }) => outOfDate(`printed another value than its module declares: ${message}`)
    )
  })
}
