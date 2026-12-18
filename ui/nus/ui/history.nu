use http-nu/datastar *

# A frame ID names an immutable draft. A new interpretation belongs to another
# frame. A reopened draft always retains its original words and revisions.
const topic = "nus.ui.draft"

def read-draft [frame: record] {
    if $frame.topic != $topic { error make {msg: "Not a draft frame"} }
    let node = (.cas $frame.hash | from json --strict)
    if $node.version != 1 { error make {msg: "Unsupported draft version"} }
    $node | insert id $frame.id
}

export def reopen [id: string] {
    if $id !~ '^[0-9a-z]{25}$' { error make {msg: "Invalid draft ID"} }
    read-draft (.get $id)
}

export def save-draft [command: string, revision: record, draft: record, --parent: string] {
    if $parent != null and (reopen $parent).command != $command {
        error make {msg: "Parent belongs to another task"}
    }
    let data = {
        version: 1
        command: $command
        parent_id: $parent
        revision: {spec: $revision.spec, context: $revision.context}
        draft: $draft
    }
    let frame = ($data | to json -r | .append $topic)
    $data | insert id $frame.id
}

export def observe [node: record, result: record] {
    {version: 1, draft_id: $node.id, revision: $node.revision, explanation: $result}
    | to json -r | .append $"nus.ui.explanation.($node.id)"
}

export def observation [id: string] {
    let node = (reopen $id)
    let frame = (.last $"nus.ui.explanation.($node.id)")
    if $frame != null { .cas $frame.hash | from json --strict }
}

# The cursor and rows come from the SAME bounded read. No frame is appended on GET.
export def snapshot [] {
    let frames = (.cat --topic $topic --last 32 | collect)
    let cursor = if ($frames | is-empty) { "0000000000000000000000000" } else { ($frames | last).id }
    {cursor: $cursor, nodes: ($frames | reverse | each {|f| read-draft $f }) }
}

# Subscribe strictly after the snapshot, including writes during reconnection.
# Refresh the bounded view on every event. A transport cursor is not a DOM ack.
export def follow [initial: record, render: closure] {
    .cat --topic $topic --after $initial.cursor --follow
    | where topic == $topic
    | each { snapshot }
    | prepend $initial
    | each {|view| do $render $view | to datastar-patch-elements --id $view.cursor }
    | to sse
}
