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

# Execute an HTTP request and return `{status, body, url, method}` without raising on non-2xx
# status codes. Shared by `nus request` and `nus request-raw`.
def "nus http-send" [request: record]: nothing -> record<status: int, body: any, url: string, method: string> {
    let prefix = $request.service | str uppercase | str replace --all "-" "_"
    let base = nus base $request.service $request.base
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
    let base_headers = ($request.headers | nus given)
    let base_headers = if ($cookies | is-empty) {
        $base_headers
    } else if "Cookie" in $base_headers {
        $base_headers | update Cookie { $"($in); ($cookies)" }
    } else {
        $base_headers | insert Cookie $cookies
    }
    let headers = $base_headers | merge $credentials.headers
    let query = ($request.query | nus given) | merge $credentials.query
    let url = if ($query | is-empty) {
        $"($base)($path)"
    } else {
        $"($base)($path)?($query | url build-query)"
    }
    let body = $request.body? | default null
    let response = if $body == null {
        match $request.method {
            "get" => (http get --full --allow-errors --raw --headers $headers $url)
            "delete" => (http delete --full --allow-errors --raw --headers $headers $url)
            "post" => (http post --full --allow-errors --raw --headers $headers $url "")
            "put" => (http put --full --allow-errors --raw --headers $headers $url "")
            "patch" => (http patch --full --allow-errors --raw --headers $headers $url "")
            "head" => (http head --full --allow-errors --headers $headers $url)
            "options" => (http options --full --allow-errors --headers $headers $url)
            "trace" => (
                if (which curl | is-not-empty) {
                    let hdr_args = $headers | transpose k v | each {|h| ["-H" $"($h.k): ($h.v)"] } | flatten
                    let marker = "__NUS_HTTP_STATUS__:"
                    let res = (^curl -sS -X TRACE ...$hdr_args -w $"\n($marker)%{http_code}" $url | complete)
                    if $res.exit_code != 0 {
                        error make --unspanned { msg: $"TRACE ($url) failed: ($res.stderr)" }
                    }
                    let parts = $res.stdout | split row $"\n($marker)"
                    let status = $parts | last | str trim | into int
                    let body_text = $parts | slice 0..-2 | str join $"\n($marker)"
                    {status: $status, body: $body_text}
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
                http delete --full --allow-errors --raw --headers $headers --content-type $media --data $data $url
            )
            "post" => (
                http post --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            "put" => (
                http put --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            "patch" => (
                http patch --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            _ => (nus unsent $request.method)
        }
    }
    {
        status: $response.status
        body: ($response.body? | default "")
        url: $url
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
