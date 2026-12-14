def "nus mcp-auth" [service: string, auth: list]: nothing -> record {
    let prefix = $service | str uppercase | str replace --all "-" "_"
    let token = $env | get --optional $"($prefix)_TOKEN"
    $auth | reduce --fold {} {|entry, carried|
        match $entry.kind {
            "bearer" if $token != null => ($carried | insert Authorization $"Bearer ($token)")
            "header" if $token != null => ($carried | insert $entry.name $token)
            _ => $carried
        }
    }
}

def "nus mcp-value" []: any -> any {
    let value = $in
    match ($value | describe --detailed | get type) {
        "datetime" => ($value | format date "%+")
        "list" => ($value | each { nus mcp-value })
        "record" => (
            $value | transpose k v | where v != null | reduce --fold {} {|row, acc|
                $acc | insert $row.k ($row.v | nus mcp-value)
            }
        )
        _ => $value
    }
}

# Invoke an MCP tool, resource, or prompt through persistent `nus mcp` (plugin when registered).
def "nus mcp-invoke" [req: record]: nothing -> string {
    let prefix = $req.service | str uppercase | str replace --all "-" "_"
    let transport = $req.transport? | default "stdio"
    let target = if $transport == "stdio" {
        $env | get --optional $"($prefix)_CMD" | default ($req.command? | default "")
    } else {
        let ep = $env | get --optional $"($prefix)_URL" | default ($req.endpoint? | default null)
        if $ep == null {
            error make --unspanned { msg: $"the MCP mapping names no endpoint for ($req.service); set $env.($prefix)_URL" }
        }
        $ep
    }
    let args_json = ($req.cmd_args? | default []) | to json -r
    let headers_json = (nus mcp-auth $req.service ($req.auth? | default [])) | to json -r
    let base_args = ($req.args? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
        $acc | insert $row.k ($row.v | nus mcp-value)
    }
    let body = $req.body? | default null
    let tool_args = if $body == null {
        $base_args
    } else {
        $base_args | merge ($body | nus mcp-value)
    }
    match $req.kind {
        "tool" => (
            $tool_args | to json -r | nus mcp call --transport $transport --target $target --args-json $args_json --headers-json $headers_json --tool $req.target --raw
        )
        "resources_list" => (
            nus mcp resources --transport $transport --target $target --args-json $args_json --headers-json $headers_json --raw
        )
        "resource_read" => (
            nus mcp read-resource --transport $transport --target $target --args-json $args_json --headers-json $headers_json --uri $req.uri --raw
        )
        "prompts_list" => (
            nus mcp prompts --transport $transport --target $target --args-json $args_json --headers-json $headers_json --raw
        )
        "prompt" => (
            $tool_args | to json -r | nus mcp prompt --transport $transport --target $target --args-json $args_json --headers-json $headers_json --name $req.target --raw
        )
        _ => (error make --unspanned { msg: $"unknown MCP operation kind ($req.kind)" })
    }
}
