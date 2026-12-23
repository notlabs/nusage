# Validate a schema-backed JSON payload before decoding so an invalid wire payload
# always raises a Defect (`error make`) and never collapses into an Ok or ExpectedFailure Result.
def "nus decoded-strict" [
    text: string
    schema: string
    decode: closure
    --lines
]: nothing -> any {
    if (plugin list --engine | any {|p| "nus validate" in $p.commands.name }) {
        let findings = try {
            if $lines {
                $text | nus validate --schema-json $schema --lines -
            } else {
                $text | nus validate --schema-json $schema -
            }
        } catch {|val_err|
            error make --unspanned {
                msg: $"the payload could not be held to its schema: ($val_err.msg)"
            }
        }
        if ($findings | is-not-empty) {
            let report = $findings
            | each {|f|
                if $f.line != null {
                    $"($f.document):($f.line):($f.path): ($f.what)"
                } else {
                    $"($f.document):($f.path): ($f.what)"
                }
            }
            | str join (char nl)
            error make --unspanned {
                msg: $"the payload does not match its schema\n($report)"
            }
        }
    } else if (which --all nus | where type == external | is-not-empty) {
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate --schema-json $schema - ...$flags | complete
        match $checked.exit_code {
            0 => {}
            1 => {
                error make --unspanned {
                    msg: $"the payload does not match its schema\n($checked.stderr | str trim)"
                }
            }
            _ => {
                error make --unspanned {
                    msg: $"the payload could not be held to its schema: nus validate exited ($checked.exit_code)\n($checked.stderr | str trim)"
                }
            }
        }
    } else {
        error make --unspanned {
            msg: "the payload could not be held to its schema: neither `nu_plugin_nus` nor `nus` on PATH is available"
        }
    }
    $text | do $decode
}
