use codec.nu draft

# One input policy for rendered controls and semantic edits. Values are
# literal occurrences, including an explicit empty string or invalid boolean.
export def control-state [param: record, values: list<string>] {
    let explicit = ($values | is-not-empty)
    let placeholder = ($param.usage?.default?.0? | default "" | into string)
    let value = ($values | get -o 0 | default "")
    let boolean = $param.kind == switch or $param.ty == bool
    let presence = $param.kind == switch and $param.usage.negate? == null and $param.usage.bool_value? != true
    let invalid = $boolean and $explicit and $value not-in ["true" "false"]
    let options = match $param.completer {
        {inline: $choices} => $choices
        _ => []
    }
    let strict = ($param.usage?.choices?.strict? | default $param.usage?.arg?.choices?.strict? | default true)
    let select = (not $boolean) and ($options | is-not-empty) and $strict
    let checked = if $boolean and not $invalid {
        if $explicit { $value == "true" } else { $placeholder == "true" }
    }
    {
        explicit: $explicit, value: $value, placeholder: $placeholder
        boolean: $boolean, checked: $checked, invalid: $invalid
        omit: (if $presence { "unchecked" } else if $select { "first" } else { "manual" })
        restore: ($boolean and (not $presence or $placeholder == "true" or $invalid or $value == "false"))
        options: $options
    }
}

export def row-ids [clause: string, input: record<fields: list>] {
    $input.fields | where {|f| $f.key | str starts-with $"($clause)." }
    | each {|f| $f.key | split row "." | get 1 } | uniq
}

# The native report indexes rows in order. Only the editor knows their IDs.
export def field-path [command: record, input: record<fields: list>, key: string] {
    let parts = ($key | split row ".")
    let member = ($parts | length) == 3 and $parts.0 == $command.clause
    let name = if $member { $parts.2 } else { $key }
    let arg = ($command.positionals | any {|p| $p.clause == $member and $p.key == $name })
    let suffix = [(if $arg { "args" } else { "flags" }) $name]
    if not $member { return $suffix }
    let index = (row-ids $command.clause $input | enumerate | where item == $parts.1 | get 0.index)
    [clauses $command.clause $index ...$suffix]
}

export def field-key [input: record<fields: list>, path: list] {
    if $path.0 != clauses { return $path.1 }
    let id = (row-ids $path.1 $input | get $path.2)
    $"($path.1).($id).($path.4)"
}

# Read native evidence without using a displayed default as an argument.
export def inspect-field [command: record, state: record, key: string] {
    let input = ($state.draft | default {fields: []})
    let path = (field-path $command $input $key)
    let cp = ($path | into cell-path)
    let name = ($path | last)
    let param = ($command.flags ++ $command.positionals | where {|p|
        $p.key == $name and $p.clause == ($path.0 == clauses)
    } | first)
    let values = ($input.fields | where key == $key | each { $in.value })
    let control = (control-state $param $values)
    let origins = ($state.report.origins? | get -o $cp)
    {
        checked: (if $state.draft != null { $control.checked })
        origin: $origins.0?.kind?
        value: ($state.report.usage? | get -o $cp)
    }
}

# An edit changes a single scalar in place. Omission removes the occurrence.
# All other values and their order are retained.
export def edit [command: record, input: record<fields: list>, action: record] {
    let keys = ($action.set? | default {} | columns)
    if ($keys | length) + (if $action.omit? == null { 0 } else { 1 }) != 1 {
        error make {msg: "An edit must set or omit one field"}
    }
    let key = ($action.omit? | default $keys.0?)
    let path = (field-path $command $input $key)
    let name = ($path | last)
    let param = ($command.flags ++ $command.positionals | where {|p|
        $p.key == $name and $p.clause == ($path.0 == clauses)
    } | first)
    let value = if $action.set? != null { $action.set | get $key | into string }
    let omit = $value == null or ($value == "false" and (control-state $param []).omit == unchecked)
    let old = ($input.fields | where key == $key)
    if ($old | length) > 1 { error make {msg: $"Ambiguous edit of repeated field '($key)'"} }
    let fields = if $omit {
        $input.fields | where key != $key
    } else if ($old | is-empty) {
        $input.fields | append {key: $key, value: $value}
    } else {
        $input.fields | each {|f| if $f.key == $key { {key: $key, value: $value} } else { $f } }
    }
    draft $fields --original-argv $input.original_argv?
}
