#!/usr/bin/env nus
#USAGE about "Add up the laps read from standard input"
#USAGE flag (duration)"--limit <d>" help="The longest a run may take" { choices "1min" "1hr" }
#USAGE flag ("record<first: duration, each: list<duration>>")"--rests <r>" help="Rests before and between the laps"
#USAGE output "run" framing="json" default=#true {
#USAGE     schema #"{"type":"object","required":["total","mean","rest"],"properties":{"total":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"mean":{"type":"number","x-nu":{"type":"duration","unit":"min"}},"rest":{"type":["integer","null"],"x-nu":{"type":"duration","unit":"sec"}}}}"#
#USAGE }
#NUSAGE nusage-input "laps" framing="json" required=#true {
#NUSAGE     schema #"{"type":"array","items":{"type":"number","minimum":1,"x-nu":{"type":"duration","unit":"sec"}}}"#
#NUSAGE }
#NUSAGE nusage-error ("record<over: duration>")"TooLong"
let laps = $in
let total = $laps | math sum
let over = $total - ($usage.flags.limit? | default 52wk)
if $over > 0sec {
    {_tag: "Err", error: {_tag: "TooLong", data: {over: $over}}}
} else {
    let rests = $usage.flags.rests?
    {_tag: "Ok", value: {
        total: $total
        mean: ($laps | math avg)
        rest: (if $rests != null { $rests.each | append $rests.first | math sum })
    }}
}
