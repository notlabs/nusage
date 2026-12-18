#!/usr/bin/env nus
#USAGE name "gallery"
#USAGE bin "gallery"
#USAGE about "Browse Usage examples without running their commands"
#USAGE unknown_flags "error"
#USAGE arg "[fixture]" help="Suite or suite/case" { choices run="./paths.nu" }
#USAGE flag "--search <terms>" help="Find a fixture by name, command or flag"
#USAGE flag "--view <view>" default="preview" help="What to inspect" { choices "preview" "spec" "case" }
#USAGE flag "--draft <query>" help="Replace the case inputs with a shared draft query"

use ../../../gallery/browse.nu
let result = (browse $usage)
if (is-terminal) { browse display $usage.flags.view $result } else { $result | to nuon }
