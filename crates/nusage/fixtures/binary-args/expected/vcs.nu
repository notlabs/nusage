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

# A binary's output decoded as the module's closure decodes it. When that fails and
# `nu_plugin_nus` is loaded or `nus` is on PATH, the output is held to the schema the spec
# declares, line by line with `--lines`, so the error names what does not match it rather
# than what failed to convert; what failed to convert follows, as the inner error.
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
        $text | do $decode
    } catch {|err|
        if (plugin list --engine | any {|p| "nus validate" in $p.commands.name }) {
            let findings = try {
                if $lines {
                    $text | nus validate --schema-json $schema --lines -
                } else {
                    $text | nus validate --schema-json $schema -
                }
            } catch {|val_err|
                $err | error make --unspanned {
                    msg: $"the output could not be held to its schema: ($val_err.msg)"
                }
            }
            if ($findings | is-empty) {
                error make $err
            }
            let report = $findings
            | each {|f|
                if $f.line != null {
                    $"($f.document):($f.line):($f.path): ($f.what)"
                } else {
                    $"($f.document):($f.path): ($f.what)"
                }
            }
            | str join (char nl)
            $err | error make --unspanned {
                msg: $"the output does not match its schema\n($report)"
            }
        }
        if (which --all nus | where type == external | is-empty) {
            error make $err
        }
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate --schema-json $schema - ...$flags | complete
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
@usage 'nusage-forward "--help" "-h" "help" bin="vcs"'
export def --wrapped main [
    ...rest,                    # Anything else `vcs` accepts
    --repository (-R): string,  # Where to work
] {
    ^vcs ...(nus argv [] {--repository: $repository}) ...$rest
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
    ...filesets: string,                           # Only revisions touching these
    --repository (-R): string,                     # Where to work
    --revision (-r): oneof<string, list<string>>,  # Which revisions to show
    --limit (-n): int,                             # At most this many revisions
]: nothing -> table<commit_id: string, author: record<name: string, timestamp: datetime>> {
    let text = nus output vcs { ^vcs log --no-graph --template "json(self) ++ \"\\n\"" ...(nus argv [...$filesets] {--repository: $repository, --revision: $revision, --limit: ([$limit] | compact)}) }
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
    let text = nus output vcs { ^vcs evolog --no-graph --template "json(self) ++ \"\\n\"" ...(nus argv [] {--repository: $repository}) }
    nus decoded $text "{\"type\":\"object\",\"required\":[\"commit_id\",\"operation\"],\"properties\":{\"commit_id\":{\"type\":\"string\"},\"operation\":{\"anyOf\":[{\"type\":\"object\",\"required\":[\"time\"],\"properties\":{\"time\":{\"type\":\"object\",\"required\":[\"start\"],\"properties\":{\"start\":{\"type\":\"string\",\"format\":\"date-time\"}}}}},{\"type\":\"null\"}]}}}" { from json --objects | each --keep-empty { update operation {|row| if $row.operation == null { null } else { $row.operation | into datetime time.start } } } } --lines
}

# Send revisions
@usage 'flag "-f --force"'
@usage 'flag "--force-with-lease" value_optional=#true require_equals=#true help="Unless the remote moved" { arg "[REF]" }'
@usage 'flag "--host" value_optional=#true require_equals=#true help="Used with --port too" { arg "[HOST]" }'
@usage 'flag "--port <PORT>"'
@usage 'flag "--abbrev" value_optional=#true require_equals=#true { arg (int)"[N]" }'
@usage 'flag "--sign" value_optional=#true help="Sign with this key" { arg "[KEY]" }'
@usage 'arg ("oneof<glob, bool>")"[args]..." double_dash="preserve"'
export def "vcs push" [
    ...args: oneof<glob, bool>,
    --repository (-R): string,                # Where to work
    --force (-f),
    --force-with-lease: oneof<bool, string>,  # Unless the remote moved (`true` for no value)
    --host: oneof<bool, string>,              # Used with --port too (`true` for no value)
    --port: string,
    --abbrev: oneof<bool, int>,               # `true` for no value
    --sign: oneof<bool, string>,              # Sign with this key (`true` for no value)
]: nothing -> string {
    ^vcs push ...(nus argv [] {
        --repository: $repository
        --force: $force
        "--force-with-lease=": (if ($force_with_lease | describe) == bool and $force_with_lease { $force_with_lease } else { ([$force_with_lease] | compact) })
        "--host=": (if ($host | describe) == bool and $host { $host } else { ([$host] | compact) })
        --port: $port
        "--abbrev=": (if ($abbrev | describe) == bool and $abbrev { $abbrev } else { ([$abbrev] | compact) })
        --sign: (if ($sign | describe) == bool and $sign { $sign } else { ([$sign] | compact) })
    } --forward [...$args])
}
