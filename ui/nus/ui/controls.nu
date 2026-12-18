use http-nu/html *
use behavior.nu control-state
use transport.nu capture

# Field identity and presence are transport properties shared by all widgets.
# A value of "" is still explicit. A placeholder never sets a value.
export def occurrence [param: record, key: string, values: list<string>, --order: int] {
    let state = (control-state $param $values)
    let attrs = {
        id: $"field-($key)", name: $key
        data-present: ($state.explicit | into string)
        data-omit: $state.omit
        'data-on:input': $capture
    }
    let attrs = if $state.explicit { $attrs | insert data-literal ($state.value | to json -r) } else { $attrs }
    let attrs = if $order != null { $attrs | insert data-order ($order | into string) } else { $attrs }
    let attrs = if $param.usage?.required? == true { $attrs | insert aria-required "true" } else { $attrs }
    $state | merge {param: $param, attrs: $attrs, values: $values}
}

export def field [model: record, draft: record, key: string] {
    let params = ($model.positionals ++ $model.flags | where key == $key)
    if ($params | length) != 1 { error make {msg: $"Unknown or ambiguous field '($key)'"} }
    let entries = ($draft.fields | enumerate | where item.key == $key)
    occurrence $params.0 $key ($entries | each { $in.item.value }) --order $entries.0?.index?
}

# Custom widgets receive the same attributes as the default control.
export def control [field: record, --widget: closure] {
    if $widget != null { return (do $widget $field) }
    let param = $field.param
    if $field.boolean {
        let inherited = $field.placeholder == "true"
        let attrs = if $field.invalid {
            $field.attrs | merge {data-malformed: "true", data-init: "el.indeterminate = true"}
        } else { $field.attrs }
        let input = (INPUT ($attrs | merge {
            type: checkbox, value: "true", checked: ($field.checked == true)
            data-default-checked: ($inherited | into string)
            disabled: ($inherited and $field.omit == unchecked)
        }))
        if $field.invalid {
            return (SPAN {class: "nu-literal"} [$input (CODE ($field.value | to json -r))])
        }
        return $input
    }
    let options = $field.options
    if $field.omit == first {
        let inherit = if $field.placeholder == "" { "Choose…" } else { $"Default · ($field.placeholder)" }
        return (SELECT $field.attrs [
            (OPTION {value: "", selected: (not $field.explicit)} $inherit)
            (if $field.explicit and $field.value not-in $options {
                OPTION {value: $field.value, selected: true} $"Unknown · ($field.value)"
            })
            ...($options | each {|v| OPTION {value: $v, selected: ($field.explicit and $field.value == $v)} $v })
        ])
    }
    let attrs = if $param.kind == count and ($field.value == "" or $field.value =~ '^[0-9]+$') {
        {type: number, min: "1", max: "256", step: "1"}
    } else if $param.ty in [int float] {
        # Preserve incomplete values, including a leading minus, until binding.
        {type: text, inputmode: (if $param.ty == int { "numeric" } else { "decimal" })}
    } else { {type: text} }
    let input = ($field.attrs | merge $attrs | merge {value: $field.value, placeholder: $field.placeholder})
    if ($options | is-empty) { return (INPUT $input) }
    let id = $"($input.id)-suggestions"
    SPAN [(INPUT ($input | insert list $id)) (DATALIST {id: $id} ($options | each {|v| OPTION {value: $v} $v }))]
}
