/**
 * Nushell scripts with typed headers, as `nus` reports on them.
 *
 * `Nus` runs the command and decodes what it prints. What each command takes is in `./Cli.ts` and what
 * it prints in `./reports`, both generated: from the Usage spec of nus, and the JSON Schemas it publishes.
 */
import { Context, Duration, Effect, Fiber, FileSystem, Layer, Path, Schema, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { argv, type Command, type Values } from "./argv.ts"
import * as Cli from "./Cli.ts"
import * as Reports from "./reports/index.ts"

/** A script file, a directory of scripts or a Usage KDL file; or a public Mise task by name. */
export type Target = { readonly script: string | URL } | { readonly task: string }

/**
 * Command line words as typed, or a draft's fields. A draft reaches nus in a file only its owner
 * reads, but a script that runs has its arguments on its command line.
 */
export type Input = { readonly args: ReadonlyArray<string> } | { readonly draft: Reports.Draft.Draft }

export interface ReportOptions {
  /**
   * What nus should take from its host instead of finding out: task info, template and tool facts.
   * It can hold secrets, so it reaches nus in a file only its owner reads, never on the command line.
   */
  readonly context?: Reports.Context.Context | undefined
}

/** The flags of a command that are its caller's to give. The rest the client gives itself, or has another way to. */
type Flags<Args, Given extends keyof Args> = Omit<Args, Given>
type Files = "context" | "context_json" | "draft" | "draft_json"

export interface ModelOptions
  extends ReportOptions, Flags<Cli.ModelArgs, "source" | "mise" | "context" | "context_json">
{}

export interface ExplainOptions extends ReportOptions, Flags<Cli.ExplainArgs, "script" | "args" | "mise" | Files> {}

/** Without `strict`: it changes the exit code, and the report says as much. */
export interface PlanOptions
  extends ReportOptions, Flags<Cli.PlanArgs, "script" | "args" | "mise" | "strict" | Files>
{}

export interface InspectOptions extends ReportOptions, Flags<Cli.InspectArgs, "script" | "context" | "context_json"> {}

export interface ObserveOptions
  extends
    ReportOptions,
    Flags<
      Cli.ObserveArgs,
      "target" | "args" | "mise" | "stdin_null" | "timeout_ms" | "grace_ms" | "drain_ms" | Files
    >
{
  /** What the script reads from standard input. It reads nothing by default. */
  readonly stdin?: string | undefined
  /** Stop the process group after this long. */
  readonly timeout?: Duration.Input | undefined
  /**
   * How long a script that is asked to stop has until it is killed: 250 milliseconds by default.
   * On Windows it cannot be asked, and is killed at once.
   */
  readonly grace?: Duration.Input | undefined
  /** How long to read what the script left behind still prints: 250 milliseconds by default. */
  readonly drain?: Duration.Input | undefined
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

/** In whole milliseconds, which is what nus takes, up to the most that a number holds exactly. */
const millis = (duration: Duration.Input | undefined) =>
  duration === undefined
    ? undefined
    : String(Math.min(Number.MAX_SAFE_INTEGER, Math.max(0, Math.ceil(Duration.toMillis(duration)))))

export class Nus extends Context.Service<Nus, {
  /** Every command of a target with its parameters, outputs and errors: enough to build a form. */
  model(target: Target, options?: ModelOptions): Effect.Effect<Reports.Model.Model, NusFailure>
  /**
   * How the target would read the input, without running it. Input it would refuse is explained,
   * with `valid: false` and diagnostics, not failed.
   */
  explain(
    target: Target,
    input: Input,
    options?: ExplainOptions
  ): Effect.Effect<Reports.ExplainReport.ExplainReport, NusFailure>
  /** What running the script would do: effects, requirements and the program left to run. */
  plan(target: Target, input: Input, options?: PlanOptions): Effect.Effect<Reports.PlanReport.PlanReport, NusFailure>
  /** The calls a script makes and the findings on it. */
  inspect(script: string | URL, options?: InspectOptions): Effect.Effect<Reports.Inspection.Inspection, NusFailure>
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

        /** A signal reaches nus first, which has `stopping` to pass it on and end before it is killed itself. */
        const start = (args: ReadonlyArray<string>, stdin?: string, stopping: Duration.Duration = Duration.zero) =>
          spawner.spawn(ChildProcess.make(command, args, {
            cwd: options.cwd,
            env: options.env,
            extendEnv: true,
            // An inherited terminal or pipe that never closes would leave a script waiting on it.
            stdin: stdin === undefined ? "ignore" : Stream.make(new TextEncoder().encode(stdin)),
            killSignal: "SIGTERM",
            forceKillAfter: Duration.sum(stopping, Duration.seconds(5))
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
        const decode = <Args, Report>({ name, report, schemaVersion: expected }: Command<Args, Report>) => {
          const invalid = (cause: unknown) => new NusFailure({ reason: new InvalidReport({ report: name, cause }) })
          const read = Schema.decodeUnknownEffect(report)
          return Effect.fnUntraced(function*(source: string, versioned: (json: any) => boolean = () => true) {
            const json = yield* Effect.try({ try: () => JSON.parse(source), catch: invalid })
            if (versioned(json) && json?.schema_version !== expected) {
              return yield* mismatch(name, expected, json?.schema_version ?? null)
            }
            return yield* Effect.mapError(read(json), invalid)
          })
        }

        /** Its own exit code 2 is for a flag it does not know, and this client passes only its own. */
        const refused = <Args, Report>(
          { name, schemaVersion }: Command<Args, Report>,
          status: ChildProcessSpawner.ExitStatus,
          stderr: string
        ) =>
          status._tag === "Exited" && status.code === 2
            ? mismatch(name, schemaVersion, null)
            : Effect.fail(rejected(stderr.trim() || `${command} ended without a ${name} report`))

        const report = <Args extends Values<Args>, Report>(command: Command<Args, Report>) => {
          const read = decode(command)
          return Effect.fnUntraced(function*(args: Args) {
            const { status, stderr, stdout } = yield* run(argv(command, args))
            return status._tag === "Exited" && status.code === 0
              ? yield* read(stdout)
              : yield* refused(command, status, stderr)
          })
        }
        const model = report(Cli.model)
        const explain = report(Cli.explain)
        const plan = report(Cli.plan)
        const inspect = report(Cli.inspect)
        const event = decode(Cli.observe)

        const file = (script: string | URL) =>
          typeof script === "string" ? Effect.succeed(script) : Effect.mapError(path.fromFileUrl(script), unavailable)

        /** Files only this user reads, gone when the scope closes. */
        const files = Effect.fnUntraced(function*<Name extends string>(contents: { readonly [name in Name]: unknown }) {
          const given = (Object.keys(contents) as Array<Name>).filter((name) => contents[name] !== undefined)
          const paths: { [name in Name]?: string } = {}
          if (given.length === 0) return paths
          const directory = yield* fs.makeTempDirectoryScoped({ prefix: "nusage-" })
          for (const name of given) {
            const at = path.join(directory, `${name}.json`)
            yield* fs.writeFileString(at, JSON.stringify(contents[name]), { mode: 0o600 })
            paths[name] = at
          }
          return paths
        }, Effect.mapError(unavailable))

        const nameOf = Effect.fnUntraced(function*(target: Target) {
          // Without `mise`, a file or directory in the way has the name of a task.
          return "task" in target
            ? { name: target.task, mise: true }
            : { name: yield* file(target.script), mise: false }
        })

        const invocation = Effect.fnUntraced(function*(
          target: Target,
          input: Input,
          context: ReportOptions["context"]
        ) {
          const given = "args" in input
            ? { ...yield* files({ context }), args: input.args }
            : yield* files({ context, draft: input.draft })
          return { ...given, ...yield* nameOf(target) }
        })

        return Nus.of({
          model: Effect.fn("Nus.model")(function*(target, { context, ...flags } = {}) {
            const { mise, name } = yield* nameOf(target)
            return yield* model({ ...flags, ...yield* files({ context }), mise, source: name })
          }, Effect.scoped),
          explain: Effect.fn("Nus.explain")(function*(target, input, { context, ...flags } = {}) {
            const { name, ...given } = yield* invocation(target, input, context)
            return yield* explain({ ...flags, ...given, script: name })
          }, Effect.scoped),
          plan: Effect.fn("Nus.plan")(function*(target, input, { context, ...flags } = {}) {
            const { name, ...given } = yield* invocation(target, input, context)
            return yield* plan({ ...flags, ...given, script: name })
          }, Effect.scoped),
          inspect: Effect.fn("Nus.inspect")(function*(script, { context, ...flags } = {}) {
            return yield* inspect({ ...flags, ...yield* files({ context }), script: yield* file(script) })
          }, Effect.scoped),
          observe: (target, input, { context, drain, grace, stdin, timeout, ...flags } = {}) =>
            Effect.gen(function*() {
              const { name, ...given } = yield* invocation(target, input, context)
              const args = argv(Cli.observe, {
                ...flags,
                ...given,
                target: name,
                stdin_null: stdin === undefined,
                timeout_ms: millis(timeout),
                grace_ms: millis(grace),
                drain_ms: millis(drain)
              })
              const stopping = Duration.sum(
                Duration.fromInputUnsafe(grace ?? Duration.zero),
                Duration.fromInputUnsafe(drain ?? Duration.zero)
              )
              const process = yield* start(args, stdin, stopping)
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
                  return yield* refused(Cli.observe, status, yield* Fiber.join(stderr))
                })))
              )
            }).pipe(Stream.unwrap, Stream.withSpan("Nus.observe"))
        })
      })
    )
}
