use std/assert
use nus
use gallery/fixtures.nu

def verify [case: record, state: record, expected: record] {
    let c = $case.command
    for pair in ($expected | transpose key wanted) {
        let actual = match $pair.key {
            command => $c.path?
            editable => ($state.limitation == null)
            status => $state.status
            valid => $state.report.valid?
            argv => $state.argv
            fields => { if $state.draft != null { $state.draft.fields | each {|f| [$f.key $f.value] } } }
            diagnostics => {
                $state.issues ++ ($state.problems | each { $in.message }) | uniq
            }
            errors => { $state.problems | each {|p| {($p.key): $p.message} } | into record }
            _ => {
                let field = (nus ui inspect-field $c $state $pair.key)
                $field | select ...($pair.wanted | columns)
            }
        }
        assert equal $actual $pair.wanted $"($case.href) ($pair.key)"
    }
}

let catalog = (fixtures load $env.UI_FIXTURES)
for s in $catalog {
    for c in $s.cases {
        let story = (fixtures select-case $catalog $c.href)
        let state = $c.initial
        let draft = $state.draft
        let editable = ($c.behavior?.expect?.editable? | default true)
        assert equal ($draft != null) $editable $c.href
        if $draft != null {
            assert equal (nus ui from-uri $"/?(nus ui query $draft)").fields $draft.fields $c.href
        } else {
            assert ($state.limitation | is-not-empty) $c.href
            assert equal $state.report $c.original.report $c.href
            assert equal $state.argv $c.original.argv $c.href
        }
        if $c.example.argv? != null {
            assert equal $c.original.argv ($c.example.argv | each { into string }) $c.href
            if $draft != null {
                assert equal $draft.original_argv $c.original.argv $c.href
                assert equal $state.problems [] $c.href
            }
        }
        if $c.example.cmd? != null and $state.limitation == null {
            assert equal $c.command.path $c.example.cmd $c.href
        }
        if $c.example.usage? != null {
            # The fixture's datetime values cross the explanation JSON boundary.
            assert equal $c.command.path $c.example.usage.cmd $c.href
            assert equal $c.original.report.usage ($c.example.usage | to json -r | from json) $c.href
            assert equal $state.report.usage ($c.example.usage | to json -r | from json) $c.href
        }
        for step in (fixtures examples $c | enumerate) {
            let actual = if $step.index == 0 { $state } else { fixtures inspect $story $step.item.draft }
            verify $c $actual $step.item.expect
        }
    }
}

def args [catalog: list, href: string] {
    let story = (fixtures select-case $catalog $href)
    $story.case.initial.argv
}

# Equal bindings can have different origins. Exercise the oracle against the
# specific mutation which previously passed even the original-argv check.
let defaults = (fixtures select-case $catalog /f/subcommands/nested-defaults)
let base = $defaults.case.initial
let mutated = (nus ui edit $defaults.case.command $base.draft {set: {limit: "10"}})
let shadow = (fixtures inspect $defaults $mutated)
assert equal $shadow.report.usage $base.report.usage
assert equal $shadow.draft.original_argv $base.draft.original_argv
for property in [fields argv limit] {
    assert error { verify $defaults.case $shadow ($defaults.case.behavior.expect | select $property) }
}
let wrong = ($defaults.case.example | update usage.cmd [])
let prepared = (nus ui prepare $defaults.suite.source [$defaults.case.command] $wrong)
assert equal $prepared.command.path [db migrate]

let rows = (fixtures select-case $catalog /f/rows/duplicate-layers)
let stored = (nus ui from-uri "/?id=x&loras.9.lora=a&loras.r2.lora=a&loras.r2.strength=oops")
let path = (nus ui field-path $rows.case.command $stored loras.r2.strength)
assert equal $path [clauses loras 1 flags strength]
assert equal (nus ui field-key $stored $path) "loras.r2.strength"
assert equal (fixtures inspect $rows $stored).problems.0.key "loras.r2.strength"

assert equal (args $catalog /f/variadic-choices/defaults) ["a.txt"]
assert equal (args $catalog /f/switches/omitted) [Alice]
assert equal (args $catalog /f/switches/explicit-off) [Alice --no-paint "--trace=false" --force]
assert equal (args $catalog /f/switches/empty-label) [Alice "--label="]
assert equal (args $catalog /f/rows/duplicate-layers) ["--id=dusk" "--strength=0.25" mist "--strength=0.5" mist]
assert equal (args $catalog /f/binary-demo/separator) [reload --verbose x -- diff --stat -- "two words"]
assert equal (args $catalog /f/binary-demo/static-choices) [status --format json --verbose]

# The separator closes a row even if its final [note] was omitted.
let separated = (fixtures select-case $catalog /f/binary-demo/clause-separator)
let labels = (nus ui from-uri "/?groups.a.item=a&groups.b.item=b&groups.c.label=x&groups.c.item=c")
let parsed = (fixtures inspect $separated $labels)
assert equal $parsed.argv [label a ":::" b ":::" "--label=x" c]
assert equal (nus ui from-trace $separated.case.command $parsed.report).fields.key [
    groups.1.item groups.2.item groups.3.label groups.3.item
]
let reload = (fixtures select-case $catalog /f/binary-demo/separator)
assert equal (fixtures inspect $reload (nus ui from-uri "/?command=diff&command=--stat")).argv [reload -- diff --stat]
let typed = (fixtures select-case $catalog /f/subcommands/nested-defaults)
let bad = (fixtures inspect $typed (nus ui from-uri "/?target=dev&since=bad&limit=2.3"))
assert equal ($bad.problems.key | sort) [limit since]
let http = (fixtures select-case $catalog /f/http-petstore/list-pets)
let problems = (fixtures inspect $http (nus ui from-uri "/?limit=1.5&status=unknown")).problems
assert equal ($problems.key | sort) [limit status]
assert equal (fixtures inspect $http (nus ui from-uri "/?limit=5&status=sold")).problems []
print "PASS  Fixture drafts, typed script bindings, output selectors and clause rows"
