# Begin a span inside the one that `TRACEPARENT` names. `traceparent` in the result is for what the
# span covers: a header to send, or the variable of a program to start. Without a trace to add to,
# that is the span around it, or `null` where there is none.
def "nus span start" []: nothing -> record {
    let around = try {
        $env.TRACEPARENT? | into string
    } | default ""
    if $around !~ "^[0-9a-f]{2}-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}$" {
        return {traceparent: null}
    }
    if $env.NUS_TRACE_FILE? == null {
        return {traceparent: $around}
    }
    let id = random binary 8 | encode hex --lower
    let own = $around | str replace --regex "[0-9a-f]{16}-(..)$" $"($id)-$1"
    {
        traceparent: $own
        parent: $around
        id: $id
        start: (date now | into int)
    }
}

# End a span and leave it for the `nus` that runs the script, which sends it. `failed` says why, in a
# word that is the same each time. A failure in here is no failure of the script.
def "nus span end" [
    span: record
    name: string
    kind: string
    attributes: record
    failed: oneof<string, nothing>
]: nothing -> nothing {
    if $span.id? == null {
        return
    }
    try {
        let file = $env.NUS_TRACE_FILE
        # A script that runs on for days keeps the first few thousand of its spans.
        if (ls $file).size.0 < 1mb {
            let ended = {
                end: (date now | into int)
                name: $name
                kind: $kind
            }
            let line = $span | merge $ended | merge {attributes: $attributes, failed: $failed}
            $"($line | to json --raw)\n" | save --append --raw $file
        }
    }
}
