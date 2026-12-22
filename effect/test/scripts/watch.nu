#!/usr/bin/env nus
#USAGE about "Print a line and run until stopped"
#USAGE flag "--stubborn" help="Ignore the first request to stop"
let ignore = if ($usage.flags.stubborn? | default false) { "trap '' TERM INT HUP; " } else { "" }
^sh -c $"($ignore)echo ready; while :; do sleep 1; done"
