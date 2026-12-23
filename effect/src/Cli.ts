// Generated from the Usage spec of nus by `mise run //effect:generate`. Do not edit.
import type { Command } from "./argv.ts"
import * as Reports from "./reports/index.ts"

/** What `nus model` takes. */
export interface ModelArgs {
  /** A script, directory of scripts, `.kdl` spec file or active Mise task name */
  readonly source: string
  /** JSON file with authoritative task info or host facts, as for plan */
  readonly context?: string | undefined
  /** Inline equivalent of --context */
  readonly context_json?: string | undefined
  /** Take the source as a public Mise task name, whatever file or directory shares it */
  readonly mise?: boolean | undefined
  /** A usage KDL document merged onto the spec file first, as for `generate` */
  readonly overlay?: ReadonlyArray<string> | undefined
  /** The HTTP mapping beside the spec, as for `generate` */
  readonly http?: string | undefined
  /** Any protocol mapping beside the spec, as for `generate` */
  readonly protocol?: string | undefined
}

/** Print the command model of a script, tree, spec or public Mise task as NUON or JSON */
export const model: Command<ModelArgs, Reports.Model.Model> = {
  name: "model",
  selects: ["--json"],
  flags: {
    context: "--context",
    context_json: "--context-json",
    mise: "--mise",
    overlay: "--overlay",
    http: "--http",
    protocol: "--protocol"
  },
  positionals: ["source"],
  rest: undefined,
  report: Reports.Model.Model,
  schemaVersion: Reports.Model.schemaVersion
}

/** What `nus explain` takes. */
export interface ExplainArgs {
  /** Script, public Mise task name or Usage KDL file */
  readonly script: string
  /** The script's arguments */
  readonly args?: ReadonlyArray<string> | undefined
  /** Saved JSON draft, as emitted by explain */
  readonly draft?: string | undefined
  /** Inline draft with ordered explicit fields */
  readonly draft_json?: string | undefined
  /** JSON file with authoritative host facts, task info or Mise template fields */
  readonly context?: string | undefined
  /** Inline equivalent of --context. Only task execution fields are accepted inside env. */
  readonly context_json?: string | undefined
  /** Usage KDL overlay to merge before inspecting a spec file */
  readonly overlay?: ReadonlyArray<string> | undefined
  /** HTTP mapping beside the spec */
  readonly http?: string | undefined
  /** Protocol mapping beside the spec */
  readonly protocol?: string | undefined
  /** Take the script as a public Mise task name, whatever file or directory shares it */
  readonly mise?: boolean | undefined
}

/** Explain argument tokens, origins and validation as JSON without running the script or task */
export const explain: Command<ExplainArgs, Reports.ExplainReport.ExplainReport> = {
  name: "explain",
  selects: [],
  flags: {
    draft: "--draft",
    draft_json: "--draft-json",
    context: "--context",
    context_json: "--context-json",
    overlay: "--overlay",
    http: "--http",
    protocol: "--protocol",
    mise: "--mise"
  },
  positionals: ["script"],
  rest: "args",
  report: Reports.ExplainReport.ExplainReport,
  schemaVersion: Reports.ExplainReport.schemaVersion
}

/** What `nus plan` takes. */
export interface PlanArgs {
  /** The script file path, or an active colon-scoped mise task name (e.g. `nusage:mise:capture`) */
  readonly script: string
  /** Concrete arguments to bind against the script's `#USAGE` header (or Mise task spec) */
  readonly args?: ReadonlyArray<string> | undefined
  /** Saved JSON draft, as emitted by explain */
  readonly draft?: string | undefined
  /** Inline draft with ordered explicit fields */
  readonly draft_json?: string | undefined
  /** JSON file with authoritative host facts, task info or Mise template fields */
  readonly context?: string | undefined
  /** Inline equivalent of --context. Only task execution fields are accepted inside env. */
  readonly context_json?: string | undefined
  /** Take the script as a public Mise task name, whatever file shares it */
  readonly mise?: boolean | undefined
  /** Additional `.usage.kdl` effect/requirement/error catalog files to load */
  readonly spec?: ReadonlyArray<string> | undefined
  /** Additional declared tool names on top of host/workspace mise `[tools]` */
  readonly tool?: ReadonlyArray<string> | undefined
  /** Bind an `$env` entry as `KEY=VALUE` (JSON literal or plain string) */
  readonly var?: ReadonlyArray<string> | undefined
  /** Host-provided capability name (discharges matching `nusage-require` without erasing `nusage-effect`) */
  readonly capability?: ReadonlyArray<string> | undefined
  /** Validate saved script bindings (`cmd`, `args`, `flags`) or bind ordinary Nu parameters. Omitted script fields use declared defaults without consulting the environment. */
  readonly args_json?: string | undefined
  /** Explicit JSON value supplied on pipeline input (`$in`); omitted means absent input, whereas `null` is a present finite `null` value */
  readonly input_json?: string | undefined
  /** Explicit workspace root directory (auto-discovered when absent) */
  readonly workspace?: string | undefined
  /** Exit non-zero if analysis is unsupported, effects are unknown, the residual does not parse, or any error diagnostic or undeclared tool is found */
  readonly strict?: boolean | undefined
}

/** Statically audit effects, capability requirements, external authorities, mise tools, and `@const` purity, and partially evaluate a script into its tri-state `Analysis` and canonical residual Nushell program */
export const plan: Command<PlanArgs, Reports.PlanReport.PlanReport> = {
  name: "plan",
  selects: [],
  flags: {
    draft: "--draft",
    draft_json: "--draft-json",
    context: "--context",
    context_json: "--context-json",
    mise: "--mise",
    spec: "--spec",
    tool: "--tool",
    var: "--var",
    capability: "--capability",
    args_json: "--args-json",
    input_json: "--input-json",
    workspace: "--workspace",
    strict: "--strict"
  },
  positionals: ["script"],
  rest: "args",
  report: Reports.PlanReport.PlanReport,
  schemaVersion: Reports.PlanReport.schemaVersion
}

/** What `nus inspect` takes. */
export interface InspectArgs {
  /** The script whose shebang names `nus` */
  readonly script: string
  /** JSON file with authoritative host facts, as for plan */
  readonly context?: string | undefined
  /** Inline equivalent of --context */
  readonly context_json?: string | undefined
  /** Additional `.usage.kdl` spec files declaring `nusage-error` contracts */
  readonly spec?: ReadonlyArray<string> | undefined
}

/** Inspect a script's resolved calls and findings as JSON, without running it */
export const inspect: Command<InspectArgs, Reports.Inspection.Inspection> = {
  name: "inspect",
  selects: [],
  flags: {
    context: "--context",
    context_json: "--context-json",
    spec: "--spec"
  },
  positionals: ["script"],
  rest: undefined,
  report: Reports.Inspection.Inspection,
  schemaVersion: Reports.Inspection.schemaVersion
}

/** What `nus observe` takes. */
export interface ObserveArgs {
  /** Script file, `.kdl` spec file, or, with --mise, a public task name */
  readonly target: string
  /** Original argument words */
  readonly args?: ReadonlyArray<string> | undefined
  /** Saved JSON draft, as emitted by explain */
  readonly draft?: string | undefined
  /** Inline draft with ordered explicit fields */
  readonly draft_json?: string | undefined
  /** JSON file with authoritative host facts, task info or Mise template fields */
  readonly context?: string | undefined
  /** Inline equivalent of --context. Only task execution fields are accepted inside env. */
  readonly context_json?: string | undefined
  /** Run a task through Mise instead of a script through nus */
  readonly mise?: boolean | undefined
  /** Usage KDL overlay to merge before running a spec file */
  readonly overlay?: ReadonlyArray<string> | undefined
  /** HTTP mapping beside a spec file */
  readonly http?: string | undefined
  /** Protocol mapping beside a spec file */
  readonly protocol?: string | undefined
  /** Cancel the process group after this many milliseconds */
  readonly timeout_ms?: string | undefined
  /** Milliseconds to wait after a graceful cancellation signal before forcing termination */
  readonly grace_ms?: string | undefined
  /** Milliseconds to keep draining stdout/stderr pipes after the child exits */
  readonly drain_ms?: string | undefined
  /** Redirect child standard input from the null device instead of inheriting stdin */
  readonly stdin_null?: boolean | undefined
}

/** Execute a script, `.kdl` wrapper target, or Mise task and stream JSON Lines events. */
export const observe: Command<ObserveArgs, Reports.ObserveEvent.ObserveEvent> = {
  name: "observe",
  selects: [],
  flags: {
    draft: "--draft",
    draft_json: "--draft-json",
    context: "--context",
    context_json: "--context-json",
    mise: "--mise",
    overlay: "--overlay",
    http: "--http",
    protocol: "--protocol",
    timeout_ms: "--timeout-ms",
    grace_ms: "--grace-ms",
    drain_ms: "--drain-ms",
    stdin_null: "--stdin-null"
  },
  positionals: ["target"],
  rest: "args",
  report: Reports.ObserveEvent.ObserveEvent,
  schemaVersion: Reports.ObserveEvent.schemaVersion
}
