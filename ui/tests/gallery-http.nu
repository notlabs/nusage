use std/assert

def ready [url: string, job: int] {
    for _ in 1..100 {
        if $job not-in (job list | get -o id | default []) {
            error make {msg: (job recv --timeout 2sec).stderr}
        }
        let response = (try { http get -m 2sec -r $url })
        if $response != null { return $response }
        sleep 100ms
    }
    error make {msg: "Gallery did not start"}
}

def links [html: string] {
    let nav = ($html | parse -r '<nav id="fixtures"[^>]*>(?<tree>.*?)</nav>' | get 0.tree)
    $nav | parse -r '<a href="(?P<url>/f/[^"]+)"' | each { $in.url }
}

def check [url: string, page: string] {
    assert str contains $page "Usage Gallery"
    assert str contains $page (^$env.UI_NUS --version | str trim)
    assert str contains $page '<meta name="color-scheme" content="light dark">'
    let paths = (links $page)
    let cases = ([$env.UI_FIXTURES ($env.UI_ROOT | path join fixtures)]
        | each {|base| glob ($base | path join "*" "{cases,examples}" "*.nuon") }
        | flatten | each {|f| $"/f/($f | path dirname | path dirname | path basename)/($f | path parse | get stem)" } | uniq)
    assert equal ($paths | sort) ($cases | sort)
    let suite = (http get -r $"($url)/f/subcommands")
    assert equal (links $suite) ($paths | where $it =~ '^/f/subcommands/')
    let search = (http get -r $"($url)/?search=DB+nested+--no_color")
    assert equal (links $search) [/f/subcommands/nested-defaults /f/subcommands/nested-typed]
    let empty = (http get -r $"($url)/?search=unmatched123")
    assert str contains $empty "No matching fixtures"
    assert equal (links $empty) []
    let self = (http get -r $"($url)/f/gallery/browse")
    assert str contains $self '<option value="subcommands/nested-defaults"'
    assert str contains $self 'Open this selection'
    let nested = (http get -r $"($url)/f/gallery/browse/edit?fixture=rows%2Fduplicate-layers&view=case&search=test")
    assert str contains $nested 'id="show-preview" value="preview" checked'
    assert str contains $nested '<option value="case" selected>'
    assert str contains $nested 'id="filter" name="search" type="search" value=""'
    let requested = (http get -r $"($url)/?fixture=gallery%2Fbrowse&view=case")
    assert str contains $requested 'id="show-case" value="case" checked'
    let replay = (http get -r $"($url)/?fixture=subcommands%2Fnested-defaults&draft=target%3Ddev%26color%3Dfalse")
    assert equal $replay (http get -r $"($url)/f/subcommands/nested-defaults/edit?target=dev&color=false")
    assert equal (http get -e -f $"($url)/?fixture=missing").status 404
    for query in ["view=unknown" "foo=oops" "fixture=switches" "view=case&view=spec"] {
        assert equal (http get -e -f $"($url)/f/gallery/browse?($query)").status 400
    }
    for path in $paths {
        let html = (http get -m 5sec -r ($url + $path))
        assert str contains $html 'id="preview"' $path
        assert str contains $html 'id="source"' $path
        assert str contains $html 'id="case"' $path
        if ($html | str contains 'id="argv"') {
            assert str contains $html 'Parser trace' $path
        } else {
            assert str contains $html "Needs input" $path
        }
        let link = ($html | parse -r 'data-link="(?P<url>[^"]+)"' | get 0.url | str replace -a "&amp;" "&")
        let reopened = (http get -m 5sec -r ($url + $link))
        assert equal $reopened $html $path
        if $link == $path {
            assert str contains $html "Read-only." $path
            assert str contains $html "Original explanation" $path
            assert not ($html | str contains 'id="preview-form"')
            assert equal (http get -e -f $"($url)($path)/edit").status 400
        } else {
            assert str contains $link "/edit?" $path
        }
    }
    for asset in [/gallery.css /gallery.js /datastar@1.0.5.js] {
        assert str contains $page $asset
        let body = (http get -m 3sec -r ($url + $asset))
        assert ($body | is-not-empty)
        if $asset == "/gallery.css" { assert str contains $body "@media (prefers-color-scheme: dark)" }
    }
    assert equal (http get -e -f $"($url)/f/missing/case").status 404
    assert equal (http get -e -f $"($url)/run").status 404
    let defaults = (http get -r $"($url)/f/subcommands/nested-defaults")
    let color = ($defaults | parse -r '<input id="field-color" (?P<attrs>[^>]*)>' | get 0.attrs)
    assert str contains $color 'type="checkbox"'
    assert str contains $color ' checked'
    assert str contains $color 'data-present="false"'
    assert not ($defaults | str contains 'Default · true')
    assert str contains $defaults 'Use default for --color'
    let negated = (http get -r $"($url)/f/subcommands/negated")
    let color = ($negated | parse -r '<input id="field-color" (?P<attrs>[^>]*)>' | get 0.attrs)
    assert not ($color | str contains ' checked')
    assert str contains $color 'data-present="true"'
    assert str contains $negated '--no-color'
    let pets = $"($url)/f/http-petstore/list-pets/edit"
    let mistyped = (http get -r $"($pets)?limit=4.8")
    assert str contains $mistyped 'data-field="limit"'
    assert str contains $mistyped 'Needs input'
    assert equal (http get -e -f $"($pets)?unknown=1").status 400
    let incomplete = (http get -r $"($url)/f/rows/default-strength/edit?id=abc&loras.12.strength=oops")
    assert str contains $incomplete 'data-field="loras.12.lora"'
    assert str contains $incomplete 'data-field="loras.12.strength"'
    assert str contains $incomplete 'value="oops"'
    assert not ($incomplete | str contains 'id="argv"')
    let switches = $"($url)/f/switches/omitted"
    let malformed = (http get -r $"($switches)/edit?name=Alice&trace=oops")
    assert str contains $malformed 'data-malformed="true"'
    assert str contains $malformed 'data-field="trace"'
    assert str contains $malformed 'trace=oops'
    assert not ($malformed | str contains 'id="argv"')

    let revision = ($malformed | parse -r 'data-spec="(?P<spec>[^"]+)" data-context="(?P<context>[^"]+)"' | first)
    let tags = (1..6 | each { {key: tag, value: ("" | fill -c '&' -w 4096)} })
    let large = {fields: [{key: name, value: Alice} ...$tags], revision: $revision, parent_id: null}
    let too_long = (http post -m 5sec -f -r -t application/json $"($switches)/preview" $large)
    assert equal $too_long.status 200
    assert str contains $too_long.body 'Bound</span>'
    assert str contains $too_long.body 'id="argv"'
    assert str contains $too_long.body "exceeds 64 KiB"
    assert not ($too_long.body | str contains 'data-link=')

    let path = "/f/variadic-choices/repeated-and-counted"
    let initial = (http get -r ($url + $path))
    assert str contains $initial '<option value="zip" selected>'
    assert str contains $initial 'type="number"'
    assert str contains $initial 'value="b.txt"'
    let revision = ($initial | parse -r 'data-spec="(?P<spec>[^"]+)" data-context="(?P<context>[^"]+)"' | first)
    let fields = [{key: file, value: "hi there"} {key: tag, value: a} {key: tag, value: a} {key: verbose, value: "3"}]
    let body = {fields: $fields, revision: $revision, parent_id: null}
    let post = {|payload| http post -m 3sec -e -f -r -t application/json $"($url)($path)/preview" $payload }
    let patch = (do $post $body)
    assert equal $patch.status 200
    assert str contains $patch.body "event: datastar-patch-elements"
    assert str contains $patch.body "Bound</span>"
    assert str contains (http get -r $"($url)/f/http-petstore/list-pets") "Parsed</span>"
    assert str contains $patch.body 'verbose: 3'
    assert str contains $patch.body 'format: tar'
    let link = ($patch.body | parse -r 'data-link="(?P<url>[^"]+)"' | get 0.url | str replace -a "&amp;" "&")
    assert equal $link $"($path)/edit?file=hi+there&tag=a&tag=a&verbose=3"
    let edited = (http get -r ($url + $link))
    assert str contains $edited 'value="hi there"'
    assert str contains $edited 'name="format" data-present="false"'
    assert str contains $edited 'Default · tar'
    assert equal (http get -r ($url + $path)) $initial
    let bad = (do $post ($body | insert script "/tmp/other.nu"))
    assert equal $bad.status 200
    assert str contains $bad.body 'role="alert"'
    assert str contains (do $post ($body | update fields.0.value "<script>")).body "&lt;script&gt;"
    let bad_count = (do $post ($body | update fields.3.value "257"))
    assert equal $bad_count.status 200
    assert str contains $bad_count.body 'data-field="verbose"'
    assert str contains $bad_count.body 'verbose=257'
    assert not ($bad_count.body | str contains 'id="argv"')
    print $"PASS  ($paths | length) gallery pages, local assets, Datastar edits, deep links and reset"
}

let port = (port)
let url = $"http://127.0.0.1:($port)"
let server = (job spawn -k {
    $env.GALLERY_PORT = ($port | into string)
    ^nu --no-config-file ($env.UI_ROOT | path join gallery serve.nu) | complete | job send 0
})
try {
    check $url (ready $url $server)
} finally {
    if $server in (job list | get -o id | default []) { job kill $server }
}
