#!/usr/bin/env nus
#USAGE about "Say what each value arrives as"
#USAGE flag "--host <h>" default="localhost"
#USAGE flag "--pack <p>" default="zip" { choices "zip" "tar" }
#USAGE flag "--tag <t>" var=#true default="a"
#USAGE flag ("record<x: float, label: string>")"--point <p>"
#USAGE flag ("list<float>")"--gains <g>"
#USAGE flag ("record<bytes: binary, on: datetime>")"--stamp <s>"
#USAGE flag ("list<datetime>")"--days <d>"
#USAGE flag (any)"--extra <e>"
#USAGE flag ("oneof<int, string>")"--either <e>"
#USAGE flag "-v --verbose" count=#true
#USAGE flag "--fail" help="Fail in the middle of a line"
#USAGE flag "--exit <code>" help="Have the shell exit with this"
#USAGE flag "--text" help="Print it to be read"
#USAGE output ("oneof<record<flags: any>, record<flags: any, types: any, sum: float>>")"json" framing="json" default=#true
#USAGE output "text" select="--text"
#NUSAGE nusage-input ("record<scale: float, terms: list<float>>")"sum" framing="json"
#NUSAGE nusage-error "Unfinished"
let sum = $in
let flags = $usage.flags
if ($flags.exit? | is-not-empty) { exit ($flags.exit | into int) }
if ($flags.fail? | default false) {
    print --stderr --no-newline "working... "
    {_tag: "Err", error: {_tag: "Unfinished", data: null}}
} else if $sum == null {
    {_tag: "Ok", value: {flags: $flags}}
} else {
    {_tag: "Ok", value: {
        flags: $flags
        types: ($flags | items {|name, value| {$name: ($value | describe)} } | into record)
        sum: ($sum.terms | math sum | $in * $sum.scale)
    }}
}
