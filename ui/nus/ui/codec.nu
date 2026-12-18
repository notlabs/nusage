# A public draft is an ordered list of string pairs. Absence means unset.
# Only the caller knows which parameters are public. Project those onto the
# selected nus model command before binding. Never execute a query or argv.
export def draft [fields: list, --original-argv: list<string>] {
    if ($fields | length) > 256 { error make {msg: "Too many draft fields"} }
    for field in $fields {
        if ($field | describe -d | get type) != "record" or ($field | columns | sort) != [key value] or ($field.key | describe) != "string" or ($field.value | describe) != "string" {
            error make {msg: "Expected string key and value for each draft field"}
        }
        if ($field.key | str length) > 128 or ($field.value | str length) > 4096 or ($field.value | str contains (char nul)) {
            error make {msg: "Invalid draft field length or NUL"}
        }
    }
    {fields: $fields, original_argv: $original_argv}
}

def checked-query [query: string] {
    if ($query | str length -b) > 65536 { error make {msg: "The encoded query exceeds 64 KiB."} }
    $query
}

# A bare key and key= both mean explicit empty. Switches use true/false.
export def from-uri [uri: string, --original-argv: list<string>] {
    let query = ($uri | split row -n 2 "?" | get -o 1 | default "")
    draft (checked-query $query | url split-query) --original-argv $original_argv
}

export def query [draft: record] {
    if ($draft.fields | is-empty) { return "" }
    checked-query ($draft.fields | url build-query)
}

# A draft can be valid even when it cannot be represented by a public link.
export def permalink [path: string, draft: record] {
    try { {url: $"($path)?(query $draft)", reason: null} } catch {|err|
        {url: null, reason: $"Can't share this draft. ($err.msg)"}
    }
}

# Read explicit occurrences from the parser's token roles. A bound record
# alone cannot distinguish an omitted option from an explicit default.
export def from-trace [cmd: record, report: record] {
    if $report.refused? != null or ($report.errors | is-not-empty) or $report.valid? == false {
        error make {msg: "Cannot infer an editable draft from a rejected invocation."}
    }
    let row_end = ($cmd.positionals | where clause | get -o usage_name | default [] | last | default null)
    let separator = $cmd.usage.clause.separator?
    mut row = 1
    mut fields = []
    for token in $report.tokens {
        for role in $token.roles {
            # With an explicit separator the last positional can be omitted.
            if $separator != null and $role.kind == unnamed and $token.text == $separator {
                $row += 1
                continue
            }
            if $role.kind in [refused unread unknown_flag] {
                error make {msg: $"Cannot edit a token with role '($role.kind)'."}
            }
            if $role.kind not-in [arg value flag] { continue }
            let params = if $role.kind == arg { $cmd.positionals } else { $cmd.flags }
            let found = ($params | where usage_name == $role.name)
            # Output selectors owned by the wrapper have no public field.
            if ($found | is-empty) { continue }
            let p = $found.0
            let key = if $p.clause { $"($cmd.clause).($row).($p.key)" } else { $p.key }
            if $role.kind != flag {
                for value in $role.values {
                    $fields = ($fields | append {key: $key, value: $value})
                }
                if $separator == null and $p.clause and $role.kind == arg and $role.name == $row_end { $row += 1 }
            } else if $p.kind == switch {
                let off = $role.negated or ($p.usage.bool_value? == true and ($token.text | str ends-with "=false"))
                $fields = ($fields | append {key: $key, value: ((not $off) | into string)})
            } else if $p.kind == count {
                let index = ($fields | enumerate | where item.key == $key | get -o 0.index)
                if $index == null {
                    $fields = ($fields | append {key: $key, value: "1"})
                } else {
                    $fields = ($fields | update $index {|old| $old | update value { into int | $in + 1 | into string } })
                }
            }
        }
    }
    draft $fields --original-argv ($report.argv | skip ($report.prefix_len? | default 1))
}

# One flag occurrence. Repetition (including counts) is structural.
def flag-words [flag: record, value: string] {
    let word = if $flag.long != null { $"--($flag.long)" } else { $"-($flag.short)" }
    match $flag.kind {
        switch => {
            if $value == "true" { return [$word] }
            if $value != "false" { error make {msg: $"($word) expects true or false"} }
            if $flag.usage.negate? != null { return [$flag.usage.negate] }
            if $flag.usage.bool_value? == true { return [$"($word)=false"] }
            error make {msg: $"($word) has no explicit off spelling. Omit it to use its default."}
        }
        count => {
            if $value !~ '^[1-9][0-9]{0,2}$' or ($value | into int) > 256 {
                error make {msg: $"($word) expects a count from 1 to 256. Omit it for no occurrences."}
            }
            1..($value | into int) | each { $word }
        }
        _ => { [$"($word)=($value)"] }
    }
}

def group [cmd: record, fields: list, prefix: string] {
    let row = $prefix != ""
    let params = ($cmd.flags ++ $cmd.positionals | where clause == $row)
    mut seen = []
    for field in $fields {
        let options = ($params | where key == $field.key)
        if ($options | length) != 1 {
            error make {msg: $"Unknown or ambiguous field '($field.key)'"}
        }
        let param = $options.0
        if $param.usage.hide? == true { error make {msg: "Hidden field"} }
        if $field.key in $seen and ($param.kind not-in [repeated rest] or ($row and $param.kind == "rest" and $param.usage.var? != true)) {
            error make {msg: $"The editor can show only one value for '($field.key)', which occurs more than once."}
        }
        $seen = ($seen | append $field.key)
    }
    {prefix: $prefix, params: $params, fields: $fields}
}

# Bind one regular parameter group or one clause row. No defaults are injected.
def words [scope: record] {
    let row = $scope.prefix != ""
    let fields = $scope.fields
    let flags = ($scope.params | where {|p| $p.kind in [switch valued repeated count] })
    let args = ($scope.params | where {|p| $p.kind not-in [switch valued repeated count] })
    let switches = ($fields | each {|f|
        let flag = ($flags | where key == $f.key | get -o 0)
        if $flag != null { flag-words $flag $f.value }
    } | flatten)
    mut positional = []
    mut gap = false
    for arg in $args {
        let values = ($fields | where key == $arg.key | get -o value | default [])
        if ($values | is-empty) {
            if $row and $arg.usage.required {
                error make {msg: $"Missing clause argument '($arg.key)'"}
            }
            $gap = true
            continue
        }
        if $gap and $arg.double_dash != "Required" { error make {msg: $"Missing positional before '($arg.key)'"} }
        if ($values | any {|v| $v | str starts-with "-" }) or $arg.double_dash == "Required" {
            if $row or $arg.double_dash == "Forbidden" {
                error make {msg: $"Cannot safely delimit '($arg.key)'"}
            }
            if "--" not-in $positional { $positional = ($positional | append "--") }
        }
        $positional = ($positional | append $values)
    }
    # Keep ordinary leading positionals ahead of options. A rest or '--' consumes the tail.
    if "--" in $positional or $row or ($args | any {|a| $a.kind == "rest"}) {
        return ($switches ++ $positional)
    }
    $positional ++ $switches
}

# Row keys are clause.row-id.field. First occurrence determines row order.
# IDs belong to the editor. Only the spec determines separators and flag spelling.
def groups [cmd: record, draft: record] {
    let fields = $draft.fields
    if $cmd.clause == null {
        return [(group $cmd $fields "")]
    }
    let prefix = $"($cmd.clause)."
    let plain = ($fields | where {|f| not ($f.key | str starts-with $prefix) })
    let members = ($fields | where {|f| $f.key | str starts-with $prefix } | each {|f|
        let parts = ($f.key | split row ".")
        if ($parts | length) != 3 or $parts.1 !~ '^[a-zA-Z0-9_-]+$' {
            error make {msg: $"Invalid clause field '($f.key)'"}
        }
        {row: $parts.1, key: $parts.2, value: $f.value}
    })
    let rows = ($members | group-by row | values | each {|items| group $cmd $items $"($prefix)($items.0.row)." })
    [(group $cmd $plain "") ...$rows]
}

export def argv [cmd: record, draft: record] {
    let separator = $cmd.usage.clause.separator?
    mut result = $cmd.path
    for g in (groups $cmd $draft | enumerate) {
        if $g.index > 1 and $separator != null { $result = ($result | append $separator) }
        $result = ($result | append (words $g.item))
    }
    $result
}

# Usage parses text even for typed binary and HTTP wrappers. Read literal
# values the same way as nus, without evaluating expressions or providers.
def problem [p: record, value: string] {
    if $p.kind in [switch count] {
        return (try { flag-words $p $value | ignore } catch {|err| $err.msg })
    }
    let choices = ($p.usage?.choices? | default $p.usage?.arg?.choices?)
    let options = ($choices.choices? | default [])
    if $choices.strict? != false and ($options | is-not-empty) and $value not-in $options {
        return $"Choose one of ($options | str join ', ')."
    }
    if $p.ty not-in [int float number bool datetime duration filesize] { return null }
    let literal = (try { $value | from nuon })
    let ty = ($literal | describe -d | get type)
    if $p.ty in [float number] {
        if $ty not-in [int float] or not ($literal > -inf and $literal < inf) {
            return "Enter a finite number, such as 0.75."
        }
    } else if $ty != $p.ty {
        match $p.ty {
            int => "Enter a whole number."
            datetime => "Enter a date or timestamp, such as 2026-01-01 or 2026-01-01T00:00:00Z."
            bool => "Choose true or false."
            duration => "Enter a duration, such as 15min."
            filesize => "Enter a file size, such as 10mb."
        }
    }
}

# An error identifies the public key (including the stable row ID) and
# occurrence within that key. Invalid and partial values remain editable.
export def validate [cmd: record, draft: record] {
    mut issues = []
    for scope in (groups $cmd $draft) {
        for p in $scope.params {
            if $p.usage?.hide? == true { continue }
            let key = $scope.prefix + $p.key
            let fields = ($scope.fields | where key == $p.key)
            if ($fields | is-empty) and $p.usage?.required? == true and ($p.usage.default? | is-empty) {
                $issues = ($issues | append {key: $key, index: 0, message: "Required."})
            }
            for f in ($fields | enumerate) {
                let message = (problem $p $f.item.value)
                if $message != null {
                    $issues = ($issues | append {key: $key, index: $f.index, message: $message})
                }
            }
        }
    }
    $issues
}

# Use the exact same nusage build for the model and offline explanation.
export def model [nus: path, script: path, --overlay: path, --http: path] {
    let extra = [
        ...(if $overlay != null { [--overlay $overlay] } else { [] })
        ...(if $http != null { [--http $http] } else { [] })
    ]
    let result = (^$nus model $script ...$extra | complete)
    if $result.exit_code != 0 { error make {msg: $result.stderr} }
    $result.stdout | from nuon
}

export def trace [nus: path, script: path, args: list<string>] {
    let result = (^$nus explain $script -- ...$args | complete)
    if $result.exit_code != 0 { error make {msg: $result.stderr} }
    $result.stdout | from json --strict
}

export def explain [nus: path, script: path, command: record, draft: record] {
    let encoded = try { {argv: (argv $command $draft)} } catch {|err|
        {argv: null, report: null, diagnostics: [$err.msg]}
    }
    if $encoded.argv == null { return $encoded }
    let args = $encoded.argv
    let report = (trace $nus $script $args)
    let notes = if $command.clause != null and $report.usage? != null and $report.usage.clauses? == null {
        ["This nus version flattens clause rows. Use the ordered draft for editing."]
    } else { [] }
    {argv: $args, report: $report, diagnostics: $notes}
}
