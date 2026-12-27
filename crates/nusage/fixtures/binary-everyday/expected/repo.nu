alias "attr usage" = echo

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

# Run a command for its output, and fail with what the command said when it fails.
# Nushell's own error has only the exit code, since stderr went to the terminal. Here
# `tee` shows stderr as it arrives and `complete` keeps a copy for the error.
def "nus output" [
    command: string  # The command as an error names it.
    run: closure
]: any -> any {
    # At a prompt the person sees stderr, so the command keeps the terminal for its colors and
    # progress bars, and a failure is Nushell's own error.
    if $nu.is-interactive {
        let out = do $run
        $out
    } else {
        let ran = do $run | tee --stderr { print --stderr --raw --no-newline } | complete
        if $ran.exit_code != 0 { nus failed $command $ran }
        # A captured external loses its last newline, as in `let text = ^command`.
        if ($ran.stdout | describe) == string {
            $ran.stdout | str replace --regex '\r?\n\z' ""
        } else {
            $ran.stdout
        }
    }
}

# The error of a command that `complete` collected: what it said on stderr, and its exit code
# in `$err.details.code`, as only Nushell's own error for an external can have an `exit_code`.
def "nus failed" [command: string, ran: record]: nothing -> error {
    let said = $ran.stderr | ansi strip | str trim
    let why = if $ran.exit_code < 0 {
        $"`($command)` was stopped by signal (0 - $ran.exit_code)"
    } else {
        $"`($command)` exited with code ($ran.exit_code)"
    }
    let code = $"nus::exit::($ran.exit_code)"
    error make --unspanned (if ($said | is-empty) {
        {msg: $why, code: $code}
    } else {
        {msg: $said, code: $code, help: $why}
    })
}

# A version control system, called the way people call one
@usage 'version "1.2.0"'
@usage 'flag "-R --repository <REPOSITORY>" help="Where to work" global=#true'
@usage 'flag "-p --paginate" help="Page what the command prints"'
@usage 'nusage-forward "--help" "-h" "help" "--version" "-V" "--paginate" "-p" "debug" bin="repo"'
export def --wrapped main [
    ...rest,                    # Anything else `repo` accepts
    --repository (-R): string,  # Where to work
] {
    ^repo ...(nus argv [] {--repository: $repository}) ...$rest
}

# Show what changed
@usage 'alias "st"'
export def "repo status" [
    --repository (-R): string,  # Where to work
]: nothing -> string {
    ^repo status ...(nus argv [] {--repository: $repository})
}

export alias "repo st" = repo status

# Show revisions
@usage 'alias "l" "lg"'
@usage 'flag "-r --revision <REVSETS>" var=#true help="Which revisions to show"'
@usage 'flag "-n --limit" var=#true help="At most this many revisions per page" { arg (int)"<LIMIT>" }'
@usage 'flag "--json" help="Print JSON"'
@usage 'output "text" default=#true'
@usage 'output ("record<id: string>")"json" framing="json" select="--json"'
export def "repo log" [
    --repository (-R): string,                     # Where to work
    --revision (-r): oneof<string, list<string>>,  # Which revisions to show
    --limit (-n): oneof<int, list<int>>,           # At most this many revisions per page
]: nothing -> record<id: string> {
    nus output repo { ^repo log --json ...(nus argv [] {--repository: $repository, --revision: $revision, --limit: ([$limit] | flatten | compact)}) } | from json
}

export alias "repo lg" = repo log

# List files
export def "repo l" [
    --repository (-R): string,  # Where to work
]: nothing -> string {
    ^repo l ...(nus argv [] {--repository: $repository})
}

# Say what a revision is for
@usage 'flag "-m --message <MESSAGE>" var=#true help="A paragraph of the description"'
export def "repo describe" [
    --repository (-R): string,                    # Where to work
    --message (-m): oneof<string, list<string>>,  # A paragraph of the description
]: nothing -> string {
    ^repo describe ...(nus argv [] {--repository: $repository, --message: $message})
}

# Manage bookmarks
@usage 'alias "b"'
export def "repo bookmark" [
    --repository (-R): string,  # Where to work
]: nothing -> string {
    ^repo bookmark ...(nus argv [] {--repository: $repository})
}

export alias "repo b" = repo bookmark

# List bookmarks
@usage 'alias "l"'
@usage 'alias "ls" hide=#true'
@usage 'flag "--json" help="Print JSON"'
@usage 'output "text" default=#true'
@usage 'output ("table<name: string, at: datetime>")"json" framing="json" select="--json"'
export def "repo bookmark list" [
    --repository (-R): string,  # Where to work
]: nothing -> table<name: string, at: datetime> {
    nus output repo { ^repo bookmark list --json ...(nus argv [] {--repository: $repository}) } | from json | into datetime at
}

export alias "repo bookmark l" = repo bookmark list
export alias "repo bookmark ls" = repo bookmark list
export alias "repo b list" = repo bookmark list
export alias "repo b l" = repo bookmark list
export alias "repo b ls" = repo bookmark list

# Track a remote bookmark
@usage 'alias "l"'
export def "repo bookmark link" [
    --repository (-R): string,  # Where to work
]: nothing -> string {
    ^repo bookmark link ...(nus argv [] {--repository: $repository})
}

export alias "repo b link" = repo bookmark link
