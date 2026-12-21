use super::*;
use std::ops::Range;

fn open(state: &mut State, path: &Path, text: &str) -> String {
    let uri = file_uri(path);
    let language = if path.extension().is_some_and(|ext| ext == "kdl") {
        "kdl"
    } else {
        "nushell"
    };
    state.editor_says(json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {"textDocument": {
            "uri": uri, "languageId": language, "version": 1, "text": text,
        }},
    }));
    uri
}

fn assert_definition(
    state: &mut State,
    from: &str,
    (line, character): (u32, u32),
    to: &str,
    (target, columns): (u32, Range<u32>),
) {
    let routed = state.editor_says(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "textDocument/definition",
        "params": {
            "textDocument": {"uri": from},
            "position": {"line": line, "character": character},
        },
    }));
    assert!(routed.to_nu.is_empty(), "forwarded {:?}", routed.to_nu);
    assert_eq!(
        routed.to_editor,
        [json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "uri": to,
                "range": {
                    "start": {"line": target, "character": columns.start},
                    "end": {"line": target, "character": columns.end},
                },
            },
        })]
    );
}

#[test]
fn nested_command_and_alias_lead_to_the_inline_handler_and_back() {
    let path = std::env::temp_dir().join(format!("nusage-lsp-inline-{}.nu", std::process::id()));
    let source = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "repo" subcommand_required=#true {
#USAGE   cmd "l🔍st" { alias "ls" }
#USAGE }
export def "repo l🔍st" [usage] { $usage.cmd }
"#;
    let mut state = State::default();
    let uri = open(&mut state, &path, source);
    // Both names include their quotes. The magnifier counts as two UTF-16 code units.
    assert_definition(&mut state, &uri, (3, 18), &uri, (5, 11..23));
    assert_definition(&mut state, &uri, (3, 30), &uri, (5, 11..23));
    assert_definition(&mut state, &uri, (5, 21), &uri, (3, 13..20));
}

#[cfg(unix)]
#[test]
fn navigation_uses_the_open_sidecar_and_reexported_main_without_running_mounts() {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("nusage-lsp-split-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let script = dir.join("items.nu");
    let child = dir.join("show.nu");
    let sidecar = dir.join(".items.nu.usage.kdl");
    let marker = dir.join("mounted");
    let run = format!("touch '{}'; printf 'cmd discovered'", marker.display());
    let source = "#!/usr/bin/env nus\nexport use show.nu\n";
    let spec = format!("subcommand_required #true\ncmd \"show\"\nmount run={run:?}\n");
    fs::write(&script, source).unwrap();
    fs::write(&sidecar, &spec).unwrap();
    fs::write(&child, "# saved\nexport def main [u] { $u.cmd }\n").unwrap();

    let mut state = State::default();
    open(&mut state, &script, source);
    let edited = spec.replace(
        "cmd \"show\"",
        "// edited\ncmd /*🔎*/ \"show\" { alias \"s\" }",
    );
    let spec_uri = open(&mut state, &sidecar, &edited);
    let child_uri = open(&mut state, &child, "export def main [u] { $u.cmd }\n");

    // Line zero belongs to the child module itself. Its parent alone has a prelude.
    assert_definition(&mut state, &spec_uri, (2, 13), &child_uri, (0, 11..15));
    assert_definition(&mut state, &spec_uri, (2, 27), &child_uri, (0, 11..15));
    assert_definition(&mut state, &child_uri, (0, 12), &spec_uri, (2, 11..17));
    assert!(!marker.exists(), "navigation executed the mount");
    fs::remove_dir_all(dir).unwrap();
}
