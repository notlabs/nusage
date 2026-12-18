#!/usr/bin/env nu
use std/assert
let root = ($env.FILE_PWD | path dirname)
assert equal (which nus | first | get path | path expand) ($env.UI_NUS | path expand) "The gallery shebang must use the pinned nus"
print $"Testing with (^$env.UI_NUS --version | str trim)"
let store = (mktemp -d)
try {
    with-env {UI_ROOT: $root, UI_FIXTURES: ($root | path dirname | path join crates nusage fixtures)} {
        ^http-nu eval -I $root --store $store --datastar ($env.FILE_PWD | path join test.nu)
        ^http-nu eval -I $root --store $store --datastar ($env.FILE_PWD | path join reopen.nu)
        ^nu --no-config-file ($env.FILE_PWD | path join browse.nu)
        ^http-nu eval -I $root --datastar ($env.FILE_PWD | path join gallery.nu)
        ^nu --no-config-file ($env.FILE_PWD | path join gallery-http.nu)
    }
} finally {
    rm -r $store
}
