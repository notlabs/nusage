use std/assert
use nus

let view = (nus ui snapshot)
assert equal ($view.nodes | length) 3
let b = (nus ui reopen $view.nodes.0.id)
let a = (nus ui reopen $view.nodes.1.id)
let root = (nus ui reopen $a.parent_id)
assert equal $a.parent_id $b.parent_id
assert equal $root.draft.original_argv.1 "-vv"
assert equal $root.revision {spec: "spec1", context: "ctx1"}
assert equal $a.draft.fields.1.key "loras.9.lora"
assert equal $b.draft.fields.0.value Alice
assert equal (nus ui observation $root.id).explanation.report.usage.flags.verbose 2
assert equal (nus ui observation $b.id) null
assert equal (nus ui snapshot).cursor $view.cursor
let latest = (1..34 | each {|sequence|
    let node = (nus ui save-draft sample $root.revision $b.draft --parent $root.id)
    nus ui observe $node {sequence: $sequence} | ignore
    $node.id
})
let recent = (nus ui snapshot)
assert equal $recent.nodes.id ($latest | last 32 | reverse)
assert equal $recent.cursor ($latest | last)
assert equal (nus ui reopen $root.id) $root
print "PASS  Immutable drafts, sibling branches and observation after reopening the store"
