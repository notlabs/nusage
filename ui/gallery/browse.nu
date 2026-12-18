use fixtures.nu
use ../nus/ui/core.nu

def normalize [text: string] {
    $text | str lowercase | str replace -a "_" "-"
}

# A suite is a prefix of the same paths the completer offers. Search narrows
# the choices, without changing an open case or its draft.
export def resolve [catalog: list, usage: record] {
    let path = $usage.args.fixture
    let story = if $path != null { fixtures select-case $catalog $"/f/($path)" }
    let scope = if $path == null or $story != null { $catalog } else {
        $catalog | where id == $path
    }
    if ($scope | is-empty) { return null }
    if $story == null and ($usage.flags.draft != null or $usage.flags.view != preview) {
        error make {msg: "Select a suite/case first"}
    }
    let terms = (normalize ($usage.flags.search | default "") | split row -r '\s+'
        | each { str replace -r '^--' '' } | where $it != "")
    let choices = if ($terms | is-empty) { $scope } else {
        $scope | each {|s|
            let matches = ($s.cases | where {|c|
                let keys = (normalize $c.search)
                $terms | all {|term| $keys | str contains $term }
            })
            if ($matches | is-not-empty) { $s | update cases $matches }
        }
    }
    {choices: $choices, story: $story, view: $usage.flags.view, search: $usage.flags.search, path: $path, query: $usage.flags.draft}
}

# Hosts may supply ordered fields directly. A share URL is optional output.
export def preview [story: record, --draft: record<fields: list>] {
    let state = if $draft == null { $story.case.initial } else { fixtures inspect $story $draft }
    let href = $story.case.href
    let link = if $state.draft == null { {url: $href, reason: null} } else {
        core permalink $"($href)/edit" $state.draft
    }
    {fixture: $story.case.path, bin: $story.suite.bin, link: $link,
        command: $story.case.command, original: $story.case.original}
    | merge $state
}

export def main [usage: record] {
    let catalog = (fixtures load --fixture $usage.args.fixture)
    let page = (resolve $catalog $usage)
    if $page == null { error make {msg: $"Unknown fixture '($usage.args.fixture)'"} }
    let story = $page.story
    if $story == null {
        return ($page.choices | each {|s| $s.cases | each {|c|
            {fixture: $c.path, command: ([$s.bin ...($c.command.path? | default [])] | str join " "), status: $c.initial.status}
        } } | flatten)
    }
    match $page.view {
        spec => $story.suite.sources
        case => { {example: $story.case.example, behavior: $story.case.behavior} }
        preview => {
            let draft = if $page.query != null { core from-uri $"?($page.query)" }
            preview $story --draft $draft
        }
    }
}

# Interactive terminals show a table of matches or the current binding.
# Piped callers receive the entire result, including original evidence.
export def display [view: string, result: any] {
    if $view == spec { return ($result.text | str join "\n") }
    if $view == case { return ($result | to nuon -i 2) }
    if ($result | describe -d | get type) == list {
        if ($result | is-empty) { return "No matching fixtures" }
        return $result
    }
    $result | select fixture bin status argv problems issues pending limitation link
    | insert binding ($result.report.usage? | default $result.report.values?) | to nuon -i 2
}
