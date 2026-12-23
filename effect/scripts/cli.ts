/**
 * Writes `src/Cli.ts` from the Usage spec of nus itself: what each command behind a report takes, and
 * which report it prints. With `--check` it writes nothing and fails when the module is out of date.
 *
 * It runs nus without the client, which needs the module to be there.
 */
import { Codegen } from "effect"
import { execFileSync } from "node:child_process"
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { basename, join } from "node:path"
import { type Field, fieldsOf } from "../src/Field.ts"
import type { Model } from "../src/reports/index.ts"

const commands = ["model", "explain", "plan", "inspect", "observe"]
const nus = join(import.meta.dirname, "../../target/install/bin/nus")
const file = join(import.meta.dirname, "../src/Cli.ts")

const pascalCase = (name: string) => name.replace(/(?:^|[-_])(\w)/g, (_, letter: string) => letter.toUpperCase())

/** nus as `nus model` describes any binary with a spec. Usage gives every CLI built with it the first request. */
const describe = (): Model.Model => {
  const directory = mkdtempSync(join(tmpdir(), "nusage-cli-"))
  try {
    const spec = join(directory, "nus.usage.kdl")
    writeFileSync(spec, execFileSync(nus, ["__usage_spec__"]))
    return JSON.parse(execFileSync(nus, ["model", "--json", spec], { encoding: "utf8", maxBuffer: 2 ** 26 }))
  } finally {
    rmSync(directory, { recursive: true })
  }
}

interface Output {
  readonly framing: string
  readonly select?: string
  readonly schema?: string
}

/** The type of a value, which `argv` writes. */
const typeOf = ({ key, kind, negate, ty }: Model.Param) => {
  if (kind === "switch" && negate === null) return "boolean"
  if (ty === "string" || ty === "path") {
    if (kind === "required" || kind === "optional" || kind === "valued") return "string"
    if (kind === "repeated" || kind === "rest") return "ReadonlyArray<string>"
  }
  throw new Error(`\`${key}\` is a ${kind} of ${ty}, which src/argv.ts does not write`)
}

const model = describe()
const definitions = commands.map((name) => {
  const command = model.commands.find(({ path }) => path.length === 1 && path[0] === name)
  if (command === undefined) throw new Error(`nus has no command ${name}`)
  const outputs = (command.usage.outputs ?? []) as unknown as ReadonlyArray<Output>
  const output = outputs.find(({ framing }) => framing === "json" || framing === "jsonl")
  if (output?.schema === undefined) throw new Error(`nus ${name} declares no JSON output with a schema`)
  const report = pascalCase(basename(JSON.parse(output.schema).$id, ".schema.json"))
  // Which output there is is not for the caller to pick, as the client decodes the one.
  const selectors = outputs.flatMap(({ select }) => select ?? [])
  const fields = fieldsOf(command).fields.filter(({ param }) => !selectors.includes(`--${param.long}`))

  const property = ({ name, param }: Field<Model.Param>) =>
    `${param.doc === null ? "" : Codegen.docComment(param.doc)}readonly ${name}${param.must_supply ? "" : "?"}: ${typeOf(param)}${
      param.must_supply ? "" : " | undefined"
    }`
  const args = `${pascalCase(name)}Args`
  const flags = fields.flatMap(({ name, param }) => param.long === null ? [] : [`${name}: ${Codegen.literal(`--${param.long}`)}`])
  const positionals = fields.filter(({ param, section }) => section === "args" && param.kind !== "rest")
  const rest = fields.find(({ param }) => param.kind === "rest")
  return `/** What \`nus ${name}\` takes. */
export interface ${args} {
${fields.map((field) => property(field).replace(/^/gm, "  ")).join("\n")}
}

${Codegen.docComment(command.about ?? name)}export const ${name}: Command<${args}, Reports.${report}.${report}> = {
  name: ${Codegen.literal(name)},
  selects: ${JSON.stringify(output.select === undefined ? [] : [output.select])},
  flags: {
    ${flags.join(",\n    ")}
  },
  positionals: ${JSON.stringify(positionals.map(({ name }) => name))},
  rest: ${rest === undefined ? "undefined" : Codegen.literal(rest.name)},
  report: Reports.${report}.${report},
  schemaVersion: Reports.${report}.schemaVersion
}
`
})

const source = `// Generated from the Usage spec of nus by \`mise run //effect:generate\`. Do not edit.
import type { Command } from "./argv.ts"
import * as Reports from "./reports/index.ts"

${definitions.join("\n")}`

// Git checks the module out with CRLF on Windows, unless it is told not to.
const isCurrent = () => readFileSync(file, "utf8").replaceAll("\r\n", "\n") === source

if (!process.argv.includes("--check")) {
  writeFileSync(file, source)
} else if (!isCurrent()) {
  console.error("src/Cli.ts is out of date with the nus of this checkout.\nRun `mise run //effect:generate`.")
  process.exitCode = 1
}
