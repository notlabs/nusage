# Execute an HTTP request and return `{status, body, url, method}` without raising on non-2xx
# status codes, so wrappers with declared `nusage-error` variants can classify declared errors
# into `Err` and raise `Defect` for undeclared statuses.
def "nus request-raw" [request: record]: nothing -> record<status: int, body: string, url: string, method: string> {
    let prefix = $request.service | str uppercase | str replace --all "-" "_"
    let base = nus base $request.service $request.base
    let path = $request.params | transpose name value | reduce --fold $request.path {|param, path|
        $path | str replace --all $"{($param.name)}" ($param.value | nus word | url encode)
    }
    let token = $env | get --optional $"($prefix)_TOKEN"
    let user = $env | get --optional $"($prefix)_USER"
    let credentials = $request.auth | reduce --fold {headers: {}, query: {}} {|auth, carried|
        match $auth.kind {
            "bearer" if $token != null => {
                $carried | update headers { insert Authorization $"Bearer ($token)" }
            }
            "header" if $token != null => {
                $carried | update headers { insert $auth.name $token }
            }
            "query" if $token != null => {
                $carried | update query { insert $auth.name $token }
            }
            "basic" if $user != null => {
                let password = $env | get --optional $"($prefix)_PASSWORD" | default ""
                let encoded = $"($user):($password)" | encode base64
                $carried | update headers { insert Authorization $"Basic ($encoded)" }
            }
            _ => $carried
        }
    }
    let headers = ($request.headers | nus given) | merge $credentials.headers
    let query = ($request.query | nus given) | merge $credentials.query
    let url = if ($query | is-empty) {
        $"($base)($path)"
    } else {
        $"($base)($path)?($query | url build-query)"
    }
    let body = $request.body? | default null
    let response = if $body == null {
        match $request.method {
            "get" => (http get --full --allow-errors --raw --headers $headers $url)
            "delete" => (http delete --full --allow-errors --raw --headers $headers $url)
            "post" => (http post --full --allow-errors --raw --headers $headers $url "")
            "put" => (http put --full --allow-errors --raw --headers $headers $url "")
            "patch" => (http patch --full --allow-errors --raw --headers $headers $url "")
            _ => (nus unsent $request.method)
        }
    } else {
        let data = $body
        let media = $request.media
        match $request.method {
            "delete" => (
                http delete --full --allow-errors --raw --headers $headers --content-type $media --data $data $url
            )
            "post" => (
                http post --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            "put" => (
                http put --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            "patch" => (
                http patch --full --allow-errors --raw --headers $headers --content-type $media $url $data
            )
            _ => (nus unsent $request.method)
        }
    }
    {status: $response.status, body: $response.body, url: $url, method: $request.method}
}
