#!/usr/bin/env nus
#USAGE about "Hold jj's typed commands to what the jj on PATH does"
use std/assert
$env.NUS_MODULES = {
    jj: ($env.FILE_PWD | path join dist jj.nu)
} | to nuon
let dir = mktemp --directory
# Nothing of the user's: neither their configuration nor their identity.
$env.JJ_CONFIG = $dir | path join config.toml
# An alias takes the place of a keyword in a template, so the typed commands can't use keywords.
{
    user: {name: Test, email: test@example.com}
    template-aliases: ([name root current_workspace target source path conflict conflict_side_count file_type executable]
        | each {|name| {$name: '"alias"'} } | into record)
} | to toml | save $env.JJ_CONFIG
let repo = $dir | path join repo
^jj --quiet git init $repo
^jj --quiet --repository $repo describe --message "the change"
"" | save ($repo | path join new.txt)
# Whatever the user's Git ignores.
^jj --quiet --repository $repo file track --include-ignored root:new.txt
"#!/usr/bin/env nus
let change = jj log --revision '@' | first
{
    description: $change.description
    text: (^jj log --no-graph --revision '@' --template description)
    bookmarks: (jj bookmark list | length)
    workspace: (jj workspace list | first | update target { get description })
    changed: (jj diff | get target)
}
| to json
"
| save ($dir | path join calls.nu)
cd $repo
let called = ^nus ($dir | path join calls.nu) | from json
assert equal $called {description: "the change\n", text: "the change", bookmarks: 0, workspace: {name: default, root: $repo, current: true, target: "the change\n"}, changed: [new.txt]}

# Two sides that change the same file, and an executable one beside it.
"" | save run.sh
^jj --quiet file track --include-ignored run.sh
^jj --quiet file chmod x run.sh
for side in [left right] {
    ^jj --quiet new --message $side 'subject(exact:"the change")'
    $side | save --force new.txt
}
^jj --quiet new 'subject(exact:left)' 'subject(exact:right)'
"#!/usr/bin/env nus
{all: (jj file list), conflicts: (jj file list | where conflict | get path)} | to json
"
| save ($dir | path join files.nu)
let files = ^nus ($dir | path join files.nu) | from json
assert equal $files.conflicts [new.txt]
assert equal $files.all [
    [path conflict conflict_side_count file_type executable];
    [new.txt true 2 conflict false]
    [run.sh false 1 file true]
]
cd $env.FILE_PWD

# A typed command passes its own `--template`, which it leaves out of its options. It has to leave
# out those that jj refuses together with it as well. A new jj can add some.
def commands [cmd: record, words: list<string>]: nothing -> list<record> {
    [{name: ($words | str join " "), flags: $cmd.flags}]
    | append ($cmd.subcommands | transpose word cmd | each {|sub| commands $sub.cmd ($words | append $sub.word) } | flatten)
}
let offered = ^nus nu --no-config-file --commands '
use dist/jj.nu *
scope commands | where name starts-with "jj " | each {|command|
    let options = $command.signatures | values | first | where parameter_type in [switch named]
    {name: $command.name, options: $options.parameter_name}
} | to json'
| from json
let refused = commands (^usage generate json --file dist/jj.usage.kdl | from json | get cmd) [jj] | each {|command|
    let options = $offered | where name == $command.name | get 0?.options? | default [template]
    let template = $command.flags | where {|flag| "template" in $flag.long } | get 0?
    if $template == null or "template" in $options { [] } else {
        $template.conflicts? | default [] | where {|flag| ($flag | str trim --left --char "-") in $options } | each {|flag| $"($command.name) ($flag)" }
    }
} | flatten
assert equal $refused []
rm --recursive $dir
print $"(^jj --version): typed commands and text agree"
