# A binary's output decoded as the module's closure decodes it. When that fails and a `nus` is
# on PATH, the output is held to the schema the spec declares, line by line with `--lines`, so
# the error names what does not match it rather than what failed to convert; what failed to
# convert follows, as the inner error.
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
    } catch {|err|
        if (which nus | is-empty) {
            error make $err
        }
        let file = mktemp --tmpdir nusage-XXXXXX.schema.json
        $schema | save --force $file
        let flags = if $lines { [--lines] } else { [] }
        let checked = $text | ^nus validate $file - ...$flags | complete
        rm $file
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
