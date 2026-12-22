/** Writes a typed function for each command of a script, a directory of scripts or a Mise task. */
import { Codegen, Data, Effect, FileSystem, JsonSchema, Path, SchemaRepresentation } from "effect"
import type { Schema } from "effect"
import { type Field, fieldsOf } from "./Field.ts"
import { Nus, type NusFailure } from "./Nus.ts"
import type { Model } from "./reports/index.ts"

/** A command whose calls cannot be typed. */
export class CannotGenerate extends Data.TaggedError("CannotGenerate")<{
  readonly target: string
  readonly message: string
}> {}

export interface Module {
  readonly file: string
  readonly source: string
}

export interface GenerateOptions {
  readonly scripts?: ReadonlyArray<string> | undefined
  readonly tasks?: ReadonlyArray<string> | undefined
  /** The directory the modules go to. They find their scripts by the relative path from it. */
  readonly out: string
}

const pascalCase = (words: string) => words.replace(/(?:^|[^A-Za-z0-9]+)([A-Za-z0-9])/g, (_, letter) => letter.toUpperCase())
const camelCase = (words: string) => pascalCase(words).replace(/^./, (letter) => letter.toLowerCase())

type Json = { readonly [key: string]: Schema.Json }

/** The unit of the numbers that are durations. */
const durationUnit = (annotations: { readonly [key: string]: unknown } | undefined) => {
  const nu = annotations?.["x-nu"] as { readonly type: string; readonly unit: string } | undefined
  return nu?.type === "duration" ? nu.unit : undefined
}

/** A duration as any number of its unit, or null: nus checks its choices and bounds, which are numbers too. */
const anyDuration = (schema: JsonSchema.JsonSchema): JsonSchema.JsonSchema => {
  if (durationUnit(schema) === undefined) return schema
  const { description, type, "x-nu": nu } = schema
  const number = { type: "number", "x-nu": nu }
  return {
    ...(Array.isArray(type) && type.includes("null") ? { anyOf: [number, { type: "null" }] } : number),
    ...(description !== undefined && { description })
  }
}

/** Has the numbers that are durations decode to them. */
const withDurations = (node: SchemaRepresentation.Representation): SchemaRepresentation.Representation => {
  const typed = <A extends { readonly type: SchemaRepresentation.Representation }>(member: A): A => ({
    ...member,
    type: withDurations(member.type)
  })
  switch (node._tag) {
    case "Number": {
      const unit = durationUnit(node.annotations)
      if (unit === undefined) return node
      const { "x-nu": _, ...annotations } = node.annotations!
      const toCode = (): SchemaRepresentation.Generation.DeclarationOutput => ({
        runtime: `Script.duration(${Codegen.literal(unit)})`,
        Type: "Duration.Duration",
        importDeclarations: [
          `import { Script } from "@notlabs/nusage"`,
          `import type * as Duration from "effect/Duration"`
        ]
      })
      return { _tag: "Declaration", annotations: { ...annotations, toCode }, typeParameters: [], checks: [] }
    }
    case "Arrays":
      return { ...node, elements: node.elements.map(typed), rest: node.rest.map(withDurations) }
    case "Objects":
      return {
        ...node,
        propertySignatures: node.propertySignatures.map(typed),
        indexSignatures: node.indexSignatures.map(typed)
      }
    case "Union":
      return { ...node, types: node.types.map(withDurations) }
    case "Suspend":
      return { ...node, thunk: withDurations(node.thunk) }
    default:
      return node
  }
}

/** Imports a JSON Schema into the module as a type and the schema that decodes it. */
const addSchema = (module: Codegen.Module, name: string, json: Model.JsonSchema) => {
  const { references, representation } = SchemaRepresentation.toRepresentation(
    SchemaRepresentation.fromJsonSchemaDocument(JsonSchema.fromSchemaDraft2020_12(json as Json), {
      // A Nushell record type names the columns that matter, so the rest are dropped.
      closeObjects: true,
      includeAnnotationKey: (key) => key === "x-nu",
      onEnter: anyDuration,
      patterns: "apply"
    }).ast
  )
  return module.addSchemas({ [name]: withDurations(representation) }, {
    references: Object.fromEntries(Object.entries(references).map(([ref, node]) => [ref, withDurations(node)]))
  }).get(name)!
}

const described = (schema: Model.JsonSchema, description: string | null): Schema.Json =>
  description === null || typeof schema === "boolean" ? schema : { description, ...schema as Json }

const argsSchema = (fields: ReadonlyArray<Field<Model.Param>>, clause?: readonly [name: string, rows: Json]): Json => ({
  type: "object",
  additionalProperties: false,
  required: fields.filter(({ param }) => param.must_supply).map(({ name }) => name),
  properties: {
    ...Object.fromEntries(fields.map(({ name, param }) => [name, described(param.json_schema, param.doc)])),
    ...(clause && { [clause[0]]: clause[1] })
  }
})

const listOf = (framing: Model.Framing, schema: Model.JsonSchema): Model.JsonSchema =>
  framing === "jsonl" ? { type: "array", items: schema } : schema

/** What the runtime needs of a field, without the documentation the types have. */
const runtimeField = ({ name, param, section }: Field<Model.Param>) => ({
  name,
  section,
  param: {
    key: param.key,
    kind: param.kind,
    ty: param.ty,
    negate: param.negate,
    default: param.default,
    json_schema: param.json_schema,
    choice_words: param.choice_words
  }
})

/** Whether `nus observe` can run the command: a script does itself, and Mise runs a task. */
const canRun = ({ task }: Model.Model) => ({ execution, is_provider, usage }: Model.Command) =>
  usage.hidden !== true && !is_provider && (typeof execution === "string"
    ? execution === "external" && task !== undefined
    : "script" in execution || "handler" in execution)

// As `addSchemas` imports it, so a module has one `Schema`.
const schema = Codegen.importNamespace("effect/Schema", "Schema")
const effect = Codegen.importNamespace("effect/Effect", "Effect", { typeOnly: true })
const nus = Codegen.importNamed("@notlabs/nusage", "Nus", { typeOnly: true })
const nusFailure = Codegen.importNamed("@notlabs/nusage", "NusFailure", { typeOnly: true })
const script = Codegen.importNamed("@notlabs/nusage", "Script")

/** The error classes of a module, shared by the commands that declare the same error. */
const errorClasses = (module: Codegen.Module) => {
  const classes = new Map<string, Codegen.DeclarationBinding>()
  return ({ doc, json_schema = {}, tag }: Model.ErrorVariant) => {
    const identity = JSON.stringify([tag, json_schema])
    const known = classes.get(identity)
    if (known !== undefined) return known
    const data = addSchema(module, `${pascalCase(tag)}Data`, json_schema)
    const binding = module.declare(tag)
    const quoted = Codegen.literal(tag)
    module.define(binding, [
      Codegen.code`${doc === undefined ? "" : Codegen.docComment(doc)}export class ${binding} extends ${schema}.TaggedError<${binding}>()(${quoted}, { data: ${data} }) {
  override get message() {
    return ${Codegen.literal(doc ?? tag)}
  }
}`
    ], [data])
    classes.set(identity, binding)
    return binding
  }
}

const generate = Effect.fnUntraced(function*(
  target: string,
  model: Model.Model,
  location: Codegen.Fragment
) {
  const commands = model.commands.filter(canRun(model))
  if (commands.length === 0) {
    return yield* new CannotGenerate({ target, message: `${target} has no command that a script or a Mise task runs` })
  }
  const module = new Codegen.Module()
  const errorClass = errorClasses(module)

  for (const command of commands) {
    const words = [model.bin, ...command.path].join(" ")
    const { errors = [], input, json_output: output } = command
    if (input !== undefined && input.framing !== "text" && input.json_schema === undefined) {
      return yield* new CannotGenerate({
        target,
        message: `${words} reads ${input.ty}, and JSON has no way to write a value of it`
      })
    }
    const type = pascalCase(command.path.length === 0 ? model.bin : command.path.join(" "))

    // The flags that select the output are the function's to pass.
    const selects = output?.fields ?? []
    const { clause, fields: all } = fieldsOf(command)
    const fields = all.filter(({ param, section }) =>
      !selects.some(({ path }) => path[0] === section && path[1] === param.key)
    )
    const rows = clause && { type: "array", items: argsSchema(clause.fields) }
    const args = addSchema(module, `${type}Args`, argsSchema(fields, clause && [clause.name, rows!]))
    // Input that has to be given comes after the arguments, so they have to be given too.
    const required = input?.required === true
    const optional = !required && fields.every(({ param }) => !param.must_supply)

    const value = output && addSchema(module, `${type}Output`, listOf(output.framing, output.json_schema))
    const body = input && addSchema(
      module,
      `${type}Input`,
      input.framing === "text" ? { type: "string" } : listOf(input.framing, input.json_schema!)
    )
    const classes = errors.map((error) => [error.tag, errorClass(error)] as const)

    const binding = module.declare(camelCase(type))
    const failures = Codegen.join([...classes.map(([, binding]) => binding), nusFailure], " | ")
    const list = (items: ReadonlyArray<unknown>) =>
      items.length === 0 ? "[]" : `[\n    ${items.map((item) => JSON.stringify(item)).join(",\n    ")}\n  ]`
    const properties = [
      Codegen.code`target: ${location}`,
      Codegen.code`command: ${JSON.stringify(command.path)}`,
      Codegen.code`fields: ${list(fields.map(runtimeField))}`,
      clause && Codegen.code`clause: ${JSON.stringify({ ...clause, fields: clause.fields.map(runtimeField) })}`,
      selects.length > 0 && Codegen.code`selects: ${list(selects)}`,
      Codegen.code`output: { framing: ${Codegen.literal(output?.framing ?? "text")}, schema: ${value ?? Codegen.code`${schema}.String`} }`,
      input && Codegen.code`input: { framing: ${Codegen.literal(input.framing)}, schema: ${body!} }`,
      classes.length === 0 ? "errors: {}" : Codegen.code`errors: { ${
        Codegen.join(classes.map(([tag, binding]) => Codegen.code`${Codegen.propertyKey(tag)}: ${binding}`), ", ")
      } }`
    ].filter((property) => property !== undefined && property !== false)
    const about = command.about_long ?? command.about
    module.define(binding, [
      Codegen.code`${about === null ? "" : Codegen.docComment(about)}export const ${binding}: (args${optional ? "?" : ""}: ${args}${
        body && Codegen.code`, input${required ? "" : "?"}: ${body}`
      }) => ${effect}.Effect<${value ?? "string"}, ${failures}, ${nus}> = ${script}.make({
  ${Codegen.join(properties, ",\n  ")}
})`
    ], [value, body, ...classes.map(([, binding]) => binding)].filter((binding) => binding !== undefined))
  }
  return `// Generated from ${target} by nusage-effect. Do not edit.\n${module.print()}`
})

/** The modules for the targets, without writing them. */
export const modules = Effect.fn("generate.modules")(function*(
  { out, scripts = [], tasks = [] }: GenerateOptions
): Effect.fn.Return<
  ReadonlyArray<Module>,
  NusFailure | CannotGenerate,
  Nus | FileSystem.FileSystem | Path.Path
> {
  const nus = yield* Nus
  const fs = yield* FileSystem.FileSystem
  const path = yield* Path.Path

  const fromScript = Effect.fnUntraced(function*(given: string) {
    // A directory's commands are known by the directory, and run through its `mod.nu`.
    const source = path.basename(given) === "mod.nu" ? path.dirname(given) : given
    const isDirectory = yield* fs.stat(source).pipe(
      Effect.map(({ type }) => type === "Directory"),
      Effect.catch(() => Effect.succeed(false))
    )
    const model = yield* nus.model({ script: source })
    const from = path.relative(path.resolve(out), path.resolve(isDirectory ? path.join(source, "mod.nu") : source))
    const url = from.split(path.sep).map(encodeURIComponent).join("/")
    return {
      file: `${path.basename(path.resolve(source), ".nu")}.ts`,
      source: yield* generate(
        path.basename(path.resolve(source)),
        model,
        `{ script: new URL(${Codegen.literal(url.startsWith("..") ? url : `./${url}`)}, import.meta.url) }`
      )
    }
  })
  const fromTask = Effect.fnUntraced(function*(task: string) {
    const model = yield* nus.model({ task })
    return {
      file: `${task.replace(/[^A-Za-z0-9]+/g, "-").replace(/^-|-$/g, "")}.ts`,
      source: yield* generate(task, model, `{ task: ${Codegen.literal(task)} }`)
    }
  })

  const written = yield* Effect.all([...scripts.map(fromScript), ...tasks.map(fromTask)], { concurrency: 4 })
  const files = written.map(({ file }) => file)
  const twice = files.find((file, index) => files.indexOf(file) !== index)
  if (twice !== undefined) {
    return yield* new CannotGenerate({ target: twice, message: `two targets would both be written to ${twice}` })
  }
  return written
})
