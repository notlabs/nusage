alias "attr usage" = echo

# A value as an argv word: a datetime in ISO 8601, a glob as it is, for Nushell to expand as it
# does in a call of the binary itself, and anything else as Nushell writes it.
def "nus word" []: any -> oneof<string, glob> {
    let value = $in
    match ($value | describe --detailed | get type) {
        datetime => ($value | format date "%+")
        glob => $value
        _ => ($value | into string)
    }
}

# The argv for one invocation or clause occurrence. Scoped flags precede its
# positionals. Ordinary flags come before all rows, never inside a row.
def "nus argv" [
    positionals: list<any>, flags: record, scoped: record = {}
    --forward: list<any>  # The remaining words belong to the invoked command.
    --separate            # Its first argument requires a literal --.
    --rows: list<list<any>>
    --separator: string
]: nothing -> list<any> {
    let words = $positionals | compact | each { nus word }
    let argv = ($scoped | nus flag-words) ++ $words ++ ($flags | nus flag-words)
    if $rows != null {
        let instances = $rows | enumerate | each {|row|
            if $row.index == 0 or $separator == null {
                $row.item
            } else {
                [$separator ...$row.item]
            }
        } | flatten
        return ($argv ++ $instances)
    }
    if $forward == null { return $argv }
    let tail = $forward | compact | each { nus word }
    if $separate and ($tail | is-not-empty) { $argv ++ [--] ++ $tail } else { $argv ++ $tail }
}

def "nus flag-words" []: record -> list<any> {
    $in | transpose name value | each {|flag|
        match ($flag.value | describe --detailed | get type) {
            # `--color=`, whose value goes in the same word, is `--color` without one.
            bool => (if $flag.value { [($flag.name | str trim --right --char '=')] } else { [] })
            int => (0..<$flag.value | each { $flag.name })
            nothing => []
            _ => {
                let attached = $flag.name | str ends-with '='
                [$flag.value] | flatten | each {|value|
                    # A glob stays the word it is written as: several would be one value and operands.
                    let word = $value | nus word | into string
                    if $attached { [($flag.name + $word)] } else { [$flag.name $word] }
                } | flatten
            }
        }
    } | flatten
}

# Run a command for its output, and fail with what the command said when it fails.
# Nushell's own error has only the exit code, since stderr went to the terminal. Here
# `tee` shows stderr as it arrives and `complete` keeps a copy for the error.
def "nus output" [
    command: string  # The command as an error names it.
    run: closure
]: any -> any {
    # At a prompt the person sees stderr, so the command keeps the terminal for its colors and
    # progress bars, and a failure is Nushell's own error.
    if $nu.is-interactive {
        let out = do $run
        $out
    } else {
        let ran = do $run | tee --stderr { print --stderr --raw --no-newline } | complete
        if $ran.exit_code != 0 { nus failed $command $ran }
        # A captured external loses its last newline, as in `let text = ^command`.
        if ($ran.stdout | describe) == string {
            $ran.stdout | str replace --regex '\r?\n\z' ""
        } else {
            $ran.stdout
        }
    }
}

# The error of a command that `complete` collected: what it said on stderr, and its exit code
# in `$err.details.code`, as only Nushell's own error for an external can have an `exit_code`.
def "nus failed" [command: string, ran: record]: nothing -> error {
    let said = $ran.stderr | ansi strip | str trim
    let why = if $ran.exit_code < 0 {
        $"`($command)` was stopped by signal (0 - $ran.exit_code)"
    } else {
        $"`($command)` exited with code ($ran.exit_code)"
    }
    let code = $"nus::exit::($ran.exit_code)"
    error make --unspanned (if ($said | is-empty) {
        {msg: $why, code: $code}
    } else {
        {msg: $said, code: $code, help: $why}
    })
}

# A binary's output decoded as the module's closure decodes it. When that fails and
# `nu_plugin_nus` is loaded or `nus` is on PATH, the output is held to the schema the spec
# declares, line by line with `--lines`, so the error names what does not match it rather
# than what failed to convert; what failed to convert follows, as the inner error.
# The error is the decoding's own when the output matches or there is no `nus` to ask,
# and the inner one under why the output could not be held to its schema when the check
# did not run.
def "nus decoded" [
    text: string
    schema: string
    decode: closure
    --lines
]: nothing -> any {
    try {
        $text | do $decode
    } catch {|err|
        if (plugin list --engine | any {|p| "nus validate" in $p.commands.name }) {
            let findings = try {
                if $lines {
                    $text | nus validate --schema-json $schema --lines -
                } else {
                    $text | nus validate --schema-json $schema -
                }
            } catch {|val_err|
                $err | error make --unspanned {
                    msg: $"the output could not be held to its schema: ($val_err.msg)"
                }
            }
            if ($findings | is-empty) {
                error make $err
            }
            let report = $findings
            | each {|f|
                if $f.line != null {
                    $"($f.document):($f.line):($f.path): ($f.what)"
                } else {
                    $"($f.document):($f.path): ($f.what)"
                }
            }
            | str join (char nl)
            $err | error make --unspanned {
                msg: $"the output does not match its schema\n($report)"
            }
        }
        if (which --all nus | where type == external | is-empty) {
            error make $err
        }
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate --schema-json $schema - ...$flags | complete
        match $checked.exit_code {
            0 => { error make $err }
            1 => {
                $err | error make --unspanned {
                    msg: $"the output does not match its schema\n($checked.stderr | str trim)"
                }
            }
            _ => {
                $err | error make --unspanned {
                    msg: $"the output could not be held to its schema: nus validate exited ($checked.exit_code)\n($checked.stderr | str trim)"
                }
            }
        }
    }
}

# A CLI whose outputs declare JSON Schemas
@usage 'nusage-forward "--help" "-h" "help" bin="probe"'
export def --wrapped main [
    ...rest,  # Anything else `probe` accepts
] {
    ^probe ...$rest
}

# Show status
@usage 'flag "--json" help="As JSON"'
@usage 'output "text" default=#true'
@usage 'output "json" framing="json" select="--json" {
        schema #"""
{
  "type": "object",
  "required": ["ok", "took", "at", "size"],
  "properties": {
    "ok": {"type": "boolean"},
    "took": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "at": {"type": "string", "format": "date-time"},
    "size": {"type": "integer", "x-nu": {"type": "filesize", "unit": "kB"}},
    "note": {"type": "string"},
    "seen": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}}
  }
}
"""#
    }'
export def "probe status" []: nothing -> record<ok: bool, took: duration, at: datetime, size: filesize, note: oneof<string, nothing>, seen: oneof<datetime, nothing>> {
    let text = nus output probe { ^probe status --json ...(nus argv [] {}) }
    nus decoded $text "{\"type\":\"object\",\"required\":[\"ok\",\"took\",\"at\",\"size\"],\"properties\":{\"ok\":{\"type\":\"boolean\"},\"took\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"ms\"}},\"at\":{\"type\":\"string\",\"format\":\"date-time\"},\"size\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"filesize\",\"unit\":\"kB\"}},\"note\":{\"type\":\"string\"},\"seen\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"datetime\",\"unit\":\"sec\"}}}}" { from json | default null note | default null seen | update took {|row| $row.took | into duration --unit ms } | into datetime at | update size {|row| $row.size * 1kB } | update seen {|row| if $row.seen == null { null } else { (1970-01-01T00:00:00Z) + ($row.seen | into duration --unit sec) } } }
}

# Stream events
@usage 'flag "--json" help="One JSON object per line"'
@usage 'output "text" default=#true'
@usage 'output "jsonl" framing="jsonl" select="--json" {
        schema file="events.schema.json"
    }'
export def "probe events" []: nothing -> table<at: datetime, kind: string, detail: oneof<string, nothing>> {
    let text = nus output probe { ^probe events --json ...(nus argv [] {}) }
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"type\":\"object\",\"required\":[\"at\",\"kind\"],\"properties\":{\"at\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"datetime\",\"unit\":\"sec\"}},\"kind\":{\"enum\":[\"start\",\"stop\"]},\"detail\":{\"type\":[\"string\",\"null\"]}}}" { from json --objects | each --keep-empty { default null detail | update at {|row| (1970-01-01T00:00:00Z) + ($row.at | into duration --unit sec) } } } --lines
}

# Describe the project
@usage 'output "json" framing="json" default=#true {
        schema file="report.schema.json"
    }'
export def "probe report" []: nothing -> record<name: string, dependencies: table<name: string, version: string, optional: oneof<bool, nothing>, since: oneof<datetime, nothing>>, meta: record<built: datetime, took: oneof<duration, nothing>>, tags: list<string>, icon: binary, score: oneof<number, nothing>> {
    let text = nus output probe { ^probe report ...(nus argv [] {}) }
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"dependency\":{\"type\":\"object\",\"required\":[\"name\",\"version\"],\"properties\":{\"name\":{\"type\":\"string\"},\"version\":{\"type\":\"string\"},\"optional\":{\"type\":\"boolean\"},\"since\":{\"type\":\"string\",\"format\":\"date-time\"}}}},\"type\":\"object\",\"required\":[\"name\",\"dependencies\",\"meta\",\"tags\",\"icon\"],\"properties\":{\"name\":{\"type\":\"string\"},\"dependencies\":{\"type\":\"array\",\"items\":{\"$ref\":\"#/$defs/dependency\"}},\"meta\":{\"type\":\"object\",\"required\":[\"built\"],\"properties\":{\"built\":{\"type\":\"string\",\"format\":\"date-time\"},\"took\":{\"type\":\"number\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"sec\"}}}},\"tags\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"icon\":{\"type\":\"string\",\"contentEncoding\":\"base64\"},\"score\":{\"anyOf\":[{\"type\":\"number\"},{\"type\":\"null\"}]}}}" { from json | update dependencies { default null optional } | update dependencies { default null since } | update meta { default null took } | default null score | update dependencies {|row| $row.dependencies | update since {|row| if $row.since == null { null } else { $row.since | into datetime } } } | into datetime meta.built | update meta.took {|row| if $row.meta.took == null { null } else { $row.meta.took | into duration --unit sec } } | update icon {|row| $row.icon | decode base64 } }
}

# Show the peer, when there is one
@usage 'output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": "null"},
    {
      "type": "object",
      "required": ["host"],
      "properties": {
        "host": {"type": "string"},
        "port": {"type": "integer"},
        "since": {"type": "string", "format": "date-time"},
        "link": {
          "oneOf": [
            {"type": "null"},
            {"type": "object", "required": ["up"], "properties": {"up": {"type": "boolean"}, "latency": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}}
          ]
        }
      }
    }
  ]
}
"""#
    }'
export def "probe peer" []: nothing -> oneof<nothing, record<host: string, port: oneof<int, nothing>, since: oneof<datetime, nothing>, link: oneof<nothing, record<up: bool, latency: oneof<duration, nothing>>>>> {
    let text = nus output probe { ^probe peer ...(nus argv [] {}) }
    nus decoded $text "{\"oneOf\":[{\"type\":\"null\"},{\"type\":\"object\",\"required\":[\"host\"],\"properties\":{\"host\":{\"type\":\"string\"},\"port\":{\"type\":\"integer\"},\"since\":{\"type\":\"string\",\"format\":\"date-time\"},\"link\":{\"oneOf\":[{\"type\":\"null\"},{\"type\":\"object\",\"required\":[\"up\"],\"properties\":{\"up\":{\"type\":\"boolean\"},\"latency\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"ms\"}}}}]}}}]}" { from json | if $in == null { null } else { $in | default null port | default null since | default null link | update link {|row| if $row.link == null { null } else { $row.link | default null latency } } | update since {|row| if $row.since == null { null } else { $row.since | into datetime } } | update link {|row| if $row.link == null { null } else { $row.link | update latency {|row| if $row.latency == null { null } else { $row.latency | into duration --unit ms } } } } } }
}
