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
    if ($text =~ '(?:\d{16}|[.\d][eE]|\d\.)') {
        let stripped = ($text | str replace --all --regex '"(?:\\.|[^"\\])*"' '""')
        for row in ($stripped | parse --regex '(?<![.\dEe+-])(?<n>-?(?:\d+\.\d+[eE][+-]?\d+|\d+\.\d+|\d+[eE][+-]?\d+|\d{19,}))(?![.\dEe])') {
            let tok = $row.n
            if ($tok !~ '[.eE]') {
                if (try { ($tok | into int | into string) != $tok } catch { true }) {
                    error make --unspanned {msg: $"JSON integer ($tok) is outside Nushell's exact 64-bit signed integer range"}
                }
            } else {
                let f = (try { $tok | into float } catch { null })
                if $f == null or (($f | into string) in ["NaN", "inf", "-inf"]) {
                    error make --unspanned {msg: $"JSON number ($tok) overflows IEEE-754 float64"}
                }
                let body = ($tok | str trim --left --char "-")
                let ep = ($body | split row --regex '[eE]')
                let mp = ($ep.0 | split row ".")
                let frac = ($mp | get --optional 1 | default "")
                let raw_digits = ($"($mp.0)($frac)" | str trim --left --char "0")
                if ($raw_digits | is-not-empty) {
                    let digits = ($raw_digits | str trim --right --char "0")
                    let tz = ($raw_digits | str length) - ($digits | str length)
                    let raw_exp = if ($ep | length) > 1 {
                        let neg_exp = ($ep.1 | str starts-with "-")
                        let abs_exp = ($ep.1 | str trim --left --char "-" | str trim --left --char "+" | str trim --left --char "0")
                        if ($abs_exp | is-empty) {
                            0
                        } else {
                            let mag = (try { $abs_exp | into int } catch { 1000000000 })
                            if $neg_exp { -$mag } else { $mag }
                        }
                    } else { 0 }
                    let exp = $raw_exp - ($frac | str length) + $tz
                    if $exp < 0 {
                        if (($f mod 1 | into string) in ["0", "-0"]) {
                            error make --unspanned {msg: $"JSON number ($tok) loses fractional precision in IEEE-754 float64"}
                        }
                    } else {
                        mut exact = ($exp <= 22)
                        if $exact {
                            mut m = 0
                            if ($digits | str length) <= 18 {
                                $m = ($digits | into int)
                                while ($m mod 2) == 0 { $m = ($m // 2) }
                            } else {
                                mut chunks = []
                                mut rem = $digits
                                while ($rem | str length) > 9 {
                                    let cut = ($rem | str length) - 9
                                    $chunks = ([($rem | str substring $cut.. | into int)] | append $chunks)
                                    $rem = ($rem | str substring 0..<$cut)
                                }
                                $chunks = ([($rem | into int)] | append $chunks)
                                while (($chunks | last) mod 2) == 0 {
                                    mut carry = 0
                                    mut next = []
                                    for c in $chunks {
                                        let v = $carry * 1000000000 + $c
                                        let q = $v // 2
                                        $carry = $v mod 2
                                        if ($next | is-not-empty) or $q > 0 {
                                            $next = ($next | append $q)
                                        }
                                    }
                                    $chunks = $next
                                }
                                if ($chunks | length) > 2 {
                                    $exact = false
                                } else if ($chunks | length) == 2 {
                                    $m = $chunks.0 * 1000000000 + $chunks.1
                                } else {
                                    $m = $chunks.0
                                }
                            }
                            if $exact {
                                if $m > 9007199254740991 {
                                    $exact = false
                                } else {
                                    for _ in 0..<$exp {
                                        if $m > 1801439850948198 { $exact = false; break }
                                        $m = $m * 5
                                    }
                                    if $m > 9007199254740991 { $exact = false }
                                }
                            }
                        }
                        if not $exact {
                            error make --unspanned {msg: $"JSON number ($tok) loses integer precision in IEEE-754 float64"}
                        }
                    }
                }
            }
        }
    }
    $text | do $decode
}
