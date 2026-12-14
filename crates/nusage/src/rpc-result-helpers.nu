# Execute a JSON-RPC 2.0 call and return `{ok: true, result: <json-text>}` or
# `{ok: false, error: <rpc-error-record>}` so wrappers declaring `nusage-error` variants
# can match declared `rpc_code`s while transport/HTTP failures remain Defects.
def "nus rpc-invoke-outcome" [req: record]: nothing -> record {
    let params = if ($req.param_structure? | default "by-name") == "by-position" {
        let base_list = ($req.param_list? | default []) | each { nus rpc-value }
        let body = $req.body? | default null
        if $body != null { $base_list | append ($body | nus rpc-value) } else { $base_list }
    } else {
        let base_map = ($req.params? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
            $acc | insert $row.k ($row.v | nus rpc-value)
        }
        let body = $req.body? | default null
        if $body == null {
            $base_map
        } else if ($req.body_param? | default null) != null {
            $base_map | insert $req.body_param ($body | nus rpc-value)
        } else {
            $base_map | merge ($body | nus rpc-value)
        }
    }
    let prefix = $req.service | str uppercase | str replace --all "-" "_"
    let session_id = $req.session_id? | default ($env | get --optional $"($prefix)_SESSION_ID")
    let transport = $req.transport? | default "http"
    if $transport == "http" {
        let base_url = nus rpc-endpoint $req.service $req.endpoint
        let creds = nus rpc-auth $req.service ($req.auth? | default [])
        let url = if ($creds.query | is-empty) {
            $base_url
        } else {
            $"($base_url)?($creds.query | url build-query)"
        }
        let base_envelope = if ($req.notification? | default false) {
            {jsonrpc: "2.0", method: $req.method, params: $params}
        } else {
            {jsonrpc: "2.0", id: 1, method: $req.method, params: $params}
        }
        let envelope = if $session_id != null {
            $base_envelope | insert sessionId $session_id
        } else {
            $base_envelope
        }
        let response = http post --full --allow-errors --raw --content-type "application/json" --headers $creds.headers $url ($envelope | to json -r)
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
    let creds = nus rpc-auth $req.service ($req.auth? | default [])
    let params_json = $params | to json -r
    let headers_json = $creds.headers | to json -r
    let target = if $transport == "stdio" {
        $env | get --optional $"($prefix)_CMD" | default ($req.command? | default "")
    } else {
        nus rpc-endpoint $req.service $req.endpoint
    }
    let args_json = ($req.args? | default []) | to json -r
    let framing = $req.framing? | default "ndjson"
    let omit_jsonrpc = $req.omit_jsonrpc? | default false
    let raw_env = if $session_id != null {
        if $omit_jsonrpc {
            $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --no-jsonrpc --method $req.method --envelope --raw
        } else {
            $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --method $req.method --envelope --raw
        }
    } else if $omit_jsonrpc {
        $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --no-jsonrpc --method $req.method --envelope --raw
    } else {
        $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --method $req.method --envelope --raw
    }
    let env_rec = $raw_env | from json
    if ($env_rec.ok? | default false) {
        {ok: true, result: (($env_rec | get --optional result) | to json -r)}
    } else {
        {ok: false, error: ($env_rec | get --optional error | default {})}
    }
}
