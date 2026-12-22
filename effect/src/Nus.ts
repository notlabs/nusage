/**
 * Nushell scripts with typed headers, as `nus` reports on them.
 *
 * `Nus` runs the command and decodes what it prints with the schemas in `./reports`, which are
 * generated from the ones nus publishes.
 */
import { Context, Duration, Effect, Fiber, FileSystem, Layer, Path, Schema, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import * as Reports from "./reports/index.ts"

/** A script file, a directory of scripts or a Usage KDL file; or a public Mise task by name. */
export type Target = { readonly script: string | URL } | { readonly task: string }

/**
 * Command line words as typed, or a draft's fields. A draft reaches nus in a file only its owner
 * reads. A script that runs has the values on its own command line either way.
 */
export type Input = { readonly args: ReadonlyArray<string> } | { readonly draft: Reports.Draft.Draft }

export interface ReportOptions {
  /**
   * What nus should take from its host instead of finding out: task info, template and tool facts.
   * It can hold secrets, so it reaches nus in a file only its owner reads, never on the command line.
   */
  readonly context?: Reports.Context.Context | undefined
}

export interface ObserveOptions extends ReportOptions {
  /** What the script reads from standard input. It reads nothing by default. */
  readonly stdin?: string | undefined
  /** Stop the process group after this long. */
  readonly timeout?: Duration.Input | undefined
}

/** `nus` did not start, or its input could not be written. */
export class Unavailable extends Schema.TaggedError<Unavailable>()("Unavailable", {
  command: Schema.String,
  cause: Schema.Defect()
}) {
  override get message() {
    return `cannot run ${this.command}: ${this.cause instanceof Error ? this.cause.message : String(this.cause)}`
  }
}

/** `nus` ran and refused: no such script, a header it cannot read, or input the script does not take. */
export class Rejected extends Schema.TaggedError<Rejected>()("Rejected", {
  message: Schema.String,
  /** What is wrong with each field, when nus refused a draft. */
  diagnostics: Schema.Array(Reports.ExplainReport.ExplainDiagnostic)
}) {}

/** This client and the `nus` it runs are of different versions. */
export class VersionMismatch extends Schema.TaggedError<VersionMismatch>()("VersionMismatch", {
  report: Schema.String,
  /** The `schema_version` this client reads. */
  expected: Schema.Int,
  /** The one `nus` wrote; `null` from a version that wrote none, or does not know the request. */
  found: Schema.NullOr(Schema.Json),
  /** What `nus --version` prints. */
  version: Schema.String
}) {
  override get message() {
    const found = this.found === null ? "does not write one" : `writes ${JSON.stringify(this.found)}`
    return `${this.version} is not the version this client is for: it reads schema_version ${this.expected} of the ${this.report} report, and nus ${found}. Install the client from the release nus came from.`
  }
}

/** `nus` wrote a report that does not match its schema. */
export class InvalidReport extends Schema.TaggedError<InvalidReport>()("InvalidReport", {
  report: Schema.String,
  cause: Schema.Defect()
}) {
  override get message() {
    return `the ${this.report} report does not match its schema: ${
      this.cause instanceof Error ? this.cause.message : String(this.cause)
    }`
  }
}

/** The script and the function generated from it have drifted apart. */
export class OutOfDate extends Schema.TaggedError<OutOfDate>()("OutOfDate", {
  message: Schema.String
}) {}

/**
 * The caller, the client and `nus` disagree. `reason` says how; `Effect.catchReason` handles one.
 */
export class NusFailure extends Schema.TaggedError<NusFailure>()("NusFailure", {
  reason: Schema.Union([Unavailable, Rejected, VersionMismatch, InvalidReport, OutOfDate])
}) {
  override get message() {
    return this.reason.message
  }
}

export interface Options {
  /** The `nus` to run: a path, or a name to look up in `PATH`. */
  readonly command?: string | undefined
  /** Where it runs, and what relative script paths start from. */
  readonly cwd?: string | undefined
  /** Variables to add to this process's environment. */
  readonly env?: Record<string, string> | undefined
}

/** What nus says of input it refused, one line a field when it refused a draft. */
export const rejected = (message: string): NusFailure => {
  const [, json] = /^(?:nus: )?invalid draft: (\[.*\])\s*$/s.exec(message) ?? []
  const diagnostics = json === undefined ? undefined : readDiagnostics(json)
  return new NusFailure({
    reason: diagnostics?._tag === "Some"
      ? new Rejected({
        message: diagnostics.value.map(({ code, message, path }) =>
          code === "unknown_field" && path ? `${message}: ${path.at(-1)}` : message
        ).join("\n"),
        diagnostics: diagnostics.value
      })
      : new Rejected({ message: message.trim().replace(/^nus: /, ""), diagnostics: [] })
  })
}
const readDiagnostics = Schema.decodeUnknownOption(
  Schema.fromJsonString(Schema.Array(Reports.ExplainReport.ExplainDiagnostic))
)

/** A signal reaches nus first, which passes it on and gives the script this long to act on it. */
const stopping = { killSignal: "SIGTERM", forceKillAfter: "5 seconds" } as const

export class Nus extends Context.Service<Nus, {
  /** Every command of a target with its parameters, outputs and errors: enough to build a form. */
  model(target: Target, options?: ReportOptions): Effect.Effect<Reports.Model.Model, NusFailure>
  /**
   * How the target would read the input, without running it. Input it would refuse is explained,
   * with `valid: false` and diagnostics, not failed.
   */
  explain(
    target: Target,
    input: Input,
    options?: ReportOptions
  ): Effect.Effect<Reports.ExplainReport.ExplainReport, NusFailure>
  /** What running the script would do: effects, requirements and the program left to run. */
  plan(target: Target, input: Input, options?: ReportOptions): Effect.Effect<Reports.PlanReport.PlanReport, NusFailure>
  /** The calls a script makes and the findings on it. */
  inspect(script: string | URL, options?: ReportOptions): Effect.Effect<Reports.Inspection.Inspection, NusFailure>
  /**
   * Runs the target and streams its output, ending with the `finished` event, which has the exit
   * status. Interrupting the stream stops the process group. The context is for checking a draft;
   * the script inherits this environment.
   */
  observe(
    target: Target,
    input: Input,
    options?: ObserveOptions
  ): Stream.Stream<Reports.ObserveEvent.ObserveEvent, NusFailure>
}>()("@notlabs/nusage/Nus") {
  static readonly layer = (options: Options = {}): Layer.Layer<
    Nus,
    never,
    ChildProcessSpawner.ChildProcessSpawner | FileSystem.FileSystem | Path.Path
  > =>
    Layer.effect(
      Nus,
      Effect.gen(function*() {
        const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
        const fs = yield* FileSystem.FileSystem
        const path = yield* Path.Path
        const command = options.command ?? "nus"

        const unavailable = (cause: unknown) => new NusFailure({ reason: new Unavailable({ command, cause }) })

        const start = (args: ReadonlyArray<string>, stdin?: string) =>
          spawner.spawn(ChildProcess.make(command, args, {
            cwd: options.cwd,
            env: options.env,
            extendEnv: true,
            // An inherited terminal or pipe that never closes would leave a script waiting on it.
            stdin: stdin === undefined ? "ignore" : Stream.make(new TextEncoder().encode(stdin)),
            ...stopping
          })).pipe(Effect.mapError(unavailable))

        const text = <E>(bytes: Stream.Stream<Uint8Array, E>) =>
          bytes.pipe(Stream.decodeText(), Stream.mkString, Effect.mapError(unavailable))

        const run = Effect.fnUntraced(function*(args: ReadonlyArray<string>) {
          const process = yield* start(args)
          const [stdout, stderr, status] = yield* Effect.all([
            text(process.stdout),
            text(process.stderr),
            Effect.mapError(process.exitStatus, unavailable)
          ], { concurrency: "unbounded" })
          return { stdout, stderr, status }
        }, Effect.scoped)

        const mismatch = Effect.fnUntraced(function*(report: string, expected: number, found: Schema.Json) {
          const version = yield* run(["--version"]).pipe(
            Effect.map(({ stdout }) => stdout.trim() || command),
            Effect.catch(() => Effect.succeed(command))
          )
          return yield* new NusFailure({ reason: new VersionMismatch({ report, expected, found, version }) })
        })

        /** The version is read before the rest, so another version's report is named as one. */
        const decode = <A>(report: string, schema: Schema.Decoder<A>, expected: number) => {
          const invalid = (cause: unknown) => new NusFailure({ reason: new InvalidReport({ report, cause }) })
          const read = Schema.decodeUnknownEffect(schema)
          return Effect.fnUntraced(function*(source: string, versioned: (json: any) => boolean = () => true) {
            const json = yield* Effect.try({ try: () => JSON.parse(source), catch: invalid })
            if (versioned(json) && json?.schema_version !== expected) {
              return yield* mismatch(report, expected, json?.schema_version ?? null)
            }
            return yield* Effect.mapError(read(json), invalid)
          })
        }

        /** Its own exit code 2 is for a flag it does not know, and this client passes only its own. */
        const refused = (report: string, expected: number, status: ChildProcessSpawner.ExitStatus, stderr: string) =>
          status._tag === "Exited" && status.code === 2
            ? mismatch(report, expected, null)
            : Effect.fail(rejected(stderr.trim() || `${command} ended without a ${report} report`))

        const report = <A>(name: string, schema: Schema.Decoder<A>, expected: number) => {
          const read = decode(name, schema, expected)
          return Effect.fnUntraced(function*(args: ReadonlyArray<string>) {
            const { status, stderr, stdout } = yield* run([name, ...args])
            return status._tag === "Exited" && status.code === 0
              ? yield* read(stdout)
              : yield* refused(name, expected, status, stderr)
          })
        }
        const model = report("model", Reports.Model.Model, Reports.Model.schemaVersion)
        const explain = report("explain", Reports.ExplainReport.ExplainReport, Reports.ExplainReport.schemaVersion)
        const plan = report("plan", Reports.PlanReport.PlanReport, Reports.PlanReport.schemaVersion)
        const inspect = report("inspect", Reports.Inspection.Inspection, Reports.Inspection.schemaVersion)
        const event = decode("observe", Reports.ObserveEvent.ObserveEvent, Reports.ObserveEvent.schemaVersion)

        const file = (script: string | URL) =>
          typeof script === "string" ? Effect.succeed(script) : Effect.mapError(path.fromFileUrl(script), unavailable)
        // Otherwise a file or directory in the way has the name.
        const mise = (target: Target) => "task" in target ? ["--mise"] : []
        const nameOf = (target: Target) => "task" in target ? Effect.succeed(target.task) : file(target.script)

        /** Files only this user reads, gone when the scope closes. */
        const flags = Effect.fnUntraced(function*(files: Record<string, unknown>) {
          const given = Object.entries(files).filter(([, value]) => value !== undefined)
          if (given.length === 0) return []
          const directory = yield* fs.makeTempDirectoryScoped({ prefix: "nusage-" })
          return yield* Effect.forEach(given, ([name, value]) => {
            const at = path.join(directory, `${name}.json`)
            return Effect.as(fs.writeFileString(at, JSON.stringify(value), { mode: 0o600 }), `--${name}=${at}`)
          })
        }, Effect.mapError(unavailable))

        const invocation = Effect.fnUntraced(function*(target: Target, input: Input, options: ReportOptions) {
          const files = yield* flags({
            context: options.context,
            draft: "draft" in input ? input.draft : undefined
          })
          return [...files, ...mise(target), yield* nameOf(target), ...("args" in input ? ["--", ...input.args] : [])]
        })

        /** In whole milliseconds, which is what nus takes. An infinite one is none. */
        const timeout = (after: Duration.Input = Duration.infinity) => {
          const millis = Math.max(0, Math.ceil(Duration.toMillis(after)))
          return Number.isSafeInteger(millis) ? [`--timeout-ms=${millis}`] : []
        }

        return Nus.of({
          model: Effect.fn("Nus.model")(function*(target, options = {}) {
            const files = yield* flags({ context: options.context })
            return yield* model(["--json", ...files, ...mise(target), yield* nameOf(target)])
          }, Effect.scoped),
          explain: Effect.fn("Nus.explain")(function*(target, input, options = {}) {
            return yield* explain(yield* invocation(target, input, options))
          }, Effect.scoped),
          plan: Effect.fn("Nus.plan")(function*(target, input, options = {}) {
            return yield* plan(yield* invocation(target, input, options))
          }, Effect.scoped),
          inspect: Effect.fn("Nus.inspect")(function*(script, options = {}) {
            return yield* inspect([...yield* flags({ context: options.context }), yield* file(script)])
          }, Effect.scoped),
          observe: (target, input, options = {}) =>
            Effect.gen(function*() {
              const process = yield* start([
                "observe",
                ...(options.stdin === undefined ? ["--stdin-null"] : []),
                ...timeout(options.timeout),
                ...yield* invocation(target, input, options)
              ], options.stdin)
              const stderr = yield* Effect.forkScoped(text(process.stderr))
              let finished = false
              return process.stdout.pipe(
                Stream.mapError(unavailable),
                Stream.decodeText(),
                Stream.splitLines,
                Stream.filter((line) => line !== ""),
                Stream.mapEffect((line) => event(line, ({ event }) => event !== "stdout" && event !== "stderr")),
                Stream.tap((event) =>
                  Effect.sync(() => {
                    finished = event.event === "finished"
                  })
                ),
                Stream.concat(Stream.unwrap(Effect.gen(function*() {
                  if (finished) return Stream.empty
                  const status = yield* Effect.mapError(process.exitStatus, unavailable)
                  return yield* refused("observe", Reports.ObserveEvent.schemaVersion, status, yield* Fiber.join(stderr))
                })))
              )
            }).pipe(Stream.unwrap, Stream.withSpan("Nus.observe"))
        })
      })
    )
}
