use http-nu/datastar *
use codec.nu draft

# The original literal is authoritative until this particular control changes.
# Native input.value and checked can be lossy for invalid or partial values.
export const capture = r#'
    const omit = el.dataset.omit;
    el.dataset.present = String(omit === "unchecked" ? el.checked : omit !== "first" || el.selectedIndex !== 0);
    if (el.dataset.present === "false") {
        delete el.dataset.order
    } else if (el.dataset.order == null && el.form) {
        const orders = Array.from(el.form.elements, f => Number(f.dataset.order ?? -1));
        el.dataset.order = String(Math.max(-1, ...orders) + 1)
    };
    el.dataset.literal = JSON.stringify(el.type === "checkbox" ? String(el.checked) : el.value);
    delete el.dataset.malformed
'#

export const reset = r#'
    const input = el.closest(".nu-input").querySelector("[name]");
    if (input.type === "checkbox") {
        input.checked = input.dataset.defaultChecked === "true";
        input.indeterminate = false
    } else input.value = "";
    input.dataset.present = "false";
    delete input.dataset.literal;
    delete input.dataset.malformed;
    delete input.dataset.order;
    input.focus();
    el.form.dispatchEvent(new Event("input", {bubbles:true}))
'#

# Retain input order across unrelated edits, even if the form groups controls
# differently. Newly supplied controls follow existing occurrences.
export const submit = r#'@post(evt.submitter?.value || el.getAttribute("action") || "/preview", {
    retry: "never",
    payload: {
        parent_id: el.dataset.parent || null,
        revision: {spec: el.dataset.spec, context: el.dataset.context},
        fields: Array.from(el.elements)
            .filter(f => f.name && f.dataset.present === "true")
            .sort((a, b) => Number(a.dataset.order ?? Infinity) - Number(b.dataset.order ?? Infinity))
            .map(f => ({key: f.name, value: f.dataset.literal == null ? f.value : JSON.parse(f.dataset.literal)}))
    }
})'#

export def form-attrs [revision: record, parent: any] {
    {
        novalidate: true, method: post, action: "/preview"
        data-parent: ($parent | default ""), data-spec: $revision.spec, data-context: $revision.context
        'data-on:submit__prevent': $submit
    }
}

# POSTs carry occurrences, never a command, script, provider, or effective flags.
# Require the client to name the revision it actually edited.
export def payload [body: string, revision: record] {
    if ($body | str length --utf-8-bytes) > 65536 { error make {msg: "Draft exceeds 64 KiB"} }
    let input = (try { $body | from json --strict } catch { error make {msg: "Malformed JSON"} })
    if ($input | describe -d | get type) != "record" or ($input | columns | sort) != [fields parent_id revision] {
        error make {msg: "Expected fields, parent_id and revision"}
    }
    if $input.revision != $revision {
        error make {msg: "The spec or context changed. Reload before saving."}
    }
    if $input.parent_id != null and (($input.parent_id | describe) != "string" or $input.parent_id !~ '^[0-9a-z]{25}$') {
        error make {msg: "Invalid parent ID"}
    }
    if ($input.fields | describe -d | get type) != "list" {
        error make {msg: "Expected an ordered list of draft fields"}
    }
    {parent_id: $input.parent_id, draft: (draft $input.fields)}
}

# Datastar 1.0.5 applies patches only on 200, even for validation errors.
export def patch [element: record] {
    $element | to datastar-patch-elements | to sse
    | metadata set { merge {'http.response': {status: 200, headers: {'cache-control': 'no-store'}}} }
}
