/**
 * A form for a command: its fields come from `nus model`, and `nus explain` checks what is in
 * them, so a form takes exactly what the command does.
 */
import { Effect, type Schema } from "effect"
import { type Field, type Fields, fieldsOf, toDraft, type Values } from "./Field.ts"
import { type ExplainOptions, type ModelOptions, Nus, type NusFailure, type Target } from "./Nus.ts"
import type { Draft, ExplainReport, Model } from "./reports/index.ts"

export type { Clause, Field, Fields, Value, Values } from "./Field.ts"

export interface Form extends Fields<Model.Param> {
  readonly target: Target
  /** The command as the model has it, with its description, outputs and errors. */
  readonly model: Model.Command
}

/** Something nus has to say about the input. */
export interface Issue {
  readonly severity: ExplainReport.ExplainDiagnostic["severity"]
  readonly message: string
  /** The field it is about; `undefined` when it is about several, or about none. */
  readonly field: string | undefined
  /** The row of the clause the field is in. */
  readonly row: number | undefined
}

export interface Checked {
  /** Whether the command takes the values; `null` while only a run can tell. */
  readonly valid: boolean | null
  readonly issues: ReadonlyArray<Issue>
  /** The values as nus reads them, to preview with `Nus.plan` and to run with `Nus.observe`. */
  readonly draft: Draft.Draft
  readonly report: ExplainReport.ExplainReport
}

/** A form for each command of a target that can be run. */
export const forTarget = Effect.fn("Form.forTarget")(function*(
  target: Target,
  options?: ModelOptions
): Effect.fn.Return<ReadonlyArray<Form>, NusFailure, Nus> {
  const nus = yield* Nus
  const { commands } = yield* nus.model(target, options)
  return commands
    .filter(({ execution, usage }) => execution !== "group" && usage.hidden !== true)
    .map((model) => ({ ...fieldsOf(model), target, model }))
})

/** The values as a draft, the input `Nus.plan` and `Nus.observe` take. Text in it is as someone types it. */
export const draft = (form: Form, values: Values): Draft.Draft => toDraft(form, values, "typed")

/** What a field holds before anyone types: the default its parameter declares, as it would be typed. */
export const initial = ({ param }: Field<Model.Param>): Schema.Json | undefined => {
  switch (param.kind) {
    case "switch":
      return param.default === null ? undefined : param.default === "true"
    case "count":
      return param.default === null ? undefined : Number(param.default)
    case "rest":
    case "repeated":
      return param.default_words.length === 0 ? undefined : param.default_words
    default:
      return param.default_words[0]
  }
}

/** Has nus check the values, without running the command. */
export const check = Effect.fn("Form.check")(function*(
  form: Form,
  values: Values,
  options?: ExplainOptions
): Effect.fn.Return<Checked, NusFailure, Nus> {
  const nus = yield* Nus
  const draft = toDraft(form, values, "typed")
  const report = yield* nus.explain(form.target, { draft }, options)
  const issues = report.diagnostics.map(({ message, path = [], severity }): Issue => {
    const [section, key] = path.slice(-2)
    const inClause = path[0] === "clauses"
    const field = (inClause ? form.clause?.fields : form.fields)
      ?.find((field) => field.section === section && field.param.key === key)
    return { severity, message, field: field?.name, row: inClause && typeof path[2] === "number" ? path[2] : undefined }
  })
  return { valid: report.valid, issues, draft, report }
})
