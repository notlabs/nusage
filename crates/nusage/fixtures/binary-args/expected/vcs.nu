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

# A version control system whose JSON is a template's, as jj's is
@usage 'flag "-R --repository <REPOSITORY>" help="Where to work" global=#true'
export def main [
    --repository (-R): string,  # Where to work
]: nothing -> string {
    ^vcs ...(nus argv [] {--repository: $repository})
}

# Show revisions
@usage 'flag "-r --revision <REVSETS>" var=#true help="Which revisions to show"'
@usage 'flag "-T --template <TEMPLATE>" help="Render each revision with this"'
@usage 'flag "-G --no-graph" help="A flat list, not a graph"'
@usage 'flag "-n --limit" help="At most this many revisions" { arg (int)"<LIMIT>" }'
@usage 'arg "[FILESETS]..." help="Only revisions touching these"'
@usage 'output "text" default=#true'
@usage 'output "json" framing="jsonl" {
        schema #"{"type": "object", "required": ["commit_id", "author"], "properties": {"commit_id": {"type": "string"}, "author": {"type": "object", "required": ["name", "timestamp"], "properties": {"name": {"type": "string"}, "timestamp": {"type": "string", "format": "date-time"}}}}}"#
    }'
export def "vcs log" [
    ...filesets: string,            # Only revisions touching these
    --repository (-R): string,      # Where to work
    --revision (-r): list<string>,  # Which revisions to show
    --limit (-n): int,              # At most this many revisions
]: nothing -> table<commit_id: string, author: record<name: string, timestamp: datetime>> {
    let text = ^vcs log --no-graph --template "json(self) ++ \"\\n\"" ...(nus argv [...$filesets] {--repository: $repository, --revision: $revision, --limit: ([$limit] | compact)})
    nus decoded $text "{\"type\":\"object\",\"required\":[\"commit_id\",\"author\"],\"properties\":{\"commit_id\":{\"type\":\"string\"},\"author\":{\"type\":\"object\",\"required\":[\"name\",\"timestamp\"],\"properties\":{\"name\":{\"type\":\"string\"},\"timestamp\":{\"type\":\"string\",\"format\":\"date-time\"}}}}}" { from json --objects | each --keep-empty { into datetime author.timestamp } } --lines
}

# Show how a change evolved
@usage 'flag "-T --template <TEMPLATE>" help="Render each entry with this"'
@usage 'flag "-G --no-graph" help="A flat list, not a graph"'
@usage 'output "json" framing="jsonl" {
        schema #"{"type": "object", "required": ["commit_id", "operation"], "properties": {"commit_id": {"type": "string"}, "operation": {"anyOf": [{"type": "object", "required": ["time"], "properties": {"time": {"type": "object", "required": ["start"], "properties": {"start": {"type": "string", "format": "date-time"}}}}}, {"type": "null"}]}}}"#
    }'
export def "vcs evolog" [
    --repository (-R): string,  # Where to work
]: nothing -> table<commit_id: string, operation: oneof<record<time: record<start: datetime>>, nothing>> {
    let text = ^vcs evolog --no-graph --template "json(self) ++ \"\\n\"" ...(nus argv [] {--repository: $repository})
    nus decoded $text "{\"type\":\"object\",\"required\":[\"commit_id\",\"operation\"],\"properties\":{\"commit_id\":{\"type\":\"string\"},\"operation\":{\"anyOf\":[{\"type\":\"object\",\"required\":[\"time\"],\"properties\":{\"time\":{\"type\":\"object\",\"required\":[\"start\"],\"properties\":{\"start\":{\"type\":\"string\",\"format\":\"date-time\"}}}}},{\"type\":\"null\"}]}}}" { from json --objects | each --keep-empty { update operation {|row| if $row.operation == null { null } else { $row.operation | into datetime time.start } } } } --lines
}
