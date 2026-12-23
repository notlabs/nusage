#!/usr/bin/env nus
#USAGE about "Lay out a package in `dist`: its files in `upload`, with Packslip's `release.toml`, and the archives that are signed in `archives`"
#USAGE arg "<module>" help="The Nushell module, named by the command it types: `jj.nu` for `jj`"
#USAGE arg "[script]" help="The program, when it is a script of the package's own. Otherwise it comes from `--upstream`"
#USAGE flag "--version <version>" required=#true help="The version of the program"
#USAGE flag "--upstream <repo>" help="The GitHub repository that releases the program, such as `jj-vcs/jj`, as `v<version>`"
#USAGE flag "--archives <regex>" default="." help="Which files of the upstream release are the program's archives"
#USAGE flag "--dist <dir>" default="dist"
let command = $usage.args.module | path parse | get stem
let version = $usage.flags.version
let dist = $usage.flags.dist
rm --recursive --force ($dist | path join archives) ($dist | path join upload)
mkdir ($dist | path join archives) ($dist | path join upload)
let module = {kind: nu-module, name: $command}

let release: record = if $usage.flags.upstream != null {

    # The archives stay where upstream has them. They are only fetched to be signed for, and to find the program in each.
    let endpoint = $"repos/($usage.flags.upstream)/releases/tags/v($version)"
    let archives = ^gh api $endpoint
    | from json
    | get assets
    | where name =~ $usage.flags.archives
    | each {|asset|
        let file = $dist | path join archives $asset.name
        http get --raw $asset.browser_download_url | save $file
        let digest = $"sha256:(open --raw $file | hash sha256)"
        if $digest != $asset.digest {
            error make --unspanned {msg: $"($asset.name) is ($digest), and GitHub has ($asset.digest)"}
        }
        {path: $"archives/($asset.name)", url: $asset.browser_download_url}
    }
    if ($archives | is-empty) {
        error make --unspanned {msg: $"($endpoint) has no file that matches `($usage.flags.archives)`"}
    }
    cp $usage.args.module ($dist | path join upload $"($command).nu")
    {
        artifact: $archives
        resource: [
            ($module | insert asset $"upload/($command).nu")
        ]
    }
} else if $usage.args.script != null {
    let files = $dist | path join files
    rm --recursive --force $files
    mkdir $files
    cp $usage.args.script ($files | path join $command)
    cp $usage.args.module ($files | path join $"($command).nu")
    ^chmod +x ($files | path join $command)
    let archive = $"($command)-($version).tar.gz"
    ^tar -czf ($dist | path join upload $archive) -C $files $command $"($command).nu"
    {
        artifact: [
            {
                path: $"upload/($archive)"
                portable: true
            }
        ]
        resource: [
            ($module | insert archive $"($command).nu")
        ]
    }
} else {
    error make --unspanned {
        msg: "a package needs a script of its own or an `--upstream` that has the program"
    }
}
{
    version: $version
    bin: [$command]
}
| merge $release
| to toml
| save ($dist | path join upload release.toml)
print $"($command) ($version): (ls ($dist | path join upload) | get name | path basename | str join ', ')"
