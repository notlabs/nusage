#!/usr/bin/env nus
#MISE description="Compare the warm-path latency of two builds of `nus` and `nu_plugin_nus`"
#USAGE arg "<baseline>" help="Directory with the `nus` and `nu_plugin_nus` to compare against"
#USAGE flag "--candidate <dir>" help="Directory with the build being measured (default: builds and uses target/release)"
#USAGE flag "--rounds <n>" help="Rounds, each running both builds in alternating order" default="15"
#USAGE flag "--calls <n>" help="Timed calls of each plugin case in a round" default="10"
# Every upstream is `echo_upstream`, so the times are what `nus`, its plugin and its bridges add.
# The builds take turns within a round and swap who goes first, so load on the machine falls on
# both. Each build has bridges of its own, in a namespace and state directory of their own.

# What a long-lived shell with the plugin loaded does; run by `nu --plugins`, hence the text.
const PLUGIN_ROUND = r#'
let b = $env.BENCH | from json
let stdio = {|uri: string| nus mcp read-resource --transport stdio --target $b.upstream --args-json '["mcp"]' --uri $uri }
let stdio_raw = {|uri: string| nus mcp read-resource --transport stdio --target $b.upstream --args-json '["mcp"]' --uri $uri --raw }
let cases = {
    "mcp read 1.4 KB": {|| do $stdio echo://small }
    "mcp read 1.4 KB --raw": {|| do $stdio_raw echo://small }
    "mcp read 850 KB": {|| do $stdio echo://large }
    "mcp read 850 KB --raw": {|| do $stdio_raw echo://large }
    "mcp read 1.4 KB, http to bridge": {|| nus mcp read-resource --transport http --target $b.url --headers-json $b.headers --uri echo://small }
    "mcp call": {|| {n: 1} | nus mcp call --transport stdio --target $b.upstream --args-json '["mcp"]' --tool echo }
    "rpc call": {|| {n: 1} | nus rpc call --transport stdio --target $b.upstream --args-json '["rpc"]' --method echo }
    "ws send + recv": {|| nus ws send --url $b.ws ping; nus ws recv --url $b.ws | collect }
    "proto encode": {|| {text: hi, count: 2} | nus proto encode --descriptor $b.descriptor --message echo.Ping }
}
$cases | items {|case, call|
    for _ in 1..3 { do $call | ignore }
    1..$b.calls | each { {case: $case, ns: (timeit { do $call | ignore } | into int)} }
} | flatten | to json --raw
'#

def bridge-env [build: record] {
    {
        NUSAGE_BIN: ($build.dir | path join nus)
        NUSAGE_BRIDGE_DIR: $build.state
        NUSAGE_BRIDGE_NAMESPACE: $build.namespace
        NUSAGE_SUPERVISOR: pitchfork
    }
}

def cli-cases [build: record, shared: record]: nothing -> record {
    let nus = $build.dir | path join nus
    let read = [mcp read-resource --transport stdio --target $shared.upstream --args-json '["mcp"]' --uri]
    {
        "mcp read 1.4 KB": {|| ^$nus ...$read echo://small }
        "mcp read 850 KB": {|| ^$nus ...$read echo://large }
        "mcp read 850 KB --raw": {|| ^$nus ...$read echo://large --raw }
        "mcp read 1.4 KB, http to bridge": {|| ^$nus mcp read-resource --transport http --target $build.url --headers-json $build.headers --uri echo://small }
        "rpc call": {|| '{"n":1}' | ^$nus rpc call --transport stdio --target $shared.upstream --args-json '["rpc"]' --method echo }
        "ws send": {|| ^$nus ws send --url $shared.ws ping }
        "proto encode": {|| '{"text":"hi","count":2}' | ^$nus proto encode --descriptor $shared.descriptor --message echo.Ping }
        "--version": {|| ^$nus --version }
    }
}

def median-ms []: list<int> -> float { $in | math median | $in / 1_000_000 | math round --precision 2 }

let root = $env.MISE_PROJECT_ROOT? | default $env.PWD
let candidate = if $usage.flags.candidate? == null {
    ^cargo build --release --workspace --bins --locked
    $root | path join target release
} else {
    $usage.flags.candidate | path expand
}
^cargo build --release --package nusage-client --example echo_upstream --locked

let work = mktemp --directory --tmpdir nusage-bench.XXXXXX
let upstream = $root | path join target release examples echo_upstream | path expand
let descriptor = $work | path join echo.binpb
^$upstream descriptor | save --raw $descriptor

let ws_url = $work | path join ws-url
let ws_server = job spawn { ^$upstream ws o> $ws_url }
while ($ws_url | path type) != file or (open --raw $ws_url | str trim | is-empty) { sleep 20ms }
let shared = {upstream: $upstream, descriptor: $descriptor, ws: (open --raw $ws_url | str trim)}

let builds = [
    {name: baseline, dir: ($usage.args.baseline | path expand)}
    {name: candidate, dir: $candidate}
] | each {|build|
    $build | insert state ($work | path join $build.name) | insert namespace $"nusage-bench-($build.name)-($nu.pid)"
}

def start-mcp-bridge [upstream: path]: record -> record {
    let build = $in
    with-env (bridge-env $build) {
        ^($build.dir | path join nus) mcp read-resource --transport stdio --target $upstream --args-json '["mcp"]' --uri echo://small | ignore
    }
    let endpoint = open (glob ($build.state | path join endpoints 'mcp-*.json') | first)
    $build
    | insert url $"($endpoint.url)/mcp"
    | insert headers ({Authorization: $"Bearer ($endpoint.token)"} | to json --raw)
}

def measure [builds: table, shared: record, rounds: int, calls: int]: nothing -> table {
    1..$rounds | each {|round|
        let order = if $round mod 2 == 0 { $builds | reverse } else { $builds }
        print --stderr $"round ($round) of ($rounds)"
        let plugin = $order | each {|build|
            let bench = $shared | merge ($build | select url headers) | insert calls $calls
            with-env (bridge-env $build | insert BENCH ($bench | to json --raw)) {
                ^nu --no-config-file --plugins $"[($build.dir | path join nu_plugin_nus | to nuon)]" --commands $PLUGIN_ROUND
            } | from json | insert build $build.name | insert path "warm plugin"
        } | flatten
        let cli = cli-cases ($builds | first) $shared | columns | each {|case|
            $order | each {|build|
                let call = cli-cases $build $shared | get $case
                let took = with-env (bridge-env $build) { timeit { do $call | ignore } }
                {case: $case, ns: ($took | into int), build: $build.name, path: "fresh CLI"}
            }
        } | flatten
        $plugin | append $cli
    } | flatten
}

# Pitchfork starts a bridge in the caller's directory and through mise, which in this project would
# first bring its dependencies up to date.
cd $work
let measured = try {
    let builds = $builds | each { start-mcp-bridge $upstream }
    {samples: (measure $builds $shared ($usage.flags.rounds | into int) ($usage.flags.calls | into int))}
} catch {|err|
    {error: $err.rendered}
}

# The bridges and the server outlive a failed run unless they are stopped here.
for build in $builds {
    with-env (bridge-env $build) {
        for kind in [mcp rpc ws] { ^($build.dir | path join nus) $kind close | ignore }
    }
}
job kill $ws_server
cd $root
rm --recursive $work
if $measured.error? != null { error make --unspanned {msg: $measured.error} }

$measured.samples | group-by path case --to-table | each {|group|
    let of = {|name: string| $group.items | where build == $name | get ns | median-ms }
    let before = do $of baseline
    let after = do $of candidate
    {
        path: $group.path
        case: $group.case
        "baseline ms": $before
        "candidate ms": $after
        change: $"(($after - $before) / $before * 100 | math round)%"
    }
} | to md
