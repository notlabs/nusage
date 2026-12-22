# A single task can declare an output contract. Keep the original argument list for
# every other invocation. ^mise always calls the executable directly.
def __nus_decode_mise_output [output: record, data: string] {
    let use_plugin = (which "nus mise-output" | where type == plugin | is-not-empty)
    if ($output.pipeline? != null) {
        if ($output.schema? != null) {
            let json_text = ($data | ^$nu.current-exe -n --stdin -c $"($output.pipeline) | to json --raw")
            let req = {schema: $output.schema, lines: ($output.objects? | default false), text: $json_text}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        } else {
            $data | ^$nu.current-exe -n --stdin -c $"($output.pipeline) | to nuon" | from nuon
        }
    } else if ($output.format? == null) {
        $data
    } else if ($output.schema? != null) {
        if $output.format == "json" or $output.format == "nuon" {
            let req = {schema: $output.schema, format: $output.format, lines: ($output.objects? | default false), text: $data}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        } else {
            let parsed = (match $output.format {
                yaml => { $data | from yaml }
                csv => { $data | from csv --infer }
                tsv => { $data | from tsv --infer }
                xml => { $data | from xml }
                toml => { $data | from toml }
                _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
            })
            let req = {schema: $output.schema, lines: ($output.objects? | default false), value: $parsed}
            if $use_plugin {
                $req | nus mise-output --decode
            } else {
                $req | to json -r | ^$__nus_reader mise-output --decode | from nuon
            }
        }
    } else {
        match $output.format {
            json if ($output.objects? | default false) => { $data | from json --objects --strict }
            json => { $data | from json --strict }
            yaml => { $data | from yaml }
            csv => { $data | from csv --infer }
            tsv => { $data | from tsv --infer }
            xml => { $data | from xml }
            toml => { $data | from toml }
            nuon => { $data | from nuon }
            _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
        }
    }
}

export def --wrapped "mise run" [...words] {
    # Let Nu apply external argument quoting and glob expansion just as it does for ^mise.
    let output = if (which "nus mise-output" | where type == plugin | is-not-empty) {
        let expanded = ($words | each {|w|
            if ($w | describe) == "glob" {
                let matches = (try { glob ($w | into string) | sort } catch { [] })
                if ($matches | is-not-empty) {
                    $matches | each {|p| try { $p | path relative-to $env.PWD } catch { $p } }
                } else {
                    [($w | into string)]
                }
            } else {
                [($w | into string)]
            }
        } | flatten)
        nus mise-output -- ...$expanded
    } else if (($__nus_reader | path type) == "file") or (which --all $__nus_reader | where type == external | is-not-empty) {
        ^$__nus_reader mise-output -- ...$words | from json --strict
    } else {
        null
    }
    if $output == null {
        $in | ^mise run ...$words
    } else if ($output.typed_errors? | default false) {
        let res = ($in | ^mise run ...$output.argv | complete)
        if $res.exit_code == 0 {
            if ($res.stderr | is-not-empty) {
                print --stderr --no-newline $res.stderr
            }
            let decoded = (__nus_decode_mise_output $output $res.stdout)
            {_tag: "Ok", value: $decoded}
        } else if $res.exit_code == 3 {
            let envelopes = (
                $res.stderr
                | lines
                | reverse
                | each {|line|
                    let trimmed = ($line | str trim)
                    if ($trimmed | is-empty) {
                        null
                    } else {
                        let rec = (try { $trimmed | from json --strict } catch { try { $trimmed | from nuon } catch { null } })
                        if (($rec | describe | str starts-with "record") and (($rec._tag? | default "") == "Err") and ("error" in $rec)) {
                            $rec
                        } else {
                            null
                        }
                    }
                }
                | compact
            )
            if ($envelopes | is-not-empty) {
                $envelopes.0
            } else {
                if ($res.stderr | is-not-empty) {
                    print --stderr --no-newline $res.stderr
                }
                error make --unspanned {msg: $"mise task exited with code ($res.exit_code)"}
            }
        } else {
            if ($res.stderr | is-not-empty) {
                print --stderr --no-newline $res.stderr
            }
            error make --unspanned {msg: $"mise task exited with code ($res.exit_code)"}
        }
    } else {
        # Capture stdout alone. A failed task stops here, before any decoder runs.
        let data = ($in | ^mise run ...$output.argv)
        __nus_decode_mise_output $output $data
    }
}
