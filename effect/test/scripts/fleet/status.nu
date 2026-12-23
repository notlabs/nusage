#!/usr/bin/env nus
#USAGE about "List the services"
#USAGE output ("table<name: string, up: duration>")"services" framing="jsonl" default=#true
[{name: "api", up: 90sec} {name: "db", up: 2hr}]
