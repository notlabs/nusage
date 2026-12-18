use http-nu/html *
use http-nu/datastar SCRIPT-DATASTAR
use nus
use icons.nu icon
use preview.nu

def label [s: string] {
    $s | str replace -a "-" " " | str capitalize
}

def action [id: string, glyph: string, title: string] {
    BUTTON {id: $id, type: button, title: $title, aria-label: $title} (icon $glyph)
}

def folder [suite: record, selected: any, expand: bool] {
    let name = (label ($suite.id | str replace -r '^(binary|http)-' ""))
    DETAILS {class: suite, open: ($expand or $selected.suite?.id? == $suite.id)} [
        (SUMMARY [(icon right) (icon folder) (SPAN $name) (SMALL ($suite.cases | length | into string))])
        (DIV {class: cases} ($suite.cases | each {|c|
            let attrs = {href: $c.href}
            A (if $c.href == $selected.case?.href? { $attrs | insert aria-current page } else { $attrs }) [
                (icon story) (SPAN (label $c.name))
            ]
        }))
    ]
}

export def tree [page: record] {
    let expand = ($page.search | is-not-empty) or ($page.path != null and $page.path !~ '/')
    NAV {id: fixtures, aria-label: Fixtures} [
        ...($page.choices | group-by category | transpose title suites | each {|group|
            SECTION [
                (H2 $group.title)
                ...($group.suites | each {|s| folder $s $page.story $expand })
            ]
        })
        (if ($page.choices | is-empty) { P {id: empty} "No matching fixtures" })
    ]
}

def sidebar [page: record, model: record] {
    let field = (nus ui field $model.command $model.draft search)
    let scope = if $page.path != null and $page.path !~ '/' { $page.path }
    let current = ($page.path | default $page.story?.case?.path?)
    let url = if $current == null or $scope != null { "/search" } else { "/search?" + ({fixture: $current} | url build-query) }
    ASIDE {id: sidebar} [
        (A {href: "/", class: brand} [(SPAN (icon stack)) "Usage Gallery"])
        (FORM {class: search, role: search, action: "/", method: get,
            'data-on:input__debounce.120ms': ("@get('" + $url + "', {contentType:'form'})")} [
            (icon search)
            (if $scope != null { INPUT {type: hidden, name: fixture, value: $scope} })
            (INPUT {id: filter, name: $field.param.key, type: search, value: $field.value, title: $field.param.doc,
                placeholder: "Find a fixture…", aria-label: "Find a fixture", autocomplete: off, maxlength: "4096"})
            (KBD "/")
        ])
        (tree $page)
        (FOOTER [
            (A {href: "/f/gallery/browse"} "Inspect gallery command")
            (CODE $env.UI_NUS_VERSION)
        ])
    ]
}

def topbar [catalog: list, story: record] {
    let links = ($catalog | each { $in.cases.href } | flatten | append $story.case.href | uniq)
    let i = ($links | enumerate | where item == $story.case.href | get 0.index)
    let prev = ($links | get (($i + ($links | length) - 1) mod ($links | length)))
    let next = ($links | get (($i + 1) mod ($links | length)))
    HEADER {class: topbar} [
        (action toggle panel "Toggle sidebar")
        (NAV {class: crumb, aria-label: Breadcrumb} [
            (A {href: "/"} "All fixtures")
            (icon right)
            (A {href: $"/f/($story.suite.id)"} (label $story.suite.id))
            (icon right)
            (STRONG {aria-current: page} (label $story.case.name))
        ])
        (A {href: $prev, id: prev, title: "Previous case", aria-label: "Previous case"} (icon left))
        (A {href: $next, id: next, title: "Next case", aria-label: "Next case"} (icon right))
        (BUTTON {id: share, type: button, title: "Copy a link including edits", aria-label: "Copy link"} [(icon link) (SPAN "Copy link")])
    ]
}

def toolbar [story: record, views: list] {
    DIV {class: toolbar} [
        ...($views | each {|name|
            LABEL {for: $"show-($name)"} [(icon (if $name == case { "file" } else { $name })) (label $name)]
        })
        (DIV {class: sizes} [
            (action desktop desktop "Full width")
            (action mobile mobile "Phone width")
        ])
        (A {href: $story.case.href, class: reset, title: "Restore fixture values", aria-label: "Reset"} [(icon reset) (SPAN "Reset")])
    ]
}

export def page [page: record, model: record, state: any] {
    let story = $page.story
    let field = (nus ui field $model.command $model.draft view)
    HTML {lang: en} [
        (HEAD [
            (META {charset: "utf-8"})
            (META {name: "color-scheme", content: "light dark"})
            (META {name: viewport, content: "width=device-width, initial-scale=1"})
            (TITLE (if $story == null { "Usage Gallery" } else { $"(label $story.case.name) · (label $story.suite.id) · Usage Gallery" }))
            (LINK {rel: stylesheet, href: "/gallery.css"})
            (SCRIPT-DATASTAR)
            (SCRIPT {type: module, src: "/gallery.js"})
        ])
        (BODY [
            (sidebar $page $model)
            (if $story == null {
                MAIN [(HEADER {class: topbar} [(action toggle panel "Toggle sidebar") (A {href: "/"} "All fixtures")])
                    (DIV {class: workspace} (H1 "No matching fixtures"))]
            } else { MAIN [
                (topbar $page.choices $story)
                ...($field.options | each {|name|
                    INPUT {type: radio, class: tab, name: $field.param.key, id: $"show-($name)", value: $name, checked: ($name == $page.view)}
                })
                (toolbar $story $field.options)
                (DIV {class: workspace} [
                    (DIV {id: preview} (preview canvas $story $state $model.paths))
                    (DIV {id: source} (preview sources $story))
                    (DIV {id: case} (preview example $story))
                ])
            ] })
            (DIV {role: status, id: toast})
        ])
    ]
}
