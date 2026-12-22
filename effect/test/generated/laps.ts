// Generated from laps.nu by nusage-effect. Do not edit.
import * as Schema from "effect/Schema"
import { Script, type NusFailure, type Nus } from "@notlabs/nusage"
import type * as Duration from "effect/Duration"
import type * as Effect from "effect/Effect"

export type LapsArgs = { readonly "limit"?: Duration.Duration, readonly "rests"?: { readonly "first": Duration.Duration, readonly "each": globalThis.ReadonlyArray<Duration.Duration> } }

export const LapsArgs = Schema.Struct({ "limit": Schema.optionalKey(Script.duration("ns").annotate({ "description": "The longest a run may take" })), "rests": Schema.optionalKey(Schema.Struct({ "first": Script.duration("ns"), "each": Schema.Array(Script.duration("ns")) }).annotate({ "description": "Rests before and between the laps" })) })

export type LapsOutput = { readonly "total": Duration.Duration, readonly "mean": Duration.Duration, readonly "rest": Duration.Duration | null }

export const LapsOutput = Schema.Struct({ "total": Script.duration("ms"), "mean": Script.duration("min"), "rest": Schema.Union([Script.duration("sec"), Schema.Null]) })

export type LapsInput = globalThis.ReadonlyArray<Duration.Duration>

export const LapsInput = Schema.Array(Script.duration("sec"))

export type TooLongData = { readonly "over": Duration.Duration }

export const TooLongData = Schema.Struct({ "over": Script.duration("ns") })

export class TooLong extends Schema.TaggedError<TooLong>()("TooLong", { data: TooLongData }) {
  override get message() {
    return "TooLong"
  }
}

/** Add up the laps read from standard input */
export const laps: (args: LapsArgs, input: LapsInput) => Effect.Effect<LapsOutput, TooLong | NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/laps.nu", import.meta.url) },
  command: [],
  fields: [
    {"name":"limit","section":"flags","param":{"key":"limit","kind":"valued","ty":"duration","negate":null,"default":null,"json_schema":{"type":"integer","x-nu":{"type":"duration","unit":"ns"},"enum":[60000000000,3600000000000]},"choice_words":["1min","1hr"]}},
    {"name":"rests","section":"flags","param":{"key":"rests","kind":"valued","ty":"record<first: duration, each: list<duration>>","negate":null,"default":null,"json_schema":{"type":"object","required":["first","each"],"properties":{"first":{"type":"integer","x-nu":{"type":"duration","unit":"ns"}},"each":{"type":"array","items":{"type":"integer","x-nu":{"type":"duration","unit":"ns"}}}}}}}
  ],
  output: { framing: "json", schema: LapsOutput },
  input: { framing: "json", schema: LapsInput },
  errors: { TooLong: TooLong }
})
