/**
 * Writes `src/reports/` from the JSON Schemas nus publishes, one module a schema, so no
 * report type is written by hand. With `--check` it writes nothing and fails when a module is
 * missing, out of date or left over.
 */
import { Codegen, JsonSchema, SchemaRepresentation } from "effect"
import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { join } from "node:path"

const schemas = join(import.meta.dirname, "../../crates/nusage/schemas")
const reports = join(import.meta.dirname, "../src/reports")
const suffix = ".schema.json"
const definition = "#/$defs/"

const pascalCase = (name: string) => name.replace(/(?:^|[-_])(\w)/g, (_, letter: string) => letter.toUpperCase())

/** The versions a schema pins `schema_version` to, wherever a report carries it. */
const versions = (schema: unknown): ReadonlyArray<number> => {
  if (typeof schema !== "object" || schema === null) return []
  return Object.entries(schema).flatMap(([key, value]) =>
    key === "schema_version" && typeof value?.const === "number" ? [value.const] : versions(value)
  )
}

const banner = (source: string) =>
  `// Generated from ${source} by \`mise run //effect:generate\`. Do not edit.\n`

const report = (file: string): readonly [name: string, source: string] => {
  const name = pascalCase(file.slice(0, -suffix.length))
  const json = JSON.parse(readFileSync(join(schemas, file), "utf8"), (key, value) => {
    if (key === "$defs") {
      return Object.fromEntries(Object.entries(value).map(([name, schema]) => [pascalCase(name), schema]))
    }
    return key === "$ref" && value.startsWith(definition)
      ? definition + pascalCase(value.slice(definition.length))
      : value
  })
  const { representation, references } = SchemaRepresentation.toRepresentation(
    SchemaRepresentation.fromJsonSchemaDocument(JsonSchema.fromSchemaDraft2020_12(json)).ast
  )
  const module = new Codegen.Module()
  module.addSchemas({ [name]: representation }, { references })
  const [version, ...others] = new Set(versions(json))
  if (others.length > 0) throw new Error(`${file} pins more than one schema_version`)
  if (version !== undefined) {
    module.add(Codegen.code`/** The \`schema_version\` this module reads. */\nexport const schemaVersion = ${version}`)
  }
  return [name, `${banner(`crates/nusage/schemas/${file}`)}${module.print()}`]
}

const modules = readdirSync(schemas).filter((file) => file.endsWith(suffix)).sort().map(report)
const expected = new Map<string, string>([
  ...modules.map(([name, source]) => [`${name}.ts`, source] as const),
  [
    "index.ts",
    banner(`crates/nusage/schemas`) + modules.map(([name]) => `export * as ${name} from "./${name}.ts"\n`).join("")
  ] as const
])

mkdirSync(reports, { recursive: true })
const present = readdirSync(reports)
const leftOver = present.filter((file) => !expected.has(file))
const outOfDate = [...expected].filter(([file, source]) =>
  // Git checks them out with CRLF on Windows, unless it is told not to.
  !present.includes(file) || readFileSync(join(reports, file), "utf8").replaceAll("\r\n", "\n") !== source
)

if (process.argv.includes("--check")) {
  const stale = [...outOfDate.map(([file]) => file), ...leftOver]
  if (stale.length > 0) {
    console.error(`src/reports is out of date: ${stale.join(", ")}\nRun \`mise run //effect:generate\`.`)
    process.exitCode = 1
  }
} else {
  for (const file of leftOver) rmSync(join(reports, file))
  for (const [file, source] of outOfDate) writeFileSync(join(reports, file), source)
}
