# Give Playwright the same handwritten observations as the Nu tests and Case view.
let root = ($env.FILE_PWD | path dirname | path dirname | path join fixtures)
let cases = (glob ($root | path join "*" examples "*.nuon") | each {|file|
    let suite = ($file | path dirname | path dirname | path basename)
    let name = ($file | path parse | get stem)
    {path: $"/f/($suite)/($name)", example: (open $file)}
})
$env.UI_EXAMPLES = ($cases | transpose -r -d | to json -r)
$env.GALLERY_PORT = (port | into string)
^npm test
