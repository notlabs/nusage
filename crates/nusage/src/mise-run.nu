# A single task can declare an output contract. Keep the original argument list for
# every other invocation. ^mise always calls the executable directly.
def __nus_decode_mise_output [output: record, data: string] {
    let lines = $output.objects? | default false
    if ($output.pipeline? != null) {
        if ($output.schema? != null) {
            let json_text = $data | __nus_mise_pipeline $"($output.pipeline) | to json --raw"
            __nus_mise_checked {schema: $output.schema, lines: $lines, text: $json_text}
        } else {
            $data | __nus_mise_pipeline $"($output.pipeline) | to nuon" | from nuon
        }
    } else if ($output.format? == null) {
        $data
    } else if ($output.schema? != null) and $output.format in [json nuon] {
        __nus_mise_checked {schema: $output.schema, format: $output.format, lines: $lines, text: $data}
    } else {
        let value = match $output.format {
            json if $lines => { $data | from json --objects --strict }
            json => { $data | from json --strict }
            yaml => { $data | from yaml }
            csv => { $data | from csv --infer }
            tsv => { $data | from tsv --infer }
            xml => { $data | from xml }
            toml => { $data | from toml }
            nuon => { $data | from nuon }
            _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
        }
        if $output.schema? == null {
            $value
        } else {
            __nus_mise_checked {schema: $output.schema, lines: $lines, value: $value}
        }
    }
}

# A document as its schema types it, or an error that says what doesn't fit.
def __nus_mise_checked [document: record] {
    if (plugin list --engine | any {|p| "nus mise-output" in $p.commands.name }) {
        $document | nus mise-output --decode
    } else {
        $document
        | to json -r
        | ^$__nus_reader mise-output --decode
        | complete
        | __nus_mise_printed
        | from nuon
    }
}

# Text through the decoder a task declares, which runs in a Nushell of its own.
def __nus_mise_pipeline [code: string]: string -> string {
    ^$nu.current-exe -n --stdin -c $code | complete | __nus_mise_printed
}

# What a decoder or `nus` printed. When it fails, the error is what it said, without the name that `nus` puts first.
def __nus_mise_printed []: record -> string {
    let ran = $in
    if $ran.exit_code != 0 {
        error make --unspanned {msg: ($ran.stderr | ansi strip | str trim | str replace --regex "^nus: " "")}
    }
    $ran.stdout
}

# The tasks of a run, from the report that Mise writes when the run ends.
def __nus_mise_report [path: path]: nothing -> list<any> {
    try { open --raw $path | from json | get tasks } catch { [] }
}

# The declared result in what a run printed, or an error that says why there is none.
# Mise prints every task of the run to the same stdout, so its report says whose text this can be.
def __nus_mise_result [output: record, data: string, tasks: list<any>] {
    if $output.format == null and $output.pipeline == null { return $data }
    let own = $tasks | where name == $output.task
    let blank = $data | str trim | is-empty
    # Mise reports a task as skipped also when it prints the cached output of the last run.
    if ($own | is-not-empty) and ($own | all {|task| $task.status == skipped }) and not $output.cached {
        error make --unspanned {
            msg: $"Mise skipped `($output.task)`, so there is no result"
            code: "nus::mise::skipped"
            help: "Its outputs are up to date, its `skip_if` is met, or `task.skip` lists it. `mise run --force` runs it in the first two cases. With `cache = { enabled = true }` on the task, Mise prints the last output again when the outputs are up to date."
        }
    }
    if $blank and not $output.objects and $output.format in [json nuon yaml xml] {
        error make --unspanned {
            msg: $"`($output.task)` declares a result in ($output.format | str uppercase) but printed nothing"
            code: "nus::mise::no_output"
        }
    }
    let others = $tasks
    | where name != $output.task and ($it.status == cached or $it.attempts != null)
    | get name
    | uniq
    if ($others | is-empty) { return (__nus_decode_mise_output $output $data) }
    try { __nus_decode_mise_output $output $data } catch {|err|
        let names = $others | each { $"`($in)`" } | str join ", "
        error make --unspanned {
            msg: $"cannot read the result of `($output.task)`: ($err.msg)"
            code: "nus::mise::unreadable"
            help: $"Mise also ran ($names), and prints the stdout of all tasks together, so their output may be mixed in. A task that only prepares something for others can print to stderr, or have `silent = \"stdout\"`."
        }
    }
}

export def --wrapped "mise run" [...words] {
    # The plan is an argument, so the task has the input, output and terminal of this call.
    __nus_mise_call (__nus_mise_plan $words) $words
}

# How to call a task and read its result, or null when there is nothing to decode.
# When nobody can say what the task declares, the call goes to Mise as it is, after a line about it.
def __nus_mise_plan [words: list<any>] {
    let plan = try { __nus_mise_lookup $words } catch {|err|
        let why = $err.msg | ansi strip | str replace --all --regex '\s+' ' ' | str trim
        {warning: $"nus: cannot read the declared result of the task, so this call returns text: ($why)"}
    }
    if $plan.warning? == null { return $plan }
    print --stderr $plan.warning
    null
}

def __nus_mise_lookup [words: list<any>] {
    # Let Nu apply external argument quoting and glob expansion just as it does for ^mise.
    if (plugin list --engine | any {|p| "nus mise-output" in $p.commands.name }) {
        let expanded = ($words | each {|w|
            if ($w | describe) == "glob" {
                let matches = (try { glob ($w | into string) | sort } catch { [] })
                if ($matches | is-not-empty) {
                    $matches | each {|p| try { $p | path relative-to $env.PWD } catch { $p } }
                } else {
                    [($w | into string)]
                }
            } else {
                [($w | into string)]
            }
        } | flatten)
        nus mise-output --trust -- ...$expanded
    } else if (($__nus_reader | path type) == "file") or (which --all $__nus_reader | where type == external | is-not-empty) {
        ^$__nus_reader mise-output --trust -- ...$words | complete | __nus_mise_printed | from json --strict
    } else {
        null
    }
}

# Only the first command of a block gets its input, and only the last one the terminal.
def __nus_mise_call [output: any, words: list<any>] {
    if $output == null {
        ^mise run ...$words
    } else {
        __nus_mise_typed $output ($output.report | default { mktemp --tmpdir })
    }
}

def __nus_mise_typed [output: record, report: path] {
    try {
        with-env {MISE_TASK_REPORT_FILE: $report} {
            if ($output.error_tags | is-not-empty) {
                # The declared error is a line on stderr, so it is read here and not shown.
                let res = ^mise run ...$output.argv
                | tee --stderr {
                    lines
                    | where {|line| (__nus_mise_envelope $line) == null }
                    | each {|line| print --stderr $line }
                    | ignore
                }
                | complete
                let envelopes = $res.stderr | lines | each {|line| __nus_mise_envelope $line } | compact
                if $res.exit_code == 3 and ($envelopes | is-not-empty) {
                    let last = $envelopes | last
                    if ($last.error | describe --detailed | get type) == record and ($last.error._tag? in $output.error_tags) {
                        return $last
                    }
                }
                for envelope in $envelopes { print --stderr ($envelope | to json --raw) }
                if $res.exit_code != 0 { nus failed $"mise run ($output.task)" $res }
                {_tag: "Ok", value: (__nus_mise_result $output $res.stdout (__nus_mise_report $report))}
            } else {
                # A failed task stops here, before any decoder runs.
                let data = nus output $"mise run ($output.task)" { ^mise run ...$output.argv }
                __nus_mise_result $output $data (__nus_mise_report $report)
            }
        }
    } finally {
        if $output.report == null { rm --force $report }
    }
}

# The error a task declares, `{_tag: "Err", error: ...}`, or null for any other line.
def __nus_mise_envelope [line: string] {
    if "_tag" not-in $line { return null }
    let value = try { $line | from json --strict } catch { try { $line | from nuon } catch { null } }
    if ($value | describe --detailed | get type) == record and $value._tag? == "Err" and "error" in $value {
        $value
    }
}
