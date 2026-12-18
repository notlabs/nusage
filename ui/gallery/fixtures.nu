# Keep discovery and binding usable in plain Nu, without an HTTP runtime.
use ../nus/ui/core.nu

const upstream = path self ../../crates/nusage/fixtures
const local = path self ../fixtures

def search-terms [cmd: any] {
    if $cmd == null { return [] }
    $cmd.flags ++ $cmd.positionals | each {|p|
        [
            $p.key $p.usage_name $p.usage?.negate?
            ...($p.usage?.long? | default [] | each {|name| $"--($name)" })
            ...($p.usage?.short? | default [] | each {|name| $"-($name)" })
        ] | compact | uniq
    } | flatten
}

# The completion provider only needs names. It never binds or runs a case.
def discover [root: path] {
    let suites = ([$root $local] | each {|base| glob ($base | path join "*" cases) }
        | flatten | each {|cases|
            let dir = ($cases | path dirname)
            let id = ($dir | path basename)
            let examples = ($local | path join $id examples)
            let names = ([(glob ($cases | path join '*.nuon')) (glob ($examples | path join '*.nuon'))]
                | flatten | path parse | get stem | uniq | sort)
            let cases = ($names | each {|name| {name: $name, path: $"($id)/($name)"} })
            {id: $id, dir: $dir, examples: $examples, cases: $cases}
        } | sort-by id)
    if ($suites.id | uniq | length) != ($suites | length) {
        error make {msg: "Use a unique directory name for each fixture suite"}
    }
    $suites
}

export def paths [catalog?: list] {
    let suites = if $catalog == null { discover $upstream } else { $catalog }
    $suites | each {|s| [$s.id ...$s.cases.path] } | flatten
}

# No request chooses a source path. Only discover supplies directories.
def suite [entry: record] {
    let dir = $entry.dir
    let id = $entry.id
    let kdl = (glob ($dir | path join "*.usage.kdl") | get -o 0)
    let script = ($dir | path join script.nu)
    let source = if $kdl != null { $kdl } else if ($script | path exists) {
        $script
    } else {
        glob ($dir | path join "*" mod.nu) | first | path dirname
    }
    let overlay = (glob ($dir | path join "*.overlay.kdl") | get -o 0)
    let http = (glob ($dir | path join "*.http.kdl") | get -o 0)
    let nus = ($env.UI_NUS? | default "nus")
    let model = (core model $nus $source --overlay $overlay --http $http)
    let opts = if $overlay == null { [] } else { [--overlay $overlay] }
    let spec = (^$nus spec $source ...$opts)
    let category = if $http != null { "HTTP" } else if $kdl != null { "Binaries" } else { "Scripts" }
    let adapter = {
        nus: $nus, bin: $model.bin, spec: $spec
        script: (if $category == Scripts { $source })
    }
    let cases = ($entry.cases | each {|choice|
        let name = $choice.name
        let file = ($dir | path join cases $"($name).nuon")
        let extra = ($entry.examples | path join $"($name).nuon")
        let case = if ($file | path exists) { $file } else { $extra }
        let example = (open $case)
        let behavior = if ($extra | path exists) { open $extra }
        let prepared = (core prepare $adapter $model.commands $example)
        let cmd = $prepared.command
        let raw = (open -r $case)
        let steps = if $behavior != null and $case != $extra { open -r $extra }
        $prepared | merge $choice | merge {
            href: $"/f/($choice.path)"
            search: ([$model.bin $id $name ...($cmd.path? | default []) ...(search-terms $cmd)] | str join " ")
            example: $example, raw: $raw, behavior: $behavior, steps: $steps
        }
    })
    {
        id: $id, category: $category, bin: $model.bin, source: $adapter, commands: $model.commands
        spec: $spec, digest: ($spec | hash sha256), cases: $cases
        sources: ([$source $overlay $http] | compact | each {|file|
            if ($file | path type) == dir {
                {name: "Assembled command tree", text: $spec}
            } else {
                {name: ($file | path basename), text: (open -r $file)}
            }
        })
    }
}

export def load [root: path = $upstream, --fixture: string] {
    let id = ($fixture | default "" | split row / | first)
    discover $root | where {|s| $id == "" or $s.id == $id }
    | each {|s| suite $s } | sort-by -r category
}

export def select-case [catalog: list, href: string] {
    for s in $catalog {
        let c = ($s.cases | where href == $href | get -o 0)
        if $c != null {
            return {
                suite: $s, case: $c
                revision: {spec: $s.digest, context: ([$c.raw $c.steps] | str join | hash sha256)}
            }
        }
    }
    null
}

export def inspect [story: record, draft: record] {
    if $story.case.initial.limitation != null {
        error make {msg: "This invocation is read-only."}
    }
    core project $story.suite.source $story.case.command $draft
}

# Both the gallery and tests walk the handwritten examples. Edits are inputs.
# Expected observations never participate in constructing a draft.
export def examples [case: record] {
    if $case.behavior == null { return [] }
    let first = {title: "Initial", draft: $case.initial.draft, expect: $case.behavior.expect}
    $case.behavior.edits? | default [] | reduce -f [$first] {|action, steps|
        let draft = (core edit $case.command ($steps | last).draft $action)
        let title = if $action.omit? != null {
            $"Omit ($action.omit)"
        } else {
            let pair = ($action.set | transpose key value | first)
            $"Set ($pair.key) to ($pair.value | to nuon)"
        }
        $steps | append {title: $title, draft: $draft, expect: $action.expect}
    }
}
