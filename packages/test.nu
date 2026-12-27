#!/usr/bin/env nus
#USAGE about "Hold a package to what nus and a release make of it"
use std/assert
let here = $env.FILE_PWD
let root = mktemp --directory
let package = $root | path join greet
mkdir $package
cd $package
"#!/usr/bin/env nus\n#USAGE arg '<name>'\n{hello: $usage.args.name} | to json --raw\n" | save main.nu
"export def main [name: string]: nothing -> record<hello: string> { {hello: $name} }\n" | save greet.nu

# Packslip's manifest is what Mise keeps in an install, and what nus reads there.
^nus ($here | path join pack.nu) greet.nu main.nu --version 1.0.0 | ignore
cd dist
^packslip keygen --out key o+e>| ignore
^packslip create --manifest upload/release.toml --project example.com/greet --url-base https://example.com --key key --no-log --out . o+e>| ignore
let statement = ^packslip show packslip.sigstore.json | from json
assert equal $statement.predicate.resources [
    {kind: nu-module, name: greet, archive: greet.nu}
]

let install = $root | path join install
mkdir $install ($install | path join .mise-bins)
^tar -xzf upload/greet-1.0.0.tar.gz -C $install
$statement | to json | save ($install | path join .mise-packslip.json)
^ln -s ($install | path join greet) ($install | path join .mise-bins greet)
$env.PATH = $env.PATH | prepend ($install | path join .mise-bins)
"#!/usr/bin/env nus\n[(greet ana).hello (^greet bo)] | to json --raw\n" | save ($root | path join calls.nu)
assert equal (^nus ($root | path join calls.nu) | from json) [ana '{"hello":"bo"}']

# A script's version is its own, and a release of it is not repeated.
cd $root
let unreleased = {|releases|
    [$releases] | to json | ^nus ($here | path join unreleased.nu) | from json
}
assert equal (do $unreleased []) [
    {name: greet, version: "1.0.0"}
]
assert equal (do $unreleased [
    {
        tag_name: greet-v1.0.0
        assets: []
    }
]) []

# A package of an upstream program counts its releases for each version, and has one when a file differs.
mkdir tool/dist/upload
rm --recursive greet
cd tool/dist/upload
"export def tool [] { 1 }\n" | save tool.nu
{
    version: "2.1.0"
    bin: [tool]
    artifact: [
        {path: archives/tool.zip, url: "https://example.com/tool.zip"}
    ]
} | to toml | save release.toml
let assets = ls | each {|file| {name: $file.name, digest: $"sha256:(open --raw $file.name | hash sha256)"} }
let signed = $assets | append {name: packslip.tool.sigstore.json, digest: "sha256:0"}
cd $root
let next = {|n|
    [
        {name: tool, version: $"2.1.0-($n)"}
    ]
}
assert equal (do $unreleased []) (do $next 1)
assert equal (do $unreleased [
    {tag_name: tool-v2.0.0-7, assets: $signed}
]) (do $next 1)
assert equal (do $unreleased [
    {tag_name: tool-v2.1.0-9, assets: $signed}
]) []
let older = [
    {
        tag_name: tool-v2.1.0-10
        assets: []
    }
    {tag_name: tool-v2.1.0-9, assets: $signed}
]
assert equal (do $unreleased $older) (do $next 11)

# A module without a program types the one that PATH has.
rm --recursive tool
mkdir there/bin installs/packslip-there/3.0.0 there/dist
cd there
"#!/bin/sh\necho \"hello $1\"\n" | save bin/there
^chmod +x bin/there
"export def main [name: string]: nothing -> record<said: string> { {said: (^there $name)} }\n" | save there.nu
let pack = {
    ^nus ($here | path join pack.nu) there.nu --version 3.0.0 --requires 2.5 | ignore
    open --raw dist/upload/there-3.0.0.tar.gz | hash sha256
}
let digest = do $pack
cd dist
^packslip keygen --out key o+e>| ignore
^packslip create --manifest upload/release.toml --project example.com/there --url-base https://example.com --key key --no-log --out . o+e>| ignore
let statement = ^packslip show packslip.sigstore.json | from json
assert equal ($statement.predicate.artifacts | first | select bin? requires.bin) {
    bin: null
    requires.bin: [{name: there, min: "2.5"}]
}
# Mise unpacks it into the directory that it then puts on PATH.
let install = $root | path join installs packslip-there 3.0.0
^tar -xzf upload/there-3.0.0.tar.gz -C $install
$statement | to json | save ($install | path join .mise-packslip.json)
"#!/usr/bin/env nus\n[(there ana).said (^there bo)] | to json --raw\n" | save ($root | path join there.nu)
with-env {PATH: ($env.PATH | prepend [$install ($root | path join there bin)])} {
    assert equal (^nus ($root | path join there.nu) | from json) ["hello ana" "hello bo"]
}

# Its releases are counted like those of an upstream program, and packing the same module again makes no new one.
cd ..
sleep 1100ms
"export def main [name: string]: nothing -> record<said: string> { {said: (^there $name)} }\n" | save --force there.nu
assert equal (do $pack) $digest
cd $root
let assets = ls there/dist/upload | each {|file| {name: ($file.name | path basename), digest: $"sha256:(open --raw $file.name | hash sha256)"} }
assert equal (do $unreleased []) [
    {name: there, version: "3.0.0-1"}
]
assert equal (do $unreleased [
    {tag_name: there-v3.0.0-1, assets: $assets}
]) []
cd $here
rm --recursive $root
print "a package is packed, found by nus and released once"
