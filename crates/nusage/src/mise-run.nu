# A single task can declare an output contract. Keep the original argument list for
# every other invocation. ^mise always calls the executable directly.
export def --wrapped "mise run" [...words] {
    # Let Nu apply external argument quoting and conversions just as it does for ^mise.
    let output = ^$__nus_reader mise-output -- ...$words | from json --strict
    if $output == null {
        $in | ^mise run ...$words
    } else {
        # Capture stdout alone. A failed task stops here, before any decoder runs.
        let data = ($in | ^mise run ...$output.argv)
        if $output.schema != null {
            {schema: $output.schema, lines: $output.objects, text: $data}
            | to json -r | ^$__nus_reader mise-output --decode | from nuon
        } else {
            match $output.format {
                json if $output.objects => { $data | from json --objects --strict }
                json => { $data | from json --strict }
                yaml => { $data | from yaml }
                csv => { $data | from csv }
                tsv => { $data | from tsv }
                xml => { $data | from xml }
                toml => { $data | from toml }
                nuon => { $data | from nuon }
                _ => { error make {msg: $"Unsupported result reader ($output.format)"} }
            }
        }
    }
}
