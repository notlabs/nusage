#!/usr/bin/env nus
#USAGE about "Hold jj's typed commands to what the jj on PATH does"
use std/assert
$env.NUS_MODULES = {
    jj: ($env.FILE_PWD | path join dist jj.nu)
} | to nuon
let dir = mktemp --directory
# Nothing of the user's: neither their configuration nor their identity.
$env.JJ_CONFIG = $dir | path join config.toml
"user = {name = 'Test', email = 'test@example.com'}\n" | save $env.JJ_CONFIG
let repo = $dir | path join repo
^jj --quiet git init $repo
^jj --quiet --repository $repo describe --message "the change"
"#!/usr/bin/env nus
let change = jj log --revision '@' | first
{
    description: $change.description
    text: (^jj log --no-graph --revision '@' --template description)
    bookmarks: (jj bookmark list | length)
    workspace: (jj workspace list | get 0.name)
}
| to json
"
| save ($dir | path join calls.nu)
cd $repo
let called = ^nus ($dir | path join calls.nu) | from json
assert equal $called {description: "the change\n", text: "the change", bookmarks: 0, workspace: default}
cd $env.FILE_PWD
rm --recursive $dir
print $"(^jj --version): typed commands and text agree"
