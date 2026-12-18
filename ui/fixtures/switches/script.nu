#!/usr/bin/env nus
#USAGE name "switches"
#USAGE bin "switches"
#USAGE about "Compare omitted values, explicit choices and switches"
#USAGE unknown_flags "error"
#USAGE arg "<name>" help="Display name"
#USAGE flag "--force" help="Presence switch"
#USAGE flag "--paint" default=#true negate="--no-paint" help="Disable with --no-paint"
#USAGE flag "--trace" bool_value=#true default=#true help="Accepts an explicit false"
#USAGE flag "-v --verbose" count=#true help="Increase verbosity"
#USAGE flag "--tag <tag>" var=#true help="Repeatable tag"
#USAGE flag "--label <label>" help="An empty label is still explicit"
error make {msg: "UI tests may only inspect this script"}
