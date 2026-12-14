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
    let list = ($place.shape | str starts-with "list<") and ($words | last | str starts-with "[")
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
