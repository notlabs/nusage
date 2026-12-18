# Usage Gallery

Run `mise run //ui:gallery` from this checkout and open
[the gallery](http://127.0.0.1:7332/). Pitchfork keeps it running after the
task exits. Use `mise -C ui daemons ls`, `mise -C ui daemons restart usage-gallery`
or `mise -C ui daemons stop usage-gallery` to manage it. For a foreground
session use `mise run //ui:serve` with an optional `GALLERY_PORT` override.
The gallery and tests use the nusage release pinned in [mise.toml](mise.toml).
The [lockfile](mise.lock) has a Linux x86-64 binary for that release.
The server serves all assets locally, including Datastar. It never runs
fixture handlers, dynamic completions, fake binaries or HTTP operations.

## Browse from the command line

The [gallery command](fixtures/gallery/gallery/mod.nu) works without a server.
The [path provider](fixtures/gallery/gallery/paths.nu), tree and breadcrumbs
all use the same discovered suites and cases. Select a suite to narrow the
list, or a case to inspect its arguments. Search also matches command paths,
short flags and negations.

```nu
mise run //ui:browse
mise run //ui:browse --search 'db --no-color'
mise run //ui:browse subcommands
mise run //ui:browse subcommands/nested-defaults --view spec
mise run //ui:browse subcommands/nested-defaults --view case
mise run //ui:browse subcommands/nested-defaults --draft 'target=dev&color=false'
```

`--draft` replaces the inputs with the query after `/edit?` in a copied link.
Omit it to restore the case. Piped output is NUON, including the original
invocation and full explanation for a preview.

```nu
^mise run -q //ui:browse subcommands/nested-defaults --draft 'target=dev&color=false'
| from nuon | select argv report.origins.flags.color link.url
```

In the browser, [inspect the gallery itself](http://127.0.0.1:7332/f/gallery/browse)
and choose **Open this selection**. A list opens with its first result beside
the tree. The navigation parameters belong to the gallery. On `/edit` the
whole query belongs to the selected example, even when it also has a `view`
or `search` field.

## Browse in the browser

Press `/` to find a suite, case, command or flag. **Preview** renders the selected
command with the case's explicit arguments. Edit a value to inspect the new
arguments, binding and parser trace. **Copy link** includes edits in the URL.
**Reset** reopens the original case. **Spec** and **Case** show the source and
the recorded example. Use public example data since links contain field values.

Checkboxes show the effective value. **Use default** removes an explicit
override. Unchecking a presence-only flag omits it. The × button restores
an omitted scalar, which differs from entering an empty string. **Needs input**
marks invalid or missing values. Partial edits can still be shared and reopened.
Above 64 KiB of URL-encoded query, the preview and **Copy arguments** remain
available while **Copy link** is disabled.

**Original invocation** keeps the input words and their native explanation.
**Arguments** shows the current projection, which can use canonical spelling.
If the editor cannot represent an invocation safely, **Original arguments**
stays read-only. A valid invocation can be read-only, as in
[repeated scalar flags](fixtures/subcommands/examples/repeated-limit.nuon).

- **Bound** means `nus explain` produced a script binding.
- **Parsed** means `usage explain` parsed the assembled binary or HTTP spec.
  The wrapper's output selectors are supplied automatically. Expected outputs
  and errors come from the case and stay fixed when the input changes.
- **Offline** means a dynamic mount cannot be resolved from its declarations.
- **Rejected** means the parser rejected the original arguments. The case
  retains the exact input and diagnostic.

## Adding a case

The gallery discovers [nusage fixtures](../crates/nusage/fixtures/README.md)
and [UI examples](fixtures/) at startup. Use a unique directory name, a
`script.nu` with its Usage header and one `cases/<name>.nuon` per example.
For example, [explicit off](fixtures/switches/cases/explicit-off.nuon) contains
only the words passed to [the script](fixtures/switches/script.nu).

```nuon
{argv: [Alice --no-paint "--trace=false" --force]}
```

The native explanation selects the command for `argv`. Use `cmd` for a target
without arguments. An expected `usage.cmd` is an assertion.

## Specifying behavior

Put a handwritten example in `fixtures/<suite>/examples/<name>.nuon`. It can
add observations to an existing case of the same name or provide its own
`argv` or `cmd` with an optional initial `draft`. The [color example](fixtures/subcommands/examples/nested-defaults.nuon)
checks default, explicit off, explicit on and omission. Each `set` or `omit`
acts on the preceding draft. Ordered `fields` are literal input pairs.
The native report supplies binding origins. **Expected behavior** displays the
same observations and links to the state after each edit.

Restart the gallery after editing fixtures. Each case has a stable address
under `/f/<suite>/<name>`.

- `mise run //ui:check` (also `//ui:test`) checks CLI and plain Nu results, examples, HTTP pages,
  links and history. The repository's affected-project checks select it for gallery changes.
- `mise run //ui:test:interactions` runs Playwright in headless Chromium on a
  separate loopback port. Its browser dependencies are local to the test suite.

## Using the same data in another host

In plain Nu, [core](nus/ui/core.nu) exposes the model, draft edits and
explanations. The [gallery](gallery/browse.nu) accepts a bound `$usage`
record for navigation and an ordered draft for edits. An editor can keep
the catalog in memory and choose its own controls. It can pass the draft
directly even when it would be too large to share in a URL.

```nu
use ui/nus/ui/core.nu
use ui/gallery/fixtures.nu
use ui/gallery/browse.nu
let catalog = (fixtures load)
let story = (browse resolve $catalog $usage).story
let initial = (browse preview $story)
let changed = (core edit $initial.command $initial.draft {set: {color: false}})
browse preview $story --draft $changed
```

This example assumes the gallery invocation selects `subcommands/nested-defaults`.
The [plain Nu tests](tests/browse.nu) show the complete binding and replay.

## Projecting a Usage command into HTTP

Give `http-nu` the `ui` directory with `-I` and enable `--datastar`.
Select a dedicated `--store` for apps using persistent history.
Import `nus` in the handler. The standalone codec also works in ordinary Nu
with `use ui/nus/ui/codec.nu`.

```nu
use nus
let command = (nus ui model $nus $script).commands.0
let draft = (nus ui from-uri "/?name=Alice&tag=a&tag=b&paint=false")
let state = (nus ui project {nus: $nus, script: $script} $command $draft)
nus ui form $command $draft
```

Choose the trusted script, command and public fields on the server. Keep
the model, draft and explanation separate. The model describes Usage, the
draft records ordered string occurrences, and the report describes binding.
`nus ui field` exposes the same identity and presence to the default control
and to a widget passed with `--widget`. Pass `--widgets` to `nus ui form` for
per-key overrides. Use `nus ui fields` to supply your own form wrapper.

- Query keys use model keys. An absent key inherits the default. Both `?name`
  and `?name=` mean an explicit empty string. Switches use `true` or `false`.
  Unrepresentable values produce diagnostics. Counts give the number of occurrences.
- Repeat a key for multiple values. Clause keys use `clause.row-id.field`.
  Row order follows first appearance. Use `nus ui validate` for field messages
  keyed by row and occurrence. Pass the original words separately with
  `--original-argv`. The canonical arguments can use different spellings.
- `nus ui form-attrs` sends JSON with `parent_id`, `revision` and `fields`.
  Validate with `nus ui payload`, then restrict fields for this view. The
  parent is a draft frame ID or null. A revision has `spec` and `context`.
- `save-draft` appends an immutable version. `observe` stores its explanation
  separately. `follow` starts with a fresh 32-draft snapshot on each connection
  and tails subsequent draft frames. Older IDs remain addressable via `reopen`.
