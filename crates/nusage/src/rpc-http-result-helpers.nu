# The wrapper needs the URL only if no declared error matches the code.
def "nus rpc-invoke-outcome" [req: record]: nothing -> record {
    let sent = nus rpc-post $req (nus rpc-prepare $req)
    if $sent.parsed.error? != null {
        return {ok: false, url: $sent.url, error: $sent.parsed.error}
    }
    {ok: true, result: ($sent.parsed.result? | to json -r)}
}
