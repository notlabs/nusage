# Validate an encoded stdin document against its declared JSON Schema before sending it to
# the wrapped command. Schema violations always raise a Defect (`error make`), never a Result.
def "nus encoded-strict" [doc: string, schema: string, --lines]: nothing -> string {
    if (plugin list --engine | any {|p| "nus validate" in $p.commands.name }) {
        let findings = try {
            if $lines {
                $doc | nus validate --schema-json $schema --lines -
            } else {
                $doc | nus validate --schema-json $schema -
            }
        } catch {|val_err|
            error make --unspanned {msg: $"input could not be held to declared schema: ($val_err.msg)"}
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
            error make --unspanned {msg: $"input does not match declared schema:\n($report)"}
        }
        return $doc
    }
    if (which --all nus | where type == external | is-empty) {
        error make --unspanned {
            msg: "cannot validate input against declared schema: neither `nu_plugin_nus` nor `nus` on PATH is available"
        }
    }
    let check = if $lines {
        $doc | ^nus validate --lines --schema-json $schema - | complete
    } else {
        $doc | ^nus validate --schema-json $schema - | complete
    }
    if $check.exit_code != 0 {
        error make --unspanned {msg: $"input does not match declared schema:\n($check.stderr | str trim)"}
    }
    $doc
}
