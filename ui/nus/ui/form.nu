use http-nu/html *
use controls.nu *
use behavior.nu row-ids
use transport.nu reset

# Add a blank occurrence locally. Row IDs are transport keys, never arguments.
const add = r#'
    const list = el.closest(".nu-list");
    const row = list.querySelector("template").content.cloneNode(true);
    const id = crypto.randomUUID();
    for (const node of row.querySelectorAll("[name], [id], [for], [list], [data-key]")) {
        for (const a of ["name", "id", "for", "list", "data-key"]) {
            if (node.hasAttribute(a)) node.setAttribute(a, node.getAttribute(a).replace("__row__", id))
        }
    };
    const first = row.querySelector("[name]");
    const group = row.querySelector("[data-group-label]");
    group.setAttribute("aria-label", group.dataset.groupLabel + " " + (list.querySelectorAll(":scope > .nu-row").length + 1));
    list.insertBefore(row, el);
    first.focus()
'#

const remove = r#'
    const form = el.form;
    const list = el.closest(".nu-list");
    el.closest(".nu-row").remove();
    list.querySelectorAll(":scope > .nu-row").forEach((row, i) => row.setAttribute("aria-label", row.dataset.groupLabel + " " + (i + 1)));
    form.dispatchEvent(new Event("input", {bubbles:true}))
'#

def spelling [p: record] {
    if $p.long != null { $"--($p.long)" } else if $p.short != null { $"-($p.short)" } else { $"<($p.usage_name)>" }
}

def caption [p: record, key: string, multiple: bool] {
    DIV {class: "nu-caption"} [
        (if $multiple { CODE (spelling $p) } else { LABEL {for: $"field-($key)"} (CODE (spelling $p)) })
        (if $p.usage?.required? == true { SPAN {class: "nu-required", title: Required} "*" })
        (SPAN {class: "nu-type"} (if $p.kind == count { "count" } else { $p.ty }))
        (if $p.doc != null { SMALL $p.doc })
    ]
}

def editor [f: record, widgets: record, --repeat: string] {
    let name = (spelling $f.param)
    let id = if $repeat == null { $f.attrs.id } else { $"($f.attrs.id)-($repeat)" }
    let input = ($f | update attrs { merge {id: $id, aria-label: $name} })
    let widget = ($widgets | get -o $f.param.key)
    let checkbox = $f.boolean and $widget == null
    DIV {class: "nu-input"} [
        (control $input --widget $widget)
        (if $checkbox and $repeat == null {
            if $f.placeholder != "" { SPAN {class: "nu-default"} "Default" }
        })
        (if $checkbox and $repeat == null {
            if $f.restore {
                BUTTON {class: "nu-restore", type: button, 'data-on:click': $reset,
                    aria-label: $"Use default for ($name)"} "Use default"
            }
        } else if $repeat == null {
            BUTTON {class: "nu-clear", type: button, 'data-on:click': $reset,
                title: "Omit this value", aria-label: $"Omit ($name)"} "×"
        })
    ]
}

def row [content: list, description: string, index: int] {
    DIV {class: "nu-row", role: group, data-group-label: $description, aria-label: $"($description) ($index + 1)"} [
        ...$content
        (BUTTON {type: button, class: "nu-remove", 'data-on:click': $remove,
            title: "Remove", aria-label: $"Remove ($description)"} "−")
    ]
}

def repeat-list [rows: list, blank: record, label: string] {
    DIV {class: "nu-list"} [
        ...$rows
        (TEMPLATE $blank)
        (BUTTON {type: button, class: "nu-add", 'data-on:click': $add} $"＋ Add ($label)")
    ]
}

def parameter [p: record, key: string, draft: record, widgets: record] {
    let entries = ($draft.fields | enumerate | where item.key == $key)
    let multiple = $p.kind in [repeated rest] and (not $p.clause or $p.usage.var? == true)
    DIV {class: "nu-field", data-key: $key} [
        (caption $p $key $multiple)
        (if $multiple {
            let rows = ($entries | enumerate | each {|entry|
                let f = (occurrence $p $key [$entry.item.item.value] --order $entry.item.index)
                row [(editor $f $widgets --repeat ($entry.index | into string))] $p.key $entry.index
            })
            let blank = (row [(editor (occurrence $p $key []) $widgets --repeat "__row__")] $p.key 0)
            repeat-list $rows $blank $p.key
        } else {
            let values = ($entries | each { $in.item.value })
            editor (occurrence $p $key $values --order $entries.0?.index?) $widgets
        })
    ]
}

# Render one selected command from nus model. Consumers can override a widget
# by key and supply their own transport attributes or wrap just the fields.
export def fields [model: record, draft: record, --widgets: record = {}] {
    let public = ($model.positionals ++ $model.flags | where {|p| $p.usage?.hide? != true })
    let simple = ($public | where clause == false | each {|p| parameter $p $p.key $draft $widgets })
    if $model.clause == null { return $simple }
    let clause = $model.clause
    let ids = (row-ids $clause $draft)
    let render = {|id, index|
        let entries = ($public | where clause | each {|p|
            parameter $p $"($clause).($id).($p.key)" $draft $widgets
        })
        row [(DIV {class: "nu-members"} $entries)] $clause $index
    }
    let rows = ($ids | enumerate | each {|r| do $render $r.item $r.index })
    $simple | append (FIELDSET {class: "nu-clause"} [
        (LEGEND $clause)
        (repeat-list $rows (do $render "__row__" 0) "row")
    ])
}

export def main [model: record, draft: record, --attrs: record = {}, --widgets: record = {}] {
    FORM $attrs (fields $model $draft --widgets $widgets)
}
