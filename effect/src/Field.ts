/** Values as the fields of a draft, the one input every target takes whatever its flags are called. */
import { Duration, Option } from "effect"
import type { Draft, Model } from "./reports/index.ts"

/** What of a parameter decides how its values are written. */
export type FieldParam = Pick<Model.Param, "key" | "kind" | "ty" | "negate" | "default" | "json_schema" | "choice_words">

export interface Field<P extends FieldParam = FieldParam> {
  /** The property that holds its value. */
  readonly name: string
  readonly section: "args" | "flags"
  readonly param: P
}

/** A repeatable group of parameters: its value is a list of rows, each with the group's fields. */
export interface Clause<P extends FieldParam = FieldParam> {
  readonly name: string
  readonly key: string
  readonly fields: ReadonlyArray<Field<P>>
}

export interface Fields<P extends FieldParam = FieldParam> {
  readonly command: ReadonlyArray<string>
  readonly fields: ReadonlyArray<Field<P>>
  readonly clause?: Clause<P> | undefined
}

/** A value as JSON has it, except that a duration is one. */
export type Value =
  | null
  | boolean
  | number
  | string
  | Duration.Duration
  | ReadonlyArray<Value>
  | { readonly [key: string]: Value }

export type Values = { readonly [name: string]: Value | undefined }

/** The fields of a command, each named by its key, and by section where an argument and a flag share one. */
export const fieldsOf = (command: Model.Command): Fields<Model.Param> => {
  const fields = (inClause: boolean) => {
    const args = command.positionals.filter((param) => param.clause === inClause)
    const flags = command.flags.filter((param) => param.clause === inClause)
    const shared = new Set(args.map(({ key }) => key).filter((key) => flags.some((flag) => flag.key === key)))
    const field = (section: "args" | "flags") => (param: Model.Param): Field<Model.Param> => ({
      name: shared.has(param.key) ? `${section}_${param.key}` : param.key,
      section,
      param
    })
    return [...args.map(field("args")), ...flags.map(field("flags"))]
  }
  const own = fields(false)
  const key = command.clause_key
  return {
    command: command.path,
    fields: own,
    clause: key === undefined ? undefined : {
      name: own.some(({ name }) => name === key) ? `clauses_${key}` : key,
      key,
      fields: fields(true)
    }
  }
}

const isRecord = (value: Value | undefined): value is { readonly [key: string]: Value } =>
  typeof value === "object" && value !== null && !Array.isArray(value) && !Duration.isDuration(value)

const countsTime = ({ "x-nu": nu }: { readonly [key: string]: Value }) => isRecord(nu) && nu.type === "duration"

/** The member of a union the value belongs to, by its JSON type and required properties. */
const memberFor = (value: Value, schema: Value | undefined): { readonly [key: string]: Value } => {
  if (!isRecord(schema)) return {}
  if (!Array.isArray(schema.anyOf)) return schema
  const isDuration = Duration.isDuration(value)
  const type = value === null ? "null" : Array.isArray(value) ? "array" : isDuration ? "number" : typeof value
  const members = schema.anyOf.map((member) => memberFor(value, member)).filter((member) =>
    (member.type === type || (member.type === "integer" && (isDuration || Number.isInteger(value)))) &&
    (!isRecord(value) || !Array.isArray(member.required) || member.required.every((key) => String(key) in value))
  )
  // A number is one of nanoseconds only where it can be no other.
  return members.find((member) => countsTime(member) === isDuration) ?? members[0] ?? {}
}

const binary = (bytes: ReadonlyArray<Value>) =>
  `0x[${bytes.map((byte) => Number(byte).toString(16).padStart(2, "0")).join("")}]`

/** A duration to the nanosecond, however long. An infinite one is written as such, which nus refuses. */
const duration = (value: Duration.Duration) =>
  Option.match(Duration.toNanos(value), { onNone: () => Duration.format(value), onSome: (nanos) => `${nanos}ns` })

/** A value as NUON: JSON, with the units and datetimes its schema names. */
const nuon = (value: Value, schema: Value | undefined): string => {
  if (Duration.isDuration(value)) return duration(value)
  const { format, items, properties, "x-nu": nu } = memberFor(value, schema)
  if (Array.isArray(value)) return `[${value.map((item) => nuon(item, items)).join(", ")}]`
  if (isRecord(value)) {
    return `{${
      Object.entries(value).map(([key, item]) =>
        `${JSON.stringify(key)}: ${nuon(item, isRecord(properties) ? properties[key] : undefined)}`
      ).join(", ")
    }}`
  }
  if (typeof value === "number" && isRecord(nu)) return `${value}${String(nu.unit)}`
  return typeof value === "string" && format !== "date-time" ? JSON.stringify(value) : String(value)
}

/** One word of the command line. Text is passed on as it is, so a form can hold what the user typed. */
const word = (value: Value, { choice_words = [], ty }: FieldParam, schema: Value | undefined): string | null => {
  if (value === null || typeof value === "string") return value
  if (ty === "binary" && Array.isArray(value)) return binary(value)
  const written = nuon(value, schema)
  // Of the ways to write a choice, Usage takes only the one it is declared with.
  const { enum: choices = [] } = memberFor(value, schema)
  const chosen = Array.isArray(choices) ? choices.findIndex((choice) => nuon(choice, schema) === written) : -1
  return choice_words[chosen] ?? written
}

/** The words for a value, one an occurrence. */
const words = (value: Value, param: FieldParam): ReadonlyArray<string | null> => {
  switch (param.kind) {
    case "switch":
      // Leaving the switch out says `false`, and is the only way to where nothing negates it.
      return value === false && param.negate === null && param.default !== "true" ? [] : [String(value)]
    case "count":
      return typeof value === "number" ? Array.from({ length: value }, () => "1") : [word(value, param, undefined)]
    case "rest":
    case "repeated": {
      const { items } = memberFor([], param.json_schema)
      return Array.isArray(value)
        ? value.map((item) => word(item, param, items))
        : [word(value, param, items)]
    }
    default:
      return [word(value, param, param.json_schema)]
  }
}

/** The draft that supplies the values. What is `undefined` or names no field is left out. */
export const toDraft = ({ clause, command, fields }: Fields, values: Values): Draft.Draft => {
  const occurrences = (fields: ReadonlyArray<Field>, values: Values, prefix: ReadonlyArray<string | number>) =>
    fields.flatMap(({ name, param, section }) => {
      const value = values[name]
      return value === undefined
        ? []
        : words(value, param).map((value) => ({ path: [...prefix, section, param.key], value }))
    })
  const rows = clause && values[clause.name]
  return {
    command,
    fields: [
      ...occurrences(fields, values, []),
      ...(clause && Array.isArray(rows)
        ? rows.flatMap((row, index) => isRecord(row) ? occurrences(clause.fields, row, ["clauses", clause.key, index]) : [])
        : [])
    ]
  }
}
