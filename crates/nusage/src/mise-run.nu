# A single task can declare an output contract. Keep the original argument list for
# every other invocation. ^mise always calls the executable directly.
def __nus_decode_mise_output [output: record, data: string] {
    let use_plugin = (plugin list --engine | any {|p| "nus mise-output" in $p.commands.name })
    if ($output.pipeline? != null) {
        if ($output.schema? != null) {
            let json_text = ($data | ^$nu.current-exe -n --stdin -c $"($output.pipeline) | to json --raw")
            let req = {schema: $output.schema, lines: ($output.objects? | default false), text: $json_text}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        } else {
            $data | ^$nu.current-exe -n --stdin -c $"($output.pipeline) | to nuon" | from nuon
        }
    } else if ($output.format? == null) {
        $data
    } else if ($output.schema? != null) {
        if $output.format == "json" or $output.format == "nuon" {
            let req = {schema: $output.schema, format: $output.format, lines: ($output.objects? | default false), text: $data}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        } else {
            let parsed = (match $output.format {
                yaml => { $data | from yaml }
                csv => { $data | from csv --infer }
                tsv => { $data | from tsv --infer }
                xml => { $data | from xml }
                toml => { $data | from toml }
                _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
            })
            let req = {schema: $output.schema, lines: ($output.objects? | default false), value: $parsed}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        }
    } else {
        match $output.format {
            json if ($output.objects? | default false) => { $data | from json --objects --strict }
            json => { $data | from json --strict }
            yaml => { $data | from yaml }
            csv => { $data | from csv --infer }
            tsv => { $data | from tsv --infer }
            xml => { $data | from xml }
            toml => { $data | from toml }
            nuon => { $data | from nuon }
            _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
        }
    }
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
    if ($own | is-not-empty) and ($own | all {|task| $task.status == skipped }) and ($blank or not $output.cached) {
        error make --unspanned {
            msg: $"Mise skipped `($output.task)`, so there is no result"
            code: "nus::mise::skipped"
            help: "`mise run --force` runs a task whose outputs are up to date. With `cache = { enabled = true }` on the task, Mise prints its last output instead."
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
            help: $"Mise also ran ($names), and prints the stdout of all tasks together. A task that only prepares something for others can print to stderr, or have `silent = \"stdout\"`."
        }
    }
}

export def --wrapped "mise run" [...words] {
    let input = $in
    # Let Nu apply external argument quoting and glob expansion just as it does for ^mise.
    let output = if (plugin list --engine | any {|p| "nus mise-output" in $p.commands.name }) {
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
        nus mise-output -- ...$expanded
    } else if (($__nus_reader | path type) == "file") or (which --all $__nus_reader | where type == external | is-not-empty) {
        ^$__nus_reader mise-output -- ...$words | from json --strict
    } else {
        null
    }
    if $output == null { return ($input | ^mise run ...$words) }

    let command = $"mise run ($output.task)"
    let report = $output.report | default { mktemp --tmpdir }
    try {
        with-env {MISE_TASK_REPORT_FILE: $report} {
            if $output.typed_errors {
                let res = ($input | ^mise run ...$output.argv | complete)
                let envelope = if $res.exit_code == 3 { __nus_mise_envelope $res.stderr }
                if $envelope != null { return $envelope }
                if ($res.stderr | is-not-empty) {
                    print --stderr --no-newline $res.stderr
                }
                if $res.exit_code != 0 { nus failed $command $res }
                {_tag: "Ok", value: (__nus_mise_result $output $res.stdout (__nus_mise_report $report))}
            } else {
                # A failed task stops here, before any decoder runs.
                let data = nus output $command { $input | ^mise run ...$output.argv }
                __nus_mise_result $output $data (__nus_mise_report $report)
            }
        }
    } finally {
        if $output.report == null { rm --force $report }
    }
}

# The error a task declares, which it writes to stderr as the last `{_tag: "Err", error: ...}`.
def __nus_mise_envelope [stderr: string] {
    $stderr
    | lines
    | reverse
    | each {|line|
        let trimmed = ($line | str trim)
        if ($trimmed | is-empty) {
            null
        } else {
            let rec = (try { $trimmed | from json --strict } catch { try { $trimmed | from nuon } catch { null } })
            if (($rec | describe | str starts-with "record") and (($rec._tag? | default "") == "Err") and ("error" in $rec)) {
                $rec
            } else {
                null
            }
        }
    }
    | compact
    | get 0?
}
