#!/usr/bin/env nus
#USAGE name "mix"
#USAGE bin "mix"
#USAGE about "Combine ordered layers with individual strengths"
#USAGE flag "--id <id>" required=#true help="Name for this combination"
#USAGE clause "loras" {
#USAGE   arg "<lora>" help="Layer identifier"
#USAGE   flag "--strength" default="1.0" help="Weight for this layer" { arg (float)"<strength>" }
#USAGE }
error make {msg: "UI tests may only inspect this script"}
