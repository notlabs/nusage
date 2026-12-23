# nusage's activation for Nushell, as `nus activate nu` prints it, in place of `mise activate
# nu`. Save it beside Nushell's configuration, and use it from `config.nu`:
#
#     nus activate nu | save --force ($nu.default-config-dir | path join nus.nu)
#     use ($nu.default-config-dir | path join nus.nu)    # in config.nu
#
# The file is the same for every nusage and every machine, so it is saved once, or linked: a
# checkout of nusage's repository links it into place with `mise dot apply`, as `mise
# bootstrap` does. Its own commands stay in the module.
#
# The environment mise resolves for the working directory and `MISE_ENV` is an overlay,
# `mise-<n>`, and the typed commands of its packages, and of `NUS_MODULES`, another,
# `nus-<n>`. Before each prompt a hook checks whether `PWD`, `MISE_ENV`, or relevant mise
# config/lockfiles changed and, when they did, asks mise for the environment and hides the
# overlays of the last one and uses those of this one, so the line after a `cd` has the
# directory's tools and commands, and leaving takes them away with all they set. Above them
# is `prompt`, where what is set at the prompt lands, so it stays from one directory to the
# next, with `mise shell`. Only an interactive shell is activated: a script, or `nu --mcp`,
# keeps the environment it started with.

# Make this shell's own environment the one from before mise, and keep its PATH as the one
# mise resolves from. A shell can start with mise's environment for its directory already
# set, as mise's `nu` wrapper, `mise exec`, an editor or an activated parent shell starts
# it: what mise sets there, from an empty PATH so that its PATH is only what mise adds, is
# taken out, so that what is below the overlays is the same wherever the shell started.
def --env nus-revert []: nothing -> nothing {
    # The program, not this module's `mise`.
    let mise = which --all mise | where type == external | get path.0?
    if $mise != null {
        let here = try {
            do {
                hide-env --ignore-errors __MISE_DIFF __MISE_SESSION
                $env.PATH = []
                ^$mise env --json
            }
            | from json
        } catch {
            {}
        }
        let added = $here.PATH? | default "" | split row (char esep) | where $it != ""
        # PATH is a list once Nushell's configuration has converted it, a string before.
        $env.PATH = $env.PATH
        | if ($in | describe) == "string" { split row (char esep) } else { $in }
        | where $it not-in $added
        let set = $here
        | items {|name, value| if $name != "PATH" and ($env | get -o $name) == $value { $name } }
        | compact
        nus-unset ...$set
    }
    nus-unset __MISE_DIFF __MISE_SESSION
    $env.__NUS_PATH = $env.PATH
}

# Take variables out of this shell's own environment, below the overlays, by setting them to
# null: Nushell passes no null to the programs it runs, and reads it as no value. Hiding them
# would not last, as Nushell brings back what is hidden below an overlay when the overlay is
# hidden, and the overlays change with every environment.
def --env nus-unset [...names: string]: nothing -> nothing {
    load-env ($names | reduce --fold {} {|name, vars| $vars | insert $name null })
}

# The overlay above an environment's, where what is set at the prompt lands, so that it stays
# from one environment to the next. It is made at the first prompt and used again at every
# change, keeping what is in it, and it has `mise shell`, which mise's own activation has,
# above the commands of any package of mise's: mise prints the variables for the shell to
# set, and takes a `__MISE_DIFF` as the sign of an activated shell, which is asked of mise's
# hook for that call alone. A variable it takes away is set to null, as `nus-unset` does.
const PROMPT = r##'# What is set at this shell's prompt, and `mise shell`, as `nus-overlays` writes it.
export def --env --wrapped "mise shell" [...args: string] {
    let diff = with-env {MISE_SHELL: nu} { ^mise hook-env -s nu }
    | lines
    | where $it starts-with "set,__MISE_DIFF,"
    | each { str substring ("set,__MISE_DIFF," | str length).. }
    | get -o 0
    | default ""
    let stdout = with-env {MISE_SHELL: nu, __MISE_DIFF: $diff} { ^mise shell ...$args }
    let rows = $stdout
    | lines
    | where $it != ""
    | each {|line| $line | split row --number 3 "," }
    load-env ($rows | reduce --fold {} {|row, vars|
        $vars | insert $row.1 (if $row.0 == "set" { $row.2? | default "" } else { null })
    })
}

export def --env --wrapped "mise sh" [...args: string] {
    mise shell ...$args
}
'##

# Stat a single path (file or directory) into a lightweight metadata entry when it exists,
# following symlinks via `path expand` so edits to symlink targets invalidate the fingerprint.
def nus-stat-entry [p: path]: nothing -> any {
    if not ($p | path exists) {
        return null
    }
    let meta = try { ls --all --directory $p | get -o 0 } catch { null }
    if $meta == null {
        return null
    }
    let real = try { $p | path expand } catch { $p }
    if $real != $p {
        let real_meta = try { ls --all --directory $real | get -o 0 } catch { null }
        if $real_meta != null {
            return [$p ($meta.modified | into int) $meta.size $real ($real_meta.modified | into int) $real_meta.size]
        }
        return [$p ($meta.modified | into int) $meta.size $real null null]
    }
    [$p ($meta.modified | into int) $meta.size]
}

# Stat a conf.d directory and its entries (following symlinks) when it exists.
def nus-stat-dir-entries [dir: path]: nothing -> list<any> {
    if not ($dir | path exists) {
        return []
    }
    let self = nus-stat-entry $dir
    let real_dir = try { $dir | path expand } catch { $dir }
    let children = try { ls --all $real_dir } catch { [] }
    | each {|child|
        if $child.type == "symlink" {
            nus-stat-entry $child.name
        } else {
            [$child.name ($child.modified | into int) $child.size]
        }
    }
    | compact
    if $self != null {
        [$self] | append $children
    } else {
        $children
    }
}

# Extract Mise dotenv references (`[env] _.file` / `[settings] env_file`) from a TOML config file.
# Returns `{unknown: true}` whenever dotenv paths are dynamic (Tera) or cannot be resolved statically,
# signaling the fast-path to refresh conservatively.
def nus-config-dotenv [toml_path: path]: nothing -> record {
    let real = try { $toml_path | path expand } catch { $toml_path }
    let raw = try { open --raw $real } catch { return {unknown: true, entries: []} }
    if (not ($raw | str contains "_.file")) and (not ($raw | str contains "env_file")) {
        return {unknown: false, entries: []}
    }
    let doc = try { $raw | from toml } catch { return {unknown: true, entries: []} }
    let base = $real | path dirname
    mut candidates = []
    let env_file_setting = $doc.settings?.env_file?
    if $env_file_setting != null {
        $candidates = ($candidates | append $env_file_setting)
    }
    let env_sec = $doc.env?
    let dot_file = if ($env_sec != null) and (($env_sec | describe) | str starts-with "record") {
        let nested = $env_sec | get -o _
        let from_nested = if ($nested != null) and (($nested | describe) | str starts-with "record") {
            $nested | get -o file
        } else {
            null
        }
        if $from_nested != null { $from_nested } else { $env_sec | get -o "_.file" }
    } else {
        null
    }
    if $dot_file != null {
        let items = if (($dot_file | describe) | str starts-with "list") { $dot_file } else { [$dot_file] }
        for item in $items {
            if ($item | describe) == "string" {
                $candidates = ($candidates | append $item)
            } else if (($item | describe) | str starts-with "record") and (($item.path? | describe) == "string") {
                $candidates = ($candidates | append $item.path)
            } else {
                return {unknown: true, entries: []}
            }
        }
    }
    if ($candidates | is-empty) {
        return {unknown: true, entries: []}
    }
    mut entries = []
    for c in $candidates {
        if (($c | describe) != "string") or ($c | str contains "{{") or ($c | str contains "{%") {
            return {unknown: true, entries: []}
        }
        let resolved = if ($c | str starts-with "/") or ($c | str starts-with "~") {
            $c
        } else {
            $base | path join $c
        }
        let st = nus-stat-entry $resolved
        $entries = ($entries | append (if $st != null { $st } else { [$resolved null] }))
    }
    {unknown: false, entries: $entries}
}

# Fingerprint everything that can change `^mise env --json` output for this prompt: `PWD`,
# `MISE_*` selector variables (excluding internal `__MISE_*`), and resolved mtimes/sizes of
# mise config, lockfiles, and dotenv files along the ancestor chain plus global config.
# Returns `null` when a config references dynamic/unknown dotenv files so the caller refreshes.
def nus-mise-fingerprint []: nothing -> any {
    let pwd = $env.PWD
    let mise_vars = $env
    | transpose key val
    | where {|row| ($row.key starts-with "MISE_") and (not ($row.key starts-with "__MISE_")) }
    | sort-by key
    | each {|row| [$row.key (try { $row.val | to nuon } catch { $row.val | describe })] }
    let mise_envs = ($env.MISE_ENV? | default "" | split row "," | each { str trim } | where $it != "")

    let base_names = [
        "mise.toml"
        "mise.local.toml"
        ".mise.toml"
        ".mise.local.toml"
        "mise.lock"
        ".tool-versions"
        ".env"
        ".env.local"
        "mise/config.toml"
        "mise/config.local.toml"
        ".mise/config.toml"
        ".mise/config.local.toml"
        ".config/mise.toml"
        ".config/mise.local.toml"
        ".config/mise/config.toml"
        ".config/mise/config.local.toml"
        ".config/mise/mise.toml"
        ".config/mise/mise.local.toml"
    ]
    let env_names = $mise_envs | each {|e|
        [
            $"mise.($e).toml"
            $"mise.($e).local.toml"
            $".mise.($e).toml"
            $".mise.($e).local.toml"
            $".env.($e)"
            $".env.($e).local"
            $".config/mise.($e).toml"
            $".config/mise/config.($e).toml"
            $".mise/config.($e).toml"
            $"mise/config.($e).toml"
        ]
    } | flatten
    let rel_names = $base_names | append $env_names

    mut dirs = []
    mut cur = $pwd
    loop {
        $dirs = ($dirs | append $cur)
        let parent = $cur | path dirname
        if $parent == $cur {
            break
        }
        $cur = $parent
    }

    let ancestor_files = $dirs | each {|d|
        let direct = $rel_names | each {|rel| nus-stat-entry ($d | path join $rel) } | compact
        let conf_d = ["mise/conf.d" ".mise/conf.d" ".config/mise/conf.d"]
        | each {|sub| nus-stat-dir-entries ($d | path join $sub) }
        | flatten
        $direct | append $conf_d
    } | flatten

    let global_dir = $env.MISE_CONFIG_DIR? | default ($nu.home-dir | path join .config mise)
    let global_rels = ["config.toml" "config.local.toml" "mise.toml" "mise.local.toml"]
    | append ($mise_envs | each {|e| [$"config.($e).toml" $"mise.($e).toml"] } | flatten)
    let global_files = ($global_rels | each {|rel| nus-stat-entry ($global_dir | path join $rel) } | compact)
    | append (nus-stat-dir-entries ($global_dir | path join conf.d))

    let extra_files = [$env.MISE_GLOBAL_CONFIG_FILE? $env.MISE_CONFIG_FILE?]
    | where {|p| ($p != null) and ($p != "") }
    | each {|p| nus-stat-entry $p }
    | compact

    let env_file_entries = ($env.MISE_ENV_FILE? | default "" | split row "," | each { str trim } | where $it != "")
    | each {|p|
        let resolved = if ($p | str starts-with "/") or ($p | str starts-with "~") { $p } else { $pwd | path join $p }
        let st = nus-stat-entry $resolved
        if $st != null { $st } else { [$resolved null] }
    }

    let base_files = $ancestor_files | append $global_files | append $extra_files
    mut dotenv_entries = []
    for entry in $base_files {
        let p = $entry.0? | default ""
        if ($p | str ends-with ".toml") {
            let dot = nus-config-dotenv $p
            if $dot.unknown {
                return null
            }
            $dotenv_entries = ($dotenv_entries | append $dot.entries)
        }
    }

    let files = $base_files | append $env_file_entries | append $dotenv_entries
    {pwd: $pwd, mise_vars: $mise_vars, files: $files} | to nuon | hash sha256
}

# Reconcile user prompt-level PATH edits against the base PATH and the entries mise last added.
def nus-path-state [dir: path]: nothing -> record {
    let cur_path = $env.PATH
    | if ($in | describe) == "string" { split row (char esep) } else { $in }
    let last_path = try { open ($dir | path join last-path.nuon) } catch { null }
    let mise_added = try { open ($dir | path join mise-added.nuon) } catch { [] }
    let saved_base = try { open ($dir | path join base-path.nuon) } catch { $env.__NUS_PATH }
    let saved_prepend = try { open ($dir | path join user-prepend.nuon) } catch { [] }
    let path_dirty = ($last_path != null) and ($cur_path != $last_path)

    if not $path_dirty {
        return {
            cur_path: $cur_path
            user_base: $saved_base
            user_prepend: $saved_prepend
            path_dirty: false
        }
    }

    let user_base = $cur_path | where $it not-in $mise_added
    let anchor = if ($mise_added | is-not-empty) {
        $cur_path | enumerate | where {|row| $row.item in $mise_added } | get index.0?
    } else {
        $cur_path | enumerate | where {|row| $row.item in $env.__NUS_PATH } | get index.0?
    }
    let user_prepend = if $anchor != null and $anchor > 0 {
        $cur_path | first $anchor | where $it not-in $mise_added
    } else {
        []
    }
    $user_base | to nuon | save --force ($dir | path join base-path.nuon)
    $user_prepend | to nuon | save --force ($dir | path join user-prepend.nuon)
    "1" | save --force ($dir | path join prompt-owns-path)
    {
        cur_path: $cur_path
        user_base: $user_base
        user_prepend: $user_prepend
        path_dirty: true
    }
}

# Write what changes this shell's overlays into `dir`, and whether the environment changed:
# the module of the environment mise resolves from the PATH from before mise (plus any user
# prompt-level PATH edits), the module `nus modules` writes for the packages it names, each
# named by what it holds, and `switch.nu`, which hides the overlays in use and uses these.
def nus-overlays [dir: path]: nothing -> bool {
    mkdir $dir
    let pstate = nus-path-state $dir
    let prompt = $dir | path join prompt.nu
    let prompt_wrapper_flag = $dir | path join prompt-has-wrapper
    let prev_has_wrapper = (try { open --raw $prompt_wrapper_flag } catch { "" }) == "1"
    let has_plugin = (plugin list --engine | any {|p| "nus mise-output" in $p.commands.name })
    let can_wrap_now = $has_plugin or ((with-env {PATH: $pstate.cur_path} {
        which --all nus | where type == external | get path.0?
    }) != null)
    let prompt_needs_reload = (not ($prompt | path exists)) or ($prev_has_wrapper != $can_wrap_now)

    # Fast-path: skip spawning `^mise env --json` when PWD, MISE_*, and config/lockfile/dotenv
    # mtimes are unchanged, the previous refresh succeeded, and prompt.nu needs no reload.
    let stamp = nus-mise-fingerprint
    let prev_stamp = try { open --raw ($dir | path join stamp) } catch { "" }
    let prev_key = try { open --raw ($dir | path join key) } catch { "" }
    if ($stamp != null) and ($stamp == $prev_stamp) and ($prev_key != "") and (not $prompt_needs_reload) {
        if $pstate.path_dirty {
            $pstate.cur_path | to nuon | save --force ($dir | path join last-path.nuon)
        }
        return false
    }

    let found = with-env {PATH: $pstate.user_base} { ^mise env --json | complete }
    if $found.exit_code != 0 {
        # Said once for each cause, not at every prompt.
        let why = $found.stderr | str trim
        if (try { open --raw ($dir | path join why) } catch { "" }) != $why {
            $why | save --force ($dir | path join why)
            print --stderr $why
        }
        return false
    }
    rm --force ($dir | path join why)
    let key = $found.stdout | hash sha256
    if ($prev_key == $key) and (not $prompt_needs_reload) and (not $pstate.path_dirty) {
        if $stamp != null {
            $stamp | save --force ($dir | path join stamp)
        } else {
            rm --force ($dir | path join stamp)
        }
        return false
    }

    let raw_vars = $found.stdout
    | from json
    | if "PATH" in $in { update PATH {|v| $v.PATH | split row (char esep) | where $it != "" } } else { $in }
    let mise_path = $raw_vars.PATH? | default $pstate.user_base
    let new_mise_added = $mise_path | where $it not-in $pstate.user_base
    let final_path = $pstate.user_prepend | append $mise_path | uniq
    let vars = if "PATH" in $raw_vars or ($pstate.user_prepend | is-not-empty) {
        $raw_vars | upsert PATH $final_path
    } else {
        $raw_vars
    }
    $new_mise_added | to nuon | save --force ($dir | path join mise-added.nuon)
    $final_path | to nuon | save --force ($dir | path join last-path.nuon)
    $pstate.user_base | to nuon | save --force ($dir | path join base-path.nuon)
    $pstate.user_prepend | to nuon | save --force ($dir | path join user-prepend.nuon)

    let environment = [
        "# An environment mise resolves, as `nus-overlays` writes it."
        ("export-env { load-env " + ($vars | to nuon) + " }")
    ]
    | str join "\n"

    # The nus the environment has (including any project tool PATH), falling back to the base PATH.
    let nus = with-env {PATH: ($final_path | append $env.__NUS_PATH | uniq)} {
        which --all nus | where type == external | get path.0?
    }
    mut modules_ok = true
    # A package has its programs in a `.mise-bins`, and `nus modules` finds those with a module.
    let installed = $nus != null and ($final_path | any {|dir| ($dir | path basename) == ".mise-bins" })
    let packages = if "NUS_MODULES" in $vars or $installed {
        if $nus == null {
            print --stderr "nus: the environment names packages, and nus is not on its PATH"
            $modules_ok = false
            ""
        } else {
            # Not the modules of the environment this shell is still in.
            let mod_env = {NUS_MODULES: null, NUS_TOOLS: null} | merge $vars
            let mod_res = with-env $mod_env { ^$nus modules | complete }
            if $mod_res.exit_code != 0 {
                let why = $mod_res.stderr | str trim
                if ($why | is-not-empty) {
                    print --stderr $why
                } else {
                    print --stderr $"nus modules exited with code ($mod_res.exit_code)"
                }
                $modules_ok = false
                ""
            } else {
                let warn = $mod_res.stderr | str trim
                if ($warn | is-not-empty) {
                    print --stderr $warn
                }
                $mod_res.stdout
            }
        }
    } else {
        ""
    }
    # Each change uses the environment's overlays under names they have not had: Nushell does
    # not bring back the commands of an overlay that is used again after it was hidden, unless
    # it was first made before the first prompt. A module's file is named by what it holds, so
    # that one met again is the same file.
    let count = (
        try {
            open --raw ($dir | path join count) | into int
        } catch {
            0
        }
    ) + 1
    $count | into string | save --force ($dir | path join count)
    let modules = [[kind, text]; [mise, $environment] [nus, $packages]]
    | where ($it.text | str trim | is-not-empty)
    | each {|module|
        let file = $dir | path join $"($module.kind)-($module.text | hash sha256 | str substring 0..<8).nu"
        if not ($file | path exists) {
            $module.text | save $file
        }
        {file: $file, name: $"($module.kind)-($count)"}
    }
    let can_wrap = $has_plugin or ($nus != null)
    mut reload_prompt = false
    if (not ($prompt | path exists)) or ($prev_has_wrapper != $can_wrap) {
        let wrapper = if $has_plugin {
            try { nus mise-output --module } catch { "" }
        } else if $nus != null {
            let res = with-env $vars { ^$nus mise-output --module | complete }
            if $res.exit_code == 0 { $res.stdout } else { "" }
        } else {
            ""
        }
        [$PROMPT $wrapper] | str join (char nl) | save --force $prompt
        if ($wrapper | str trim | is-not-empty) {
            "1" | save --force $prompt_wrapper_flag
        } else {
            "0" | save --force $prompt_wrapper_flag
        }
        $reload_prompt = true
    }
    let used = overlay list
    | where active and (($it.name starts-with "mise-") or ($it.name starts-with "nus-"))
    | get name
    let prompt_owns_path = (try { open --raw ($dir | path join prompt-owns-path) } catch { "" }) == "1"
    let prompt_use = if $reload_prompt {
        $"overlay use --reload ($prompt | to nuon) as prompt"
    } else {
        $"overlay use ($prompt | to nuon) as prompt"
    }
    let path_sync = if $prompt_owns_path {
        [$"$env.PATH = ($final_path | to nuon)"]
    } else {
        []
    }
    [
        "# How this shell's overlays change, as `nus-overlays` writes it."
        ...($used | each {|name| $"overlay hide ($name | to nuon)" })
        ...(
            $modules
            | each {|module| $"overlay use ($module.file | to nuon) as ($module.name | to nuon)" }
        )
        $prompt_use
        ...$path_sync
    ]
    | str join "\n"
    | save --force ($dir | path join switch.nu)
    if $modules_ok {
        let post_stamp = with-env $vars { nus-mise-fingerprint }
        $key | save --force ($dir | path join key)
        if $post_stamp != null {
            $post_stamp | save --force ($dir | path join stamp)
        } else {
            rm --force ($dir | path join stamp)
        }
    } else {
        rm --force ($dir | path join key) ($dir | path join stamp)
    }
    true
}

# The hook's code: change the overlays as `nus-overlays` wrote into `dir`.
def nus-overlays-code [dir: path]: nothing -> string {
    $"source (($dir | path join switch.nu) | to nuon)"
}

export-env {

    # `nu --mcp` and `nu --lsp` count as interactive too, and have no prompt.
    let served = ($nu.is-mcp? | default false) or ($nu.is-lsp? | default false)
    if $nu.is-interactive and not $served {
        nus-revert
        # Beside Nushell's own cache, as nus keeps its.
        let root = $nu.cache-dir | path dirname | path join nusage activate
        # A shell's files are written again whenever its environment changes, so the
        # directories that have not changed for a week can go, whether their shell has ended
        # or not.
        let old = try { ls $root } catch { [] }
        | where type == dir and modified < ((date now) - 7day)
        | get name
        for dir in $old {
            rm --recursive --force $dir
        }
        let dir = $root | path join $"($nu.pid)-(random uuid)"
        $env.config.hooks.pre_prompt = (
            $env.config.hooks.pre_prompt?
            | default []
            | append {condition: {|| nus-overlays $dir }, code: (nus-overlays-code $dir)}
        )
    }
}
