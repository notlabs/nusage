# Execute a GraphQL operation returning `{ok: true, result: <json-text>}` or
# `{ok: false, url, error: {code, message, extensions}}` so wrappers declaring `nusage-error`
# variants can match `extensions.code` while HTTP/transport failures remain Defects.
def "nus graphql-outcome" [req: record]: nothing -> record {
    let sent = nus graphql-send $req
    let parsed = $sent.parsed
    let errors = $parsed | get --optional errors | default []
    if not ($errors | is-empty) {
        let first = $errors | first
        let ext = $first | get --optional extensions | default {}
        let code = if ($ext | describe --detailed | get type) == "record" {
            $ext | get --optional code
        } else {
            null
        }
        let message = $first | get --optional message | default ($first | to json -r)
        return {
            ok: false
            url: $sent.url
            error: {code: $code, message: $message, extensions: $ext}
        }
    }
    let data = $parsed | get --optional data
    let field = $req.field? | default null
    let result = if $field != null and $data != null {
        $data | get --optional $field
    } else {
        $data
    }
    {ok: true, result: ($result | to json -r)}
}
