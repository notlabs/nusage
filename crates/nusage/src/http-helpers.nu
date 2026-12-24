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

# Execute an HTTP request and return `{status, body, url, method}` without raising on non-2xx
# status codes. Shared by `nus request` and `nus request-raw`. A request that gets no complete
# answer within `nus timeout` is an error. `url` is what `nus shown-url` gives.
def "nus http-send" [request: record]: nothing -> record<status: int, body: any, url: string, method: string> {
    let prefix = $request.service | str uppercase | str replace --all "-" "_"
    let base = nus base $request.service $request.base
    let limit = nus timeout $request.service
    let path = $request.params | transpose name value | reduce --fold $request.path {|param, path|
        $path | str replace --all $"{($param.name)}" ($param.value | nus word | url encode --all)
    }
    let token = $env | get --optional $"($prefix)_TOKEN"
    let user = $env | get --optional $"($prefix)_USER"
    let credentials = $request.auth | reduce --fold {headers: {}, query: {}} {|auth, carried|
        match $auth.kind {
            "bearer" if $token != null => {
                $carried | update headers { insert Authorization $"Bearer ($token)" }
            }
            "header" if $token != null => {
                $carried | update headers { insert $auth.name $token }
            }
            "query" if $token != null => {
                $carried | update query { insert $auth.name $token }
            }
            "basic" if $user != null => {
                let password = $env | get --optional $"($prefix)_PASSWORD" | default ""
                let encoded = $"($user):($password)" | encode base64
                $carried | update headers { insert Authorization $"Basic ($encoded)" }
            }
            _ => $carried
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
    let started = date now
    let response = try {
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
            let media = $request.media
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
        # The first label says what is wrong. Another may quote the URL with its query.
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
    # Without an answer the status is null. An answer that breaks off keeps its status, and its body
    # is null, or what had arrived with an `error` beside it: neither is the whole body. One that has
    # no body to break off can also give null, when its headers say how that body would be encoded.
    # An empty body with another status that is sent as compressed looks the same as one that breaks
    # off, so it is an error too.
    let bodyless = $request.method == "head" or $response.status in [204 304]
    let broken = $response.status == null or $response.error? != null or ($response.body == null and not $bodyless)
    let late = $broken and $limit != null and ($response.late? == true or (date now) - $started >= $limit)
    let failed = if $late {
        "timeout"
    } else if $broken {
        "transport"
    } else if $response.status >= 400 {
        $response.status | into string
    }
    nus span end $span $"($request.method | str uppercase) ($request.path)" client (
        nus request-attributes $request $base $response.status
    ) $failed
    if $broken {
        let why = if $late {
            $"no complete answer within ($limit); set $env.($prefix)_TIMEOUT to allow more time, or to `0sec` for no limit"
        } else if $response.status != null {
            $"the answer broke off after status ($response.status)"
        } else {
            $response.error
        }
        error make --unspanned {msg: $"($request.method | str uppercase) ($shown) failed: ($why)"}
    }
    {
        status: $response.status
        body: ($response.body | default "")
        url: $shown
        method: $request.method
    }
}

# The request a wrapper makes, and the response's body (text or binary). The URL is the
# service's base, as `nus base` finds it, the path with each `{param}` filled in, and the
# query after it, a null dropped and a list repeated. The credentials are the environment's:
# `$env.<SERVICE>_TOKEN` is the bearer token, or the key the service asks for in a header or
# the query, and `$env.<SERVICE>_USER` with `$env.<SERVICE>_PASSWORD` is basic authentication;
# a credential the environment lacks is not sent. A body goes as `http post` sends a value of
# its media type: a record as JSON for `application/json`. A response that is not a success is
# an error naming the status, with the response's text.
def "nus request" [request: record]: nothing -> any {
    let response = nus http-send $request
    if $response.status >= 400 {
        error make --unspanned {
            msg: $"($response.method | str uppercase) ($response.url) answered ($response.status)\n($response.body)"
        }
    }
    $response.body
}

def "nus unsent" [method: string]: nothing -> error {
    error make --unspanned {msg: $"the wrapper sends no ($method | str uppercase) request"}
}
