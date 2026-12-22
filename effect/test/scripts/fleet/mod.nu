#!/usr/bin/env nus
#USAGE about "Run the fleet"
#USAGE flag "--region <region>" help="Where to act" global=#true
#USAGE subcommand_required #true
#USAGE cmd "restart" help="Restart one service" { arg "<service>" }

export def restart [usage] { $"restarted ($usage.args.service)" }
