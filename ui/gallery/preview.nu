use nus
use http-nu/html *
use icons.nu icon
use fixtures.nu

def snippet [title: string, value: string] {
    DIV {class: "code-block"} [
        (DIV {class: "source-name"} $title)
        (PRE (CODE $value))
    ]
}

export def sources [story: record] {
    $story.suite.sources | each {|source| snippet $source.name $source.text }
}

export def example [story: record] {
    DIV [
        (snippet $"($story.case.name).nuon" $story.case.raw)
        (if $story.case.steps != null { snippet "Expected behavior" $story.case.steps })
    ]
}

def render-values [value: any] {
    if ($value | describe -d | get type) == list and ($value | is-not-empty) and ($value | all {|v| ($v | describe -d | get type) == record }) {
        let keys = ($value | columns)
        return (DIV {class: "scroll"} (TABLE [
            (THEAD (TR ($keys | each {|k| TH $k })))
            (TBODY ($value | each {|row| TR ($keys | each {|k| TD ($row | get -o $k | to nuon) }) }))
        ]))
    }
    PRE (CODE ($value | to nuon -i 2))
}

# This is fixture evidence. Editing the form never invokes its underlying command.
def recorded [story: record] {
    let case = $story.case.example
    let cmd = $story.case.command
    [
        (if $story.case.behavior != null {
            SECTION {class: "card sample", aria-label: "Expected behavior"} [
                (H2 "Expected behavior")
                ...(fixtures examples $story.case | each {|step|
                    let href = if $step.draft == null { $story.case.href } else {
                        (nus ui permalink $"($story.case.href)/edit" $step.draft).url
                    }
                    DETAILS [
                        (SUMMARY $step.title)
                        (render-values $step.expect)
                        (if $href != null { A {href: $href, class: "example-link"} "Open this state" })
                    ]
                })
            ]
        })
        (if $story.case.original != null {
            DETAILS {class: "card sample", aria-label: "Original invocation"} [
                (SUMMARY "Original invocation")
                (H2 "Original argv")
                (render-values $story.case.original.argv)
                (H2 "Original explanation")
                (render-values $story.case.original.report)
            ]
        })
        (if "output" in $case or "error" in $case or "stdout" in $case {
            SECTION {class: "card sample"} [
                (H2 (if "error" in $case { "Expected error" } else { "Expected output" }))
                (if "error" in $case { PRE $case.error } else if "output" in $case { render-values $case.output })
                (if "stdout" in $case { DETAILS [(SUMMARY "Recorded stdout") (PRE $case.stdout)] })
            ]
        })
        (if "complete" in $case {
            SECTION {class: "card sample"} [
                (H2 "Expected completions")
                (CODE $case.complete.line)
                (render-values $case.complete.expect)
            ]
        })
        (if $cmd.output? != null {
            DETAILS {class: "card sample"} [(SUMMARY "Declared output type") (PRE $cmd.output)]
        })
    ] | compact
}

def words [bin: string, argv: list] {
    CODE {id: "argv", role: status, aria-label: "Command line"} [
        (B $bin)
        ...($argv | each {|w|
            let text = if $w =~ '^[a-zA-Z0-9_@./=,:+-]+$' { $w } else { $w | to json -r }
            SPAN {class: (if $w =~ '^-' { "option" } else { "arg" })} (" " + $text)
        })
    ]
}

export def failure [msg: string] {
    SECTION {id: "result", class: "problem", role: alert} [(STRONG "Check the draft") (P $msg)]
}

export def result [story: record, state: record] {
    let report = $state.report
    let warn = $state.status in ["Needs input" Offline Rejected]
    let attrs = {id: "result", aria-labelledby: "arguments-heading", aria-live: polite}
    let section = if $state.link.url != null { $attrs | insert data-link $state.link.url } else { $attrs }
    SECTION $section [
        (DIV {class: "result-heading"} [
            (H2 {id: "arguments-heading"} (if $state.limitation == null { "Arguments" } else { "Original arguments" }))
            (SPAN {class: (if $warn { "status warn" } else { "status" })} [
                (icon (if $warn { "alert" } else { "check" })) $state.status
            ])
        ])
        (if $state.limitation != null {
            P {class: "notice"} [(STRONG "Read-only. ") $state.limitation]
        })
        (if $state.link.reason != null { P {role: alert, class: "notice"} $state.link.reason })
        (if $state.argv != null {
            DIV {class: "command-line"} [
                (words $story.suite.bin $state.argv)
                (BUTTON {type: button, id: "copy", title: "Copy arguments", aria-label: "Copy arguments"} (icon copy))
            ]
        })
        (if $story.suite.id == gallery and $state.status == Bound and $report.usage.cmd == [] and $state.link.url != null {
            A {class: "example-link", href: (nus ui permalink "/" $state.draft).url} "Open this selection"
        })
        ...($state.problems | each {|problem|
            P {class: issue, data-field: $problem.key, data-index: ($problem.index | into string)} [
                (CODE $problem.key) " " (SPAN $problem.message)
            ]
        })
        ...($state.pending | each {|issue| P {class: issue} ($issue | into string) })
        (if ($state.issues | is-not-empty) {
            let errors = ($state.issues | each {|issue| P {class: issue} ($issue | into string) })
            if ($state.problems | is-empty) { DIV $errors } else {
                DETAILS {id: diagnostics, data-preserve-attr: "open"} [(SUMMARY "Additional diagnostics") ...$errors]
            }
        })
        (if $report.usage? != null {
            DETAILS {id: binding, data-preserve-attr: "open"} [(SUMMARY "Bound $usage") (render-values $report.usage)]
        } else if ($report.values? | is-not-empty) {
            DETAILS {id: binding, data-preserve-attr: "open"} [(SUMMARY "Parsed values") (render-values ($report.values | select name value origins))]
        })
        (if $report.origins? != null {
            DETAILS {id: origins, data-preserve-attr: "open"} [(SUMMARY "Value origins") (render-values $report.origins)]
        })
        (if $report != null {
            DETAILS {id: trace, data-preserve-attr: "open"} [(SUMMARY "Parser trace") (render-values $report.tokens)]
        })
    ]
}

export def canvas [story: record, state: record, paths: list] {
    let cmd = $story.case.command
    let name = ([$story.suite.bin ...($cmd.path? | default [])] | str join " ")
    let endpoint = $"($story.case.href)/preview"
    # Only the gallery's own provider is trusted. Its choices are already
    # available in the catalog, including when inspecting the gallery itself.
    let widgets = if $story.suite.id == gallery and $cmd.path == [] {
        {fixture: {|f| nus ui control ($f | update options $paths) }}
    } else { {} }
    let attrs = (nus ui form-attrs $story.revision null | merge {
        id: "preview-form", action: $endpoint, autocomplete: off
        'data-on:input__debounce.180ms': 'el.requestSubmit()'
    })
    [
        (ARTICLE {class: "card command"} [
            (HEADER {class: "intro"} [
                (SPAN {class: "terminal"} (icon terminal))
                (DIV [(H1 $name) (if $cmd.about? != null { P $cmd.about })])
            ])
            (if $state.draft != null {
                if ($cmd.positionals ++ $cmd.flags | is-empty) {
                    P {class: "no-args"} "This command has no editable arguments."
                } else {
                    nus ui form $cmd $state.draft --attrs $attrs --widgets $widgets
                }
            })
            (result $story $state)
        ])
        ...(recorded $story)
    ]
}
