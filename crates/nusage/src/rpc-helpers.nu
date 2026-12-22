# Pack JSON-RPC params according to `param_structure` (`by-name`, `either`, or `by-position`).
def "nus rpc-prepare" [req: record]: nothing -> record {
    let structure = $req.param_structure? | default "by-name"
    let params = if $structure == "by-position" {
        let base_list = ($req.param_list? | default []) | each --keep-empty { nus protocol-value }
        let body = $req.body? | default null
        let raw_idx = $req.body_index? | default null
        if $body != null {
            let idx = if $raw_idx != null {
                [$raw_idx ($base_list | length)] | math min
            } else {
                $base_list | length
            }
            $base_list | insert $idx ($body | nus protocol-value)
        } else if $raw_idx != null and ($base_list | length) > $raw_idx {
            $base_list | insert $raw_idx null
        } else {
            $base_list
        }
    } else {
        let base_map = ($req.params? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
            $acc | insert $row.k ($row.v | nus protocol-value)
        }
        let body = $req.body? | default null
        if $body == null {
            $base_map
        } else if ($req.body_param? | default null) != null {
            $base_map | insert $req.body_param ($body | nus protocol-value)
        } else {
            $base_map | merge ($body | nus protocol-value)
        }
    }
    let prefix = $req.service | str uppercase | str replace --all "-" "_"
    let session_id = $req.session_id? | default ($env | get --optional $"($prefix)_SESSION_ID")
    let transport = $req.transport? | default "http"
    let creds = nus protocol-auth $req.service ($req.auth? | default [])
    let target = if $transport == "stdio" {
        $env | get --optional $"($prefix)_CMD" | default ($req.command? | default "")
    } else {
        nus protocol-endpoint $req.service $req.endpoint "RPC"
    }
    {
        params: $params
        session_id: $session_id
        transport: $transport
        creds: $creds
        target: $target
        args_json: (($req.args? | default []) | to json -r)
        headers_json: ($creds.headers | to json -r)
        framing: ($req.framing? | default "ndjson")
        omit_jsonrpc: ($req.omit_jsonrpc? | default false)
    }
}

# Execute a JSON-RPC 2.0 call over HTTP (pure Nu) or stdio/WebSocket (persistent `nus rpc`).
def "nus rpc-invoke" [req: record]: nothing -> string {
    let ctx = nus rpc-prepare $req
    if ($req.event? | default false) {
        let timeout_ms = $req.params? | default {} | get --optional timeout_ms | default ($req.params? | default {} | get --optional "timeout-ms") | default 30000
        let after = $req.params? | default {} | get --optional after
        let raw_ev = if $after != null {
            if $ctx.session_id != null {
                if $ctx.omit_jsonrpc {
                    nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --after $after --timeout-ms $timeout_ms --raw
                } else {
                    nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --after $after --timeout-ms $timeout_ms --raw
                }
            } else if $ctx.omit_jsonrpc {
                nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --after $after --timeout-ms $timeout_ms --raw
            } else {
                nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --after $after --timeout-ms $timeout_ms --raw
            }
        } else if $ctx.session_id != null {
            if $ctx.omit_jsonrpc {
                nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --timeout-ms $timeout_ms --raw
            } else {
                nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --timeout-ms $timeout_ms --raw
            }
        } else if $ctx.omit_jsonrpc {
            nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --timeout-ms $timeout_ms --raw
        } else {
            nus rpc wait-event --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --timeout-ms $timeout_ms --raw
        }
        let ev = $raw_ev | from json
        return (($ev | get --optional params | default {}) | to json -r)
    }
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
            return "null"
        }
        let parsed = $response.body | from json
        let rpc_err = $parsed | get --optional error
        if $rpc_err != null {
            let code = $rpc_err | get --optional code | default 0
            let message = $rpc_err | get --optional message | default ($rpc_err | to json -r)
            error make --unspanned {
                msg: $"JSON-RPC error ($code) in ($req.method): ($message)"
            }
        }
        let result = $parsed | get --optional result
        if ($req.streaming? | default false) {
            if ($req.jsonl? | default false) {
                return ({type: "result", result: $result} | to json -r)
            }
            return ({events: [], result: $result} | to json -r)
        }
        return ($result | to json -r)
    }
    let params_json = $ctx.params | to json -r
    if ($req.notification? | default false) {
        if $ctx.session_id != null {
            if $ctx.omit_jsonrpc {
                $params_json | nus rpc notify --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method
            } else {
                $params_json | nus rpc notify --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method
            }
        } else if $ctx.omit_jsonrpc {
            $params_json | nus rpc notify --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method
        } else {
            $params_json | nus rpc notify --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method
        }
        "null"
    } else if ($req.streaming? | default false) {
        if ($req.jsonl? | default false) {
            if $ctx.session_id != null {
                if $ctx.omit_jsonrpc {
                    $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --jsonl --raw
                } else {
                    $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --jsonl --raw
                }
            } else if $ctx.omit_jsonrpc {
                $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --jsonl --raw
            } else {
                $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --jsonl --raw
            }
        } else if $ctx.session_id != null {
            if $ctx.omit_jsonrpc {
                $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --raw
            } else {
                $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --raw
            }
        } else if $ctx.omit_jsonrpc {
            $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --raw
        } else {
            $params_json | nus rpc stream --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --raw
        }
    } else if $ctx.session_id != null {
        if $ctx.omit_jsonrpc {
            $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --no-jsonrpc --method $req.method --raw
        } else {
            $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --session-id $ctx.session_id --method $req.method --raw
        }
    } else if $ctx.omit_jsonrpc {
        $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --no-jsonrpc --method $req.method --raw
    } else {
        $params_json | nus rpc call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --framing $ctx.framing --headers-json $ctx.headers_json --method $req.method --raw
    }
}
