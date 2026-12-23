#!/usr/bin/env nus
#NUSAGE nusage-require "env:DEPLOY_KEY" secret=#true help="the deploy key"
#USAGE arg "<region>"
print $"($usage.args.region) with a key of ($env.DEPLOY_KEY | str length) characters"
