alias "attr usage" = echo

# Greet someone
#
# A contract fixture.
# Its value is the record it was handed.
@usage 'arg "<name>" help="Who to greet,\nby name"'
@usage 'flag "-l --loud" help="Shout the greeting"'
@usage 'flag "--times" help="How many times to greet" default="1" { arg (int)"<n>" }'
@usage 'output ("record<cmd: list<string>, args: record<name: string>, flags: record<loud: bool, times: int>>")"nuon" default=#true'
export def main [
    name: string,      # Who to greet, by name
    --loud (-l),       # Shout the greeting
    --times: int = 1,  # How many times to greet
]: nothing -> record<cmd: list<string>, args: record<name: string>, flags: record<loud: bool, times: int>> {
    let usage = {
        cmd: []
        args: {name: $name}
        flags: {loud: $loud, times: $times}
    }
    let __nusage_raw = ($in | run "../script.nu")
    (do { let __nusage_val = (if ($__nusage_raw | describe) == "string" { $__nusage_raw | from nuon } else { $__nusage_raw }); (do { let __nusage_typed: record<cmd: list<string>, args: record<name: string>, flags: record<loud: bool, times: int>> = $__nusage_val; $__nusage_typed }) })
}
