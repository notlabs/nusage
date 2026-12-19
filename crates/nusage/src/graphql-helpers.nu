# Send a GraphQL HTTP POST request and return `{url, parsed}` (raising on HTTP >= 400).
def "nus graphql-send" [req: record]: nothing -> record {
    let base_url = nus protocol-endpoint $req.service $req.endpoint "GraphQL"
    let creds = nus protocol-auth $req.service ($req.auth? | default [])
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
            $raw_vars | nus protocol-value
        }
    } else {
        let base_vars = ($req.vars? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
            $acc | insert $row.k ($row.v | nus protocol-value)
        }
        let body = $req.body? | default null
        if $body == null {
            $base_vars
        } else if ($req.body_var? | default null) != null {
            $base_vars | insert $req.body_var ($body | nus protocol-value)
        } else {
            $base_vars | merge ($body | nus protocol-value)
        }
    }
    let base_payload = if ($vars | is-empty) {
        {query: $query}
    } else {
        {query: $query, variables: $vars}
    }
    let op_name = $req.operation_name? | default null
    let payload = if $op_name != null {
        $base_payload | insert operationName $op_name
    } else {
        $base_payload
    }
    let response = http post --full --allow-errors --raw --content-type "application/json" --headers $creds.headers $url ($payload | to json -r)
    if $response.status >= 400 {
        error make --unspanned {
            msg: $"GraphQL POST ($url) answered ($response.status)\n($response.body)"
        }
    }
    {url: $url, parsed: ($response.body | from json)}
}

# Execute a GraphQL operation over HTTP POST and return the selected payload as compact JSON text.
def "nus graphql" [req: record]: nothing -> string {
    let sent = nus graphql-send $req
    let parsed = $sent.parsed
    let errors = $parsed | get --optional errors | default []
    if not ($errors | is-empty) {
        let messages = $errors | each {|e| $e | get --optional message | default ($e | to json -r) } | str join "\n"
        error make --unspanned {
            msg: $"GraphQL error from ($sent.url):\n($messages)"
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
