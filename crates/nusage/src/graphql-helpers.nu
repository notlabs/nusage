# Where the GraphQL endpoint is: `$env.<SERVICE>_URL` when set, else the endpoint the
# mapping names.
def "nus gql-endpoint" [service: string, endpoint]: nothing -> string {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let resolved = $env | get --optional $"($prefix)_URL" | default $endpoint
    if $resolved == null {
        error make --unspanned {
            msg: $"the GraphQL mapping names no endpoint for ($service); set $env.($prefix)_URL"
        }
    }
    $resolved
}

# Build auth headers/query from environment credentials (`$env.<SERVICE>_TOKEN`, `_USER`, `_PASSWORD`).
def "nus gql-auth" [service: string, auth: list]: nothing -> record {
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

# Normalize a GraphQL variable value: datetimes become RFC3339 strings; nested lists recurse.
def "nus gql-value" []: any -> any {
    let value = $in
    match ($value | describe --detailed | get type) {
        "datetime" => ($value | format date "%+")
        "list" => ($value | each { nus gql-value })
        "record" => (
            $value | transpose k v | where v != null | reduce --fold {} {|row, acc|
                $acc | insert $row.k ($row.v | nus gql-value)
            }
        )
        _ => $value
    }
}

# Execute a GraphQL operation over HTTP POST and return the selected payload as compact JSON text.
def "nus graphql" [req: record]: nothing -> string {
    let base_url = nus gql-endpoint $req.service $req.endpoint
    let creds = nus gql-auth $req.service $req.auth
    let url = if ($creds.query | is-empty) {
        $base_url
    } else {
        $"($base_url)?($creds.query | url build-query)"
    }
    let query = if ($req.raw? | default false) {
        $req.query
    } else {
        let doc = $req.document
        if ($doc | str contains "__SELECTION__") {
            let fields_override = $req.fields? | default null
            let selection = if $fields_override != null {
                $fields_override
            } else {
                let base_sel = $req.default_selection? | default "__typename"
                let extras = ($req.selected? | default []) | each {|k|
                    let map = $req.selections? | default {}
                    $map | get --optional $k | default $k
                }
                let joined = $extras | str join " "
                if ($base_sel | str contains "__EXTRA__") {
                    $base_sel | str replace --all "__EXTRA__" $joined
                } else if ($joined | is-empty) {
                    $base_sel
                } else {
                    $"($base_sel) ($joined)"
                }
            }
            $doc | str replace --all "__SELECTION__" $selection
        } else {
            $doc
        }
    }
    let vars = if ($req.raw? | default false) {
        let raw_vars = $req.raw_variables? | default null
        if $raw_vars == null {
            {}
        } else if ($raw_vars | describe --detailed | get type) == "string" {
            $raw_vars | from json
        } else {
            $raw_vars | nus gql-value
        }
    } else {
        let base_vars = ($req.vars? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
            $acc | insert $row.k ($row.v | nus gql-value)
        }
        let body = $req.body? | default null
        if $body == null {
            $base_vars
        } else if ($req.body_var? | default null) != null {
            $base_vars | insert $req.body_var ($body | nus gql-value)
        } else {
            $base_vars | merge ($body | nus gql-value)
        }
    }
    let payload = if ($vars | is-empty) {
        {query: $query}
    } else {
        {query: $query, variables: $vars}
    }
    let response = http post --full --allow-errors --raw --content-type "application/json" --headers $creds.headers $url ($payload | to json -r)
    if $response.status >= 400 {
        error make --unspanned {
            msg: $"GraphQL POST ($url) answered ($response.status)\n($response.body)"
        }
    }
    let parsed = $response.body | from json
    let errors = $parsed | get --optional errors | default []
    if not ($errors | is-empty) {
        let messages = $errors | each {|e| $e | get --optional message | default ($e | to json -r) } | str join "\n"
        error make --unspanned {
            msg: $"GraphQL error from ($url):\n($messages)"
        }
    }
    let data = $parsed | get --optional data
    let field = $req.field? | default null
    let result = if $field != null and $data != null {
        $data | get --optional $field
    } else {
        $data
    }
    $result | to json -r
}
