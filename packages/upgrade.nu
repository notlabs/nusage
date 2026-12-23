#!/usr/bin/env nus
#USAGE about "Move each package to the newest release of the program it is for, in its `mise.toml`"
# What a package's own `[tools]` pin is the program it is for.
for package in (ls */mise.toml | get name) {
    let tools = open $package | get --optional tools | default {} | columns
    if ($tools | is-not-empty) {
        ^mise -C ($package | path dirname) use --pin ...($tools | each {|tool| $"($tool)@latest" })
    }
}
