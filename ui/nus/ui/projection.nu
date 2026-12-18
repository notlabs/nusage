use codec.nu

# Release 0.2.0 has two offline explainers. Keep the compatibility boundary
# here until nus exposes checked draft emission for every source.
def native [source: record, args: list<string>] {
    if $source.script != null { return (codec trace $source.nus $source.script $args) }
    let raw = ($source.spec | ^usage explain --file - --env NUS_GALLERY=1 --format json -- $source.bin ...$args | complete)
    if $raw.exit_code != 0 { error make {msg: $raw.stderr} }
    $raw.stdout | from json --strict
}

def command-path [source: record, report: record] {
    if $source.script != null { return $report.command }
    # Usage includes the binary name. An empty path here means parse refusal.
    if ($report.command | is-not-empty) { $report.command | skip 1 }
}

def review [draft: any, argv: any, report: any, problems: list, --failure: string, --limitation: string] {
    let mounted = $report.refused? != null and ($report.tokens? | default [] | any {|t|
        $t.roles | any {|r| $r.kind == subcommand and $r.name? == mounted }
    })
    let extra = if $failure != null and not ($problems | any {|p| $p.message == $failure }) { $failure }
    let issues = ([$extra ...($report.errors? | default []) $report.refused?] | compact)
    let pending = if $mounted {
        ["Dynamic commands are unavailable in an offline preview."]
    } else { $report.pending? | default [] }
    let status = if $mounted { "Offline" } else if ($issues | is-not-empty) or ($problems | is-not-empty) or $report.valid? == false {
        if $draft == null { "Rejected" } else { "Needs input" }
    } else if ($pending | is-not-empty) { "Offline" } else if $report.usage? != null {
        "Bound"
    } else { "Parsed" }
    {
        draft: $draft, argv: $argv, report: $report, problems: $problems
        issues: $issues, pending: $pending, status: $status, limitation: $limitation
    }
}

# An input error never substitutes a corrected value or erases draft fields.
export def project [source: record, command: record, draft: record<fields: list>] {
    let problems = (codec validate $command $draft)
    let encoded = try { {words: (codec argv $command $draft)} } catch {|err| {error: $err.msg} }
    if $encoded.error? != null {
        return (review $draft null null $problems --failure $encoded.error)
    }
    let tail = ($encoded.words | skip ($command.path | length))
    let args = ($command.path ++ ($command.structured?.args? | default []) ++ $tail)
    review $draft $args (native $source $args) $problems
}

# Canonical spelling may shift token offsets. The source of a bound value
# must still agree, including defaults and every clause member.
def origins [v: any] {
    match ($v | describe -d | get type) {
        record => {
            if "tokens" in $v and ($v.kind? | describe) == "string" { return ($v | reject tokens) }
            $v | items {|k, x| {($k): (origins $x)} } | into record
        }
        list => { $v | each {|x| origins $x } }
        _ => $v
    }
}

def evidence [report: record] {
    let values = ($report.values? | default [] | each {|v| $v | select kind name value origins })
    {
        command: $report.command, valid: $report.valid?, usage: $report.usage?
        origins: (origins $report.origins?), values: (origins $values)
        errors: $report.errors, refused: $report.refused?, pending: $report.pending?, warnings: $report.warnings?
    }
}

# A case with input words is selected solely by its native parse. The caller
# may assert an expected command, but that expectation is never an input here.
export def prepare [source: record, commands: list, example: record] {
    let words = ($example.argv? | default [] | each { into string })
    let original = if $example.argv? != null { {argv: $words, report: (native $source $words)} }
    let path = if $original == null { $example.cmd } else { command-path $source $original.report }
    let command = ($commands | where path == $path | get -o 0)
    if $original == null {
        if $command == null { error make {msg: $"Unknown target ($path | to nuon)"} }
        let draft = (codec draft ($example.draft? | default []))
        return {command: $command, original: null, initial: (project $source $command $draft)}
    }

    let report = $original.report
    let decision = if $report.refused? != null or ($report.errors | is-not-empty) or $report.valid? == false {
        {reason: "The parser could not bind these arguments. The original invocation is preserved."}
    } else if $command == null {
        {reason: "The selected command has no editable declaration."}
    } else {
        try {
            let draft = (codec from-trace $command $report)
            let candidate = (project $source $command $draft)
            if $candidate.report == null or (evidence $candidate.report) != (evidence $report) {
                {reason: "Rebuilding these arguments changes the parser's result or value origins."}
            } else {
                {state: $candidate}
            }
        } catch {|err| {reason: $err.msg} }
    }
    let initial = if $decision.reason? != null {
        review null $words $report [] --limitation $decision.reason
    } else { $decision.state }
    {command: $command, original: $original, initial: $initial}
}
