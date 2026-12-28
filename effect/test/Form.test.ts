import { assert, describe, it } from "@effect/vitest"
import { Duration, Effect, Stream } from "effect"
import { join } from "node:path"
import { Form, Nus } from "@notlabs/nusage"
import { layer, scripts } from "./support.ts"

const lookup = { script: join(scripts, "lookup.nu") }
const laps = { script: join(scripts, "laps.nu") }
const mix = { script: join(scripts, "mix.nu") }
const shapes = { script: join(scripts, "shapes.nu") }

const formOf = (target: { readonly script: string }) => Effect.map(Form.forTarget(target), ([form]) => form!)

describe("a form", () => {
  it.live("has the fields the model declares", () =>
    Effect.gen(function*() {
      const form = yield* formOf(lookup)
      assert.deepStrictEqual(
        form.fields.filter(({ param }) => param.must_supply).map(({ name }) => name),
        ["id"]
      )
      const format = form.fields.find(({ name }) => name === "format")!
      assert.deepStrictEqual(format.param.json_schema, { type: "string", enum: ["tar", "zip"] })
      assert.strictEqual(format.param.doc, "Archive format")
      const initial = Object.fromEntries(form.fields.map((field) => [field.name, Form.initial(field)]))
      assert.deepInclude(initial, { times: "1", cache: true, verbose: 0, id: undefined })

      const names = (yield* Form.forTarget({ script: join(scripts, "fleet") })).map(({ command }) => command.join(" "))
      assert.sameMembers(names, ["restart", "status", "db migrate"])
    }).pipe(Effect.provide(layer())))

  it.live("takes the defaults it is filled in with, untouched", () =>
    Effect.gen(function*() {
      const form = yield* formOf(shapes)
      const initial = Object.fromEntries(form.fields.map((field) => [field.name, Form.initial(field)]))
      assert.deepInclude(initial, { host: "localhost", pack: "zip", tag: ["a"], verbose: 0, extra: undefined })
      const { report, valid } = yield* Form.check(form, initial)
      assert.strictEqual(valid, true)
      assert.deepInclude(report.usage?.flags, { host: "localhost", pack: "zip", tag: ["a"] })
    }).pipe(Effect.provide(layer())))

  it.live("reads text as someone types it, and refuses a value it has no field for", () =>
    Effect.gen(function*() {
      const form = yield* formOf(shapes)
      const { report } = yield* Form.check(form, { extra: "2024", either: "7" })
      assert.deepInclude(report.usage?.flags, { extra: 2024, either: 7 })
      const { issues, valid } = yield* Form.check(form, { retries: "2" })
      assert.strictEqual(valid, false)
      assert.deepStrictEqual(issues.map(({ field }) => field), [undefined])
    }).pipe(Effect.provide(layer())))

  // The same input typed on a command line, which is what `nus explain` is for.
  const cases: ReadonlyArray<readonly [values: Form.Values, args: ReadonlyArray<string>]> = [
    [{ id: "a1" }, ["a1"]],
    [{}, []],
    [{ id: "a1", times: "2" }, ["a1", "--times", "2"]],
    [{ id: "a1", times: "often" }, ["a1", "--times", "often"]],
    [{ id: "a1", times: "" }, ["a1", "--times", ""]],
    [{ id: "a1", wait: "5sec" }, ["a1", "--wait", "5sec"]],
    [{ id: "a1", wait: "5" }, ["a1", "--wait", "5"]],
    [{ id: "a1", max_size: "2kb" }, ["a1", "--max-size", "2kb"]],
    [{ id: "a1", max_size: "big" }, ["a1", "--max-size", "big"]],
    [{ id: "a1", format: "zip" }, ["a1", "--format", "zip"]],
    [{ id: "a1", format: "rar" }, ["a1", "--format", "rar"]],
    [{ id: "a1", verbose: 3 }, ["a1", "-vvv"]],
    [{ id: "a1", dry_run: true, cache: false }, ["a1", "--dry-run", "--no-cache"]],
    [{ id: "a1", tags: ["x", "y"] }, ["a1", "x", "y"]],
    [{ id: "a1", filter: "{owner: me, level: 3}" }, ["a1", "--filter", "{owner: me, level: 3}"]],
    [{ id: "a1", filter: { owner: "me", level: 3 } }, ["a1", "--filter", "{owner: me, level: 3}"]],
    [{ id: "a1", filter: "{owner: me}" }, ["a1", "--filter", "{owner: me}"]],
    [{ id: "a1", filter: { owner: "me", level: "high" } }, ["a1", "--filter", "{owner: me, level: high}"]]
  ]
  it.live("takes and refuses what `nus explain` does", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const form = yield* formOf(lookup)
      const verdicts = yield* Effect.forEach(cases, ([values, args]) =>
        Effect.gen(function*() {
          const [checked, explained] = yield* Effect.all(
            [Form.check(form, values), nus.explain(lookup, { args })],
            { concurrency: "unbounded" }
          )
          const what = JSON.stringify(values)
          assert.strictEqual(checked.valid, explained.valid, what)
          assert.deepStrictEqual(checked.report.usage, explained.usage, what)
          assert.strictEqual(checked.issues.some(({ severity }) => severity === "error"), !explained.valid, what)
          return checked.valid
        }), { concurrency: 4 })
      // Both answers have to come up, or the comparison shows nothing.
      assert.includeMembers(verdicts, [true, false])
    }).pipe(Effect.provide(layer())))

  it.live("writes a choice as the script declares it", () =>
    Effect.gen(function*() {
      const form = yield* formOf(laps)
      for (const limit of [Duration.minutes(1), 60_000_000_000, "1min"]) {
        const { draft, valid } = yield* Form.check(form, { limit })
        assert.deepStrictEqual(draft.fields, [{ path: ["flags", "limit"], value: "1min" }])
        assert.notStrictEqual(valid, false)
      }
    }).pipe(Effect.provide(layer())))

  it.live("puts each issue at its field, in its row", () =>
    Effect.gen(function*() {
      const form = yield* formOf(lookup)
      const { issues } = yield* Form.check(form, { id: "a1", times: "often", format: "rar" })
      assert.sameMembers(issues.map(({ field }) => field), ["times", "format"])

      const rows = yield* Form.check(yield* formOf(mix), { in_puts: [{ track: "a" }, { track: "b", gain: "loud" }] })
      assert.deepStrictEqual(rows.issues.map(({ field, row }) => ({ field, row })), [{ field: "gain", row: 1 }])
    }).pipe(Effect.provide(layer())))

  it.live("explains and runs the draft it checked", () =>
    Effect.gen(function*() {
      const nus = yield* Nus
      const form = yield* formOf(lookup)
      const { draft } = yield* Form.check(form, { id: "a1", times: "2" })
      const report = yield* nus.explain(form.target, { draft })
      assert.strictEqual(report.valid, true)
      assert.deepInclude(report.usage, { cmd: [], args: { id: "a1", tags: [] } })
      const events = yield* Stream.runCollect(nus.observe(form.target, { draft }))
      assert.deepInclude(events.at(-1), { event: "finished", exit_code: 0 })
    }).pipe(Effect.provide(layer())))
})
