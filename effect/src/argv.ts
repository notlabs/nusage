/** The command line of nus, from values under the names its Usage spec has them by: see `./Cli.ts`. */
import type { Schema } from "effect"

type Value = string | boolean | ReadonlyArray<string> | undefined

/** What a command takes: `Args extends Values<Args>` has only values that `argv` writes. */
export type Values<Args> = { readonly [name in keyof Args]: Value }

/** A command of nus that prints a report, as `Args` has what it takes. */
export interface Command<Args, Report> {
  readonly name: string
  /** The flags that ask for the report, where the command prints something else by default. */
  readonly selects: ReadonlyArray<string>
  readonly flags: { readonly [name in keyof Args]?: string }
  readonly positionals: ReadonlyArray<keyof Args>
  /** The words that go after `--`. */
  readonly rest: keyof Args | undefined
  readonly report: Schema.Decoder<Report>
  readonly schemaVersion: number
}

/** The words that give the command the values. What is `undefined` is left out, and so is a switch that is off. */
export const argv = <Args extends Values<Args>>(
  { flags, name, positionals, rest, selects }: Command<Args, unknown>,
  args: Args
): ReadonlyArray<string> => {
  const valuesOf = (name: keyof Args): ReadonlyArray<string | true> => {
    const value: Value = args[name]
    return value === undefined || value === false ? [] : typeof value === "object" ? value : [value]
  }
  const words = (name: keyof Args) => valuesOf(name).map(String)
  return [
    name,
    ...selects,
    ...(Object.keys(flags) as Array<keyof Args>).flatMap((name) =>
      valuesOf(name).map((value) => value === true ? flags[name]! : `${flags[name]}=${value}`)
    ),
    ...positionals.flatMap(words),
    ...(rest === undefined || args[rest] === undefined ? [] : ["--", ...words(rest)])
  ]
}
