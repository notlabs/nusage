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
