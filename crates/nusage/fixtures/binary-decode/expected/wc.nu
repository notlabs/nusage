alias "attr usage" = echo

# A value as an argv word: a datetime in ISO 8601, anything else as Nushell writes it.
def "nus word" []: any -> string {
    if ($in | describe --detailed | get type) == datetime {
        $in | format date "%+"
    } else {
        $in | into string
    }
}

# The argv for a wrapper's parameters: positionals in order, absent ones dropped, each
# preceded by the clause-scoped flags, then the other flags. A flag goes by its value: a
# switch once when on, a count that many times, a list once per item with its value, any
# other value once with its value; null and false add nothing.
def "nus argv" [
    positionals: list<any>, flags: record, scoped: record = {}
    --forward: list<any>  # The remaining words belong to the invoked command.
    --separate            # Its first argument requires a literal --.
]: nothing -> list<string> {
    let scoped = $scoped | nus flag-words
    let words = $positionals | compact | each { nus word }
    let instances = if ($words | is-empty) {
        $scoped
    } else {
        $words | each {|word| $scoped ++ [$word] } | flatten
    }
    let argv = $instances ++ ($flags | nus flag-words)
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
