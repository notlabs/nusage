use nus
use fixtures.nu
use browse.nu
use preview.nu
use view.nu

let root = ($env.UI_ROOT | path join gallery)
let catalog = (fixtures load $env.UI_FIXTURES)
let gallery = ($catalog | where id == gallery | first | insert paths (fixtures paths $catalog))
let command = ($gallery.commands | where path == [] | first)
let css = (open -r ($root | path join gallery.css))
let js = (open -r ($root | path join gallery.js))

def problem [status: int, msg: string] {
    $msg | metadata set --content-type text/plain | metadata set { merge {'http.response': {status: $status}} }
}

# On /edit, every query pair belongs to the inner command, even when it
# happens to declare --view, --search or another gallery parameter.
def navigate [catalog: list, gallery: record, command: record, req: record] {
    let editing = ($req.path | str ends-with "/edit")
    let fields = if $editing { [] } else { (nus ui from-uri $req.uri).fields }
    let input = if ($req.path | str starts-with "/f/") {
        let path = ($req.path | str substring 3.. | str replace -r '/edit$' "")
        nus ui draft [{key: fixture, value: $path} ...$fields]
    } else { nus ui draft $fields }
    let state = (nus ui project $gallery.source $command $input)
    if $state.status != Bound or $state.report.usage.cmd != [] {
        error make {msg: ($state.problems.0?.message? | default $state.issues.0? | default "Invalid gallery request")}
    }
    let page = (browse resolve $catalog $state.report.usage)
    if $page == null or ($editing and $page.story == null) { return null }
    if $req.path == "/search" { return (nus ui patch (view tree $page)) }
    # In the browser, show the first result alongside a list or search.
    let story = if $page.story != null { $page.story } else {
        let first = $page.choices.0?.cases?.0?.href?
        if $first != null { fixtures select-case $catalog $first }
    }
    let model = {command: $command, draft: $input, paths: $gallery.paths}
    let preview = if $story != null {
        let draft = if $editing { nus ui from-uri $req.uri } else if $page.query != null { nus ui from-uri $"?($page.query)" }
        browse preview $story --draft $draft
    }
    view page ($page | update story $story) $model $preview
}

def edit [story: record, req: record, input: any] {
    let type = ($req.headers.content-type? | default "" | split row ";" | first | str trim)
    if $type != "application/json" { error make {msg: "Expected a JSON draft"} }
    let body = (nus ui payload ($input | into string) $story.revision)
    preview result $story (browse preview $story --draft $body.draft)
}

{|req|
    let input = $in
    let path = $req.path
    if $req.method == POST and ($path | str ends-with "/preview") {
        let story = (fixtures select-case $catalog ($path | str replace -r '/preview$' ""))
        let patch = try {
            if $story == null { error make {msg: "Unknown fixture"} }
            edit $story $req $input
        } catch {|err| preview failure $err.msg }
        nus ui patch $patch
    } else if $req.method != GET {
        problem 405 "Method not allowed"
    } else if $path == "/gallery.css" {
        $css | metadata set --content-type text/css
    } else if $path == "/gallery.js" {
        $js | metadata set --content-type text/javascript
    } else if $path in ["/" "/search"] or ($path | str starts-with "/f/") {
        try {
            let response = (navigate $catalog $gallery $command $req)
            if $response == null { problem 404 "Unknown fixture" } else { $response }
        } catch {|err| problem 400 $err.msg }
    } else { problem 404 "Unknown fixture" }
}
