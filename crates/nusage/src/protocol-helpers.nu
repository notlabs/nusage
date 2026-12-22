# Resolve the endpoint URL for `$service` (`$env.<SERVICE>_URL` when set, else mapping default).
def "nus protocol-endpoint" [service: string, endpoint, label: string = "protocol"]: nothing -> string {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let resolved = $env | get --optional $"($prefix)_URL" | default $endpoint
    if $resolved == null {
        error make --unspanned {
            msg: $"the ($label) mapping names no endpoint for ($service); set $env.($prefix)_URL"
        }
    }
    $resolved
}

# Build auth headers/query from environment credentials (`$env.<SERVICE>_TOKEN`, `_USER`, `_PASSWORD`).
def "nus protocol-auth" [service: string, auth: list, --lowercase]: nothing -> record {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let token = $env | get --optional $"($prefix)_TOKEN"
    let user = $env | get --optional $"($prefix)_USER"
    let auth_header = if $lowercase { "authorization" } else { "Authorization" }
    $auth | reduce --fold {headers: {}, query: {}} {|entry, carried|
        match $entry.kind {
            "bearer" if $token != null => {
                $carried | update headers { insert $auth_header $"Bearer ($token)" }
            }
            "header" if $token != null => {
                let hdr_name = if $lowercase { $entry.name | str lowercase } else { $entry.name }
                $carried | update headers { insert $hdr_name $token }
            }
            "query" if $token != null => {
                $carried | update query { insert $entry.name $token }
            }
            "basic" if $user != null => {
                let password = $env | get --optional $"($prefix)_PASSWORD" | default ""
                let encoded = $"($user):($password)" | encode base64
                $carried | update headers { insert $auth_header $"Basic ($encoded)" }
            }
            _ => $carried
        }
    }
}

# Normalize a protocol payload value: datetimes become RFC3339 strings; nested lists/records recurse
# while preserving positional `null` list entries and explicit `null` fields inside records/bodies.
def "nus protocol-value" []: any -> any {
    let value = $in
    match ($value | describe --detailed | get type) {
        "datetime" => ($value | format date "%+")
        "list" | "table" => ($value | each --keep-empty { nus protocol-value })
        "record" => (
            $value | transpose k v | reduce --fold {} {|row, acc|
                $acc | insert $row.k ($row.v | nus protocol-value)
            }
        )
        _ => $value
    }
}

# Parse a JSON-encoded CLI parameter value (or pass through an already structured Nu value).
def "nus protocol-json-value" []: any -> any {
    let value = $in
    if $value == null {
        null
    } else if ($value | describe --detailed | get type) == "string" {
        $value | from json | nus protocol-value
    } else {
        $value | nus protocol-value
    }
}
