# A notification or an empty answer has no JSON-RPC envelope to decode.
def "nus rpc-post" [req: record, ctx: record]: nothing -> record {
    let base_envelope = if ($req.notification? | default false) {
        {jsonrpc: "2.0", method: $req.method, params: $ctx.params}
    } else {
        {jsonrpc: "2.0", id: 1, method: $req.method, params: $ctx.params}
    }
    let envelope = if $ctx.session_id != null {
        $base_envelope | insert sessionId $ctx.session_id
    } else {
        $base_envelope
    }
    let response = nus protocol-post JSON-RPC $req.service $ctx.target $ctx.creds $envelope
    let parsed = if not ($req.notification? | default false) and ($response.body | str trim | is-not-empty) {
        $response.body | from json
    }
    {url: $response.url, parsed: $parsed}
}

# Without declared errors a JSON-RPC error stops the script.
def "nus rpc-call" [req: record, ctx: record]: nothing -> string {
    let sent = nus rpc-post $req $ctx
    if $sent.parsed == null { return "null" }
    let rpc_err = $sent.parsed | get --optional error
    if $rpc_err != null {
        let code = $rpc_err | get --optional code | default 0
        let message = $rpc_err | get --optional message | default ($rpc_err | to json -r)
        error make --unspanned {
            msg: $"JSON-RPC error ($code) in ($req.method) from ($sent.url): ($message)"
        }
    }
    let result = $sent.parsed | get --optional result
    if ($req.streaming? | default false) {
        if ($req.jsonl? | default false) {
            return ({type: "result", result: $result} | to json -r)
        }
        return ({events: [], result: $result} | to json -r)
    }
    return ($result | to json -r)
}
