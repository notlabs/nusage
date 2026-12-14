# Validate an encoded stdin document against its declared JSON Schema before sending it to
# the wrapped command. Schema violations always raise a Defect (`error make`), never a Result.
def "nus encoded-strict" [doc: string, schema: string, --lines]: nothing -> string {
    let file = (mktemp -t nusage-input-schema.XXXXXX.json)
    try {
        $schema | save --force $file
        let check = if $lines {
            $doc | ^nus validate --lines $file - | complete
        } else {
            $doc | ^nus validate $file - | complete
        }
        rm --force $file
        if $check.exit_code != 0 {
            error make --unspanned {msg: $"input does not match declared schema:\n($check.stderr | str trim)"}
        }
        $doc
    } catch {|err|
        rm --force $file
        error make $err
    }
}
