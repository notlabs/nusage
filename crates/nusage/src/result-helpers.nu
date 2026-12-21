# Validate a schema-backed JSON payload before decoding so an invalid wire payload
# always raises a Defect (`error make`) and never collapses into an Ok or ExpectedFailure Result.
def "nus decoded-strict" [
    text: string
    schema: string
    decode: closure
    --lines
]: nothing -> any {
    if (which nus | where type == external | is-not-empty) {
        let file = mktemp --tmpdir nusage-XXXXXX.schema.json
        $schema | save --force $file
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate $file - ...$flags | complete
        rm --force $file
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
    }
    if ($text =~ '\d{19}') {
        let stripped = ($text | str replace --all --regex '"(?:\\.|[^"\\])*"' '""')
        for row in ($stripped | parse --regex '(?<![.\dEe+-])(?<n>-?\d{19,})(?![.\dEe])') {
            if (try { ($row.n | into int | into string) != $row.n } catch { true }) {
                error make --unspanned {msg: $"JSON integer ($row.n) is outside Nushell's exact 64-bit signed integer range"}
            }
        }
    }
    $text | do $decode
}
