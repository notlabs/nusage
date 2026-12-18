use std/assert
use http-nu/html *
use nus

let script = ($env.UI_ROOT | path join fixtures switches script.nu)
let model = (nus ui model $env.UI_NUS $script).commands.0
let raw = [Alice -vv --tag a --tag b --tag a]
let uri = "/edit?name=Alice&tag=a&tag=b&tag=a&verbose=2&paint=false&trace=false&force=true&label="
let draft = (nus ui from-uri $uri --original-argv $raw)
assert equal $draft.original_argv $raw
assert equal (nus ui query $draft) ($uri | split row "?" | last)
assert equal (nus ui from-uri "/?label") (nus ui from-uri "/?label=")
assert equal (nus ui query (nus ui from-uri "/?label=x?y")) "label=x%3Fy"
assert equal (nus ui query (nus ui from-uri "/?label=%2B+%26%3D%3F")) "label=%2B+%26%3D%3F"
let boundary = (nus ui draft (1..16 | each { {key: tag, value: ("" | fill -c x -w 4091)} }))
let fitting = (nus ui permalink "/edit" ($boundary | update fields.0.value { $in + "x" }))
assert equal ($fitting.url | split row "?" | last | str length -b) 65536
assert equal (nus ui from-uri $fitting.url).fields.1 $boundary.fields.1
let over = ($boundary | update fields.0.value { $in + "xx" })
assert equal (nus ui permalink "/edit" $over).url null
assert error { nus ui from-uri ($fitting.url + "x") }
let read = (nus ui explain $env.UI_NUS $script $model $draft)
assert equal $read.argv [Alice "--tag=a" "--tag=b" "--tag=a" --verbose --verbose --no-paint "--trace=false" --force "--label="]
assert $read.report.valid
assert equal $read.report.usage.flags {force: true, paint: false, trace: false, verbose: 2, tag: [a b a], label: ""}
let unset = (nus ui from-uri "/?name=Alice")
let omitted = (nus ui explain $env.UI_NUS $script $model $unset)
assert equal $omitted.argv [Alice]
assert equal $omitted.report.usage.flags.paint true
assert equal $omitted.report.origins.flags.paint.0.kind default
assert equal (nus ui argv $model (nus ui from-uri "/?name=Alice&trace=true&paint=true")) [Alice --trace --paint]
let disabled = (nus ui control (nus ui field $model $draft paint)).__html
assert str contains $disabled 'type="checkbox"'
assert str contains $disabled 'data-present="true"'
assert not ($disabled | str contains ' checked')
let inherited = (nus ui control (nus ui field $model $unset paint)).__html
assert str contains $inherited 'data-present="false"'
assert str contains $inherited ' checked'
let present = (nus ui control (nus ui field $model $draft force)).__html
assert str contains $present ' checked'
assert str contains $present 'data-omit="unchecked"'
assert equal (nus ui field $model $unset label).explicit false
assert (nus ui field $model $draft label).explicit
let off = (nus ui explain $env.UI_NUS $script $model (nus ui from-uri "/?name=Alice&force=false"))
assert equal $off.argv null
assert str contains $off.diagnostics.0 "no explicit off"
assert error { nus ui argv $model (nus ui from-uri "/?force") }
assert error { nus ui argv $model (nus ui from-uri "/?verbose=900000") }
assert error { nus ui argv $model (nus ui from-uri "/?name=a&name=b") }
assert error { nus ui argv $model (nus ui from-uri "/?script=exec") }
assert equal (nus ui argv $model (nus ui from-uri "/?name=--bad")) [-- --bad]
assert equal (nus ui explain $env.UI_NUS $script $model (nus ui from-uri "/")).report.valid false

let rows = ($env.UI_ROOT | path join fixtures rows script.nu)
let clause = (nus ui model $env.UI_NUS $rows).commands.0
let paired = (nus ui from-uri "/?id=one&loras.9.lora=a&loras.9.strength=0.25&loras.r2.lora=a&loras.r2.strength=0.50")
let report = (nus ui explain $env.UI_NUS $rows $clause $paired)
assert equal $report.argv ["--id=one" "--strength=0.25" a "--strength=0.50" a]
assert $report.report.valid
assert equal (nus ui from-uri $"/?(nus ui query $paired)") $paired
assert error { nus ui argv $clause (nus ui from-uri "/?loras.2.strength=2") }
assert error { nus ui argv $clause (nus ui from-uri "/?loras..lora=a") }
assert equal $report.report.usage.clauses.loras.1.flags.strength 0.5
for v in ["" "no" "-" "1.5.2" "NaN" "1e333"] {
    let bad = ($paired | update fields.4.value $v)
    let errors = (nus ui validate $clause $bad)
    assert equal $errors.key ["loras.r2.strength"]
    assert str contains $errors.0.message "finite number"
}
for v in ["-0.7" "0" "0.5" "1e-2"] {
    assert equal (nus ui validate $clause ($paired | update fields.4.value $v)) []
}
let invalid = (nus ui explain $env.UI_NUS $rows $clause ($paired | update fields.4.value "oops"))
assert equal $invalid.report.valid false
assert str contains $invalid.report.errors.0 "loras.1.flags.strength"
assert equal (nus ui validate $model (nus ui from-uri "/?name=A&verbose=0&force=false") | get key | sort) [force verbose]

let revision = {spec: "spec1", context: "ctx1"}
let body = {parent_id: null, revision: $revision, fields: []}
assert equal (nus ui payload ($body | to json -r) $revision).draft.fields []
for bad in ["{bad" "{}" "null" "[]" "true" ($body | insert argv [] | to json -r) ($body | update fields [{key:x,value:1}] |to json -r) ($body | update fields {} | to json -r)] {
    assert error { nus ui payload $bad $revision }
}
assert error { nus ui payload ($body|to json -r) {spec:"spec2",context:"ctx1"} }
assert equal (nus ui patch (P {id: "errors"} "Check input") | metadata | get 'http.response'.status) 200
let root = (nus ui save-draft sample $revision $draft)
nus ui observe $root $read | ignore
let a = (nus ui save-draft sample $revision $paired --parent $root.id)
let snap = (nus ui snapshot)
let b = (nus ui save-draft sample $revision $unset --parent $root.id)
assert equal $snap.cursor $a.id
assert equal (.cat --topic nus.ui.draft --after $snap.cursor --follow | first | get id) $b.id
assert error { nus ui save-draft other $revision $paired --parent $root.id }
print "PASS  Usage codec, rows, partial payloads, patches and snapshot cursor"
