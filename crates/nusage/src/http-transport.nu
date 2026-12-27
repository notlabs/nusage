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
