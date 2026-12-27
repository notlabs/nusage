# Only the request needs the credentials. Callers get the URL fit for an error message.
def "nus protocol-post" [protocol: string, service: string, endpoint: string, creds: record, payload: record]: nothing -> record {
    let limit = nus timeout $service
    let url = if ($creds.query | is-empty) {
        $endpoint
    } else {
        # A query belongs before the fragment, even when the endpoint has a query of its own.
        let parts = $endpoint | split row --number 2 "#"
        let sep = if ($parts.0 | str contains "?") { "&" } else { "?" }
        $parts | update 0 $"($parts.0)($sep)($creds.query | url build-query)" | str join "#"
    }
    let shown = $url | nus shown-url $url
    let data = $payload | to json -r
    let sent = timeit --output {
        try {
            http post --full --allow-errors --raw --max-time $limit --content-type "application/json" --headers $creds.headers $url $data
        } catch {|err|
            nus http-error $err
        }
    }
    let response = $sent.output
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let failure = nus http-failure $response post $prefix $sent.time $limit
    if $failure != null {
        error make --unspanned {msg: $"($protocol) POST ($shown) failed: ($failure.reason)"}
    }
    if $response.status >= 400 {
        error make --unspanned {
            msg: $"($protocol) POST ($shown) answered ($response.status)\n($response.body)"
        }
    }
    {url: $shown, body: ($response.body | default "")}
}
