# A call over stdio or WebSocket uses the persistent connection of `nus rpc`.
def "nus rpc-call" [req: record, ctx: record]: nothing -> string {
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
