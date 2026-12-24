# Execute a JSON-RPC 2.0 call and return `{ok: true, result: <json-text>}` or
# `{ok: false, error: <rpc-error-record>}` so wrappers declaring `nusage-error` variants
# can match declared `rpc_code`s while transport/HTTP failures remain Defects.
def "nus rpc-invoke-outcome" [req: record]: nothing -> record {
    let ctx = nus rpc-prepare $req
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
