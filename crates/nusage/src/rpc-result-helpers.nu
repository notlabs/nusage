# Execute a JSON-RPC 2.0 call and return `{ok: true, result: <json-text>}` or
# `{ok: false, error: <rpc-error-record>}` so wrappers declaring `nusage-error` variants
# can match declared `rpc_code`s while transport/HTTP failures remain Defects.
def "nus rpc-invoke-outcome" [req: record]: nothing -> record {
    let ctx = nus rpc-prepare $req
    if $ctx.transport == "http" {
        let url = if ($ctx.creds.query | is-empty) {
            $ctx.target
        } else {
            $"($ctx.target)?($ctx.creds.query | url build-query)"
        }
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
        let response = http post --full --allow-errors --raw --content-type "application/json" --headers $ctx.creds.headers $url ($envelope | to json -r)
        if $response.status >= 400 {
            error make --unspanned {
                msg: $"JSON-RPC POST ($url) answered ($response.status)\n($response.body)"
            }
        }
        if ($req.notification? | default false) or ($response.body | str trim | is-empty) {
            return {ok: true, result: "null"}
        }
        let parsed = $response.body | from json
        let rpc_err = $parsed | get --optional error
        if $rpc_err != null {
            return {ok: false, error: $rpc_err}
        }
        return {ok: true, result: (($parsed | get --optional result) | to json -r)}
    }
    let params_json = $ctx.params | to json -r
    let raw_env = if $ctx.session_id != null {
        if $ctx.omit_jsonrpc {
            $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --envelope --raw
        } else {
            $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --envelope --raw
        }
    } else if $ctx.omit_jsonrpc {
        $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --envelope --raw
    } else {
        $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --envelope --raw
    }
    let env_rec = $raw_env | from json
    if ($env_rec.ok? | default false) {
        {ok: true, result: (($env_rec | get --optional result) | to json -r)}
    } else {
        {ok: false, error: ($env_rec | get --optional error | default {})}
    }
}
