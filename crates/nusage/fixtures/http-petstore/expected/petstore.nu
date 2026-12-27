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

# How long a request to the service may take, from connecting to the last byte of the answer:
# `$env.<SERVICE>_TIMEOUT` when set, else 30 seconds. It is a duration or its text, or a number of
# seconds; `0sec` is no limit, which is `null` here.
def "nus timeout" [service: string]: nothing -> oneof<duration, nothing> {
    let name = $"($service | str uppercase | str replace --all "-" "_")_TIMEOUT"
    let given = $env | get --optional $name | default --empty 30sec | into string
    let limit = try {
        # `into duration` would read a number as nanoseconds.
        match (
            try {
                $given | into float
            }
        ) {
            null => ($given | into duration)
            $seconds => ($seconds * 1sec)
        }
    } catch {
        -1sec
    }
    if $limit < 0sec {
        error make --unspanned {
            msg: $"$env.($name) is `($given)`; set a duration such as `2min`, or `0sec` for no limit"
        }
    }
    if $limit > 0sec { $limit }
}

# The requested URL as a message may show it: without the login in its base, the value of any query
# parameter, or a fragment. Only the base can hold a login, as a path may have an `@` of its own.
# With an `@` after a `?` or `#`, where the login ends is unclear, so only the scheme is left.
def "nus shown-url" [base: string]: string -> string {
    if $base =~ '(?s)[?#].*@' { return ($base | str replace --regex '(?s)^(\w+://)?.*' "$1***") }
    let shown = $base | str replace --regex '(?s)^(\w+://)?.*@' "$1***@"
    let parts = $in | str replace $base $shown | split row "#" | first | split row --number 2 "?"
    # A name ends at its `=`. Text without one, or with the path of the request in it, is a value.
    let query = $parts.1? | default "" | split row "&" | str replace --regex '(?s)^([^=/?]+=)?.*' "$1***"
    if ($parts.1? | is-empty) { $parts.0 } else { $"($parts.0)?($query | str join '&')" }
}

# The first label says what is wrong. Another may quote the URL with its query.
def "nus http-error" [err: record]: nothing -> record {
    let what = [
        ($err.msg | str trim --char ".")
        $err.details.labels.0?.text?
    ]
    {
        status: null
        error: ($what | compact | str join ": ")
        body: null
    }
}

# A span needs the kind of failure before the caller raises the error.
# `took` is from `timeit`, as `date now` goes back when the system corrects its clock.
def "nus http-failure" [response: record, method: string, prefix: string, took: duration, limit: oneof<duration, nothing>]: nothing -> oneof<record, nothing> {
    # Without an answer the status is null. An answer that breaks off keeps its status, and its body
    # is null, or what had arrived with an `error` beside it: neither is the whole body. One that has
    # no body to break off can also give null, when its headers say how that body would be encoded.
    # An empty body with another status that is sent as compressed looks the same as one that breaks
    # off, so it is an error too.
    let bodyless = $method == "head" or $response.status in [204 304]
    let broken = $response.status == null or $response.error? != null or ($response.body == null and not $bodyless)
    if not $broken { return null }
    if $limit != null and ($response.late? == true or $took >= $limit) {
        return {
            kind: "timeout"
            reason: $"no complete answer within ($limit); set $env.($prefix)_TIMEOUT to allow more time, or to `0sec` for no limit"
        }
    }
    let reason = if $response.status != null {
        $"the answer broke off after status ($response.status)"
    } else {
        $response.error
    }
    {kind: "transport", reason: $reason}
}

# Where the service is: `$env.<SERVICE>_URL` when set, else the base the mapping names, with
# no `/` at the end; `<SERVICE>` is the service's name in upper case, `-` as `_`.
def "nus base" [service: string, base]: nothing -> string {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let base = $env | get --optional $"($prefix)_URL" | default $base
    if $base == null {
        error make --unspanned {
            msg: $"the mapping names no base URL for ($service); set $env.($prefix)_URL"
        }
    }
    $base | str trim --right --char "/"
}

# A record's fields that have a value, each as a query or header carries it: a list as a
# list of words, anything else as one word. Only `null` is omitted, preserving explicit
# boolean `false` values while unset switches pass `null`.
def "nus given" []: record -> record {
    $in | transpose name value | where value != null | reduce --fold {} {|field, given|
        let value = if ($field.value | describe --detailed | get type) == list {
            $field.value | each { nus word }
        } else {
            $field.value | nus word
        }
        $given | insert $field.name $value
    }
}

# The headers of a request with the ones that carry the trace on to the service, unless the request
# has one of its own or `OTEL_PROPAGATORS` leaves `tracecontext` out.
def "nus propagated" [span: record, headers: record]: nothing -> record {
    let propagators = $env.OTEL_PROPAGATORS? | default --empty tracecontext | split row "," | str trim
    let own = $headers | columns | str lowercase | any { $in in [traceparent tracestate] }
    if $span.traceparent == null or $own or "tracecontext" not-in $propagators {
        return $headers
    }
    let state = $env.TRACESTATE? | default ""
    $headers
    | insert traceparent $span.traceparent
    | if $state =~ "^[!-~][ -~]*$" { insert tracestate $state } else { }
}

# What a span says about a request: neither the path as sent nor the query, as either may hold a
# value that nobody should see.
def "nus request-attributes" [request: record, base: string, status: oneof<int, nothing>]: nothing -> record {
    let server = try {
        $base | url parse
    } catch {
        {}
    }
    let port = match $server {
        {port: "", scheme: "https"} => 443
        {port: "", scheme: "http"} => 80
        _ => (
            try {
                $server.port | into int
            }
        )
    }
    {
        http.request.method: ($request.method | str uppercase)
        url.template: $request.path
        server.address: $server.host?
        server.port: $port
        http.response.status_code: $status
    }
}

# Execute an HTTP request and return the response without raising on non-2xx
# status codes. Shared by `nus request` and `nus request-raw`. A request that gets no complete
# answer within `nus timeout` is an error. `url` is what `nus shown-url` gives.
def "nus http-send" [request: record]: nothing -> record<status: int, body: any, url: string, method: string, message: string> {
    let prefix = $request.service | str uppercase | str replace --all "-" "_"
    let base = nus base $request.service $request.base
    let limit = nus timeout $request.service
    let path = $request.params | transpose name value | reduce --fold $request.path {|param, path|
        $path | str replace --all $"{($param.name)}" ($param.value | nus word | url encode --all)
    }
    let token = $env | get --optional $"($prefix)_TOKEN"
    let user = $env | get --optional $"($prefix)_USER"
    let password = $env | get --optional $"($prefix)_PASSWORD" | default ""
    # When schemes share a header, use the first one with a credential.
    let credentials = $request.auth | reduce --fold {headers: {}, query: {}} {|auth, carried|
        let name = $auth.name? | default "Authorization"
        let value = match $auth.kind {
            "bearer" if $token != null => $"Bearer ($token)"
            "header" | "query" => $token
            "basic" if $user != null => {
                let encoded = $"($user):($password)" | encode base64
                $"Basic ($encoded)"
            }
            _ => null
        }
        if $value == null {
            $carried
        } else if $auth.kind == "query" {
            $carried | update query { upsert $name $value }
        } else if ($name | str lowercase) in ($carried.headers | columns | str lowercase) {
            $carried
        } else {
            $carried | update headers { insert $name $value }
        }
    }
    let cookies = ($request.cookies? | default {} | nus given) | transpose name value | each {|c|
        if ($c.value | describe --detailed | get type) == list {
            $c.value | each {|v| $"($c.name)=($v)" }
        } else {
            [$"($c.name)=($c.value)"]
        }
    } | flatten | str join "; "
    let base_headers = $request.headers | nus given
    let base_headers = if ($cookies | is-empty) {
        $base_headers
    } else if "Cookie" in $base_headers {
        $base_headers | update Cookie { $"($in); ($cookies)" }
    } else {
        $base_headers | insert Cookie $cookies
    }
    let span = nus span start
    let headers = nus propagated $span ($base_headers | merge $credentials.headers)
    let query = ($request.query | nus given) | merge $credentials.query
    let url = if ($query | is-empty) {
        $"($base)($path)"
    } else {
        $"($base)($path)?($query | url build-query)"
    }
    let shown = $url | nus shown-url $base
    let body = $request.body? | default null
    let sent = timeit --output {
        try {
            if $body == null {
                match $request.method {
                    "get" => (
                        http get --full --allow-errors --raw --max-time $limit --headers $headers $url
                    )
                    "delete" => (
                        http delete --full --allow-errors --raw --max-time $limit --headers $headers $url
                    )
                    "post" => (
                        http post --full --allow-errors --raw --max-time $limit --headers $headers $url ""
                    )
                    "put" => (
                        http put --full --allow-errors --raw --max-time $limit --headers $headers $url ""
                    )
                    "patch" => (
                        http patch --full --allow-errors --raw --max-time $limit --headers $headers $url ""
                    )
                    "head" => (
                        http head --full --allow-errors --max-time $limit --headers $headers $url
                    )
                    "options" => (
                        http options --full --allow-errors --max-time $limit --headers $headers $url
                    )
                    "trace" => (
                        if (which curl | is-not-empty) {
                            let hdr_args = $headers | transpose k v | each {|h| ["-H" $"($h.k): ($h.v)"] } | flatten
                            let marker = "__NUS_HTTP_STATUS__:"
                            # Below a millisecond, which curl would take for no limit, it is one.
                            let seconds = if $limit == null { 0 } else { [($limit / 1sec) 0.001] | math max }
                            # `-q`, which has to come first, leaves out the user's `.curlrc`, as the
                            # other methods do. What curl prints about a failure can hold the URL and
                            # the headers, so only its exit code is passed on.
                            let res = (^curl -q -s --globoff --connect-timeout $seconds --max-time $seconds -X TRACE ...$hdr_args -w $"\n($marker)%{http_code}" $url | complete)
                            if $res.exit_code != 0 {
                                {
                                    status: null
                                    error: $"curl ended with exit code ($res.exit_code), which `man curl` explains"
                                    body: null
                                    late: ($res.exit_code == 28)
                                }
                            } else {
                                let parts = $res.stdout | split row $"\n($marker)"
                                let status = $parts | last | str trim | into int
                                let body_text = $parts | slice 0..-2 | str join $"\n($marker)"
                                {status: $status, body: $body_text}
                            }
                        } else {
                            nus unsent $request.method
                        }
                    )
                    _ => (nus unsent $request.method)
                }
            } else {
                let data = $body
                # `http` writes a record or list as JSON for `application/json` only, so it is told
                # that type for the others too, and a header names the operation's own, unless the call
                # has one.
                let as_json = (
                    $request.media != "application/json"
                    and $request.media =~ '(?i)^\s*(application/json|[^;]*\+json)\s*(;|$)'
                    and ($data | describe) =~ '^(record|table|list)'
                )
                let media = if $as_json { "application/json" } else { $request.media }
                let headers = if $as_json and "content-type" not-in ($headers | columns | str lowercase) {
                    $headers | insert Content-Type $request.media
                } else {
                    $headers
                }
                match $request.method {
                    "delete" => (
                        http delete --full --allow-errors --raw --max-time $limit --headers $headers --content-type $media --data $data $url
                    )
                    "post" => (
                        http post --full --allow-errors --raw --max-time $limit --headers $headers --content-type $media $url $data
                    )
                    "put" => (
                        http put --full --allow-errors --raw --max-time $limit --headers $headers --content-type $media $url $data
                    )
                    "patch" => (
                        http patch --full --allow-errors --raw --max-time $limit --headers $headers --content-type $media $url $data
                    )
                    _ => (nus unsent $request.method)
                }
            }
        } catch {|err|
            nus http-error $err
        }
    }
    let response = $sent.output
    let failure = nus http-failure $response $request.method $prefix $sent.time $limit
    let failed = if $failure != null {
        $failure.kind
    } else if $response.status >= 400 {
        $response.status | into string
    }
    nus span end $span $"($request.method | str uppercase) ($request.path)" client (
        nus request-attributes $request $base $response.status
    ) $failed
    # Only the diagnostic is redacted. A typed error decodes the original response.
    let body = $response.body | default ""
    let message = if $failure != null {
        $failure.reason
    } else if $response.status not-in 200..299 and ($body | describe) == "string" {
        $body
    } else {
        ""
    }
    let safe = if ($message | is-not-empty) and ($request.auth | is-not-empty) {
        let hidden = [$token $password] | compact | where {|v| $v != "" }
        let basic = if $user != null { $"($user):($password)" | encode base64 }
        let encoded = $hidden | each { encode base64 }
        [$basic ...$encoded ...$hidden] | compact | sort-by --reverse {|v| $v | str length }
        | reduce --fold $message {|value, text| $text | str replace --all $value "***" }
    } else {
        $message
    }
    if $failure != null {
        error make --unspanned {msg: $"($request.method | str uppercase) ($shown) failed: ($safe)"}
    }
    {
        status: $response.status
        body: $body
        message: $safe
        url: $shown
        method: $request.method
    }
}

# The request a wrapper makes, and the response's body (text or binary). The URL is the
# service's base, as `nus base` finds it, the path with each `{param}` filled in, and the
# query after it, a null dropped and a list repeated. The credentials are the environment's:
# `$env.<SERVICE>_TOKEN` is the bearer token, or the key the service asks for in a header or
# the query, and `$env.<SERVICE>_USER` with `$env.<SERVICE>_PASSWORD` is basic authentication;
# an absent password is empty. A record or list goes as JSON for `application/json` and every
# `+json` type, and any other body as `http post` sends a value of its media type. A response
# that is not a success is an error naming the status, with the response's text.
def "nus request" [request: record]: nothing -> any {
    let response = nus http-send $request
    if $response.status >= 400 {
        error make --unspanned {
            msg: $"($response.method | str uppercase) ($response.url) answered ($response.status)\n($response.message)"
        }
    }
    $response.body
}

def "nus unsent" [method: string]: nothing -> error {
    error make --unspanned {msg: $"the wrapper sends no ($method | str uppercase) request"}
}

# A JSON body as it came, once it is held to its schema: what the schema refuses is an error, and a
# field that it doesn't list is a hint on stderr. Both name the field and what the schema allows,
# and never the value, as a body may hold a password.
#
# The module checks by itself, because its caller may have neither `nus` nor its plugin, and
# starting `nus` can take longer than the request.
def "nus checked-body" [schema: string]: any -> any {
    let body = $in
    # The body as `http` sends it: text that is JSON is the body itself. A null is no body, bytes
    # go out as they are, and what doesn't become JSON is for `http` to refuse.
    let sent = try {
        match ($body | describe) {
            "nothing" | "binary" => []
            "string" => [(try { $body | from json --strict } catch { $body })]
            _ => [($body | to json --raw | from json)]
        }
    } catch {
        []
    }
    let root = $schema | from json
    let findings = nus body-findings $sent "" [$root] $root | uniq
    for hint in ($findings | where not refused) {
        print --stderr $"hint: ($hint.what)"
    }
    let refused = $findings | where refused | get what
    if ($refused | is-not-empty) {
        error make --unspanned {
            msg: $"the body does not match its schema, so nothing was sent\n($refused | str join (char nl))"
        }
    }
    $body
}

# What `schemas`, which all hold at the place `at` of a body, find in the `values` that stand there:
# a row for each thing they refuse, and one with `refused: false` for each field that none of them
# lists. The items of a list are checked together, field by field, so that a long list is a matter
# for Nushell's own commands and not for a loop.
#
# Only what is certain is refused. What is not read here, such as `format` and `not`, is left to the
# service, and `oneOf` is read as `anyOf`, because the alternatives in OpenAPI documents often
# overlap.
def "nus body-findings" [
    values: list<any>
    at: string
    schemas: list<any>
    root: any
    seen: list<string> = [] # The references that led here from the same place.
    depth: int = 0          # The unions around these values.
]: nothing -> table {
    mut found = []
    mut places = [{values: $values, at: $at, schemas: $schemas, seen: $seen, hints: ($depth == 0)}]
    while ($places | is-not-empty) {
        let place = $places | first
        $places = $places | skip 1
        if ($place.values | is-empty) { continue }
        let at = $place.at
        let named = if $at == "" { "the body" } else { $"`($at)`" }
        let below = if $at == "" { "" } else { $"($at)." }
        let all = nus schema-parts $place.schemas $root $place.seen
        let types = nus json-types $place.values

        for part in $all.parts {
            let unmet = nus unmet $place.values $types $part
            if $unmet != null {
                $found ++= [{at: $at, what: $"($named) ($unmet.what)", refused: true, types: $unmet.types}]
            }
        }

        let about = $all.parts | where items? != null
        if array in $types and ($about | is-not-empty) {
            let from = $about | each { $in.prefixItems? | default [] | length } | math max
            let items = $place.values | nus only $types [array] | each { skip $from } | flatten
            let either = nus schema-parts $place.schemas $root [] --alternatives
            | get parts
            | where items? != null
            # An alternative may list more of what is in the items.
            let hints = $place.hints and ($either | length) == ($about | length)
            $places ++= [{values: $items, at: $"($at)[]", schemas: ($about | get items), seen: [], hints: $hints}]
        }

        if object in $types {
            let records = $place.values | nus only $types [object]
            for name in ($all.parts | each { $in.required? | default [] } | flatten | uniq) {
                if ($records | any {|record| $record not-has $name }) {
                    let what = $"`($below)($name)` is required"
                    $found ++= [{at: $"($below)($name)", what: $what, refused: true, types: null}]
                }
            }
            let known = nus schema-parts $place.schemas $root [] --alternatives | get parts
            let listed = $known | each { $in.properties? | default {} | columns } | flatten | uniq
            let asked = $known | each { $in.required? | default [] } | flatten | uniq
            for field in ($records | columns) {
                let name = $"($below)($field)"
                let about = $all.parts | each {|part| nus field-schemas $part $field } | flatten
                let either = $known | each {|part| nus field-schemas $part $field } | flatten
                if ($about | is-not-empty) {
                    # Without the field in one of them, `get` fails.
                    let given = try {
                        $records | get $field
                    } catch {
                        $records | where {|record| $record has $field } | get $field
                    }
                    # An alternative may list more of what is in the field.
                    let hints = $place.hints and ($either | length) == ($about | length)
                    $places ++= [{values: $given, at: $name, schemas: $about, seen: [], hints: $hints}]
                } else if ($either | is-not-empty) or $field in $asked {
                    # One of the alternatives lists it, or a schema only asks for it.
                } else if $place.hints and ($listed | is-not-empty) {
                    let near = $listed | sort-by { str distance $field } | first
                    let meant = if ($near | str distance $field) <= ($field | str length) / 2 {
                        $". Did you mean `($near)`?"
                    }
                    let what = $"the schema of the body does not list the field `($name)`($meant)"
                    $found ++= [{at: $name, what: $what, refused: false, types: null}]
                }
            }
        }

        # Nushell allows 50 calls inside each other. What is in more unions than this is left to the
        # service.
        if $depth == 20 { continue }
        for branches in ($all.parts | each { [$in.anyOf? $in.oneOf?] } | flatten | compact) {
            # Values that look alike most likely fit the same alternative.
            for alike in ($place.values | group-by --to-table { describe } | get items) {
                let tried = $branches | each {|branch|
                    {findings: (nus body-findings $alike $at [$branch] $root $all.seen ($depth + 1))}
                }
                let fits = $tried | where {|branch| $branch.findings | all { not $in.refused } }
                let distinct = $alike | uniq
                if ($fits | is-not-empty) {
                    $found ++= $fits | first | get findings
                } else if ($distinct | length) > 1 {
                    # Those with the same values in the fields that tell the alternatives apart are
                    # still checked together, and one by one only if that fails as well.
                    let telling = nus schema-parts $branches $root $all.seen --alternatives
                    | get parts
                    | each { $in.properties? | default {} | transpose name schema }
                    | flatten
                    | where {|field|
                        nus schema-parts [$field.schema] $root []
                        | get parts
                        | any { $in has const or $in has enum }
                    }
                    | get name
                    | uniq
                    let split = $distinct | group-by --to-table {|value|
                        match $value {
                            {} => ($telling | each {|name| $value | get --optional $name } | to nuon)
                            _ => ""
                        }
                    } | get items
                    let split = if ($split | length) > 1 { $split } else { $distinct | each { [$in] } }
                    let union = [{anyOf: $branches}]
                    let again = {at: $at, schemas: $union, seen: $all.seen, hints: false}
                    $places ++= $split | each {|values| {values: $values, ...$again} }
                } else {
                    # An alternative of another type says nothing about this value.
                    let typed = $tried | where {|branch|
                        $branch.findings | all { $in.types == null or $in.at != $at }
                    }
                    let types = if ($typed | is-empty) {
                        $tried.findings | flatten | where at == $at | get types | flatten | uniq
                    }
                    let what = if $types != null {
                        $"($named) must be of type ($types | str join ' or ')"
                    } else {
                        $typed
                        | each { $in.findings | where refused | get what | uniq | str join " and " }
                        | uniq
                        | str join ", or "
                    }
                    $found ++= [{at: $at, what: $what, refused: true, types: $types}]
                }
            }
        }
    }
    $found
}

# The schemas that hold where `schemas` do: these, what their `$ref` and `allOf` name in turn, and
# with `--alternatives` what `anyOf` and `oneOf` do. A reference in `seen` adds nothing again.
def "nus schema-parts" [
    schemas: list<any>
    root: any
    seen: list<string>
    --alternatives
]: nothing -> record<parts: list<any>, seen: list<string>> {
    mut parts = []
    mut seen = $seen
    mut rest = $schemas
    while ($rest | is-not-empty) {
        let next = $rest | first
        $rest = $rest | skip 1
        # `false` allows no value, and `true` any.
        let part = match $next { false => {enum: []}, {} => $next, _ => { continue } }
        $parts ++= [$part]
        $rest ++= $part.allOf? | default []
        if $alternatives { $rest ++= ($part.anyOf? | default []) ++ ($part.oneOf? | default []) }
        let ref = $part."$ref"?
        # One to another file or to an anchor is left to the service.
        if $ref != null and $ref not-in $seen and ($ref == "#" or ($ref | str starts-with "#/")) {
            $seen ++= [$ref]
            let path = $ref
            | split row "/"
            | skip 1
            | url decode
            | str replace --all "~1" "/"
            | str replace --all "~0" "~"
            $rest ++= try {
                [($path | reduce --fold $root {|key, node|
                    match $node { [..] => ($node | get ($key | into int)), _ => ($node | get $key) }
                })]
            } catch {
                []
            }
        }
    }
    {parts: $parts, seen: $seen}
}

# What a schema says about a field: its entry in `properties` and those in `patternProperties` that
# match its name, or else `additionalProperties`, unless that only allows it. Where it is uncertain
# whether a pattern matches, `additionalProperties` may not be about the field.
def "nus field-schemas" [schema: record, field: string]: nothing -> list<any> {
    let named = $schema.properties? | default {}
    let own = if $named has $field { [($named | get $field)] } else { [] }
    let patterns = $schema.patternProperties? | default {} | transpose pattern schema | each {|entry|
        {schema: $entry.schema, matches: (nus matches $field $entry.pattern)}
    }
    let own = $own ++ ($patterns | where matches == true | each { $in.schema })
    if ($own | is-not-empty) or ($patterns | any { $in.matches == null }) { return $own }
    match $schema.additionalProperties? {
        {} => [$schema.additionalProperties]
        false => [{enum: [], only: ($named | columns)}]
        _ => []
    }
}

# Whether a pattern matches a text, or null when that is uncertain: JSON Schema has the regular
# expressions of JavaScript, and Nushell reads some of them in another way or not at all.
def "nus matches" [text: string, pattern: string]: nothing -> oneof<bool, nothing> {
    # Other escapes, brackets and `&&`, `--` or `~~` in a class, an open repetition and flags.
    let differs = '\\[^DSWdnrstw\W]|\\[\[\]<>]|\[\^?\]|\[[^\]]*\[|&&|--|~~|\{,|\(\?[^:=!]'
    # Outside ASCII, a class such as `\w` and the dot have other characters.
    let ascii = $text =~ '^[ -~]*$'
    if $pattern =~ $differs or (not $ascii and $pattern =~ '\\[DSWdsw]|\.') { return null }
    try { $text =~ $pattern } catch { null }
}

# The types that JSON Schema has for `values`, each once. A number without a fraction is an integer.
def "nus json-types" [values: list<any>]: nothing -> list<string> {
    match ($values | describe) {
        "list<string>" => [string]
        "list<int>" => [integer]
        "list<bool>" => [boolean]
        $table if ($table | str starts-with table) => [object]
        _ => (
            $values | each {|value|
                match $value {
                    null => "null"
                    {} => "object"
                    [..] => "array"
                    _ => (match ($value | describe) {
                        "string" => "string"
                        "bool" => "boolean"
                        _ => (if $value mod 1 == 0 { "integer" } else { "number" })
                    })
                }
            } | uniq
        )
    }
}

# The values of the types `wanted`, among values of `types`.
def "nus only" [types: list<string>, wanted: list<string>]: list<any> -> list<any> {
    let values = $in
    if ($types | all { $in in $wanted }) { return $values }
    $values | where {|value| nus json-types [$value] | first | $in in $wanted }
}

# What a schema asks of a value itself, by its type, allowed values and limits, where one of
# `values` doesn't have it, and `types` when it is the type. Null when they all have it.
def "nus unmet" [
    values: list<any>
    given: list<string> # The JSON types of the values.
    schema: record
]: nothing -> oneof<record, nothing> {
    let allowed = if $schema has const { [$schema.const] } else { $schema.enum? }
    if $allowed != null and ($values | uniq | any {|value| $value not-in $allowed }) {
        let what = match ($allowed | each { to json --raw }) {
            [] => (match $schema.only? {
                null | [] => "is not allowed"
                $names => $"is not allowed, only ($names | each { $"`($in)`" } | str join ', ')"
            })
            [$one] => $"must be ($one)"
            $several => $"must be one of ($several | str join ', ')"
        }
        return {what: $what, types: null}
    }

    let types = [$schema.type?] | flatten | compact
    # The input type asks for Nushell's own value where the schema has a duration, bytes or a date
    # in another type, and `http` sends those as numbers, a list of numbers and text.
    let accepted = $types
    | append (if number in $types or $schema.format? == duration { "integer" })
    | append (if $schema.contentEncoding? != null { "array" })
    | append (if $schema.x-nu?.type? == datetime { "string" })
    if ($types | is-not-empty) and ($given | any { $in not-in $accepted }) {
        let names = {integer: int, boolean: bool, array: list, object: record}
        let types = $types | each {|type| $names | get --optional $type | default $type }
        return {what: $"must be of type ($types | str join ' or ')", types: $types}
    }

    # Nushell takes close numbers for equal, so `<` and `>` are certain, and `<=` and `>=` are not.
    # From 2^53 on, different whole numbers can be the same float.
    let same = {|a, b| ($a | into string) == ($b | into string) and ($a | math abs) < 2 ** 53 }
    let limits = [
        [name of what fails];
        [minimum [integer number] "must be at least" {|limit| ($in | math min) < $limit }]
        [maximum [integer number] "must be at most" {|limit| ($in | math max) > $limit }]
        [exclusiveMinimum [integer number] "must be more than" {|limit| $in | math min | $in < $limit or (do $same $in $limit) }]
        [exclusiveMaximum [integer number] "must be less than" {|limit| $in | math max | $in > $limit or (do $same $in $limit) }]
        [minLength [string] "must have a length of at least" {|limit| ($in | str length --chars | math min) < $limit }]
        [maxLength [string] "must have a length of at most" {|limit| ($in | str length --chars | math max) > $limit }]
        [pattern [string] "must match" {|limit| $in | any {|text| $text !~ $limit and (nus matches $text $limit) == false } }]
        [minItems [array] "must have a length of at least" {|limit| ($in | each { length } | math min) < $limit }]
        [maxItems [array] "must have a length of at most" {|limit| ($in | each { length } | math max) > $limit }]
    ]
    for limit in ($limits | where {|limit| $schema has $limit.name and ($given | any { $in in $limit.of }) }) {
        let bound = $schema | get $limit.name
        # A pattern that Nushell can't read refuses nothing.
        let fails = try { $values | nus only $given $limit.of | do $limit.fails $bound } catch { false }
        if $fails { return {what: $"($limit.what) ($bound)", types: null} }
    }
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

# Swagger Petstore
#
# A sample API that uses a petstore as an example.
#
# The long story.
@usage 'version "1.0.0"'
export def main []: nothing -> string {
    nus base petstore "https://petstore.example.com/v1"
}

# List all pets
@usage 'flag "--limit" help="How many items to return at one time (max 100)" {
        arg (int)"<LIMIT>"
    }'
@usage 'flag "--status" {
        arg "<STATUS>" {
            choices "available" "sold"
        }
    }'
@usage 'flag "--tags" help="Only pets with these tags" var=#true {
        arg "<TAGS>"
    }'
@usage 'flag "--x-request-id" {
        arg "<X_REQUEST_ID>"
    }'
@usage 'output "json" framing="json" default=#true {
        schema file="schemas/list-pets.schema.json"
    }'
export def "petstore list-pets" [
    --limit: int,                       # How many items to return at one time (max 100)
    --status: string@[available sold],
    --tags: list<string>,               # Only pets with these tags
    --x-request-id: string,
]: nothing -> table<name: string, tag: oneof<string, nothing>, owner: oneof<record<name: string, pets: oneof<int, nothing>>, nothing>, born: oneof<datetime, nothing>, id: int> {
    let text = nus request {
        service: petstore
        base: "https://petstore.example.com/v1"
        auth: [{kind: bearer}]
        method: get
        path: /pets
        params: {}
        query: {limit: $limit, status: $status, tags: $tags}
        headers: {X-Request-Id: $x_request_id}
        cookies: {}
    }
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"Pet\":{\"allOf\":[{\"$ref\":\"#/$defs/NewPet\"},{\"type\":\"object\",\"required\":[\"id\"],\"properties\":{\"id\":{\"type\":\"integer\",\"format\":\"int64\"}}}]},\"NewPet\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"tag\":{\"type\":[\"string\",\"null\"]},\"owner\":{\"anyOf\":[{\"$ref\":\"#/$defs/Owner\"},{\"type\":\"null\"}]},\"born\":{\"type\":\"string\",\"format\":\"date-time\"}}},\"Owner\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"pets\":{\"type\":\"integer\",\"exclusiveMinimum\":0}}}},\"type\":\"array\",\"items\":{\"$ref\":\"#/$defs/Pet\"}}" { from json | default null tag | default null owner | update owner {|row| if $row.owner == null { null } else { $row.owner | default null pets } } | default null born | update born {|row| if $row.born == null { null } else { $row.born | into datetime } } }
}

# Create a pet
#
# Body: record
#   name: string, required
#   tag: oneof<string, nothing>
#   owner: oneof<record, nothing>
#     name: string, required
#     pets: int
#   born: datetime
@usage 'output "json" framing="json" default=#true {
        schema file="schemas/create-pets.schema.json"
    }'
export def "petstore create-pets" []: record<name: string> -> record<name: string, tag: oneof<string, nothing>, owner: oneof<record<name: string, pets: oneof<int, nothing>>, nothing>, born: oneof<datetime, nothing>, id: int> {
    let body = $in | nus checked-body "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"NewPet\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"tag\":{\"type\":[\"string\",\"null\"]},\"owner\":{\"anyOf\":[{\"$ref\":\"#/$defs/Owner\"},{\"type\":\"null\"}]},\"born\":{\"type\":\"string\",\"format\":\"date-time\"}}},\"Owner\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"pets\":{\"type\":\"integer\",\"exclusiveMinimum\":0}}}},\"$ref\":\"#/$defs/NewPet\"}"
    let text = nus request {
        service: petstore
        base: "https://petstore.example.com/v1"
        auth: [{kind: bearer}]
        method: post
        path: /pets
        params: {}
        query: {}
        headers: {}
        cookies: {}
        body: $body
        media: application/json
    }
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"Pet\":{\"allOf\":[{\"$ref\":\"#/$defs/NewPet\"},{\"type\":\"object\",\"required\":[\"id\"],\"properties\":{\"id\":{\"type\":\"integer\",\"format\":\"int64\"}}}]},\"NewPet\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"tag\":{\"type\":[\"string\",\"null\"]},\"owner\":{\"anyOf\":[{\"$ref\":\"#/$defs/Owner\"},{\"type\":\"null\"}]},\"born\":{\"type\":\"string\",\"format\":\"date-time\"}}},\"Owner\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"pets\":{\"type\":\"integer\",\"exclusiveMinimum\":0}}}},\"$ref\":\"#/$defs/Pet\"}" { from json | default null tag | default null owner | update owner {|row| if $row.owner == null { null } else { $row.owner | default null pets } } | default null born | update born {|row| if $row.born == null { null } else { $row.born | into datetime } } }
}

# Info for a specific pet
@usage 'arg (int)"<pet-id>" help="The id of the pet"'
@usage 'output "json" framing="json" default=#true {
        schema file="schemas/show-pet-by-id.schema.json"
    }'
export def "petstore show-pet-by-id" [
    pet_id: int,  # The id of the pet
]: nothing -> record<name: string, tag: oneof<string, nothing>, owner: oneof<record<name: string, pets: oneof<int, nothing>>, nothing>, born: oneof<datetime, nothing>, id: int> {
    let text = nus request {
        service: petstore
        base: "https://petstore.example.com/v1"
        auth: [{kind: bearer}]
        method: get
        path: "/pets/{petId}"
        params: {petId: $pet_id}
        query: {}
        headers: {}
        cookies: {}
    }
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"Pet\":{\"allOf\":[{\"$ref\":\"#/$defs/NewPet\"},{\"type\":\"object\",\"required\":[\"id\"],\"properties\":{\"id\":{\"type\":\"integer\",\"format\":\"int64\"}}}]},\"NewPet\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"tag\":{\"type\":[\"string\",\"null\"]},\"owner\":{\"anyOf\":[{\"$ref\":\"#/$defs/Owner\"},{\"type\":\"null\"}]},\"born\":{\"type\":\"string\",\"format\":\"date-time\"}}},\"Owner\":{\"type\":\"object\",\"required\":[\"name\"],\"properties\":{\"name\":{\"type\":\"string\"},\"pets\":{\"type\":\"integer\",\"exclusiveMinimum\":0}}}},\"$ref\":\"#/$defs/Pet\"}" { from json | default null tag | default null owner | update owner {|row| if $row.owner == null { null } else { $row.owner | default null pets } } | default null born | update born {|row| if $row.born == null { null } else { $row.born | into datetime } } }
}

# Remove a pet.
@usage 'flag "--force" required=#true'
@usage 'arg (int)"<pet-id>" help="The id of the pet"'
export def "petstore delete-pets-pet-id" [
    pet_id: int,  # The id of the pet
    --force,
]: nothing -> string {
    nus request {
        service: petstore
        base: "https://petstore.example.com/v1"
        auth: [{kind: bearer}]
        method: delete
        path: "/pets/{petId}"
        params: {petId: $pet_id}
        query: {force: (if $force { true } else { null })}
        headers: {}
        cookies: {}
    }
}
