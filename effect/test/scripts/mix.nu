#!/usr/bin/env nus
#USAGE about "Mix tracks read from standard input"
#USAGE flag "--title <title>"
#USAGE clause "in-puts" {
#USAGE     arg "<track>"
#USAGE     flag (float)"--gain <gain>" default="1.0"
#USAGE     flag (duration)"--from <from>"
#USAGE }
#USAGE output ("record<title: any, rows: list<any>, notes: list<any>>")"json" framing="json" default=#true
#NUSAGE nusage-input ("list<record<note: string>>")"notes" framing="jsonl" required=#true
let notes = $in
{title: $usage.flags.title?, rows: $usage.clauses.in_puts, notes: $notes}
