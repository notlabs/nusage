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

# A tool with text outputs no reader covers: each declares the pipeline that decodes it
export def main []: nothing -> string {
    ^wc ...(nus argv [] {})
}

# List things, one per line as `name size`
@usage 'output ("table<name: string, size: filesize>")"text" default=#true {
    nusage-decode "lines | parse \"{name} {size}\""
}'
export def "wc ls" []: nothing -> table<name: string, size: filesize> {
    ^wc ls ...(nus argv [] {}) | lines | parse "{name} {size}" | into filesize size
}

# Disk use, one per line as `size path`
@usage 'output ("table<size: filesize, path: string>")"text" default=#true {
        nusage-decode "detect columns --no-headers | rename size path"
    }'
export def "wc du" []: nothing -> table<size: filesize, path: string> {
    ^wc du ...(nus argv [] {}) | detect columns --no-headers | rename size path | into filesize size
}
