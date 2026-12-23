import { assert, describe, it } from "@effect/vitest"
import { Cause, Duration, Effect, Exit } from "effect"
import { type Nus, NusFailure, Script } from "@notlabs/nusage"
import * as Fleet from "./generated/fleet.ts"
import { laps } from "./generated/laps.ts"
import { Forbidden, lookup, NotFound } from "./generated/lookup.ts"
import { mix } from "./generated/mix.ts"
import { shapes, type ShapesArgs, Unfinished } from "./generated/shapes.ts"
import { altered, layer } from "./support.ts"

describe("a generated function", () => {
  it.live("returns the decoded value of what every parameter was given", () =>
    Effect.gen(function*() {
      const found = yield* lookup({
        id: "a1",
        tags: ["x", "--not-a-flag"],
        times: 3,
        wait: Duration.seconds(5),
        max_size: 2_000,
        format: "zip",
        verbose: 2,
        dry_run: true,
        cache: false,
        filter: { owner: "me \"and\" you", level: 3 }
      })
      assert.deepStrictEqual(found, {
        id: "a1",
        tags: ["x", "--not-a-flag"],
        times: 3,
        wait: Duration.nanos(5_000_000_000n),
        format: "zip",
        verbose: 2,
        dry_run: true,
        cache: false,
        filter: { owner: "me \"and\" you", level: 3 }
      })
      const defaults = yield* lookup({ id: "a1", dry_run: false })
      assert.deepInclude(defaults, { times: 1, cache: true, dry_run: false, verbose: 0 })
    }).pipe(Effect.provide(layer())))

  it.live("fails with each error the script declares, by its tag", () =>
    Effect.gen(function*() {
      const missing = yield* Effect.flip(lookup({ id: "missing" }))
      assert.instanceOf(missing, NotFound)
      assert.deepStrictEqual(missing.data, { id: "missing" })
      assert.instanceOf(yield* Effect.flip(lookup({ id: "secret" })), Forbidden)

      const caught = yield* lookup({ id: "missing" }).pipe(
        Effect.map(({ id }) => id),
        Effect.catchTag("NotFound", ({ data }) => Effect.succeed(`no ${data.id}`))
      )
      assert.strictEqual(caught, "no missing")
    }).pipe(Effect.provide(layer())))

  it.live("dies when the script crashes", () =>
    Effect.gen(function*() {
      const exit = yield* Effect.exit(lookup({ id: "crash" }))
      assert.isTrue(Exit.isFailure(exit) && !Cause.hasFails(exit.cause))
      const defect = Exit.isFailure(exit) ? Cause.squash(exit.cause) : undefined
      assert.instanceOf(defect, Script.ScriptCrash)
      assert.strictEqual(defect.exitCode, 1)
      assert.include(defect.message, "the database is gone")
    }).pipe(Effect.provide(layer())))

  it.live("fails with NusFailure when the script does not take the arguments", () =>
    Effect.gen(function*() {
      const failure = yield* Effect.flip(lookup({ id: "a1", times: 1.5 }))
      assert.instanceOf(failure, NusFailure)
      assert.strictEqual(failure.reason._tag, "Rejected")
      if (failure.reason._tag !== "Rejected") return
      assert.deepStrictEqual(failure.reason.diagnostics.map(({ path }) => path), [["flags", "times"]])
    }).pipe(Effect.provide(layer())))

  it.live("runs a command of a directory, asking for its JSON and decoding JSON lines", () =>
    Effect.gen(function*() {
      assert.deepStrictEqual(yield* Fleet.status(), [
        { name: "api", up: Duration.nanos(90_000_000_000n) },
        { name: "db", up: Duration.nanos(7_200_000_000_000n) }
      ])
      assert.deepStrictEqual(yield* Fleet.dbMigrate({ version: 4, region: "eu" }), { version: 4, region: "eu" })
      assert.deepStrictEqual(
        yield* Fleet.dbMigrate({ version: 0 }).pipe(Effect.catchTag("Locked", ({ data }) => Effect.succeed(data))),
        { at: 7 }
      )
      assert.strictEqual((yield* Fleet.restart({ service: "api" })).trim(), "restarted api")
    }).pipe(Effect.provide(layer())))

  it.live("passes rows of a clause and writes the input the script reads", () =>
    Effect.gen(function*() {
      const mixed = yield* mix(
        { title: "Night", in_puts: [{ track: "a", gain: 0.5, from: Duration.millis(1500) }, { track: "b" }] },
        [{ note: "loud" }, { note: "soft" }]
      )
      assert.deepStrictEqual(mixed, {
        title: "Night",
        rows: [
          { args: { track: "a" }, flags: { gain: 0.5, from: 1_500_000_000 } },
          { args: { track: "b" }, flags: { gain: 1, from: null } }
        ],
        notes: [{ note: "loud" }, { note: "soft" }]
      })
    }).pipe(Effect.provide(layer())))

  it.live("passes each value as the type it has", () =>
    Effect.gen(function*() {
      const sum = { scale: 2, terms: [1, 2.5] }
      const label = "\u001b[1m\\u0041 \"me\"\n\u0008"
      const flags = { point: { x: 1, label }, gains: [1, 2.5], extra: "2024", either: "007", verbose: 2 }
      const given = yield* shapes(flags, sum)
      assert.deepInclude(given.flags, flags)
      assert.isTrue("sum" in given)
      if (!("sum" in given)) return
      assert.strictEqual(given.sum, 7)
      assert.deepInclude(given.types, { extra: "string", either: "string", gains: "list<float>" })

      for (const extra of ["true", "[1]", "a b", ""]) {
        assert.deepInclude((yield* shapes({ extra })).flags, { extra })
      }
      assert.deepInclude((yield* shapes({ either: 7, extra: { a: "1" } })).flags, { either: 7, extra: { a: "1" } })
    }).pipe(Effect.provide(layer())))

  it.live("passes binaries and dates inside records and lists", () =>
    Effect.gen(function*() {
      const given = yield* shapes(
        { stamp: { bytes: [1, 254], on: "2026-01-02" }, days: ["2026-01-02", "2026-01-03T04:05:06Z"] },
        { scale: 1, terms: [1] }
      )
      assert.isTrue("types" in given)
      if (!("types" in given)) return
      assert.deepInclude(given.types, { stamp: "record<bytes: binary, on: datetime>", days: "list<datetime>" })
      assert.deepNestedInclude(given.flags, { "stamp.bytes": [1, 254] })

      const failure = yield* Effect.flip(shapes({ days: ["2026-01-02, 2026-01-03"] }))
      assert.instanceOf(failure, NusFailure)
      assert.strictEqual(failure.reason._tag, "Rejected", failure.message)
    }).pipe(Effect.provide(layer())))

  it.live("has nus refuse a flag the script does not have, and a count that is none", () =>
    Effect.gen(function*() {
      const removed = { host: "a", retries: 2 }
      const refused = { "flags,retries": shapes(removed), "flags,verbose": shapes({ verbose: -1 }) }
      for (const [path, call] of Object.entries(refused)) {
        const failure = yield* Effect.flip(call)
        assert.instanceOf(failure, NusFailure)
        assert.strictEqual(failure.reason._tag, "Rejected", failure.message)
        if (failure.reason._tag !== "Rejected") return
        assert.deepStrictEqual(failure.reason.diagnostics.map(({ path }) => String(path)), [path])
        if (path === "flags,retries") assert.include(failure.message, "retries")
      }
    }).pipe(Effect.provide(layer())))

  it.live("finds the declared error on a line the script had begun", () =>
    Effect.gen(function*() {
      assert.instanceOf(yield* Effect.flip(shapes({ fail: true })), Unfinished)
    }).pipe(Effect.provide(layer())))

  it.live("says how the script ended when it says nothing", () =>
    Effect.gen(function*() {
      const failure = yield* Effect.flip(shapes({ exit: "2" }))
      assert.strictEqual(failure.message, "shapes.nu exited with 2")
    }).pipe(Effect.provide(layer())))

  it.live("does not offer the flag that asks for another output", () =>
    Effect.sync(() => {
      // @ts-expect-error: with it the script prints text, which the function does not return.
      const args: ShapesArgs = { text: true }
      assert.isDefined(args)
    }))

  it.live("has durations in the unit each schema names", () =>
    Effect.gen(function*() {
      const run = yield* laps(
        { limit: Duration.minutes(1), rests: { first: Duration.seconds(5), each: [Duration.millis(1000)] } },
        [Duration.seconds(30), Duration.millis(1500)]
      )
      assert.deepStrictEqual(run, {
        total: Duration.nanos(31_500_000_000n),
        mean: Duration.nanos(15_750_000_000n),
        rest: Duration.nanos(6_000_000_000n)
      })
      assert.isNull((yield* laps({}, [Duration.seconds(1)])).rest)

      const tooLong = yield* Effect.flip(laps({ limit: Duration.minutes(1) }, [Duration.minutes(2)]))
      assert.strictEqual(tooLong._tag, "TooLong")
      if (tooLong._tag !== "TooLong") return
      assert.deepStrictEqual(tooLong.data, { over: Duration.nanos(60_000_000_000n) })

      // More nanoseconds than a number holds exactly.
      const wait = Duration.weeks(52)
      assert.isTrue(Duration.Equivalence((yield* lookup({ id: "a1", wait })).wait, wait))
    }).pipe(Effect.provide(layer())))

  it.live("fails with what nus says of a duration the script does not take", () =>
    Effect.gen(function*() {
      const second = [Duration.seconds(1)]
      const refused = {
        "flags,limit": laps({ limit: Duration.minutes(2) }, second),
        "flags,wait": lookup({ id: "a1", wait: Duration.infinity }),
        "less than the minimum of 1": laps({}, [Duration.zero]),
        "representable as a bigint": laps({}, [Duration.infinity])
      }
      for (const [about, call] of Object.entries(refused)) {
        const failure = yield* Effect.flip(Effect.asVoid(call as Effect.Effect<unknown, NusFailure, Nus>))
        assert.strictEqual(failure.reason._tag, "Rejected", failure.message)
        if (failure.reason._tag !== "Rejected") return
        assert.include([failure.message, ...failure.reason.diagnostics.map(({ path }) => String(path))].join("\n"), about)
      }
    }).pipe(Effect.provide(layer())))

  it.live("says when its script has changed since", () =>
    Effect.gen(function*() {
      const renamed = Script.make({
        target: { script: new URL("./scripts/lookup.nu", import.meta.url) },
        command: [],
        fields: [{
          name: "id",
          section: "args",
          param: { key: "id", kind: "required", ty: "string", negate: null, default: null, json_schema: { type: "string" } }
        }],
        output: { framing: "json", schema: NotFound },
        errors: {}
      })
      for (const id of ["a1", "missing"]) {
        const failure = yield* Effect.flip(renamed({ id }))
        assert.strictEqual(failure.reason._tag, "OutOfDate")
      }
    }).pipe(Effect.provide(layer())))

  it.live("names a version mismatch", () =>
    Effect.gen(function*() {
      const failure = yield* Effect.flip(lookup({ id: "a1" }))
      assert.instanceOf(failure, NusFailure)
      assert.strictEqual(failure.reason._tag, "VersionMismatch")
    }).pipe(Effect.provide(altered({
      report: (event) => "schema_version" in event ? { ...event, schema_version: 99 } : event
    }))))
})

