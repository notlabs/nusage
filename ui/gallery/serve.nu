let ui = ($env.FILE_PWD | path expand | path dirname)
let root = ($ui | path dirname)
$env.UI_ROOT = $ui
$env.UI_FIXTURES = ($root | path join crates nusage fixtures)
let port = ($env.GALLERY_PORT? | default 7332 | into int)
let address = $"127.0.0.1:($port)"
$env.UI_NUS_VERSION = (^$env.UI_NUS --version | str trim)
print --stderr $"Usage Gallery  http://($address)/  ($env.UI_NUS_VERSION)"
exec http-nu --datastar -I $ui $address ($ui | path join gallery app.nu)
