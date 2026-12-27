#!/usr/bin/env nus
#USAGE about "List the packed packages that differ from their last release, with the version to release each as"
#USAGE output ("table<name: string, version: string>")"json" default=#true
#NUSAGE nusage-input "json" framing="json" required=#true
# A module changes more often than the program it types, so a package of an upstream program is
# `<version>-<n>`: its version, and how many releases the package has had for it. That goes for
# one that leaves the program to its users too, and so has none. A script that comes with its
# module has one version for both, and is released once for each.
let releases = $in | flatten

let found = ls */dist/upload/release.toml | get name | each {|manifest|
    let upload = $manifest | path dirname
    let name = $manifest | path split | first
    let package = open $manifest
    let tag = $"($name)-v($package.version)"
    if "bin" in $package and ($package.artifact | all {|archive| "url" not-in $archive }) {
        if $tag in $releases.tag_name { null } else { {name: $name, version: $package.version} }
    } else {
        let last = $releases
        | where tag_name starts-with $"($tag)-"
        | insert n {|release| $release.tag_name | str substring ($tag | str length).. | str trim --left --char "-" | into int }
        | sort-by n
        | last
        let files = ls $upload
        | each {|file| {name: ($file.name | path basename), digest: $"sha256:(open --raw $file.name | hash sha256)"} }
        | sort-by name
        let released = $last.assets? | default [] | select name digest | where name !~ '\.sigstore\.json$' | sort-by name
        let n = ($last.n? | default 0) + 1
        if $files == $released { null } else { {name: $name, version: $"($package.version)-($n)"} }
    }
}
$found | compact | to json --raw
