#!/usr/bin/env nus
#USAGE about "Start a process that prints its id, and run until stopped"
#USAGE flag "--stubborn" help="Ignore the first request to stop"
let ignore = if ($usage.flags.stubborn? | default false) {
    "for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP']) process.on(signal, () => {}); "
} else { "" }
^node -e ($ignore + "console.log(process.pid); setInterval(() => {}, 1000)")
