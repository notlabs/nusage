// Generated from shapes.nu by nusage-effect. Do not edit.
import * as Schema from "effect/Schema"
import { Script, type NusFailure, type Nus } from "@notlabs/nusage"
import type * as Effect from "effect/Effect"

export type ShapesArgs = { readonly "host"?: string, readonly "pack"?: "zip" | "tar", readonly "tag"?: globalThis.ReadonlyArray<string>, readonly "point"?: { readonly "x": number, readonly "label": string }, readonly "gains"?: globalThis.ReadonlyArray<number>, readonly "stamp"?: { readonly "bytes": globalThis.ReadonlyArray<number>, readonly "on": string }, readonly "days"?: globalThis.ReadonlyArray<string>, readonly "extra"?: Schema.Json, readonly "either"?: number | string, readonly "verbose"?: number, readonly "fail"?: boolean, readonly "exit"?: string }

export const ShapesArgs = Schema.Struct({ "host": Schema.optionalKey(Schema.String), "pack": Schema.optionalKey(Schema.Literals(["zip", "tar"])), "tag": Schema.optionalKey(Schema.Array(Schema.String)), "point": Schema.optionalKey(Schema.Struct({ "x": Schema.Finite, "label": Schema.String })), "gains": Schema.optionalKey(Schema.Array(Schema.Finite)), "stamp": Schema.optionalKey(Schema.Struct({ "bytes": Schema.Array(Schema.Int.check(Schema.isGreaterThanOrEqualTo(0).annotate({ "expected": "a value greater than or equal to 0" })).check(Schema.isLessThanOrEqualTo(255).annotate({ "expected": "a value less than or equal to 255" }))), "on": Schema.String.annotate({ "format": "date-time" }) })), "days": Schema.optionalKey(Schema.Array(Schema.String.annotate({ "format": "date-time" }))), "extra": Schema.optionalKey(Schema.Json.annotate({ "expected": "JSON value" })), "either": Schema.optionalKey(Schema.Union([Schema.Int, Schema.String])), "verbose": Schema.optionalKey(Schema.Int.check(Schema.isGreaterThanOrEqualTo(0).annotate({ "expected": "a value greater than or equal to 0" }))), "fail": Schema.optionalKey(Schema.Boolean.annotate({ "description": "Fail in the middle of a line" })), "exit": Schema.optionalKey(Schema.String.annotate({ "description": "Have the shell exit with this" })) })

export type ShapesOutput = { readonly "flags": Schema.Json, readonly "types": Schema.Json, readonly "sum": number } | { readonly "flags": Schema.Json }

export const ShapesOutput = Schema.Union([Schema.Struct({ "flags": Schema.Json.annotate({ "expected": "JSON value" }), "types": Schema.Json.annotate({ "expected": "JSON value" }), "sum": Schema.Finite }), Schema.Struct({ "flags": Schema.Json.annotate({ "expected": "JSON value" }) })])

export type ShapesInput = { readonly "scale": number, readonly "terms": globalThis.ReadonlyArray<number> }

export const ShapesInput = Schema.Struct({ "scale": Script.float, "terms": Schema.Array(Script.float) })

export type UnfinishedData = Schema.Json

export const UnfinishedData = Schema.Json.annotate({ "expected": "JSON value" })

export class Unfinished extends Schema.TaggedError<Unfinished>()("Unfinished", { data: UnfinishedData }) {
  override get message() {
    return "Unfinished"
  }
}

/** Say what each value arrives as */
export const shapes: (args?: ShapesArgs, input?: ShapesInput) => Effect.Effect<ShapesOutput, Unfinished | NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/shapes.nu", import.meta.url) },
  command: [],
  fields: [
    {"name":"host","section":"flags","param":{"key":"host","kind":"valued","ty":"string","negate":null,"default":"\"localhost\"","json_schema":{"type":"string"}}},
    {"name":"pack","section":"flags","param":{"key":"pack","kind":"valued","ty":"string","negate":null,"default":"\"zip\"","json_schema":{"type":"string","enum":["zip","tar"]},"choice_words":["zip","tar"]}},
    {"name":"tag","section":"flags","param":{"key":"tag","kind":"repeated","ty":"string","negate":null,"default":"[a]","json_schema":{"type":"array","items":{"type":"string"}}}},
    {"name":"point","section":"flags","param":{"key":"point","kind":"valued","ty":"record<x: float, label: string>","negate":null,"default":null,"json_schema":{"type":"object","required":["x","label"],"properties":{"x":{"type":"number"},"label":{"type":"string"}}}}},
    {"name":"gains","section":"flags","param":{"key":"gains","kind":"valued","ty":"list<float>","negate":null,"default":null,"json_schema":{"type":"array","items":{"type":"number"}}}},
    {"name":"stamp","section":"flags","param":{"key":"stamp","kind":"valued","ty":"record<bytes: binary, on: datetime>","negate":null,"default":null,"json_schema":{"type":"object","required":["bytes","on"],"properties":{"bytes":{"type":"array","items":{"type":"integer","minimum":0,"maximum":255}},"on":{"type":"string","format":"date-time"}}}}},
    {"name":"days","section":"flags","param":{"key":"days","kind":"valued","ty":"list<datetime>","negate":null,"default":null,"json_schema":{"type":"array","items":{"type":"string","format":"date-time"}}}},
    {"name":"extra","section":"flags","param":{"key":"extra","kind":"valued","ty":"any","negate":null,"default":null,"json_schema":{}}},
    {"name":"either","section":"flags","param":{"key":"either","kind":"valued","ty":"oneof<int, string>","negate":null,"default":null,"json_schema":{"anyOf":[{"type":"integer"},{"type":"string"}]}}},
    {"name":"verbose","section":"flags","param":{"key":"verbose","kind":"count","ty":"int","negate":null,"default":"0","json_schema":{"type":"integer","minimum":0}}},
    {"name":"fail","section":"flags","param":{"key":"fail","kind":"switch","ty":"bool","negate":null,"default":null,"json_schema":{"type":"boolean"}}},
    {"name":"exit","section":"flags","param":{"key":"exit","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}}
  ],
  output: { framing: "json", schema: ShapesOutput },
  input: { framing: "json", schema: ShapesInput },
  errors: { Unfinished: Unfinished }
})
