#!/usr/bin/env nus
#USAGE about "Write the Usage spec of the Git on PATH, from the option tables that its commands print"
#USAGE flag "--out <file>" required=#true help="Where to write the spec"

# Git's commands print `--help-all` from the same tables that they parse their options with.
# These take more than their table says: options of `git log`, of `git diff` or of a command they run.
# Like the commands without a table, they stay as `^git` runs them.
const PARTIAL = [
    annotate backfill bisect blame bundle checkout--worker difftool fast-export format-patch
    last-modified reflog replay shortlog show submodule--helper whatchanged
]
# Two print a table only for some of their arguments.
const ASKED = {config: [config --get], diff: [diff --no-index]}
# Values that are a number, for `--depth 1` as well as `--depth $depth`.
const NUMBERS = [n number num depth count]
# Values that name something on this machine, where Nushell expands `~` as in a call of `^git`.
const PATHS = [file path dir directory template-directory gitdir]
# A similarity such as `50%` is not, though the table says `<n>`.
const SIMILARITY = [break-rewrites find-copies find-renames]

def node [name: string, args: list<any>, props: record = {}, children: list<any> = []]: nothing -> record {
    {name: $name, args: $args, props: $props, children: $children}
}

# What Git prints, on either stream and whatever its exit code is.
def --wrapped said [...words: string]: nothing -> string {
    let ran = ^git ...$words | complete
    $ran.stdout + $ran.stderr
}

# The options of a table: `    -t, --[no-]tags       limit to tags`. The help starts at column 26,
# on the next line when the option reaches it, and goes on there when it has more lines.
def options []: string -> list<record> {
    $in
    | lines
    | reduce --fold [] {|line, found|
        if $line =~ '^ {26}\S' and ($found | is-not-empty) {
            let last = $found | last
            $found | drop | append ($last | update help { append ($line | str trim) })
        } else if $line =~ '^ {4}-' {
            $found | append (if $line =~ '^.{24}  \S' {
                {option: ($line | str substring 4..24 | str trim), help: [($line | str substring 26..)]}
            } else {
                {option: ($line | str trim), help: []}
            })
        } else {
            $found
        }
    }
    | each {|row|
        $row.option
        | parse --regex '^(?:-(?<short>[^-\s\[<,]))?(?:, )?(?:--(?<negatable>\[no-\])?(?<long>[A-Za-z0-9][A-Za-z0-9-]*))?(?<value>.*)$'
        | insert help ($row.help | str join " ")
    }
    | flatten
}

# The flags of one option. `-NUM` is a number and no option, and Nushell keeps `-h` for its help.
def flags [option: record, names: list<string>]: nothing -> list<record> {
    let short = if ($option.short | is-empty) or $option.short == h { null } else { $"-($option.short)" }
    let long = if ($option.long | is-empty) { null } else { $"--($option.long)" }
    let spelling = [$short $long] | compact | str join " "
    if ($spelling | is-empty) or $option.value =~ '^[A-Za-z]' { return [] }
    let help = if ($option.help | is-empty) { {} } else { {help: $option.help} }
    # `--no-contains <commit>` has a line of its own, where it takes a value.
    let negation = if ($option.negatable | is-not-empty) and $"no-($option.long)" not-in $names { $"--no-($option.long)" }

    # `-n[<n>]` takes its value in the same word, which no Usage flag can say. It is the bare `-n` here.
    if ($option.value | is-empty) or $option.value =~ '^\[[^=]' {
        return [(node flag [$spelling] (if $negation != null { {negate: $negation} } else { {} } | merge $help))]
    }
    let word = $option.value | str replace --all --regex '[^A-Za-z0-9]+' "-" | str trim --char "-" | default --empty value
    let type = if $word in $NUMBERS and $option.long not-in $SIMILARITY { "oneof<int, string>" } else if $word in $PATHS { "path" } else { "string" }
    let flag = if $option.value starts-with "[=" {
        node flag [$spelling] ({value_optional: true, require_equals: true} | merge $help) [(node arg [{value: $"[($word)]", type: $type}])]
    } else {
        # The table doesn't say whether several add up or the last one counts, so that is left to Git.
        node flag [$spelling] ({var: true} | merge $help) [(node arg [{value: $"<($word)>", type: $type}])]
    }
    [$flag] | append (if $negation != null { node flag [$negation] {help: $"Undo ($long)"} })
}

# The command that `git ...$words` runs.
def command [words: list<string>, help: string, subcommands: list<record> = []]: nothing -> record {
    let name = $words | last
    let options = said ...($ASKED | get --optional $name | default $words) --help-all | options
    let names = $options.long | compact
    let flags = $options | each {|option| flags $option $names } | flatten | uniq-by args
    let synopsis = said ...$words -h | split row "\n\n" | first
    # A glob is what Nushell makes of the words of `^git`: `~` and `*.md` are expanded and a URL is left alone.
    # `true` is none, as in `git config set core.bare true`.
    # Some commands take every word after the first operand for one too, so the options go before it.
    let operands = node arg [{value: "[args]...", type: "oneof<glob, bool>"}] {double_dash: preserve}
    node cmd [$name] (if ($help | is-empty) { {} } else { {help: $help} }) [
        (node long_help [($"($help)\n\n($synopsis)" | str trim)])
        ...$flags
        $operands
        ...$subcommands
    ]
}

$env.LC_ALL = "C"
let out = $usage.flags.out | path expand
# Some commands print their options only in a repository.
let repository = mktemp --directory
cd $repository
^git init --quiet

let help = said help --all --no-external-commands --no-aliases
| parse --regex '(?m)^ {3}(?<name>\S+) +(?<help>\S.*)$'
| transpose --header-row --as-record
let tables = said --list-cmds=parseopt | split row --regex '\s+' | append ($ASKED | columns) | where $it not-in $PARTIAL
let commands = said --list-cmds=main | lines | uniq | par-each --keep-order {|name|
    if $name in $tables {
        let subcommands = said $name --git-completion-helper | split row --regex '\s+' | where $it =~ '^[a-z]'
        command [$name] ($help | get --optional $name | default "") ($subcommands | each {|word| command [$name $word] "" })
    } else {
        # `nus check` knows a hidden command, and the module leaves it to `^git`.
        node cmd [$name] {hide: true}
    }
}

# The options before the command are the root's alone, since `git status -C dir` isn't `git -C dir status`.
let root = said --help
| split row "\n\n"
| first
| parse --regex '(?<![\w-])(?<name>--?[A-Za-z][A-Za-z-]*)'
| get name
| uniq
| where $it not-in [-h --help]
| each {|name| node flag [$name] }
let version = said --version | parse --regex '(?<version>\d+\.\d+\.\d+)' | get 0.version
cd /
rm --recursive $repository

let spec = [(node name [git]) (node bin [git]) (node version [$version]) (node about ["The stupid content tracker"]) ...$root ...$commands]
| to kdl --format nodes
$"// @generated by packages/git/spec.nu from the options that Git ($version) prints\n($spec)\n" | save --force $out
print $"($out): Git ($version), with the options of ($commands | where ($it.props.hide? | is-empty) | length) commands"
