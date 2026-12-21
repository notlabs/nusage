alias "attr usage" = echo

# A value as an argv word: a datetime in ISO 8601, anything else as Nushell writes it.
def "nus word" []: any -> string {
    if ($in | describe --detailed | get type) == datetime {
        $in | format date "%+"
    } else {
        $in | into string
    }
}

# The argv for one invocation or clause occurrence. Scoped flags precede its
# positionals. Ordinary flags come before all rows, never inside a row.
def "nus argv" [
    positionals: list<any>, flags: record, scoped: record = {}
    --forward: list<any>  # The remaining words belong to the invoked command.
    --separate            # Its first argument requires a literal --.
    --rows: list<list<string>>
    --separator: string
]: nothing -> list<string> {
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

def "nus flag-words" []: record -> list<string> {
    $in | transpose name value | each {|flag|
        match ($flag.value | describe --detailed | get type) {
            bool => (if $flag.value { [$flag.name] } else { [] })
            int => (0..<$flag.value | each { $flag.name })
            nothing => []
            _ => {
                let attached = $flag.name | str ends-with '='
                [$flag.value] | flatten | each {|value|
                    let word = $value | nus word
                    if $attached { [($flag.name + $word)] } else { [$flag.name $word] }
                } | flatten
            }
        }
    } | flatten
}

# A binary's output decoded as the module's closure decodes it. When that fails and a `nus` is
# on PATH, the output is held to the schema the spec declares, line by line with `--lines`, so
# the error names what does not match it rather than what failed to convert; what failed to
# convert follows, as the inner error.
# The error is the decoding's own when the output matches or there is no `nus` to ask,
# and the inner one under why the output could not be held to its schema when the check
# did not run.
def "nus decoded" [
    text: string
    schema: string
    decode: closure
    --lines
]: nothing -> any {
    try {
        if ($text =~ '(?:\d{16}|[.\d][eE]|\d\.)') {
            let stripped = ($text | str replace --all --regex '"(?:\\.|[^"\\])*"' '""')
            for row in ($stripped | parse --regex '(?<![.\dEe+-])(?<n>-?(?:\d+\.\d+[eE][+-]?\d+|\d+\.\d+|\d+[eE][+-]?\d+|\d{19,}))(?![.\dEe])') {
                let tok = $row.n
                if ($tok !~ '[.eE]') {
                    if (try { ($tok | into int | into string) != $tok } catch { true }) {
                        error make --unspanned {msg: $"JSON integer ($tok) is outside Nushell's exact 64-bit signed integer range"}
                    }
                } else {
                    let f = (try { $tok | into float } catch { null })
                    if $f == null or (($f | into string) in ["NaN", "inf", "-inf"]) {
                        error make --unspanned {msg: $"JSON number ($tok) overflows IEEE-754 float64"}
                    }
                    let body = ($tok | str trim --left --char "-")
                    let ep = ($body | split row --regex '[eE]')
                    let mp = ($ep.0 | split row ".")
                    let frac = ($mp | get --optional 1 | default "")
                    let raw_digits = ($"($mp.0)($frac)" | str trim --left --char "0")
                    if ($raw_digits | is-not-empty) {
                        let digits = ($raw_digits | str trim --right --char "0")
                        let tz = ($raw_digits | str length) - ($digits | str length)
                        let raw_exp = if ($ep | length) > 1 {
                            let neg_exp = ($ep.1 | str starts-with "-")
                            let abs_exp = ($ep.1 | str trim --left --char "-" | str trim --left --char "+" | str trim --left --char "0")
                            if ($abs_exp | is-empty) {
                                0
                            } else {
                                let mag = (try { $abs_exp | into int } catch { 1000000000 })
                                if $neg_exp { -$mag } else { $mag }
                            }
                        } else { 0 }
                        let exp = $raw_exp - ($frac | str length) + $tz
                        if $exp < 0 {
                            if (($f mod 1 | into string) in ["0", "-0"]) {
                                error make --unspanned {msg: $"JSON number ($tok) loses fractional precision in IEEE-754 float64"}
                            }
                        } else {
                            mut exact = ($exp <= 22)
                            if $exact {
                                mut m = 0
                                if ($digits | str length) <= 18 {
                                    $m = ($digits | into int)
                                    while ($m mod 2) == 0 { $m = ($m // 2) }
                                } else {
                                    mut chunks = []
                                    mut rem = $digits
                                    while ($rem | str length) > 9 {
                                        let cut = ($rem | str length) - 9
                                        $chunks = ([($rem | str substring $cut.. | into int)] | append $chunks)
                                        $rem = ($rem | str substring 0..<$cut)
                                    }
                                    $chunks = ([($rem | into int)] | append $chunks)
                                    while (($chunks | last) mod 2) == 0 {
                                        mut carry = 0
                                        mut next = []
                                        for c in $chunks {
                                            let v = $carry * 1000000000 + $c
                                            let q = $v // 2
                                            $carry = $v mod 2
                                            if ($next | is-not-empty) or $q > 0 {
                                                $next = ($next | append $q)
                                            }
                                        }
                                        $chunks = $next
                                    }
                                    if ($chunks | length) > 2 {
                                        $exact = false
                                    } else if ($chunks | length) == 2 {
                                        $m = $chunks.0 * 1000000000 + $chunks.1
                                    } else {
                                        $m = $chunks.0
                                    }
                                }
                                if $exact {
                                    if $m > 9007199254740991 {
                                        $exact = false
                                    } else {
                                        for _ in 0..<$exp {
                                            if $m > 1801439850948198 { $exact = false; break }
                                            $m = $m * 5
                                        }
                                        if $m > 9007199254740991 { $exact = false }
                                    }
                                }
                            }
                            if not $exact {
                                error make --unspanned {msg: $"JSON number ($tok) loses integer precision in IEEE-754 float64"}
                            }
                        }
                    }
                }
            }
        }
        $text | do $decode
    } catch {|err|
        if (which nus | is-empty) {
            error make $err
        }
        let file = mktemp --tmpdir nusage-XXXXXX.schema.json
        $schema | save --force $file
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate $file - ...$flags | complete
        rm $file
        match $checked.exit_code {
            0 => { error make $err }
            1 => {
                $err | error make --unspanned {
                    msg: $"the output does not match its schema\n($checked.stderr | str trim)"
                }
            }
            _ => {
                $err | error make --unspanned {
                    msg: $"the output could not be held to its schema: nus validate exited ($checked.exit_code)\n($checked.stderr | str trim)"
                }
            }
        }
    }
}

# A CLI whose outputs declare JSON Schemas
export def main []: nothing -> string {
    ^probe ...(nus argv [] {})
}

# Show status
@usage 'flag "--json" help="As JSON"'
@usage 'output "text" default=#true'
@usage 'output "json" framing="json" select="--json" {
        schema #"""
{
  "type": "object",
  "required": ["ok", "took", "at", "size"],
  "properties": {
    "ok": {"type": "boolean"},
    "took": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "at": {"type": "string", "format": "date-time"},
    "size": {"type": "integer", "x-nu": {"type": "filesize", "unit": "kB"}},
    "note": {"type": "string"},
    "seen": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}}
  }
}
"""#
    }'
export def "probe status" []: nothing -> record<ok: bool, took: duration, at: datetime, size: filesize, note: oneof<string, nothing>, seen: oneof<datetime, nothing>> {
    let text = ^probe status --json ...(nus argv [] {})
    nus decoded $text "{\"type\":\"object\",\"required\":[\"ok\",\"took\",\"at\",\"size\"],\"properties\":{\"ok\":{\"type\":\"boolean\"},\"took\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"ms\"}},\"at\":{\"type\":\"string\",\"format\":\"date-time\"},\"size\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"filesize\",\"unit\":\"kB\"}},\"note\":{\"type\":\"string\"},\"seen\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"datetime\",\"unit\":\"sec\"}}}}" { from json | default null note | default null seen | update took {|row| $row.took | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } } | into duration --unit ms } | into datetime at | update size {|row| ($row.size | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } }) * 1kB } | update seen {|row| if $row.seen == null { null } else { (1970-01-01T00:00:00Z) + ($row.seen | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000000000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } } | into duration --unit sec) } } }
}

# Stream events
@usage 'flag "--json" help="One JSON object per line"'
@usage 'output "text" default=#true'
@usage 'output "jsonl" framing="jsonl" select="--json" {
        schema file="events.schema.json"
    }'
export def "probe events" []: nothing -> table<at: datetime, kind: string, detail: oneof<string, nothing>> {
    let text = ^probe events --json ...(nus argv [] {})
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"type\":\"object\",\"required\":[\"at\",\"kind\"],\"properties\":{\"at\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"datetime\",\"unit\":\"sec\"}},\"kind\":{\"enum\":[\"start\",\"stop\"]},\"detail\":{\"type\":[\"string\",\"null\"]}}}" { from json --objects | each --keep-empty { default null detail | update at {|row| (1970-01-01T00:00:00Z) + ($row.at | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000000000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } } | into duration --unit sec) } } } --lines
}

# Describe the project
@usage 'output "json" framing="json" default=#true {
        schema file="report.schema.json"
    }'
export def "probe report" []: nothing -> record<name: string, dependencies: table<name: string, version: string, optional: oneof<bool, nothing>, since: oneof<datetime, nothing>>, meta: record<built: datetime, took: oneof<duration, nothing>>, tags: list<string>, icon: binary, score: oneof<number, nothing>> {
    let text = ^probe report ...(nus argv [] {})
    nus decoded $text "{\"$schema\":\"https://json-schema.org/draft/2020-12/schema\",\"$defs\":{\"dependency\":{\"type\":\"object\",\"required\":[\"name\",\"version\"],\"properties\":{\"name\":{\"type\":\"string\"},\"version\":{\"type\":\"string\"},\"optional\":{\"type\":\"boolean\"},\"since\":{\"type\":\"string\",\"format\":\"date-time\"}}}},\"type\":\"object\",\"required\":[\"name\",\"dependencies\",\"meta\",\"tags\",\"icon\"],\"properties\":{\"name\":{\"type\":\"string\"},\"dependencies\":{\"type\":\"array\",\"items\":{\"$ref\":\"#/$defs/dependency\"}},\"meta\":{\"type\":\"object\",\"required\":[\"built\"],\"properties\":{\"built\":{\"type\":\"string\",\"format\":\"date-time\"},\"took\":{\"type\":\"number\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"sec\"}}}},\"tags\":{\"type\":\"array\",\"items\":{\"type\":\"string\"}},\"icon\":{\"type\":\"string\",\"contentEncoding\":\"base64\"},\"score\":{\"anyOf\":[{\"type\":\"number\"},{\"type\":\"null\"}]}}}" { from json | update dependencies { default null optional } | update dependencies { default null since } | update meta { default null took } | default null score | update dependencies {|row| $row.dependencies | update since {|row| if $row.since == null { null } else { $row.since | into datetime } } } | into datetime meta.built | update meta.took {|row| if $row.meta.took == null { null } else { $row.meta.took | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000000000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } } | into duration --unit sec } } | update icon {|row| $row.icon | decode base64 } }
}

# Show the peer, when there is one
@usage 'output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": "null"},
    {
      "type": "object",
      "required": ["host"],
      "properties": {
        "host": {"type": "string"},
        "port": {"type": "integer"},
        "since": {"type": "string", "format": "date-time"},
        "link": {
          "oneOf": [
            {"type": "null"},
            {"type": "object", "required": ["up"], "properties": {"up": {"type": "boolean"}, "latency": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}}
          ]
        }
      }
    }
  ]
}
"""#
    }'
export def "probe peer" []: nothing -> oneof<nothing, record<host: string, port: oneof<int, nothing>, since: oneof<datetime, nothing>, link: oneof<nothing, record<up: bool, latency: oneof<duration, nothing>>>>> {
    let text = ^probe peer ...(nus argv [] {})
    nus decoded $text "{\"oneOf\":[{\"type\":\"null\"},{\"type\":\"object\",\"required\":[\"host\"],\"properties\":{\"host\":{\"type\":\"string\"},\"port\":{\"type\":\"integer\"},\"since\":{\"type\":\"string\",\"format\":\"date-time\"},\"link\":{\"oneOf\":[{\"type\":\"null\"},{\"type\":\"object\",\"required\":[\"up\"],\"properties\":{\"up\":{\"type\":\"boolean\"},\"latency\":{\"type\":\"integer\",\"x-nu\":{\"type\":\"duration\",\"unit\":\"ms\"}}}}]}}}]}" { from json | if $in == null { null } else { $in | default null port | default null since | default null link | update link {|row| if $row.link == null { null } else { $row.link | default null latency } } | update port {|row| if $row.port == null { null } else { $row.port | do { let __n = $in; let __t = ($__n | describe); if $__t == "int" { $__n } else if $__t == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n mod 1 | into string) not-in ["0", "-0"]) or (($__n - 9223372036854775808.0) >= 0) or (($__n - -9223372036854775808.0) < 0) { error make --unspanned {msg: $"JSON integer ($__n) is outside Nushell's exact 64-bit signed integer range"} }; $__n | into int } else { error make --unspanned {msg: $"expected int, got ($__t)"} } } } } | update since {|row| if $row.since == null { null } else { $row.since | into datetime } } | update link {|row| if $row.link == null { null } else { $row.link | update latency {|row| if $row.latency == null { null } else { $row.latency | do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { let __p = ($__n * 1000000.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) { error make --unspanned {msg: $"numeric count overflows i64: ($__n)"} }; $__n } } else { $__n } } | into duration --unit ms } } } } } }
}
