def "nus grpc-endpoint" [service: string, endpoint]: nothing -> string {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let resolved = $env | get --optional $"($prefix)_URL" | default $endpoint
    if $resolved == null {
        error make --unspanned {
            msg: $"the gRPC mapping names no endpoint for ($service); set $env.($prefix)_URL"
        }
    }
    $resolved
}

def "nus grpc-auth" [service: string, auth: list]: nothing -> record {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let token = $env | get --optional $"($prefix)_TOKEN"
    $auth | reduce --fold {} {|entry, carried|
        match $entry.kind {
            "bearer" if $token != null => ($carried | insert authorization $"Bearer ($token)")
            "header" if $token != null => ($carried | insert ($entry.name | str downcase) $token)
            _ => $carried
        }
    }
}

def "nus grpc-value" []: any -> any {
    let value = $in
    match ($value | describe --detailed | get type) {
        "datetime" => ($value | format date "%+")
        "list" => ($value | each { nus grpc-value })
        "record" => (
            $value | transpose k v | where v != null | reduce --fold {} {|row, acc|
                $acc | insert $row.k ($row.v | nus grpc-value)
            }
        )
        _ => $value
    }
}

# Invoke a dynamic gRPC RPC through persistent `nus grpc call` (tonic + prost-reflect).
def "nus grpc-invoke" [req: record]: nothing -> string {
    let endpoint = nus grpc-endpoint $req.service_name $req.endpoint
    let headers_json = (nus grpc-auth $req.service_name ($req.auth? | default [])) | to json -r
    let base_fields = ($req.fields? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
        $acc | insert $row.k ($row.v | nus grpc-value)
    }
    let body = $req.body? | default null
    let payload = if $body == null {
        $base_fields
    } else {
        $base_fields | merge ($body | nus grpc-value)
    }
    let descriptor = $req.descriptor? | default ""
    let payload_json = $payload | to json -r
    if ($req.reflection? | default false) or ($descriptor | is-empty) {
        $payload_json | nus grpc call --endpoint $endpoint --service $req.service --method $req.method --headers-json $headers_json --reflect --raw
    } else {
        $payload_json | nus grpc call --endpoint $endpoint --descriptor $descriptor --service $req.service --method $req.method --headers-json $headers_json --raw
    }
}
