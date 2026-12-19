//! Result inspection is inert, including when a decoder is executable code.
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn inspect(source: &Path, options: &[&str], words: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_nus"))
        .env("PATH", "")
        .arg("explain")
        .args(options)
        .arg(source)
        .arg("--")
        .args(words)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["valid"], true, "{report}");
    report["result"].clone()
}

fn alternative<'a>(result: &'a Value, name: &str) -> &'a Value {
    result["alternatives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == name)
        .unwrap()
}

#[test]
fn omitted_and_explicit_default_have_different_negotiation() {
    let spec: usage::Spec = r#"
        name "report"
        bin "report"
        flag "--format <format>" default="nu" require_equals=#true
        flag "--rows"
        output "nu" default=#true
        output "structured" media_type="application/yaml"
        output "nuon" help="One record per line"
        output "summary" help="Human summary without media type"
        output "opaque" media_type="application/octet-stream"
        output "rows" framing="jsonl" select="--rows"
        select "--format"
    "#
    .parse()
    .unwrap();
    let context = json!({"task":{"name":"reports:list","usage_spec":spec}}).to_string();
    let call = |words: &[&str]| {
        inspect(
            Path::new("reports:list"),
            &["--context-json", &context],
            words,
        )
    };
    let omitted = call(&[]);
    let explicit = call(&["--format=nu"]);
    assert_eq!(omitted["selected"], "nu");
    assert_eq!(explicit["selected"], "nu");
    assert_eq!(
        omitted["automatic"],
        json!({"name":"structured","args":["--format=structured"]})
    );
    assert!(explicit["automatic"].is_null());
    let yaml = alternative(&omitted, "structured");
    assert_eq!(yaml["media_type"], "application/yaml");
    assert_eq!(yaml["args"], json!(["--format=structured"]));
    assert_eq!(yaml["decoder"]["from"]["format"], "yaml");
    assert_eq!(yaml["framing"], "text");
    assert_eq!(
        alternative(&omitted, "nuon")["decoder"]["from"]["format"],
        "nuon"
    );
    assert_eq!(
        alternative(&omitted, "nuon")["decoder"]["from"]["objects"],
        false
    );
    assert!(alternative(&omitted, "summary")["decoder"].is_null());
    assert!(alternative(&omitted, "opaque")["decoder"].is_null());
    let chosen = call(&["--format=structured"]);
    assert_eq!(chosen["selected"], "structured");
    assert_eq!(chosen["automatic"]["args"], json!([]));
    let rows = call(&["--rows"]);
    assert_eq!(rows["selected"], "rows");
    assert_eq!(rows["automatic"]["args"], json!([]));
}

#[test]
fn schema_stream_and_multiflag_output_preserve_their_own_contracts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let result = inspect(
        &root.join("binary-schema/probe.usage.kdl"),
        &[],
        &["events"],
    );
    assert_eq!(result["selected"], "jsonl");
    let stream = alternative(&result, "jsonl");
    assert_eq!(stream["framing"], "jsonl");
    assert_eq!(stream["decoder"]["from"]["objects"], true);
    assert!(stream["ty"].as_str().unwrap().starts_with("table<"));
    let schema: Value = serde_json::from_str(stream["schema"].as_str().unwrap()).unwrap();
    assert_eq!(schema["type"], "object");

    let dir = root.join("binary-args");
    let overlay = dir.join("vcs.overlay.kdl");
    let vcs = inspect(
        &dir.join("vcs.usage.kdl"),
        &["--overlay", overlay.to_str().unwrap()],
        &["log"],
    );
    assert_eq!(vcs["selected"], "json");
    assert_eq!(alternative(&vcs, "json")["args"][0], "--no-graph");
    assert_eq!(alternative(&vcs, "json")["args"][1], "--template");
    assert!(
        inspect(
            &root.join("binary-demo/demo.usage.kdl"),
            &[],
            &["install", "pkg"]
        )
        .is_null()
    );
}

#[test]
fn alternatives_retain_annotations_and_never_execute_a_decoder() {
    let workspace = tempfile::tempdir().unwrap();
    let dir = workspace.path();
    let file = dir.join("report.usage.kdl");
    let marker = dir.join("ran");
    let pipeline = format!("save '{}'", marker.display());
    std::fs::write(
        &file,
        format!(
            r#"
        name "report"
        bin "report"
        flag "--format <format>"
        output "human" default=#true
        output ("record<ok: bool>")"json" framing="json"
        output ("list<string>")"alternate" {{ nusage-decode {} }}
        output "opaque" media_type="application/octet-stream"
        nusage-error "NotFound" code=3 channel="none"
        select "--format"
    "#,
            json!(pipeline)
        ),
    )
    .unwrap();
    let result = inspect(&file, &[], &["--format=human"]);
    assert_eq!(result["selected"], "human");
    assert_eq!(result["errors"][0]["tag"], "NotFound");
    assert_eq!(result["errors"][0]["matcher"]["code"], 3);
    assert!(result["automatic"].is_null());
    let alternate = alternative(&result, "alternate");
    assert_eq!(alternate["ty"], "list<string>");
    assert_eq!(alternate["decoder"]["pipeline"], pipeline);
    assert!(alternative(&result, "opaque")["decoder"].is_null());
    assert_eq!(alternative(&result, "json")["ty"], "record<ok: bool>");
    let chosen = inspect(&file, &[], &["--format=alternate"]);
    assert_eq!(chosen["selected"], "alternate");
    assert_eq!(chosen["automatic"], json!({"name":"alternate","args":[]}));
    assert!(!marker.exists());
}

#[test]
fn custom_output_follows_effective_flags_across_spellings_and_overrides() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("render.usage.kdl");
    std::fs::write(
        &file,
        r#"
        name "render"
        bin "render"
        args_override_self #true
        flag "-T --template <template>"
        flag "-G --flat"
        arg "[tail]..."
        output "text" default=#true
        output "json" framing="json" { nusage-args "--flat" "--template" "json" }
    "#,
    )
    .unwrap();
    for words in [
        &["--flat", "--template=json"][..],
        &["-T", "json", "-G"],
        &["--template=text", "-G", "--template", "json"],
    ] {
        let result = inspect(&file, &[], words);
        assert_eq!(result["selected"], "json", "{words:?}");
        assert_eq!(result["automatic"], json!({"name":"json","args":[]}));
    }
    for words in [
        &["--flat", "--template", "json", "--template", "text"][..],
        &["--flat", "--", "--template", "json"],
        &["--template=json"],
    ] {
        let result = inspect(&file, &[], words);
        assert_eq!(result["selected"], "text", "{words:?}");
        assert!(result["automatic"].is_null(), "{words:?}");
    }
}
