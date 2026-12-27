alias "attr usage" = echo

# A value as an argv word: a datetime in ISO 8601, a glob as it is, for Nushell to expand as it
# does in a call of the binary itself, and anything else as Nushell writes it.
def "nus word" []: any -> oneof<string, glob> {
    let value = $in
    match ($value | describe --detailed | get type) {
        datetime => ($value | format date "%+")
        glob => $value
        _ => ($value | into string)
    }
}

# The argv for one invocation or clause occurrence. Scoped flags precede its
# positionals. Ordinary flags come before all rows, never inside a row.
def "nus argv" [
    positionals: list<any>, flags: record, scoped: record = {}
    --forward: list<any>  # The remaining words belong to the invoked command.
    --separate            # Its first argument requires a literal --.
    --rows: list<list<any>>
    --separator: string
]: nothing -> list<any> {
    let words = $positionals | compact | each { nus word }
    let argv = ($scoped | nus flag-words) ++ $words ++ ($flags | nus flag-words)
    if $rows != null {
        let instances = $rows | enumerate | each {|row|
            if $row.index == 0 or $separator == null {
                $row.item
            } else {
                [$separator ...$row.item]
            }
        } | flatten
        return ($argv ++ $instances)
    }
    if $forward == null { return $argv }
    let tail = $forward | compact | each { nus word }
    if $separate and ($tail | is-not-empty) { $argv ++ [--] ++ $tail } else { $argv ++ $tail }
}

def "nus flag-words" []: record -> list<any> {
    $in | transpose name value | each {|flag|
        match ($flag.value | describe --detailed | get type) {
            # `--color=`, whose value goes in the same word, is `--color` without one.
            bool => (if $flag.value { [($flag.name | str trim --right --char '=')] } else { [] })
            int => (0..<$flag.value | each { $flag.name })
            nothing => []
            _ => {
                let attached = $flag.name | str ends-with '='
                [$flag.value] | flatten | each {|value|
                    # A glob stays the word it is written as: several would be one value and operands.
                    let word = $value | nus word | into string
                    if $attached { [($flag.name + $word)] } else { [$flag.name $word] }
                } | flatten
            }
        }
    } | flatten
}

# Usage reads either a file by the module or the inline spec on stdin with -f -.
def "nus candidates" [
    place: record, buffer: string, bin: string, file: string, spec?: string
] {
    if (which usage | is-empty) { return [] }
    let name = $place.command | first
    let command = if $name == "main" { [$bin] } else { $name | split row " " }

    # Nu gives us source tokens. Split --config="two words" only for flags the
    # parser recognized, and decode literal strings without evaluating expressions.
    let flags = ast -f $buffer | where shape == shape_flag | get content
    let words = $place.command | skip 1 | each {|word|
        let pair = $word | split row -n 2 '='
        if $pair.0 in $flags { $pair } else { [$word] }
    } | flatten | each {|word|
        if $word =~ "^['\"]" {
            try { $word | from nuon } catch { $word }
        } else if $word =~ '^`.*`$' {
            $word | str trim --char '`'
        } else { $word }
    }

    # Expand completed Nu list flags (`-F [a b]` -> `-F a -F b`) before passing
    # words to Usage, keeping the word under the cursor intact.
    let head = $words | drop
    mut prior = []
    mut idx = 0
    while $idx < ($head | length) {
        let word = $head | get $idx
        let next = $head | get -o ($idx + 1)
        let items = if ($word in $flags) and ($next != null) and ($next =~ '^\[.*\]$') {
            try { $next | from nuon } catch { null }
        }
        if ($items != null) and (($items | describe --detailed | get type) == list) {
            $prior = ($prior | append ($items | each {|v| [$word ($v | into string)] } | flatten))
            $idx += 2
        } else {
            $prior = ($prior | append $word)
            $idx += 1
        }
    }
    let words = $prior | append ($words | last)

    # A list flag is one token in Nu. Complete only the element under the
    # cursor, keeping earlier elements and their separators in place.
    let list = ($place.shape | str contains "list<") and ($words | last | str starts-with "[")
    let prefix = if $list {
        let part = ast -f ($words | last) | last
        if $part.shape == "shape_list" { "" } else { $part.content }
    }
    let argv = if $list { $words | drop | append $prefix } else { $words }
    let matches = ($spec | ^usage complete-word -f $file --shell nu -- ...$command ...$argv | complete).stdout
    | lines
    | each {|line| $line | split column (char tab) value description | into record }
    if not $list { return $matches }

    let span = {start: ($place.cursor - ($prefix | str length --utf-8-bytes)), end: $place.cursor}
    {completions: ($matches | each {|m| $m | insert span $span }), options: {filter: false}}
}

def "nus complete" [place: record, buffer: string] {
    const spec = "name demo
bin demo
about \"A demo CLI\"
flag \"-v --verbose\" help=\"Say more\" global=#true count=#true
complete plugin run=#\"\"\"
echo \"plugin-1
plugin-2
plugin-3\"
\"\"\"#
cmd install help=\"Install a plugin\" {
    flag \"-g --global\" help=\"Install for every project\"
    flag \"-d --dir\" help=\"Install into this directory\" {
        arg <dir>
    }
    flag --env help=\"Environment to install into\" {
        alias \"--env_\" hide=#true
        arg <env>
    }
    arg <plugin> help=\"Plugin to install\"
    arg \"[version]\" help=\"Version to install\" required=#false default=latest
}
cmd run help=\"Run a task\" {
    flag \"-e --set\" help=\"Variable to set, repeatable\" var=#true {
        arg <var>
    }
    arg <task> help=\"Task to run\" double_dash=automatic
    arg \"[args]…\" help=\"Arguments for the task\" required=#false var=#true
    complete task run=#\"\"\"
echo \"build:Build it
test:Test it\"
\"\"\"# descriptions=#true
}
cmd dispatch help=\"Run a command found in the current project\" {
    mount run=\"echo 'cmd build { arg <target> { choices dev prod } }'\"
}
cmd reload help=\"Replace a session's command\" {
    arg \"[session]\" required=#false
    arg \"[-- command]…\" required=#false var=#true
}
cmd status help=\"Show status\" {
    flag --format help=\"Output format\" {
        arg <format> {
            choices {
                choice human help=\"A readable report\"
                choice json help=\"One report object\"
            }
        }
    }
    output human help=\"A readable report\" default=#true
    output json framing=json help=\"One report object\"
    select \"--format\"
}
cmd events help=\"Stream events\" {
    flag --json help=\"One JSON object per line\"
    output text default=#true
    output jsonl framing=jsonl select=--json
}
cmd tag help=\"Tag items\" {
    clause items {
        flag \"-l --label\" help=\"Label for the item that follows\" {
            arg <label>
        }
        arg <item> help=\"Item to tag\"
    }
}
cmd label help=\"Label groups\" {
    clause groups separator=::: {
        flag --label {
            arg <label>
        }
        flag --allow bool_value=#true
        flag --color negate=--no-color
        arg <item>
        arg \"[note]\" required=#false
    }
}
"
    nus candidates $place $buffer demo "-" $spec
}

# Run a command for its output, and fail with what the command said when it fails.
# Nushell's own error has only the exit code, since stderr went to the terminal. Here
# `tee` shows stderr as it arrives and `complete` keeps a copy for the error.
def "nus output" [
    command: string  # The command as an error names it.
    run: closure
]: any -> any {
    # At a prompt the person sees stderr, so the command keeps the terminal for its colors and
    # progress bars, and a failure is Nushell's own error.
    if $nu.is-interactive {
        let out = do $run
        $out
    } else {
        let ran = do $run | tee --stderr { print --stderr --raw --no-newline } | complete
        if $ran.exit_code != 0 { nus failed $command $ran }
        # A captured external loses its last newline, as in `let text = ^command`.
        if ($ran.stdout | describe) == string {
            $ran.stdout | str replace --regex '\r?\n\z' ""
        } else {
            $ran.stdout
        }
    }
}

# The error of a command that `complete` collected: what it said on stderr, and its exit code
# in `$err.details.code`, as only Nushell's own error for an external can have an `exit_code`.
def "nus failed" [command: string, ran: record]: nothing -> error {
    let said = $ran.stderr | ansi strip | str trim
    let why = if $ran.exit_code < 0 {
        $"`($command)` was stopped by signal (0 - $ran.exit_code)"
    } else {
        $"`($command)` exited with code ($ran.exit_code)"
    }
    let code = $"nus::exit::($ran.exit_code)"
    error make --unspanned (if ($said | is-empty) {
        {msg: $why, code: $code}
    } else {
        {msg: $said, code: $code, help: $why}
    })
}

# A demo CLI
@usage 'flag "-v --verbose" help="Say more" global=#true count=#true'
@usage 'complete "plugin" run="echo \"plugin-1\nplugin-2\nplugin-3\""'
@usage 'nusage-forward "--help" "-h" "help" bin="demo"'
export def --wrapped main [
    ...rest,              # Anything else `demo` accepts
    --verbose (-v): int,  # Say more
] {
    ^demo ...(nus argv [] {--verbose: $verbose}) ...$rest
}

# Install a plugin
@usage 'arg "<plugin>" help="Plugin to install"'
@usage 'arg "[version]" help="Version to install" default="latest"'
@usage 'flag "-g --global" help="Install for every project"'
@usage 'flag "-d --dir <dir>" require_equals=#true help="Install into this directory"'
@usage 'flag "--env <env>" help="Environment to install into"'
export def "demo install" [
    plugin: string@"nus complete",  # Plugin to install
    version?: string,               # Version to install
    --verbose (-v): int,            # Say more
    --global (-g),                  # Install for every project
    --dir (-d): path,               # Install into this directory
    --env_: string,                 # Environment to install into
]: nothing -> string {
    ^demo install ...(nus argv [$plugin $version] {
        --verbose: $verbose
        --global: $global
        "--dir=": $dir
        --env: $env_
    })
}

# Run a task
@usage 'arg "<task>" double_dash=automatic help="Task to run"'
@usage 'arg "[args]..." help="Arguments for the task"'
@usage 'flag "-e --set <var>" help="Variable to set, repeatable" var=#true'
@usage 'complete "task" descriptions=#true run="echo \"build:Build it\ntest:Test it\""'
export def "demo run" [
    task: string@"nus complete",              # Task to run
    ...args: string,                          # Arguments for the task
    --verbose (-v): int,                      # Say more
    --set (-e): oneof<string, list<string>>,  # Variable to set, repeatable
]: nothing -> string {
    ^demo run ...(nus argv [] {--verbose: $verbose, --set: $set} --forward [$task ...$args])
}

# Run a command found in the current project
@usage r#'mount run="echo 'cmd build { arg <target> { choices dev prod } }'"'#
export def "demo dispatch" [
    ...args: string@"nus complete",
    --verbose (-v): int,             # Say more
]: nothing -> string {
    ^demo dispatch ...(nus argv [] {--verbose: $verbose} --forward [...$args])
}

# Replace a session's command
@usage 'arg "[session]"'
@usage 'arg "[command]..." double_dash=required'
export def "demo reload" [
    session?: string,
    ...command: string,
    --verbose (-v): int,  # Say more
]: nothing -> string {
    ^demo reload ...(nus argv [$session] {--verbose: $verbose} --forward [...$command] --separate)
}

# Show status
@usage 'flag "--format <format>" help="Output format"'
@usage 'output "human" default=#true help="A readable report"'
@usage 'output ("record<ok: bool, tasks: list<string>>")"json" framing="json" help="One report object"'
@usage 'select "--format"'
export def "demo status" [
    --verbose (-v): int,  # Say more
]: nothing -> record<ok: bool, tasks: list<string>> {
    nus output demo { ^demo status --format json ...(nus argv [] {--verbose: $verbose}) } | from json
}

# Stream events
@usage 'flag "--json" help="One JSON object per line"'
@usage 'output "text" default=#true'
@usage 'output ("table<at: datetime, kind: string>")"jsonl" framing="jsonl" select="--json"'
export def "demo events" [
    --verbose (-v): int,  # Say more
]: nothing -> table<at: datetime, kind: string> {
    ^demo events --json ...(nus argv [] {--verbose: $verbose}) | from json --objects | each --keep-empty { into datetime at }
}

# Tag items
@usage 'clause "items" {
        flag "-l --label <label>" help="Label for the item that follows"
        arg "<item>" help="Item to tag"
    }'
export def "demo tag" [
    items: list<record> = [],  # Ordered items rows: record<args: record<item: string>, flags: record<label: oneof<string, nothing>>>
    --verbose (-v): int,       # Say more
]: nothing -> string {
    let __nus_input: list<record> = $items
    let __nus_rows = $__nus_input | each {
        let row: record = $in
        if ($row | columns | any {|key| $key not-in [args, flags]}) { error make {msg: "unknown clause field in row, expected [args, flags]"} }
        let args: record = (if "args" in $row { $row.args } else { {} })
        if ($args | columns | any {|key| $key not-in [item]}) { error make {msg: "unknown clause field in args, expected [item]"} }
        if not ("item" in $args) { error make {msg: "missing clause args.item"} }
        let flags: record = (if "flags" in $row { $row.flags } else { {} })
        if ($flags | columns | any {|key| $key not-in [label]}) { error make {msg: "unknown clause field in flags, expected [label]"} }
        let usage = {
            args: {item: (if "item" in $args { $args."item" } else { null })}
            flags: {label: (if "label" in $flags { $flags."label" } else { null })}
        }
        let checked: record<args: record<item: string>, flags: record<label: oneof<string, nothing>>> = $usage
        $checked
    }
    ^demo tag ...(nus argv [] {--verbose: $verbose} --rows ($items | each {|row| nus argv [$row.args?.item?] {} {--label: $row.flags?.label?} }))
}

# Label groups
@usage 'clause "groups" separator=":::" {
        flag "--label <label>" require_equals=#true
        flag "--allow" bool_value=#true
        flag "--color" negate="--no-color"
        arg "<item>"
        arg "[note]"
    }'
export def "demo label" [
    groups: list<record> = [],  # Ordered groups rows: record<args: record<item: string, note: oneof<string, nothing>>, flags: record<label: oneof<string, nothing>, allow: bool, color: bool>>
    --verbose (-v): int,        # Say more
]: nothing -> string {
    let __nus_input: list<record> = $groups
    if ($groups | is-empty) { error make {msg: "expected at least one row in groups"} }
    let __nus_rows = $__nus_input | each {
        let row: record = $in
        if ($row | columns | any {|key| $key not-in [args, flags]}) { error make {msg: "unknown clause field in row, expected [args, flags]"} }
        let args: record = (if "args" in $row { $row.args } else { {} })
        if ($args | columns | any {|key| $key not-in [item, note]}) { error make {msg: "unknown clause field in args, expected [item, note]"} }
        if not ("item" in $args) { error make {msg: "missing clause args.item"} }
        let flags: record = (if "flags" in $row { $row.flags } else { {} })
        if ($flags | columns | any {|key| $key not-in [label, allow, color]}) { error make {msg: "unknown clause field in flags, expected [label, allow, color]"} }
        let usage = {
            args: {item: (if "item" in $args { $args."item" } else { null }), note: (if "note" in $args { $args."note" } else { null })}
            flags: {label: (if "label" in $flags { $flags."label" } else { null }), allow: (if "allow" in $flags { $flags."allow" } else { false }), color: (if "color" in $flags { $flags."color" } else { false })}
        }
        let checked: record<args: record<item: string, note: oneof<string, nothing>>, flags: record<label: oneof<string, nothing>, allow: bool, color: bool>> = $usage
        $checked
    }
    ^demo label ...(nus argv [] {--verbose: $verbose} --rows ($groups | each {|row| nus argv [$row.args?.item? $row.args?.note?] {} {
        "--label=": $row.flags?.label?
        "--allow=": ([$row.flags?.allow?] | compact)
        --color: $row.flags?.color?
        --no-color: ($row.flags?.color? == false)
    } }) --separator ":::")
}
