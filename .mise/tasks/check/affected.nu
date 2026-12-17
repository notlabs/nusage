#!/usr/bin/env nus
#MISE description="Check the repository root and projects affected since the merge base"
#USAGE arg "<base>"
use ../../../graph/common.nu [checked project-checks]

let checks = checked mise run --affected --affected-json --affected-base $usage.args.base --affected-head HEAD --affected-committed '//...:check'
    | from json --strict
    | project-checks
    | where name != '//:check'
    | each {|task| [':::' $task.name] }
    | flatten

^mise run --timings //:check ...$checks
