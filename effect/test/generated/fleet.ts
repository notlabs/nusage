// Generated from fleet by nusage-effect. Do not edit.
import * as Schema from "effect/Schema"
import type * as Effect from "effect/Effect"
import { type NusFailure, type Nus, Script } from "@notlabs/nusage"

export type RestartArgs = { readonly "service": string, readonly "region"?: string }

export const RestartArgs = Schema.Struct({ "service": Schema.String, "region": Schema.optionalKey(Schema.String.annotate({ "description": "Where to act" })) })

/** Restart one service */
export const restart: (args: RestartArgs) => Effect.Effect<string, NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/fleet/mod.nu", import.meta.url) },
  command: ["restart"],
  fields: [
    {"name":"service","section":"args","param":{"key":"service","kind":"required","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}},
    {"name":"region","section":"flags","param":{"key":"region","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}}
  ],
  output: { framing: "text", schema: Schema.String },
  errors: {}
})

export type DbMigrateArgs = { readonly "version": number, readonly "region"?: string }

export const DbMigrateArgs = Schema.Struct({ "version": Schema.Int, "region": Schema.optionalKey(Schema.String.annotate({ "description": "Where to act" })) })

export type DbMigrateOutput = { readonly "version": number, readonly "region": Schema.Json }

export const DbMigrateOutput = Schema.Struct({ "version": Schema.Int, "region": Schema.Json.annotate({ "expected": "JSON value" }) })

export type LockedData = { readonly "at": number }

export const LockedData = Schema.Struct({ "at": Schema.Int })

export class Locked extends Schema.TaggedError<Locked>()("Locked", { data: LockedData }) {
  override get message() {
    return "Locked"
  }
}

/** Migrate the schema */
export const dbMigrate: (args: DbMigrateArgs) => Effect.Effect<DbMigrateOutput, Locked | NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/fleet/mod.nu", import.meta.url) },
  command: ["db","migrate"],
  fields: [
    {"name":"version","section":"args","param":{"key":"version","kind":"required","ty":"int","negate":null,"default":null,"json_schema":{"type":"integer"}}},
    {"name":"region","section":"flags","param":{"key":"region","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}}
  ],
  selects: [
    {"path":["flags","json"],"value":"true"}
  ],
  output: { framing: "json", schema: DbMigrateOutput },
  errors: { Locked: Locked }
})

export type StatusArgs = { readonly "region"?: string }

export const StatusArgs = Schema.Struct({ "region": Schema.optionalKey(Schema.String.annotate({ "description": "Where to act" })) })

export type StatusOutput = globalThis.ReadonlyArray<{ readonly "name": string, readonly "up": number }>

export const StatusOutput = Schema.Array(Schema.Struct({ "name": Schema.String, "up": Schema.Number.annotate({ "x-nu": { "type": "duration", "unit": "ns" } }).check(Schema.isInt().annotate({ "expected": "an integer" })) }))

/** List the services */
export const status: (args?: StatusArgs) => Effect.Effect<StatusOutput, NusFailure, Nus> = Script.make({
  target: { script: new URL("../scripts/fleet/mod.nu", import.meta.url) },
  command: ["status"],
  fields: [
    {"name":"region","section":"flags","param":{"key":"region","kind":"valued","ty":"string","negate":null,"default":null,"json_schema":{"type":"string"}}}
  ],
  output: { framing: "jsonl", schema: StatusOutput },
  errors: {}
})
