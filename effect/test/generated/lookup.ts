// Generated from lookup.nu by nusage-effect. Do not edit.
import * as Schema from "effect/Schema"
import type * as Effect from "effect/Effect"
import { type NusFailure, type Nus, Script } from "@notlabs/nusage"

export type LookupArgs = { readonly "id": string, readonly "tags"?: globalThis.ReadonlyArray<string>, readonly "times"?: number, readonly "wait"?: number, readonly "max_size"?: number, readonly "format"?: "tar" | "zip", readonly "verbose"?: number, readonly "dry_run"?: boolean, readonly "cache"?: boolean, readonly "filter"?: { readonly "owner": string, readonly "level": number } }

export const LookupArgs = Schema.Struct({ "id": Schema.String.annotate({ "description": "The record's id" }), "tags": Schema.optionalKey(Schema.Array(Schema.String).annotate({ "description": "Tags the record must have" })), "times": Schema.optionalKey(Schema.Number.annotate({ "description": "How often to try" }).check(Schema.isInt().annotate({ "expected": "an integer" }))), "wait": Schema.optionalKey(Schema.Number.annotate({ "description": "How long to wait between tries", "x-nu": { "type": "duration", "unit": "ns" } }).check(Schema.isInt().annotate({ "expected": "an integer" }))), "max_size": Schema.optionalKey(Schema.Number.annotate({ "description": "The largest record to return", "x-nu": { "type": "filesize", "unit": "b" } }).check(Schema.isInt().annotate({ "expected": "an integer" }))), "format": Schema.optionalKey(Schema.Literals(["tar", "zip"]).annotate({ "description": "Archive format" })), "verbose": Schema.optionalKey(Schema.Number.annotate({ "description": "Say more" }).check(Schema.isInt().annotate({ "expected": "an integer" })).check(Schema.isGreaterThanOrEqualTo(0).annotate({ "expected": "a value greater than or equal to 0" }))), "dry_run": Schema.optionalKey(Schema.Boolean.annotate({ "description": "Look, and change nothing" })), "cache": Schema.optionalKey(Schema.Boolean.annotate({ "description": "Read the cache first" })), "filter": Schema.optionalKey(Schema.Struct({ "owner": Schema.String, "level": Schema.Int }).annotate({ "description": "What the record must match" })) })

export type LookupOutput = { readonly "id": string, readonly "tags": globalThis.ReadonlyArray<string>, readonly "times": number, readonly "wait": number, readonly "format": Schema.Json, readonly "verbose": number, readonly "dry_run": boolean, readonly "cache": boolean, readonly "filter": Schema.Json }

export const LookupOutput = Schema.Struct({ "id": Schema.String, "tags": Schema.Array(Schema.String), "times": Schema.Int, "wait": Schema.Number.annotate({ "x-nu": { "type": "duration", "unit": "ns" } }).check(Schema.isInt().annotate({ "expected": "an integer" })), "format": Schema.Json.annotate({ "expected": "JSON value" }), "verbose": Schema.Int, "dry_run": Schema.Boolean, "cache": Schema.Boolean, "filter": Schema.Json.annotate({ "expected": "JSON value" }) })

export type NotFoundData = { readonly "id": string }

export const NotFoundData = Schema.Struct({ "id": Schema.String })

export class NotFound extends Schema.TaggedError<NotFound>()("NotFound", { data: NotFoundData }) {
  override get message() {
    return "NotFound"
  }
}

export type ForbiddenData = Schema.Json

export const ForbiddenData = Schema.Json.annotate({ "expected": "JSON value" })

export class Forbidden extends Schema.TaggedError<Forbidden>()("Forbidden", { data: ForbiddenData }) {
  override get message() {
    return "Forbidden"
  }
}

/** Look a record up */
export const lookup: (args: LookupArgs) => Effect.Effect<LookupOutput, NotFound | Forbidden | NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/lookup.nu", import.meta.url) },
  command: [],
  fields: [
    {"name":"id","section":"args","param":{"key":"id","kind":"required","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}},
    {"name":"tags","section":"args","param":{"key":"tags","kind":"rest","ty":"string","negate":null,"default":null,"json_schema":{"type":"array","items":{"type":"string"}}}},
    {"name":"times","section":"flags","param":{"key":"times","kind":"valued","ty":"int","negate":null,"default":"1","json_schema":{"type":"integer"}}},
    {"name":"wait","section":"flags","param":{"key":"wait","kind":"valued","ty":"duration","negate":null,"default":null,"json_schema":{"type":"integer","x-nu":{"type":"duration","unit":"ns"}}}},
    {"name":"max_size","section":"flags","param":{"key":"max_size","kind":"valued","ty":"filesize","negate":null,"default":null,"json_schema":{"type":"integer","x-nu":{"type":"filesize","unit":"b"}}}},
    {"name":"format","section":"flags","param":{"key":"format","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string","enum":["tar","zip"]}}},
    {"name":"verbose","section":"flags","param":{"key":"verbose","kind":"count","ty":"int","negate":null,"default":"0","json_schema":{"type":"integer","minimum":0}}},
    {"name":"dry_run","section":"flags","param":{"key":"dry_run","kind":"switch","ty":"bool","negate":null,"default":null,"json_schema":{"type":"boolean"}}},
    {"name":"cache","section":"flags","param":{"key":"cache","kind":"switch","ty":"bool","negate":"no-cache","default":"true","json_schema":{"type":"boolean"}}},
    {"name":"filter","section":"flags","param":{"key":"filter","kind":"valued","ty":"record<owner: string, level: int>","negate":null,"default":null,"json_schema":{"type":"object","required":["owner","level"],"properties":{"owner":{"type":"string"},"level":{"type":"integer"}}}}}
  ],
  output: { framing: "json", schema: LookupOutput },
  errors: { NotFound: NotFound, Forbidden: Forbidden }
})
