// Generated from mix.nu by nusage-effect. Do not edit.
import * as Schema from "effect/Schema"
import type * as Effect from "effect/Effect"
import { type NusFailure, type Nus, Script } from "@notlabs/nusage"

export type MixArgs = { readonly "title"?: string, readonly "in_puts"?: globalThis.ReadonlyArray<{ readonly "track": string, readonly "gain"?: number, readonly "from"?: number }> }

export const MixArgs = Schema.Struct({ "title": Schema.optionalKey(Schema.String), "in_puts": Schema.optionalKey(Schema.Array(Schema.Struct({ "track": Schema.String, "gain": Schema.optionalKey(Schema.Finite), "from": Schema.optionalKey(Schema.Number.annotate({ "x-nu": { "type": "duration", "unit": "ns" } }).check(Schema.isInt().annotate({ "expected": "an integer" }))) }))) })

export type MixOutput = { readonly "title": Schema.Json, readonly "rows": globalThis.ReadonlyArray<Schema.Json>, readonly "notes": globalThis.ReadonlyArray<Schema.Json> }

export const MixOutput = Schema.Struct({ "title": Schema.Json.annotate({ "expected": "JSON value" }), "rows": Schema.Array(Schema.Json.annotate({ "expected": "JSON value" })), "notes": Schema.Array(Schema.Json.annotate({ "expected": "JSON value" })) })

export type MixInput = globalThis.ReadonlyArray<{ readonly "note": string }>

export const MixInput = Schema.Array(Schema.Struct({ "note": Schema.String }))

/** Mix tracks read from standard input */
export const mix: (args: MixArgs, input: MixInput) => Effect.Effect<MixOutput, NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/mix.nu", import.meta.url) },
  command: [],
  fields: [
    {"name":"title","section":"flags","param":{"key":"title","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}}
  ],
  clause: {"name":"in_puts","key":"in_puts","fields":[{"name":"track","section":"args","param":{"key":"track","kind":"required","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}},{"name":"gain","section":"flags","param":{"key":"gain","kind":"valued","ty":"float","negate":null,"default":"1.0","json_schema":{"type":"number"}}},{"name":"from","section":"flags","param":{"key":"from","kind":"valued","ty":"duration","negate":null,"default":null,"json_schema":{"type":"integer","x-nu":{"type":"duration","unit":"ns"}}}}]},
  output: { framing: "json", schema: MixOutput },
  input: "jsonl",
  errors: {}
})
