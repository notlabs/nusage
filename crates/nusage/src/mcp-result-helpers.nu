# Invoke an MCP tool returning `{ok: true, result: <json-text>}` or
# `{ok: false, error: <mcp-error-record>}` so wrappers declaring `nusage-error`
# variants can match `mcp_error=#true` (`isError: true`) and `rpc_code` while
# transport failures remain Defects.
def "nus mcp-invoke-outcome" [req: record]: nothing -> record {
    let ctx = nus mcp-prepare $req
    let sid = $ctx.session_id
    let raw_env = if $sid != null {
        $ctx.tool_args | to json -r | nus mcp call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --session-id $sid --tool $req.target --envelope --raw
    } else {
        $ctx.tool_args | to json -r | nus mcp call --transport $ctx.transport --target $ctx.target --args-json $ctx.args_json --headers-json $ctx.headers_json --tool $req.target --envelope --raw
    }
    let env_rec = $raw_env | from json
    if ($env_rec.ok? | default false) {
        {ok: true, result: (($env_rec | get --optional result) | to json -r)}
    } else {
        {ok: false, error: ($env_rec | get --optional error | default {kind: "tool", message: ""})}
    }
}
