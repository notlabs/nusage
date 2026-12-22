alias "attr usage" = echo

# Calls the script beside it, by its path and through nus and nu
@usage 'arg "<who>"'
@usage 'output ("record<path: record<greeting: string, times: int, at: datetime>, nus: string, nu: int, at: string>")"nuon" default=#true'
export def main [
    who: string,
]: nothing -> record<path: record<greeting: string, times: int, at: datetime>, nus: string, nu: int, at: string> {
    def "./callee.nu" [
        name: string,
        --loud (-l),
        --times: int = 1,
        --chatty,          # Say what it is doing, as a script does
    ]: nothing -> record<greeting: string, times: int, at: datetime> {
        let usage = {
            cmd: []
            args: {name: $name}
            flags: {loud: $loud, times: $times, chatty: $chatty}
        }
        let __nusage_raw = ($in | run "../callee.nu")
        (do { let __nusage_val = (if ($__nusage_raw | describe) == "string" { $__nusage_raw | from nuon } else { $__nusage_raw }); (do { let __nusage_typed: record<greeting: string, times: int, at: datetime> = $__nusage_val; $__nusage_typed }) })
    }
    def "nu callee.nu" [
        name: string,
        --loud (-l),
        --times: int = 1,
        --chatty,          # Say what it is doing, as a script does
    ]: nothing -> record<greeting: string, times: int, at: datetime> {
        let usage = {
            cmd: []
            args: {name: $name}
            flags: {loud: $loud, times: $times, chatty: $chatty}
        }
        let __nusage_raw = ($in | run "../callee.nu")
        (do { let __nusage_val = (if ($__nusage_raw | describe) == "string" { $__nusage_raw | from nuon } else { $__nusage_raw }); (do { let __nusage_typed: record<greeting: string, times: int, at: datetime> = $__nusage_val; $__nusage_typed }) })
    }
    def "nus callee.nu" [
        name: string,
        --loud (-l),
        --times: int = 1,
        --chatty,          # Say what it is doing, as a script does
    ]: nothing -> record<greeting: string, times: int, at: datetime> {
        let usage = {
            cmd: []
            args: {name: $name}
            flags: {loud: $loud, times: $times, chatty: $chatty}
        }
        let __nusage_raw = ($in | run "../callee.nu")
        (do { let __nusage_val = (if ($__nusage_raw | describe) == "string" { $__nusage_raw | from nuon } else { $__nusage_raw }); (do { let __nusage_typed: record<greeting: string, times: int, at: datetime> = $__nusage_val; $__nusage_typed }) })
    }
    let usage = {
        cmd: []
        args: {who: $who}
        flags: {}
    }
    let __nusage_raw = ($in | run "../script.nu")
    (do { let __nusage_val = (if ($__nusage_raw | describe) == "string" { $__nusage_raw | from nuon } else { $__nusage_raw }); (do { let __nusage_typed: record<path: record<greeting: string, times: int, at: datetime>, nus: string, nu: int, at: string> = $__nusage_val; $__nusage_typed }) })
}
