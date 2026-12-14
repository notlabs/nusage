# Resolve the JSON-RPC endpoint or stdio command for `$service`.
def "nus rpc-endpoint" [service: string, endpoint]: nothing -> string {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let resolved = $env | get --optional $"($prefix)_URL" | default $endpoint
    if $resolved == null {
        error make --unspanned {
            msg: $"the RPC mapping names no endpoint for ($service); set $env.($prefix)_URL"
        }
    }
    $resolved
}

def "nus rpc-auth" [service: string, auth: list]: nothing -> record {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let token = $env | get --optional $"($prefix)_TOKEN"
    let user = $env | get --optional $"($prefix)_USER"
    $auth | reduce --fold {headers: {}, query: {}} {|entry, carried|
        match $entry.kind {
            "bearer" if $token != null => {
                $carried | update headers { insert Authorization $"Bearer ($token)" }
            }
            "header" if $token != null => {
                $carried | update headers { insert $entry.name $token }
            }
            "query" if $token != null => {
                $carried | update query { insert $entry.name $token }
            }
            "basic" if $user != null => {
                let password = $env | get --optional $"($prefix)_PASSWORD" | default ""
                let encoded = $"($user):($password)" | encode base64
                $carried | update headers { insert Authorization $"Basic ($encoded)" }
            }
            _ => $carried
        }
    }
}

def "nus rpc-value" []: any -> any {
    let value = $in
    match ($value | describe --detailed | get type) {
        "datetime" => ($value | format date "%+")
        "list" => ($value | each { nus rpc-value })
        "record" => (
            $value | transpose k v | where v != null | reduce --fold {} {|row, acc|
                $acc | insert $row.k ($row.v | nus rpc-value)
            }
        )
        _ => $value
    }
}

# Execute a JSON-RPC 2.0 call over HTTP (pure Nu) or stdio/WebSocket (persistent `nus rpc call`).
def "nus rpc-invoke" [req: record]: nothing -> string {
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
        return (($parsed | get --optional result) | to json -r)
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
    if ($req.notification? | default false) {
        if $session_id != null {
            if $omit_jsonrpc {
                $params_json | nus rpc notify --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --no-jsonrpc --method $req.method
            } else {
                $params_json | nus rpc notify --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --method $req.method
            }
        } else if $omit_jsonrpc {
            $params_json | nus rpc notify --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --no-jsonrpc --method $req.method
        } else {
            $params_json | nus rpc notify --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --method $req.method
        }
        "null"
    } else if $session_id != null {
        if $omit_jsonrpc {
            $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --no-jsonrpc --method $req.method --raw
        } else {
            $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --session-id $session_id --method $req.method --raw
        }
    } else if $omit_jsonrpc {
        $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --no-jsonrpc --method $req.method --raw
    } else {
        $params_json | nus rpc call --transport $transport --target $target --args-json $args_json --framing $framing --headers-json $headers_json --method $req.method --raw
    }
}
