import { assert, describe, it } from "@effect/vitest"
import { Deferred, Duration, Effect, Fiber, Record, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { existsSync, readFileSync, statSync } from "node:fs"
import { join } from "node:path"
import { Nus, NusFailure, type PlanOptions, Reports } from "@notlabs/nusage"
import { altered, command, layer, recording, scripts } from "./support.ts"

const lookup = { script: join(scripts, "lookup.nu") }
const watch = { script: join(scripts, "watch.nu") }

const reasonOf = <A, R>(effect: Effect.Effect<A, NusFailure, R>) =>
  Effect.map(Effect.flip(effect), ({ reason }) => reason)

const isRunning = (pid: number) => {
  try {
    process.kill(pid, 0)
    return true
  } catch {
    return false
  }
}

/** Whether a killed process or group goes. Each process needs a turn on a core to exit, and then someone to reap it. */
const isGone = Effect.fnUntraced(function*(pid: number) {
  for (let left = 200; left > 0 && isRunning(pid); left--) yield* Effect.sleep("10 millis")
  return !isRunning(pid)
})

describe("reports", () => {
  it.live("decode as the schemas nus publishes", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const input = { args: ["a1", "--times", "2"] }
      const [model, explained, plan, inspection] = yield* Effect.all([
        nus.model(lookup),
        nus.explain(lookup, input),
        nus.plan(lookup, input),
        nus.inspect(lookup.script)
      ], { concurrency: "unbounded" })
      assert.deepStrictEqual(model.commands.map(({ errors }) => errors?.map(({ tag }) => tag)), [["NotFound", "Forbidden"]])
      assert.strictEqual(explained.valid, true)
      assert.strictEqual(plan.schema_version, Reports.PlanReport.schemaVersion)
      assert.strictEqual(inspection.script, lookup.script)
      assert.deepStrictEqual(inspection.syntax_errors, [])
    }).pipe(Effect.provide(layer())))

  it.live("explain invalid input instead of failing", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const report = yield* nus.explain(lookup, { args: ["a1", "--times", "often"] })
      assert.strictEqual(report.valid, false)
      assert.isNotEmpty(report.diagnostics)
    }).pipe(Effect.provide(layer())))

  it.live("take a script as a file URL, and a relative path from `cwd`", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const byUrl = yield* nus.model({ script: new URL("./scripts/lookup.nu", import.meta.url) })
      const byPath = yield* nus.model({ script: "lookup.nu" })
      assert.strictEqual(byUrl.bin, byPath.bin)
    }).pipe(Effect.provide(layer({ cwd: scripts }))))
})

describe("failures", () => {
  it.live("say why nus refused", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const reason = yield* reasonOf(nus.model({ script: "no-such-script.nu" }))
      assert.strictEqual(reason._tag, "Rejected")
      assert.include(reason.message, "no-such-script.nu")
    }).pipe(Effect.provide(layer())))

  it.live("name a nus that is not there", () =>
    Effect.gen(function*() {
      const reason = yield* reasonOf(Effect.flatMap(Nus, (nus) => nus.model(lookup)))
      assert.strictEqual(reason._tag, "Unavailable")
      assert.include(reason.message, "no-such-nus")
    }).pipe(Effect.provide(layer({ command: "no-such-nus" }))))

  const version = Effect.gen(function*() {
    const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
    return (yield* spawner.string(ChildProcess.make(command, ["--version"]))).trim()
  })
  const everyReport = Effect.gen(function*() {
    const nus = yield* Nus
    const input = { args: ["a1"] }
    return {
      model: nus.model(lookup),
      explain: nus.explain(lookup, input),
      plan: nus.plan(lookup, input),
      inspect: nus.inspect(lookup.script),
      observe: Stream.runDrain(nus.observe(lookup, input))
    }
  })
  const everyReason = Effect.flatMap(everyReport, (reports) =>
    Effect.all(Record.map(reports, (report) => reasonOf<unknown, never>(report)), { concurrency: "unbounded" }))

  const versioned = (edit: (report: object) => object) => ({
    report: (report: object) => "schema_version" in report ? edit(report) : report
  })
  for (
    const [name, alter, found] of [
      // What a later version changes would not decode either: the version is what is wrong with it.
      ["writes another schema_version", versioned(() => ({ schema_version: 99 })), 99],
      ["writes none, as versions before it had one", versioned(({ schema_version: _, ...report }: any) => report), null]
    ] as const
  ) {
    it.live(`name the version of a nus that ${name}`, () =>
      Effect.gen(function*() {
        const printed = yield* version
        for (const [report, reason] of Object.entries(yield* everyReason)) {
          assert.strictEqual(reason._tag, "VersionMismatch", `${report}: ${reason.message}`)
          if (reason._tag !== "VersionMismatch") return
          assert.deepStrictEqual([reason.report, reason.found, reason.version], [report, found, printed])
          assert.include(reason.message, printed)
        }
      }).pipe(Effect.provide(altered(alter))))
  }

  // The others take an unknown flag for the script, and say that it is none.
  it.live("name the version of a nus that does not know a flag", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      for (const report of [nus.model(lookup), nus.inspect(lookup.script)]) {
        const reason = yield* reasonOf<unknown, never>(report)
        assert.strictEqual(reason._tag, "VersionMismatch", reason.message)
        assert.include(reason.message, yield* version)
      }
    }).pipe(Effect.provide(altered({ args: ([name, ...args]) => [name!, "--added-later", ...args] }))))

  it.live("tell a report that does not match its schema from another version's", () =>
    Effect.gen(function*() {
      for (const [report, reason] of Object.entries(yield* everyReason)) {
        assert.strictEqual(reason._tag, "InvalidReport", `${report}: ${reason.message}`)
      }
    }).pipe(Effect.provide(altered(versioned((report) =>
      Record.map({ ...report }, (value, key) => key === "schema_version" ? value : { other: true })
    )))))

  it.live("read a report of the same version that says more", () =>
    Effect.gen(function*() {
      yield* Effect.all(yield* everyReport, { concurrency: "unbounded" })
    }).pipe(Effect.provide(altered({ report: (report) => ({ ...report, added: true }) }))))
})

describe("options", () => {
  it.live("are the flags of the command", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const missing = (options?: PlanOptions) =>
        nus.plan({ script: join(scripts, "deploy.nu") }, { args: ["eu"] }, options).pipe(
          Effect.map(({ analysis }) => analysis.still_requires.map(({ capability }) => capability))
        )
      assert.deepStrictEqual(yield* missing(), ["env:DEPLOY_KEY"])
      assert.deepStrictEqual(yield* missing({ capability: ["network"] }), ["env:DEPLOY_KEY"])
      assert.deepStrictEqual(yield* missing({ capability: ["network", "env:DEPLOY_KEY"] }), [])
    }).pipe(Effect.provide(layer())))

  it.live("leave nus the time it gives the script before it is killed itself", () => {
    const started: Array<ChildProcess.StandardCommand> = []
    return Effect.gen(function*() {
      const nus = yield* Nus
      const options = { grace: "10 seconds", drain: "1500 micros" } as const
      const events = yield* Stream.runCollect(nus.observe(lookup, { args: ["a1"] }, options))
      assert.deepInclude(events.at(-1), { event: "finished", exit_code: 0 })
      const [{ args, options: { forceKillAfter } }] = started as [ChildProcess.StandardCommand]
      assert.includeMembers(args.map(String), ["--grace-ms=10000", "--drain-ms=2"])
      assert.isAbove(Duration.toMillis(forceKillAfter!), 10_002)
    }).pipe(Effect.provide(recording((command) => started.push(command))))
  })
})

describe("contexts and drafts", () => {
  it.live("reach nus in files only their owner reads, gone afterwards", () => {
    const secret = "s3cret-token"
    const started: Array<{ readonly args: ReadonlyArray<string>; readonly files: ReadonlyArray<string> }> = []
    const record = (command: ChildProcess.StandardCommand) => {
      const args = command.args.map(String)
      const files = args.flatMap((arg) => /^--(?:context|draft)=(.*)$/.exec(arg)?.[1] ?? [])
      for (const file of files) {
        // Windows has no such modes. What keeps others out there is that the temporary folder is the user's own.
        if (process.platform !== "win32") assert.strictEqual(statSync(file).mode & 0o777, 0o600)
        assert.include(readFileSync(file, "utf8"), secret)
      }
      started.push({ args, files })
    }
    return Effect.gen(function*() {
      const nus = yield* Nus
      const target = { script: join(scripts, "note.nu") }
      const context = { usage_env: { FLEET_REGION: secret } }
      const draft = { fields: [{ path: ["flags", "note"], value: secret }] }

      const report = yield* nus.explain(target, { draft }, { context })
      assert.strictEqual(report.valid, true)
      assert.deepInclude(report.usage?.flags, { region: secret, note: secret })
      yield* nus.plan(target, { draft }, { context })
      yield* nus.model(target, { context })
      yield* nus.inspect(target.script, { context })
      yield* Stream.runDrain(nus.observe(target, { draft }, { context }))

      assert.strictEqual(started.length, 5)
      for (const { args, files } of started) {
        assert.isNotEmpty(files)
        assert.notInclude(args.join(" "), secret)
        assert.isFalse(files.some(existsSync))
      }
    }).pipe(Effect.provide(recording(record)))
  })
})

describe("observe", () => {
  it.live("streams what the script prints, and ends with how it ended", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const events = yield* Stream.runCollect(nus.observe(lookup, { args: ["missing"] }))
      assert.strictEqual(events[0]?.event, "started")
      assert.deepInclude(events.at(-1), { event: "finished", reason: "typed_error", exit_code: 3 })
    }).pipe(Effect.provide(layer())))

  for (const [name, args] of [["", []], [", even one that ignores the request", ["--stubborn"]]] as const) {
    it.live(`stops the observed process group when interrupted${name}`, () =>
      Effect.gen(function*() {
        const nus = yield* Nus
        const started = yield* Deferred.make<number>()
        const ready = yield* Deferred.make<number>()
        const observing = yield* nus.observe(watch, { args }).pipe(
          Stream.runForEach((event) =>
            event.event === "started"
              ? Deferred.succeed(started, event.pid!)
              : event.event === "stdout"
              ? Deferred.succeed(ready, Number(Buffer.from(event.base64, "base64").toString()))
              : Effect.void
          ),
          Effect.forkChild
        )
        const script = yield* Deferred.await(started)
        const child = yield* Deferred.await(ready)
        // The group has all that the script started. Windows has none, so what it started is looked for there.
        const group = process.platform === "win32" ? child : -script
        assert.isTrue(isRunning(script) && isRunning(group))
        yield* Fiber.interrupt(observing)
        assert.isFalse(isRunning(script), "the script is still running")
        assert.isTrue(yield* isGone(group), "something the script started is still running")
      }).pipe(Effect.provide(layer())))
  }

  it.live("stops the script after its timeout", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const events = yield* Stream.runCollect(nus.observe(watch, { args: [] }, { timeout: "300 millis" }))
      assert.deepInclude(events.at(-1), { event: "finished", reason: "timeout" })
      // One of less than the millisecond that nus counts in, and one that is none.
      const early = yield* Stream.runCollect(nus.observe(watch, { args: [] }, { timeout: "1500 micros" }))
      assert.deepInclude(early.at(-1), { event: "finished", reason: "timeout" })
      const whole = yield* Stream.runCollect(nus.observe(lookup, { args: ["a1"] }, { timeout: Duration.infinity }))
      assert.deepInclude(whole.at(-1), { event: "finished", reason: "exited", exit_code: 0 })
    }).pipe(Effect.provide(layer())))
})
