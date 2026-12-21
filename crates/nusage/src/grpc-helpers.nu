# Resolve gRPC endpoint, lowercase metadata headers, payload JSON, and descriptor path.
def "nus grpc-prepare" [req: record]: nothing -> record {
    let endpoint = nus protocol-endpoint $req.service_name $req.endpoint "gRPC"
    let headers_json = (nus protocol-auth $req.service_name ($req.auth? | default []) --lowercase | get headers) | to json -r
    let base_fields = ($req.fields? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
        $acc | insert $row.k ($row.v | nus protocol-value)
    }
    let body = $req.body? | default null
    let payload = if $body == null {
        $base_fields
    } else if (($body | describe --detailed | get type) in ["list" "table"]) {
        $body | nus protocol-value
    } else {
        $base_fields | merge ($body | nus protocol-value)
    }
    {
        endpoint: $endpoint
        headers_json: $headers_json
        descriptor: ($req.descriptor? | default "")
        reflection: ($req.reflection? | default false)
        payload_json: ($payload | to json -r)
    }
}

# Invoke a dynamic gRPC RPC through persistent `nus grpc call` (tonic + prost-reflect).
def "nus grpc-invoke" [req: record]: nothing -> string {
    let ctx = nus grpc-prepare $req
    if $ctx.reflection or ($ctx.descriptor | is-empty) {
        $ctx.payload_json | nus grpc call --endpoint $ctx.endpoint --service $req.service --method $req.method --headers-json $ctx.headers_json --reflect --raw
    } else {
        $ctx.payload_json | nus grpc call --endpoint $ctx.endpoint --descriptor $ctx.descriptor --service $req.service --method $req.method --headers-json $ctx.headers_json --raw
    }
}
