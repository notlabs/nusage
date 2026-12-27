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
