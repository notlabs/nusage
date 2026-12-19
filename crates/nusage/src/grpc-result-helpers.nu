# Invoke a dynamic gRPC RPC returning `{ok: true, result: <json-text>}` or
# `{ok: false, error: {status, message}}` so wrappers declaring `nusage-error` variants can
# match declared `grpc_status` codes while transport/codec failures remain Defects.
def "nus grpc-invoke-outcome" [req: record]: nothing -> record {
    let ctx = nus grpc-prepare $req
    let raw_env = if $ctx.reflection or ($ctx.descriptor | is-empty) {
        $ctx.payload_json | nus grpc call --endpoint $ctx.endpoint --service $req.service --method $req.method --headers-json $ctx.headers_json --reflect --envelope --raw
    } else {
        $ctx.payload_json | nus grpc call --endpoint $ctx.endpoint --descriptor $ctx.descriptor --service $req.service --method $req.method --headers-json $ctx.headers_json --envelope --raw
    }
    let env_rec = $raw_env | from json
    if ($env_rec.ok? | default false) {
        let res = $env_rec | get --optional result
        let res_type = $res | describe --detailed | get type
        let streaming = $req.streaming? | default null
        let is_jsonl = if ($req.jsonl? | default false) {
            true
        } else if $streaming != null {
            $streaming in ["server" "bidi"]
        } else {
            $res_type in ["list" "table"]
        }
        let result_text = if $is_jsonl and ($res_type in ["list" "table"]) {
            $res | each {|item| $item | to json -r } | str join "\n"
        } else {
            $res | to json -r
        }
        {ok: true, result: $result_text}
    } else {
        {ok: false, error: ($env_rec | get --optional error | default {status: "UNKNOWN", message: ""})}
    }
}
