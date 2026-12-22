#!/usr/bin/env nus
#USAGE about "Migrate the schema"
#USAGE arg (int)"<version>"
#USAGE flag "--json" help="Print a record"
#USAGE output "text" default=#true
#USAGE output ("record<version: int, region: any>")"json" framing="json" select="--json"
#NUSAGE nusage-error ("record<at: int>")"Locked"
if $usage.args.version == 0 {
    {_tag: "Err", error: {_tag: "Locked", data: {at: 7}}}
} else {
    {_tag: "Ok", value: {version: $usage.args.version, region: $usage.flags.region?}}
}
