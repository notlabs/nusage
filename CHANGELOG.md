# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Give `nus extract openapi` a fallback login with `--auth bearer`, `--auth basic`, `--auth header:X-Key` or `--auth query:api_key` when a login is missing or unsupported.
- Inspect typed fields, ordered occurrences, provider dependencies and output alternatives with `nus explain` for scripts, Mise tasks and Usage KDL wrappers.
- Edit and resume explicit fields with `--draft` or `--draft-json` in `explain`, `plan` and `observe`. Supply `usage_env` to isolate argument defaults during validation.
- Run a script or one Mise task with `nus observe` for JSON Lines events, byte counts, cancellation and exit status.
- Call scripts and Mise tasks from TypeScript with typed arguments, output and errors, or build forms for them, with the Effect client in `effect/`.
- Read the JSON Schema of each parameter, input, output and declared error in `nus model --json`. The `model`, `inspect` and `observe` reports carry a `schema_version`.
- Mark the variable of a `nusage-require` as a secret with `secret=#true`. Generated OpenAPI, GraphQL and OpenRPC clients mark their token.
- Call a generated CLI command by any alias in its spec, such as `jj st` or `jj b l`, with the flags and types of the full name.
- Give a repeatable flag of a generated CLI command one value, as in `jj describe -m hello`. A list still works.
- `nus check` reports a repeatable flag given twice, because Nushell keeps only the last value.
- Pass `--mise` to `nus model`, `explain` and `plan` for a task that shares its name with a file, and `--context` to `nus inspect`.
- `nus plan` counts the secrets that Mise grants a task as supplied, for its script and the scripts that one calls. The report has them in `provided_capabilities`, as `env:NAME`.
- Trace scripts and the requests of generated HTTP clients with OpenTelemetry. Set `OTEL_EXPORTER_OTLP_ENDPOINT` to turn it on. Each run of a script is a span with its exit code, and each request is one with its method, route and status. The values of arguments, headers, bodies and queries are never recorded.
- Put a step of a script in the trace with `with-span "jj log" { jj log }`.
- A generated HTTP client passes the trace in `TRACEPARENT` on to the service, in the `traceparent` header. Generate the client again to get this and its spans. Set `OTEL_PROPAGATORS=none` to leave the header out.
- A generated HTTP client checks a JSON body against its schema before it sends anything. The error names the field and the allowed values, and never the value. A field that the schema says nothing about is sent, with a hint on stderr. It needs neither `nus` nor its plugin. Generate the client again to get this.
- `help` of a generated HTTP client's command lists the fields of the body, also the optional ones, with their types and allowed values.
- Limit `nus extract openapi` to some operations with `--path /pets` or `--tag pets`.
- `nus check` finds a flag or argument whose `env=` names a secret that a task gets in `mise.toml`. It lists the Mise tasks for that, once, and only if a parameter has an `env=`.
- Set `nusage_prerelease = "true"` in the `[vars]` of a Mise config that includes `share/nusage.toml` to install `-dev` prereleases too.
- Check and run scripts that load a plugin with `plugin use`.
- Scripts get the typed commands of an installed package without naming its module in `NUS_MODULES`. A package is a program and its Nushell module, released with Packslip for Mise. The first is `jj`.
- Get tables from `git log`, `git status`, `git ls-remote --tags` and other listing commands of Git with the package `packslip:github.com/notlabs/nusage/git`. It uses the Git you have.
- A package can have a module without a program, for one that its users already have.

### Changed

- Regenerated GraphQL, JSON-RPC, MCP and gRPC clients omit absent optional booleans, so bare `--active` stops working and callers write `--active true` or `--active false` instead (mounted MCP commands keep the switch).
- A list of `date-time` strings in a generated OpenRPC client takes Nushell dates, as a single one does. Write `[2026-12-25]` or `[('2026-12-25' | into datetime)]` instead of strings.
- A generated CLI with subcommands passes what it doesn't define to the real tool, such as `jj --version` or an alias from the user's config. `nus check` still reports a misspelled command in a script.
- When a generated CLI command with decoded output fails, the caught error's message is what the tool printed to stderr, and `$err.details.code` has the exit code, as in `nus::exit::23`. A `nus` script that doesn't catch it still exits with the tool's exit code. In plain `nu`, it now exits with 1.
- The same goes for `mise run` of a task with a declared output, other than text. Its stderr still shows while it runs.
- At a prompt, both keep the terminal for colors and progress bars, and fail with Nushell's own error. A task with declared errors is the exception, as its error arrives on stderr.
- Generated modules have to be written again to get these changes. `nus check <spec> <module>` reports a module without its aliases.
- A missing mount output in `nus explain` now produces a pending diagnostic. Check `valid` in the report before using the binding.
- `--capability env:NAME` in `nus plan` also supplies a requirement with another name and `env="NAME"`. Two requirements with the same name and different variables are listed separately.
- A flag of a generated CLI command whose value is optional takes `true` for no value, as in `git push --force-with-lease true`. Generate the module again to get this.
- `nus check` reports six more calls of a generated CLI command that Nushell reads differently than the CLI: a bare `--`, a pattern in an interpolated operand such as `$"($dir)/*.md"`, an unquoted `~` in an option's value, quotes inside a word, a switch or a flag with an optional value given twice, and a word after a flag whose optional value needs a `=`. The `--`, the pattern, the `~`, the quotes and the repeated switch are reported for a CLI whose flags go before its operands, such as Git.
- An operand of a generated CLI command that its spec types as `glob` expands an unquoted `~` or `*.md`, as a call of the CLI itself does. Quote it to pass it as it is. Generate the module again to get this.
- Built-in `nus` commands and aliases take precedence over local filenames. Use an explicit path to run a script with the same name.
- **Breaking:** a script no longer runs when the `env=` of a flag or argument names a secret, as other users of the machine can list its value. Remove the `env=` and read the variable from `$env`. A secret is a key in `#MISE secrets=[…]`, an `#MISE env=` value that Mise redacts, or the variable of a `nusage-require` with `secret=#true`.
- `nus mcp`, `nus rpc` and `nus ws` send a request straight to a bridge that is already running, instead of checking Pitchfork and the bridge first. If the bridge is gone, a new one starts and gets the request. A tool call, message or other request that may already have run is reported as failed and is never sent twice.
- Requests to bridges no longer go through `HTTP_PROXY`.
- Each platform has its own series of releases. Linux x86_64 keeps `v0.3.0`, and the others are named like `windows-x64/v0.3.0`. If your `mise.toml` has nusage with `version_prefix = "v"`, copy the entry for your platform from `share/nusage.toml`.
- `nus mcp` keeps its connections to HTTP servers on this machine open between requests.
- While Pitchfork is not running, `sessions` and `close` of `nus mcp`, `nus rpc` and `nus ws` also cover the bridges that still run.
- `nus rpc notify` without a bridge waits up to two seconds for the server to act on the message, instead of killing it at once.
- A request of a generated HTTP client may take 30 seconds, including the download of the answer. Set `<SERVICE>_TIMEOUT` to change that, for example `PETSTORE_TIMEOUT=10min`, or to `0sec` for no limit. Generate the client again to get this and the fixes of HTTP clients below.
- The URL in the errors of a generated HTTP client names the query parameters that were sent and hides their values, as in `GET https://api.example.com/pets?owner=***&limit=*** answered 400`. Generate the client again to get this.
- `nus --help` lists commands in sections by what they are for. It leaves out `parse`, `schema-value`, `prelude`, `modules`, `mise-context`, `mise-output` and `bridge`, which other programs call and which work as before.

### Removed

- `nus plan` no longer works out what a script does with certain arguments: `--residual` and the `partial_eval` and `remaining_effects` parts of its report are gone. The report covers every call of the script.

### Fixed

- Return each declared error of a Mise task as a value when a command declares more than one.
- A typed `mise run` no longer returns an error that the task does not declare as if it did. The call fails with the exit code, and the error stays on stderr.
- A typed `mise run` of a `nus` script returns the errors that the `mod.nu` above it declares. Its result now has the `_tag` of a command with errors, also when the script declares none itself.
- `nus check` names the missing module when a `use` fails.
- `nus check` no longer counts a `nothing` return after a `loop` or `while true` without a `break`.
- `nus inspect` lists the syntax and type errors that Nushell's parser reports, in `syntax_errors`. Its `schema_version` is now 2.
- `nus check` reports the errors in imported files also when the script's header or a module can't be read.
- `nus inspect` and `nus lsp` report undeclared `$usage` fields on the same lines as `nus check`.
- `nus check` accepts an error guard that leaves the loop iteration with `break` or `continue`.
- `nus check` reads a standalone script's header without a shebang and explains when a plain `nu` shebang leaves `$usage` or `$mise` unbound.
- `nus check` counts a `nothing` return for a `try` without `catch` whose block only an error can end.
- `nus check` no longer rejects a returned record or table for fields added after its `mut` declaration, also inside a loop or through another variable.
- `nus rpc stream --jsonl` keeps notifications in order even when the server sends them faster than the reader can consume them.
- `nus rpc wait-event` reports a closed connection as soon as the server exits, after checking queued events.
- A bridge counts idle time from the end of the last active request, so long tool calls and WebSocket receives can finish.
- `nus rpc` answers unsupported server requests with JSON-RPC error `-32601` and still reports them as events.
- `nus mcp` limits initialization and catalog requests with `NUSAGE_REQUEST_TIMEOUT` while allowing tool calls to finish in their own time.
- `nus rpc` honors the caller’s `NUSAGE_REQUEST_TIMEOUT` even when a bridge started with a shorter limit.
- `nus rpc` preserves JSON-RPC error codes and data for `--envelope` even when the HTTP response has an error status.
- `nus grpc` uses TLS for `https://` endpoints and reports the cause of connection failures.
- `nus ws` and `nus rpc` can connect to `wss://` servers without panicking when two rustls providers are enabled.
- `nus check` reports each missing module once per import.
- `mise run` restores the dates, file sizes and durations that a script declares in its output type.
- Editors starting `nus nu --lsp` together can no longer read a partially written kakehashi configuration or query.
- `nus extract mcp` reads resource templates from snapshots using the protocol spelling `resourceTemplates`.
- `nus extract graphql` reports the server’s introspection errors when no schema was returned.
- `nus plan` treats the raw GraphQL `query` command as a mutation because it accepts arbitrary documents, including mutations.
- GraphQL schemas allow null for nullable enum fields.
- OpenAPI extraction resolves relative servers against the final document URL and warns when a local file supplies no origin for a relative server.
- `nus extract openapi` warns about parameters with non-default serialization or a `content` declaration.
- Extractors rename flags that would collide with Nushell’s `--help` and keep the original parameter names on the wire.
- GraphQL clients accept native values for unknown custom scalars in bodies and decode JSON-like argument flags such as `JSONObject` and `jsonb`.
- OpenAPI, OpenRPC and MCP flags accept scalar unions such as integer or string and offer open enum values as suggestions.
  An OpenRPC parameter with `oneOf` of such types is now a flag instead of a part of the body.
- GraphQL and Protobuf extraction reuse schema definitions for repeated and recursive input types and messages.
- GraphQL and OpenRPC extraction errors hide URL and header credentials, including values repeated in an HTTP error response.
- MCP and OpenRPC flag types and choices follow local JSON Schema references with Unicode and percent-encoded names.
- `exec nu` works where a command wrapper runs `nus nu` in place of `nu`, at a prompt, in a script and in a Mise task.
  It stopped with "the `nu` on PATH leads back to `nus nu`".
- `mise run` in a script returns the declared value on the first call in a folder that Mise doesn't trust yet, instead of text.
  When Mise can't say what a task declares, the call prints a line with the reason to stderr, runs the task as plain Mise does and returns text.
  `nus mise-output` answers `{warning: ...}` then, instead of failing.
- A task with only `depends` in another project of a monorepo returns the result of the dependency in that project, or of the global task if the project has none of that name.
- A task that passes an argument on, as `depends = ["build {{ usage.target }}"]` does, returns the declared result of `build`.
- `mise run --no-deps` returns the result of a dependency, which Mise still runs then.
  With the setting `task.skip_depends`, a task with only `depends` returns text, because Mise doesn't run them.
- `mise run -- a` is read as Mise does, as the default task with the argument `a`.
- Tasks with `parallel` scripts or with options on their `tools` no longer fail in `nus plan`, `model` and `explain`.
- `nus extract openapi` warns about malformed optional fields and leaves `$ref` in examples and other data alone.
  A client respects each operation's login, including optional and public access.
  Extract and generate the client again to get the mapping and credential requirements for each command.
- A generated HTTP client sends a record or list as JSON for every JSON type, such as `application/merge-patch+json`.
  It failed with "Type mismatch" for all but `application/json`, and left out parameters such as `; version=1` for that one.
  Generate the client again to get this.
- `nus generate --out` and `nus extract` no longer leave half a file behind when they are stopped. Each file gets its name only when it is complete.
- `nus model`, `explain` and `plan` read the task details that Mise 2026.12.17 writes, in `--context` and for the Effect client.
  `active_profiles` in a plan has the environments that a task chooses with `mise_env`.
- A `nus` script ahead of a package's program on `PATH` no longer hides its typed commands from scripts or its module from `nus modules`.
- Errors from GraphQL, JSON-RPC (including event commands), WebSocket, gRPC and MCP hide logins, query values and fragments in service URLs.
  Generated GraphQL and JSON-RPC calls over HTTP now report lost connections and incomplete answers and have a 30-second limit.
  Set `<SERVICE>_TIMEOUT` to allow longer calls or to `0sec` for no limit.
  Event commands keep their own timeout.
  Generate the client again to get these changes.
- `mise run` in a script fails when Mise skips a task with a declared output, instead of returning `null`. With `cache = { enabled = true }` on the task, it returns the cached result.
- When a dependency's output makes the result of `mise run` unreadable, the error names the other tasks that ran and says how to keep their output apart.
- When the output of `mise run` doesn't fit its schema, the caught error says what is wrong, instead of only printing it.
- Input piped to `mise run` in a script reaches the task.
- Scripts no longer search `PATH` for the plugin, which was slow under WSL.
- A script beside or below a plain Nushell `mod.nu` runs and passes `nus check` instead of failing with a missing-shebang error.
- `nus check` resolves `#MISE extends` templates and Mise task types when no `--context-json` is supplied, instead of rejecting them as unresolved.
- `nus plan` no longer runs the `mount` command of a script that the planned one calls.
- In the plugin, `nus ws recv`, `nus rpc events` and `nus rpc wait-event` accept their number flags, such as `--count` and `--limit`. They used to fail with "Can't convert to int".
- On Windows, `nus` and `nus observe` pass on the exit code of a script unchanged. A crash, such as an access violation, used to count as a success with exit code 0, and every code above 255 became 255.
- On Windows, `nus observe` ends when the script does, as on Linux. It used to wait for every program that the script left running. Those keep running now. A timeout, Ctrl-C and ending the observer still stop everything that the script started.
- On Windows, a script that is started without input, from `NUL` or with `nus observe --stdin-null`, gets none, as on Linux. It used to get an empty string, and a missing `required=#true` input was reported as an empty pipe.
- On Windows, `nus` starts Nushell in a Mise environment with `[wrappers.nu]`. It used to start the wrapper that Mise makes for it, which fails outside of the project.
- `nus generate` accepts what `nus extract mcp` and `nus extract proto` write with `--auth`. It used to fail with "unknown property `name`". Tokens and passwords are marked as secrets.
- Generated OpenAPI, GraphQL and OpenRPC clients with basic authentication also list the variable of the password as a requirement, marked as a secret. They used to list only the one of the username.
- A script that declares errors or a typed output no longer waits for its input to be closed when it does not read it. The same goes for a script that calls one, and for generated modules once you generate them again.
- On Windows, calls to a stdio server, such as `nus rpc call`, no longer fail while Pitchfork runs. `nus` keeps the session in its own process there, as it cannot make the private files that a bridge needs. `NUSAGE_SUPERVISOR=pitchfork` still fails.
- A generated HTTP client no longer asks for the `readOnly` fields of a body, which OpenAPI requires in answers only.
- The input type of a script or of a generated client no longer asks for an optional field that has no type in the schema.
- A request of a generated HTTP client that gets no answer fails with the method, the URL and the reason, instead of hanging or failing with "Type mismatch".
- An answer that breaks off is an error in a generated HTTP client. It used to pass for an empty one.
- The URL in the errors of a generated HTTP client hides the values in the query, which include the token of a service with `query` authentication, and a user and password in `<SERVICE>_URL`.
- When Nushell is configured in Mise with `[wrappers.nu]` but not yet installed, `nus nu` and `#!/usr/bin/env nus` scripts now pass through to Mise's shim so Mise installs Nushell and runs it instead of failing with a loop error.
- `nus plan` reports the syntax errors that `nus check` does, and `--strict` fails on them. It used to call a script with an unclosed quote pure.
- `nus check` no longer finds errors in the module of a package, or on the first line, when the script defines a command that nusage or the module calls, such as `first` or `default`. Such a script always ran.
  An editor still shows them, as they come from `nu --lsp`.
- `nus check` no longer blames an unclosed bracket at the end of a script on a module that the script imports.
- `nus check` accepts a constant that uses `$nu`, such as `const home = $nu.home-dir`, and with that `use std *`.
  `nus plan` doesn't support a script with such a constant, default or import, and says so. It used to take the value for `null`.
- A generated client reports a timeout as one when the system corrects its clock during the request. It could say "transport error".
  Generate the client again to get this.
- `nus check` knows `$NU_LIB_DIRS` and `$NU_PLUGIN_DIRS`.
- `nus check` finds an undeclared field of `$usage` also in a script that reads `$in` outside a command.
- In an editor, the quick fix for missing match arms works when a line has two matches, and writes the arms in the form that the match needs.
- In an editor, a returned error that the script doesn't declare has a quick fix that declares it.
- The MCP client in `nusage-client` no longer refreshes a login because of the text of an error. A server has to send `WWW-Authenticate` with its 401.
- `nus plan` lists the effects of a `finally` block, of the `export-env` in an imported module or beside a selected handler, and of the top level of a script with a `main` that plain `nu` runs.

## [0.2.0](https://github.com/notlabs/nusage/compare/v0.1.1...v0.2.0) - 2026-12-17

### Migration from 0.1.1

- For each invocable static Usage command, export a Nu handler that accepts the bound record. For example, move the `show` branch to `export def show [usage] { $usage.args.id }`. Use `nus check` to find missing handlers and undeclared fields. Single-command scripts can still read `$usage` at the top level.
- Repeated clauses now bind to `$usage.clauses.<name>`. Each row has its own `args` and `flags`. Regenerate wrappers and pass one ordered list of rows. The old flat fields lost the association between each item and its flags.
- For presence-only switches, Usage treats `--force=false` as present. Omit the switch or use a declared negation to turn it off.

### Added

- In a nusage-enabled shell or script, pipe structured Mise task results directly into Nu. For example, `mise run catalog | where kind == setting` uses a declared output format. Explicit format choices are respected. Use `^mise run` for raw output.
- Inspect scripts and public Mise tasks with `nus model` and `nus explain`. See token origins, diagnostics and pending checks, or supply saved task metadata for offline use.
- Use `nus plan` to inspect effects, requirements and residual Nu code. Replay bound records with `--args-json` and surface unresolved checks with `--strict`.
- Resolve typed references through trusted Nu `lookup` and `parse` exports. Query optional suggestions separately with `nus search`.
- Navigate between Usage declarations and Nu handlers in the editor, with completion and diagnostics for typed record fields.
- Generate protocol clients and declare typed pipeline inputs, outputs and errors.

### Fixed

- Preserve Nu types on JSON replay and validated pipeline input using the existing `x-nu` schema extensions.
- Keep task-level validation through script dispatch and isolate dynamic choices from unrelated completion providers.
- Preserve duplicate clause items and their per-row defaults across the CLI, nested scripts, generated modules and planning.

## [0.1.1](https://github.com/notlabs/nusage/compare/v0.1.0...v0.1.1) - 2026-10-28

### Other

- updated the following local packages: nusage-nu, nusage-spec, nusage-model
