# Resolve MCP transport, target, headers, session ID, and normalized tool/prompt arguments.
def "nus mcp-prepare" [req: record]: nothing -> record {
    let prefix = $req.service | str uppercase | str replace --all "-" "_"
    let transport = $req.transport? | default "stdio"
    let target = if $transport == "stdio" {
        $env | get --optional $"($prefix)_CMD" | default ($req.command? | default "")
    } else {
        nus protocol-endpoint $req.service ($req.endpoint? | default null) "MCP"
    }
    let session_id = $req.session_id? | default ($env | get --optional $"($prefix)_SESSION_ID")
    let args_json = ($req.cmd_args? | default []) | to json -r
    let headers_json = (nus protocol-auth $req.service ($req.auth? | default []) | get headers) | to json -r
    let base_args = ($req.args? | default {}) | transpose k v | where v != null | reduce --fold {} {|row, acc|
        $acc | insert $row.k ($row.v | nus protocol-value)
    }
    let body = $req.body? | default null
    let tool_args = if $body == null {
        $base_args
    } else {
        $base_args | merge ($body | nus protocol-value)
    }
    {
        transport: $transport
        target: $target
        session_id: $session_id
        args_json: $args_json
        headers_json: $headers_json
        tool_args: $tool_args
    }
}

# Invoke an MCP tool, resource, resource template list, or prompt through persistent `nus mcp`.
def "nus mcp-invoke" [req: record]: nothing -> string {
    let ctx = nus mcp-prepare $req
    let sid = $ctx.session_id
    match $req.kind {
        "tool" => (
            if $sid != null {
                $ctx.tool_args | to json -r | nus mcp call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --tool $req.target --raw
            } else {
                $ctx.tool_args | to json -r | nus mcp call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --tool $req.target --raw
            }
        )
        "resources_list" => (
            if $sid != null {
                nus mcp resources --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --raw
            } else {
                nus mcp resources --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --raw
            }
        )
        "resource_templates_list" => (
            if $sid != null {
                nus mcp resource-templates --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --raw
            } else {
                nus mcp resource-templates --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --raw
            }
        )
        "resource_read" => (
            if $sid != null {
                nus mcp read-resource --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --uri $req.uri --raw
            } else {
                nus mcp read-resource --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --uri $req.uri --raw
            }
        )
        "prompts_list" => (
            if $sid != null {
                nus mcp prompts --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --raw
            } else {
                nus mcp prompts --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --raw
            }
        )
        "prompt" => (
            if $sid != null {
                $ctx.tool_args | to json -r | nus mcp prompt --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --name $req.target --raw
            } else {
                $ctx.tool_args | to json -r | nus mcp prompt --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --name $req.target --raw
            }
        )
        _ => (error make --unspanned { msg: $"unknown MCP operation kind ($req.kind)" })
    }
}
