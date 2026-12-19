#!/usr/bin/env nus
#MISE description="Align Mise and both Cargo workspaces with the Usage release in share/nusage.toml"
#MISE sources=["share/nusage.toml", "mise.lock", "Cargo.toml", "Cargo.lock", "crates/clap-usage/Cargo.toml", "crates/clap-usage/jj/Cargo.toml", "crates/clap-usage/jj/Cargo.lock", ".mise/tasks/usage/sync.nu"]
#USAGE flag "--check" help="Report version drift without updating locks"

let version = (open share/nusage.toml).vars.nusage_usage_version
let check = $usage.flags.check

def verify [source: string, actual: string, expected: string] {
    if $actual != $expected {
        error make --unspanned {
            msg: $"($source) uses ($actual), expected ($expected). Run `mise run usage:sync`."
        }
    }
}

if not $check {
    ^mise lock usage http:usage-source
}
let tools = (open --raw mise.lock | from toml).tools
for name in [usage http:usage-source] {
    let locked = $tools | get $name | get version | uniq | str join ", "
    verify $"mise.lock ($name)" $locked $version
}
let cli = ^usage --version | str trim | split row " " | last
verify "Usage CLI" $cli $version
let source = ^mise where http:usage-source | str trim
let library = open ($source | path join lib Cargo.toml)
verify "Usage corpus" $library.package.version $version

def usage-packages [lock: path] {
    (open --raw $lock | from toml).package | where name starts-with "usage-"
}

# The JJ extractor has its own lock. Move dependents before their dependencies
# so Cargo can also go back to an earlier release within the supported major.
for manifest in [Cargo.toml crates/clap-usage/jj/Cargo.toml] {
    let lock = $manifest | path parse | update extension lock | path join
    if not $check {
        let packages = usage-packages $lock
        for name in [usage-lib usage-rs usage-derive usage-argv usage-validation] {
            if ($packages | any {|pkg| $pkg.name == $name and $pkg.version != $version }) {
                ^cargo update --manifest-path $manifest --package $name --precise $version
            }
        }
    }
    for package in (usage-packages $lock) {
        verify $"($lock) ($package.name)" $package.version $version
    }
}
