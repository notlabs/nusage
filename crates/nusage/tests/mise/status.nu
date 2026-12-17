#!/usr/bin/env nus
#USAGE arg "<subject>"

{
    task: $mise.task.name
    project: $mise.project.root
    config: $mise.config_root
    workspace: $mise.monorepo.root
    profiles: $mise.mise_env
    channel: $mise.vars.channel
    runtime: $mise.tools.nu.version
    usage_cli: $mise.tools.usage?.version?
    subject: $usage.args.subject
} | save -f status.json
