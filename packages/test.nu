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
    {name: greet, version: "1.0.0", tag: greet-v1.0.0}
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
    artifact: [
        {path: archives/tool.zip, url: "https://example.com/tool.zip"}
    ]
} | to toml | save release.toml
let assets = ls | each {|file| {name: $file.name, digest: $"sha256:(open --raw $file.name | hash sha256)"} }
let signed = $assets | append {name: packslip.tool.sigstore.json, digest: "sha256:0"}
cd $root
let next = {|n|
    [
        {
            name: tool
            version: $"2.1.0-($n)"
            tag: $"tool-v2.1.0-($n)"
        }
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
cd $here
rm --recursive $root
print "a package is packed, found by nus and released once"
