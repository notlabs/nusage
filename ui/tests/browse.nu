# No http-nu modules, server or browser. A host keeps a catalog and edits the
# ordered fields directly. The CLI serializes these values at its boundary.
use std/assert
use ../gallery/fixtures.nu
use ../gallery/browse.nu
use ../nus/ui/core.nu

const script = path self ../fixtures/gallery/gallery/mod.nu

def --wrapped cli [...args: string] {
    ^$env.UI_NUS $script ...$args | from nuon
}

let command = (core model $env.UI_NUS ($script | path dirname)).commands.0
assert equal $command.positionals.0.completer.command [paths]
assert equal ($command.flags | where key == view | first | get completer.inline) [preview spec case]
let paths = (fixtures paths)
assert ("gallery/browse" in $paths)
let all = (cli)
assert equal (browse display preview $all) $all
assert equal (browse display preview []) "No matching fixtures"
assert equal ($all.fixture | sort) ($paths | where $it =~ '/' | sort)
assert equal (cli subcommands).fixture ($all.fixture | where $it =~ '^subcommands/')
assert equal (cli '--search=no-such-fixture') []
assert equal (cli '--search=DB nested --no_color').fixture [subcommands/nested-defaults subcommands/nested-typed]
assert equal (cli gallery/browse --view case).example {argv: [subcommands/nested-defaults]}
assert str contains (cli gallery/browse --view spec).0.text "paths.nu"
for args in [[unknown] [switches/unknown] [switches/omitted --view unknown] [switches/refused --draft "name=Bob"]] {
    assert ((^$env.UI_NUS $script ...$args | complete).exit_code != 0) ($args | to nuon)
}

let catalog = (fixtures load --fixture subcommands)
let target = "subcommands/nested-defaults"
let usage = (core trace $env.UI_NUS $script [$target]).usage
let story = (browse resolve $catalog $usage).story
let example = $story.case.behavior
mut state = (browse preview $story)
assert equal $state.argv $example.expect.argv
for step in $example.edits {
    let draft = (core edit $state.command $state.draft $step)
    $state = (browse preview $story --draft $draft)
    assert equal $state.argv $step.expect.argv
    assert equal (core inspect-field $state.command $state color).origin $step.expect.color.origin
    let replay = (cli $target --draft (core query $draft))
    assert equal $replay.report $state.report
    assert equal $replay.draft.fields $draft.fields
    assert equal $replay.original $state.original
}
let partial = (cli switches/omitted --draft "name=Alice&trace=oops")
assert str contains (browse display preview $partial) "--trace expects true or false"
assert equal $partial.status "Needs input"
assert equal $partial.draft.fields.1.value oops
assert equal $partial.argv null
assert equal $partial.link.url "/f/switches/omitted/edit?name=Alice&trace=oops"
assert equal (cli switches/omitted "--draft=").draft.fields []
let switches = (fixtures select-case (fixtures load --fixture switches) /f/switches/omitted)
let tags = (1..6 | each { {key: tag, value: ("" | fill -c '&' -w 4096)} })
let many = (core draft [{key: name, value: Alice} ...$tags])
let large = (browse preview $switches --draft $many)
assert equal $large.status Bound
assert equal $large.report.usage.flags.tag $tags.value
assert equal $large.link.url null
print "PASS  Native CLI, discovery, search, views and plain Nu edits"
