#!/usr/bin/env nus
#USAGE arg "<project>" help="A project whose mise config names github:notlabs/nusage"
#MISE description="Install this checkout's build into mise as the nusage version a project names"
#MISE depends=["//:build"]
# For `github:notlabs/nusage` in the project's config, `mise link` installs this checkout's
# built `nus` and its plugin under the version the project asks for. The project's files stay as they will be
# once the release exists; only this machine's mise holds the link, and `mise install` treats it
# as installed. A link goes when its version is uninstalled (`mise uninstall <tool>@<version>`).

let root = $env.MISE_PROJECT_ROOT? | default $env.PWD
let project = $usage.args.project | path expand

let wanted = do {
    cd $project
    mise ls --current --json | from json
} | transpose tool installs | each {|row|
    {tool: $row.tool, version: ($row.installs | get requested_version | compact | first)}
} | where {|row| $row.tool == "github:notlabs/nusage" }
if ($wanted | is-empty) {
    error make --unspanned {msg: $"($project) names no github:notlabs/nusage tool in its mise config"}
}

let linked = $wanted | each {|row|
    let dir = $root | path join target install
    mise link --force $"($row.tool)@($row.version)" $dir
    $"($row.tool)@($row.version)"
}
cd $project
mise install
$linked | str join "\n"
