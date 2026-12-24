# A JSON body as it came, once it is held to its schema: what the schema refuses is an error, and a
# field that it doesn't list is a hint on stderr. Both name the field and what the schema allows,
# and never the value, as a body may hold a password.
#
# The module checks by itself, because its caller may have neither `nus` nor its plugin, and
# starting `nus` can take longer than the request.
def "nus checked-body" [schema: string]: any -> any {
    let body = $in
    # The body as `http` sends it: text that is JSON is the body itself. A null is no body, bytes
    # go out as they are, and what doesn't become JSON is for `http` to refuse.
    let sent = try {
        match ($body | describe) {
            "nothing" | "binary" => []
            "string" => [(try { $body | from json --strict } catch { $body })]
            _ => [($body | to json --raw | from json)]
        }
    } catch {
        []
    }
    let root = $schema | from json
    let findings = nus body-findings $sent "" [$root] $root | uniq
    for hint in ($findings | where not refused) {
        print --stderr $"hint: ($hint.what)"
    }
    let refused = $findings | where refused | get what
    if ($refused | is-not-empty) {
        error make --unspanned {
            msg: $"the body does not match its schema, so nothing was sent\n($refused | str join (char nl))"
        }
    }
    $body
}

# What `schemas`, which all hold at the place `at` of a body, find in the `values` that stand there:
# a row for each thing they refuse, and one with `refused: false` for each field that none of them
# lists. The items of a list are checked together, field by field, so that a long list is a matter
# for Nushell's own commands and not for a loop.
#
# Only what is certain is refused. What is not read here, such as `format` and `not`, is left to the
# service, and `oneOf` is read as `anyOf`, because the alternatives in OpenAPI documents often
# overlap.
def "nus body-findings" [
    values: list<any>
    at: string
    schemas: list<any>
    root: any
    seen: list<string> = [] # The references that led here from the same place.
    depth: int = 0          # The unions around these values.
]: nothing -> table {
    mut found = []
    mut places = [{values: $values, at: $at, schemas: $schemas, seen: $seen, hints: ($depth == 0)}]
    while ($places | is-not-empty) {
        let place = $places | first
        $places = $places | skip 1
        if ($place.values | is-empty) { continue }
        let at = $place.at
        let named = if $at == "" { "the body" } else { $"`($at)`" }
        let below = if $at == "" { "" } else { $"($at)." }
        let all = nus schema-parts $place.schemas $root $place.seen
        let types = nus json-types $place.values

        for part in $all.parts {
            let unmet = nus unmet $place.values $types $part
            if $unmet != null {
                $found ++= [{at: $at, what: $"($named) ($unmet.what)", refused: true, types: $unmet.types}]
            }
        }

        let about = $all.parts | where items? != null
        if array in $types and ($about | is-not-empty) {
            let from = $about | each { $in.prefixItems? | default [] | length } | math max
            let items = $place.values | nus only $types [array] | each { skip $from } | flatten
            let either = nus schema-parts $place.schemas $root [] --alternatives
            | get parts
            | where items? != null
            # An alternative may list more of what is in the items.
            let hints = $place.hints and ($either | length) == ($about | length)
            $places ++= [{values: $items, at: $"($at)[]", schemas: ($about | get items), seen: [], hints: $hints}]
        }

        if object in $types {
            let records = $place.values | nus only $types [object]
            for name in ($all.parts | each { $in.required? | default [] } | flatten | uniq) {
                if ($records | any {|record| $record not-has $name }) {
                    let what = $"`($below)($name)` is required"
                    $found ++= [{at: $"($below)($name)", what: $what, refused: true, types: null}]
                }
            }
            let known = nus schema-parts $place.schemas $root [] --alternatives | get parts
            let listed = $known | each { $in.properties? | default {} | columns } | flatten | uniq
            let asked = $known | each { $in.required? | default [] } | flatten | uniq
            for field in ($records | columns) {
                let name = $"($below)($field)"
                let about = $all.parts | each {|part| nus field-schemas $part $field } | flatten
                let either = $known | each {|part| nus field-schemas $part $field } | flatten
                if ($about | is-not-empty) {
                    # Without the field in one of them, `get` fails.
                    let given = try {
                        $records | get $field
                    } catch {
                        $records | where {|record| $record has $field } | get $field
                    }
                    # An alternative may list more of what is in the field.
                    let hints = $place.hints and ($either | length) == ($about | length)
                    $places ++= [{values: $given, at: $name, schemas: $about, seen: [], hints: $hints}]
                } else if ($either | is-not-empty) or $field in $asked {
                    # One of the alternatives lists it, or a schema only asks for it.
                } else if $place.hints and ($listed | is-not-empty) {
                    let near = $listed | sort-by { str distance $field } | first
                    let meant = if ($near | str distance $field) <= ($field | str length) / 2 {
                        $". Did you mean `($near)`?"
                    }
                    let what = $"the schema of the body does not list the field `($name)`($meant)"
                    $found ++= [{at: $name, what: $what, refused: false, types: null}]
                }
            }
        }

        # Nushell allows 50 calls inside each other. What is in more unions than this is left to the
        # service.
        if $depth == 20 { continue }
        for branches in ($all.parts | each { [$in.anyOf? $in.oneOf?] } | flatten | compact) {
            # Values that look alike most likely fit the same alternative.
            for alike in ($place.values | group-by --to-table { describe } | get items) {
                let tried = $branches | each {|branch|
                    {findings: (nus body-findings $alike $at [$branch] $root $all.seen ($depth + 1))}
                }
                let fits = $tried | where {|branch| $branch.findings | all { not $in.refused } }
                let distinct = $alike | uniq
                if ($fits | is-not-empty) {
                    $found ++= $fits | first | get findings
                } else if ($distinct | length) > 1 {
                    # Those with the same values in the fields that tell the alternatives apart are
                    # still checked together, and one by one only if that fails as well.
                    let telling = nus schema-parts $branches $root $all.seen --alternatives
                    | get parts
                    | each { $in.properties? | default {} | transpose name schema }
                    | flatten
                    | where {|field|
                        nus schema-parts [$field.schema] $root []
                        | get parts
                        | any { $in has const or $in has enum }
                    }
                    | get name
                    | uniq
                    let split = $distinct | group-by --to-table {|value|
                        match $value {
                            {} => ($telling | each {|name| $value | get --optional $name } | to nuon)
                            _ => ""
                        }
                    } | get items
                    let split = if ($split | length) > 1 { $split } else { $distinct | each { [$in] } }
                    let union = [{anyOf: $branches}]
                    let again = {at: $at, schemas: $union, seen: $all.seen, hints: false}
                    $places ++= $split | each {|values| {values: $values, ...$again} }
                } else {
                    # An alternative of another type says nothing about this value.
                    let typed = $tried | where {|branch|
                        $branch.findings | all { $in.types == null or $in.at != $at }
                    }
                    let types = if ($typed | is-empty) {
                        $tried.findings | flatten | where at == $at | get types | flatten | uniq
                    }
                    let what = if $types != null {
                        $"($named) must be of type ($types | str join ' or ')"
                    } else {
                        $typed
                        | each { $in.findings | where refused | get what | uniq | str join " and " }
                        | uniq
                        | str join ", or "
                    }
                    $found ++= [{at: $at, what: $what, refused: true, types: $types}]
                }
            }
        }
    }
    $found
}

# The schemas that hold where `schemas` do: these, what their `$ref` and `allOf` name in turn, and
# with `--alternatives` what `anyOf` and `oneOf` do. A reference in `seen` adds nothing again.
def "nus schema-parts" [
    schemas: list<any>
    root: any
    seen: list<string>
    --alternatives
]: nothing -> record<parts: list<any>, seen: list<string>> {
    mut parts = []
    mut seen = $seen
    mut rest = $schemas
    while ($rest | is-not-empty) {
        let next = $rest | first
        $rest = $rest | skip 1
        # `false` allows no value, and `true` any.
        let part = match $next { false => {enum: []}, {} => $next, _ => { continue } }
        $parts ++= [$part]
        $rest ++= $part.allOf? | default []
        if $alternatives { $rest ++= ($part.anyOf? | default []) ++ ($part.oneOf? | default []) }
        let ref = $part."$ref"?
        # One to another file or to an anchor is left to the service.
        if $ref != null and $ref not-in $seen and ($ref == "#" or ($ref | str starts-with "#/")) {
            $seen ++= [$ref]
            let path = $ref
            | split row "/"
            | skip 1
            | url decode
            | str replace --all "~1" "/"
            | str replace --all "~0" "~"
            $rest ++= try {
                [($path | reduce --fold $root {|key, node|
                    match $node { [..] => ($node | get ($key | into int)), _ => ($node | get $key) }
                })]
            } catch {
                []
            }
        }
    }
    {parts: $parts, seen: $seen}
}

# What a schema says about a field: its entry in `properties` and those in `patternProperties` that
# match its name, or else `additionalProperties`, unless that only allows it. Where it is uncertain
# whether a pattern matches, `additionalProperties` may not be about the field.
def "nus field-schemas" [schema: record, field: string]: nothing -> list<any> {
    let named = $schema.properties? | default {}
    let own = if $named has $field { [($named | get $field)] } else { [] }
    let patterns = $schema.patternProperties? | default {} | transpose pattern schema | each {|entry|
        {schema: $entry.schema, matches: (nus matches $field $entry.pattern)}
    }
    let own = $own ++ ($patterns | where matches == true | each { $in.schema })
    if ($own | is-not-empty) or ($patterns | any { $in.matches == null }) { return $own }
    match $schema.additionalProperties? {
        {} => [$schema.additionalProperties]
        false => [{enum: [], only: ($named | columns)}]
        _ => []
    }
}

# Whether a pattern matches a text, or null when that is uncertain: JSON Schema has the regular
# expressions of JavaScript, and Nushell reads some of them in another way or not at all.
def "nus matches" [text: string, pattern: string]: nothing -> oneof<bool, nothing> {
    # Other escapes, brackets and `&&`, `--` or `~~` in a class, an open repetition and flags.
    let differs = '\\[^DSWdnrstw\W]|\\[\[\]<>]|\[\^?\]|\[[^\]]*\[|&&|--|~~|\{,|\(\?[^:=!]'
    # Outside ASCII, a class such as `\w` and the dot have other characters.
    let ascii = $text =~ '^[ -~]*$'
    if $pattern =~ $differs or (not $ascii and $pattern =~ '\\[DSWdsw]|\.') { return null }
    try { $text =~ $pattern } catch { null }
}

# The types that JSON Schema has for `values`, each once. A number without a fraction is an integer.
def "nus json-types" [values: list<any>]: nothing -> list<string> {
    match ($values | describe) {
        "list<string>" => [string]
        "list<int>" => [integer]
        "list<bool>" => [boolean]
        $table if ($table | str starts-with table) => [object]
        _ => (
            $values | each {|value|
                match $value {
                    null => "null"
                    {} => "object"
                    [..] => "array"
                    _ => (match ($value | describe) {
                        "string" => "string"
                        "bool" => "boolean"
                        _ => (if $value mod 1 == 0 { "integer" } else { "number" })
                    })
                }
            } | uniq
        )
    }
}

# The values of the types `wanted`, among values of `types`.
def "nus only" [types: list<string>, wanted: list<string>]: list<any> -> list<any> {
    let values = $in
    if ($types | all { $in in $wanted }) { return $values }
    $values | where {|value| nus json-types [$value] | first | $in in $wanted }
}

# What a schema asks of a value itself, by its type, allowed values and limits, where one of
# `values` doesn't have it, and `types` when it is the type. Null when they all have it.
def "nus unmet" [
    values: list<any>
    given: list<string> # The JSON types of the values.
    schema: record
]: nothing -> oneof<record, nothing> {
    let allowed = if $schema has const { [$schema.const] } else { $schema.enum? }
    if $allowed != null and ($values | uniq | any {|value| $value not-in $allowed }) {
        let what = match ($allowed | each { to json --raw }) {
            [] => (match $schema.only? {
                null | [] => "is not allowed"
                $names => $"is not allowed, only ($names | each { $"`($in)`" } | str join ', ')"
            })
            [$one] => $"must be ($one)"
            $several => $"must be one of ($several | str join ', ')"
        }
        return {what: $what, types: null}
    }

    let types = [$schema.type?] | flatten | compact
    # The input type asks for Nushell's own value where the schema has a duration, bytes or a date
    # in another type, and `http` sends those as numbers, a list of numbers and text.
    let accepted = $types
    | append (if number in $types or $schema.format? == duration { "integer" })
    | append (if $schema.contentEncoding? != null { "array" })
    | append (if $schema.x-nu?.type? == datetime { "string" })
    if ($types | is-not-empty) and ($given | any { $in not-in $accepted }) {
        let names = {integer: int, boolean: bool, array: list, object: record}
        let types = $types | each {|type| $names | get --optional $type | default $type }
        return {what: $"must be of type ($types | str join ' or ')", types: $types}
    }

    # Nushell takes close numbers for equal, so `<` and `>` are certain, and `<=` and `>=` are not.
    # From 2^53 on, different whole numbers can be the same float.
    let same = {|a, b| ($a | into string) == ($b | into string) and ($a | math abs) < 2 ** 53 }
    let limits = [
        [name of what fails];
        [minimum [integer number] "must be at least" {|limit| ($in | math min) < $limit }]
        [maximum [integer number] "must be at most" {|limit| ($in | math max) > $limit }]
        [exclusiveMinimum [integer number] "must be more than" {|limit| $in | math min | $in < $limit or (do $same $in $limit) }]
        [exclusiveMaximum [integer number] "must be less than" {|limit| $in | math max | $in > $limit or (do $same $in $limit) }]
        [minLength [string] "must have a length of at least" {|limit| ($in | str length --chars | math min) < $limit }]
        [maxLength [string] "must have a length of at most" {|limit| ($in | str length --chars | math max) > $limit }]
        [pattern [string] "must match" {|limit| $in | any {|text| $text !~ $limit and (nus matches $text $limit) == false } }]
        [minItems [array] "must have a length of at least" {|limit| ($in | each { length } | math min) < $limit }]
        [maxItems [array] "must have a length of at most" {|limit| ($in | each { length } | math max) > $limit }]
    ]
    for limit in ($limits | where {|limit| $schema has $limit.name and ($given | any { $in in $limit.of }) }) {
        let bound = $schema | get $limit.name
        # A pattern that Nushell can't read refuses nothing.
        let fails = try { $values | nus only $given $limit.of | do $limit.fails $bound } catch { false }
        if $fails { return {what: $"($limit.what) ($bound)", types: null} }
    }
}
