//! End-to-end regression tests for issue #93: `nushell-schema` soundness fixes, `Fill.tables`, `number`, nullable `x-nu`, `DIALECT_ID`, Draft 2020-12 `$ref` siblings, list/tuple/map/discriminated-union conversions, `base64url`, and ISO 8601 `format: "duration"`.

use std::fs;
use std::path::Path;
use std::process::Command;

use nu_protocol::Span;

fn nu_available() -> bool {
    Command::new("nu")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(unix)]
fn write_fake_bin(dir: &Path, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join(name);
    fs::write(&bin, "#!/bin/sh\nprintf '%s' \"$FAKE_STDOUT\"\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
fn write_fake_bin(_dir: &Path, _name: &str) {}

fn run_module_cmd_raw(
    bin_dir: &Path,
    module_path: &Path,
    invoke: &str,
    fake_stdout: &str,
) -> std::process::Output {
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let code = format!(
        "use {:?} *; {invoke} | to nuon",
        module_path.to_string_lossy()
    );
    Command::new("nu")
        .args(["-n", "-c", &code])
        .env("PATH", path_env)
        .env("FAKE_STDOUT", fake_stdout)
        .output()
        .expect("nu runs")
}

fn run_module_cmd(
    bin_dir: &Path,
    module_path: &Path,
    invoke: &str,
    fake_stdout: &str,
) -> nu_protocol::Value {
    let out = run_module_cmd_raw(bin_dir, module_path, invoke, fake_stdout);
    assert!(
        out.status.success(),
        "invoke `{invoke}` on stdout `{fake_stdout}` failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    nuon::from_nuon(&String::from_utf8_lossy(&out.stdout), Some(Span::unknown())).unwrap()
}

#[test]
fn generated_pipelines_execute_soundly_in_nushell() {
    if !nu_available() || !cfg!(unix) {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    write_fake_bin(&bin_dir, "demo");

    let spec = r#####"
name "demo"
bin "demo"

cmd "bare-objects" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "object"}
}
"""#
    }
}

cmd "map-objects" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "object", "additionalProperties": {"type": "string"}}
}
"""#
    }
}

cmd "nullable-xnu" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$schema": "https://github.com/notlabs/nusage/schema/nu/dialect",
  "type": "object",
  "required": ["took"],
  "properties": {
    "took": {"type": ["integer", "null"], "x-nu": {"type": "duration", "unit": "ms"}}
  }
}
"""#
    }
}

cmd "nested-table-fills" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["rows"],
  "properties": {
    "rows": {
      "type": "array",
      "items": {
        "type": "object",
        "required": ["id"],
        "properties": {
          "id": {"type": "integer"},
          "meta": {
            "type": "object",
            "required": ["tag"],
            "properties": {
              "tag": {"type": "string"},
              "opt": {"type": "integer"}
            }
          },
          "sub": {
            "type": "array",
            "items": {
              "type": "object",
              "required": ["k"],
              "properties": {
                "k": {"type": "string"},
                "v": {"type": "string"}
              }
            }
          }
        }
      }
    }
  }
}
"""#
    }
}

cmd "number-field" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["score"],
  "properties": {
    "score": {"type": "number"}
  }
}
"""#
    }
}

cmd "list-dates" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": ["string", "null"], "format": "date-time"}
}
"""#
    }
}

cmd "tuple-prefix" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "prefixItems": [
    {"type": "string", "format": "date-time"},
    {"type": "integer"}
  ],
  "items": false
}
"""#
    }
}

cmd "typed-map" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["label"],
  "properties": {
    "label": {"type": "string"}
  },
  "additionalProperties": {"type": "string", "format": "date-time"}
}
"""#
    }
}

cmd "iso-and-b64url" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["ttl", "padded", "unpadded"],
  "properties": {
    "ttl": {"type": "string", "format": "duration"},
    "padded": {"type": "string", "contentEncoding": "base64url"},
    "unpadded": {"type": "string", "contentEncoding": "base64url"}
  }
}
"""#
    }
}

cmd "disc-union" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "type": "object",
      "required": ["kind", "at"],
      "properties": {
        "kind": {"const": "event"},
        "at": {"type": "string", "format": "date-time"},
        "updated": {"type": ["string", "null"], "format": "date-time"}
      }
    },
    {
      "type": "object",
      "required": ["kind", "at"],
      "properties": {
        "kind": {"const": "text"},
        "at": {"type": "string"}
      }
    }
  ]
}
"""#
    }
}

cmd "disc-jsonl" {
    output "jsonl" framing="jsonl" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "type": "object",
      "required": ["kind", "at"],
      "properties": {
        "kind": {"const": "event"},
        "at": {"type": "string", "format": "date-time"}
      }
    },
    {
      "type": "object",
      "required": ["kind", "n"],
      "properties": {
        "kind": {"const": "count"},
        "n": {"type": "integer"}
      }
    }
  ]
}
"""#
    }
}

cmd "ref-siblings" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "Base": {
      "type": "object",
      "required": ["id"],
      "properties": {"id": {"type": "integer"}}
    },
    "Num": {"type": "integer"}
  },
  "$ref": "#/$defs/Base",
  "required": ["took"],
  "properties": {
    "took": {"$ref": "#/$defs/Num", "x-nu": {"type": "duration", "unit": "ms"}},
    "note": {"type": "string"}
  }
}
"""#
    }
}

cmd "nullable-rows" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["outer"],
  "properties": {
    "outer": {
      "type": "array",
      "items": {
        "type": ["object", "null"],
        "required": ["at"],
        "properties": {
          "at": {"type": "string", "format": "date-time"},
          "meta": {
            "type": "object",
            "required": ["tag"],
            "properties": {
              "tag": {"type": "string"},
              "opt": {"type": "integer"},
              "when": {"type": "string", "format": "date-time"}
            }
          }
        }
      }
    }
  }
}
"""#
    }
}

cmd "nullable-table-nested-fills" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {
    "outer": {
      "type": ["array", "null"],
      "items": {
        "type": "object",
        "required": ["id"],
        "properties": {
          "id": {"type": "integer"},
          "meta": {
            "type": "object",
            "required": ["tag"],
            "properties": {
              "tag": {"type": "string"},
              "opt": {"type": "integer"}
            }
          }
        }
      }
    }
  }
}
"""#
    }
}

cmd "allof-scoped-array" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "allOf": [
    {"items": {"type": "string", "format": "date-time"}},
    {"prefixItems": [{"type": "string"}]}
  ]
}
"""#
    }
}

cmd "allof-scoped-object" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "allOf": [
    {"required": ["a"], "properties": {"a": {"type": "string"}}},
    {"additionalProperties": {"type": "string", "format": "date-time"}}
  ]
}
"""#
    }
}

cmd "disc-mapping-sibling" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "Event": {
      "type": "object",
      "required": ["kind", "at"],
      "properties": {
        "kind": {"type": "string"},
        "at": {"type": "string", "format": "date-time"}
      }
    },
    "Count": {
      "type": "object",
      "required": ["kind", "n"],
      "properties": {
        "kind": {"type": "string"},
        "n": {"type": "integer"}
      }
    }
  },
  "type": "object",
  "discriminator": {
    "propertyName": "kind",
    "mapping": {
      "evt": "#/$defs/Event",
      "cnt": "#/$defs/Count"
    }
  },
  "oneOf": [
    {"$ref": "#/$defs/Event"},
    {"$ref": "#/$defs/Count"}
  ]
}
"""#
    }
}

cmd "jsonl-nullable-duration" {
    output "jsonl" framing="jsonl" default=#true {
        schema #"""
{
  "type": ["integer", "null"],
  "x-nu": {"type": "duration", "unit": "ms"}
}
"""#
    }
}

cmd "custom-non-jsonl-decoder" {
    output ("record<at: datetime>")"custom" framing="text" default=#true {
        nusage-decode #"do { let _ = "--objects"; $in | from json }"#
    }
}

cmd "custom-jsonl-decoder" {
    output ("table<at: datetime, id: int>")"custom" framing="jsonl" default=#true {
        nusage-decode #"lines | each { from json }"#
    }
}
"#####;

    let spec_path = dir.path().join("demo.usage.kdl");
    fs::write(&spec_path, spec).unwrap();
    let module = nusage::generate(&spec_path, None).unwrap();
    assert!(
        module.contains(r#"export def "demo bare-objects" []: nothing -> list<record>"#),
        "{module}"
    );
    assert!(
        module.contains(r#"export def "demo map-objects" []: nothing -> list<record>"#),
        "{module}"
    );
    assert!(
        module.contains(r#"export def "demo number-field" []: nothing -> record<score: number>"#),
        "{module}"
    );

    let module_path = dir.path().join("demo.nu");
    fs::write(&module_path, &module).unwrap();

    // 1. Bare & map object arrays work for empty and heterogeneous objects.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo bare-objects",
        r#"[{"a": 1}, {"b": 2}]"#,
    );
    assert_eq!(v.as_list().unwrap().len(), 2);
    let v = run_module_cmd(&bin_dir, &module_path, "demo bare-objects", "[]");
    assert!(v.as_list().unwrap().is_empty());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo map-objects",
        r#"[{"k": "v"}]"#,
    );
    assert_eq!(v.as_list().unwrap().len(), 1);

    // 2. Nullable x-nu with DIALECT_ID converts integer and keeps null.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nullable-xnu",
        r#"{"took": 250}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["took"].as_duration().unwrap(),
        250_000_000
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nullable-xnu",
        r#"{"took": null}"#,
    );
    assert!(v.as_record().unwrap()["took"].is_nothing());

    // 3. Nested optional fields inside tables fill cleanly (including empty and mixed rows).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nested-table-fills",
        r#"{"rows": []}"#,
    );
    assert!(v.as_record().unwrap()["rows"].as_list().unwrap().is_empty());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nested-table-fills",
        r#"{"rows": [{"id": 1}, {"id": 2, "meta": {"tag": "a"}, "sub": [{"k": "x"}, {"k": "y", "v": "z"}]}]}"#,
    );
    let rows = v.as_record().unwrap()["rows"].as_list().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].as_record().unwrap()["meta"].is_nothing());
    assert!(rows[0].as_record().unwrap()["sub"].is_nothing());
    assert!(rows[1].as_record().unwrap()["meta"].as_record().unwrap()["opt"].is_nothing());
    let sub = rows[1].as_record().unwrap()["sub"].as_list().unwrap();
    assert!(sub[0].as_record().unwrap()["v"].is_nothing());
    assert_eq!(sub[1].as_record().unwrap()["v"].as_str().unwrap(), "z");

    // 4. `number` accepts BOTH JSON integers and floats without Nu type mismatch.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo number-field",
        r#"{"score": 1}"#,
    );
    assert_eq!(v.as_record().unwrap()["score"].as_int().unwrap(), 1);
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo number-field",
        r#"{"score": 1.5}"#,
    );
    assert_eq!(v.as_record().unwrap()["score"].as_float().unwrap(), 1.5);

    // 5. List of nullable datetimes preserves null elements (`--keep-empty`) and converts timestamps.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo list-dates",
        r#"["2026-03-22T01:02:03Z", null]"#,
    );
    let items = v.as_list().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[0].as_date().is_ok());
    assert!(items[1].is_nothing());

    // 6. `prefixItems` tuple converts index 0 and keeps index 1.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo tuple-prefix",
        r#"["2026-03-22T01:02:03Z", 42]"#,
    );
    let items = v.as_list().unwrap();
    assert!(items[0].as_date().is_ok());
    assert_eq!(items[1].as_int().unwrap(), 42);

    // 7. Typed `additionalProperties` map converts dynamic keys while leaving fixed properties alone.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo typed-map",
        r#"{"label": "2026-03-22T01:02:03Z", "created": "2026-03-22T01:02:03Z"}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(rec["label"].as_str().unwrap(), "2026-03-22T01:02:03Z");
    assert!(rec["created"].as_date().is_ok());

    // 8. ISO 8601 `format: "duration"` and `contentEncoding: "base64url"` (padded & unpadded).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo iso-and-b64url",
        r#"{"ttl": "P1DT2H3M4.5S", "padded": "-_8=", "unpadded": "-_8"}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(
        rec["ttl"].as_duration().unwrap(),
        (86_400 + 7_200 + 180 + 4) * 1_000_000_000 + 500_000_000
    );
    assert_eq!(rec["padded"].as_binary().unwrap(), &[0xfb, 0xff]);
    assert_eq!(rec["unpadded"].as_binary().unwrap(), &[0xfb, 0xff]);

    // 9. Discriminated `oneOf` union converts only the matching branch (including optional field).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-union",
        r#"{"kind": "event", "at": "2026-03-22T01:02:03Z"}"#,
    );
    assert!(v.as_record().unwrap()["at"].as_date().is_ok());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-union",
        r#"{"kind": "event", "at": "2026-03-22T01:02:03Z", "updated": "2026-03-23T01:02:03Z"}"#,
    );
    assert!(v.as_record().unwrap()["updated"].as_date().is_ok());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-union",
        r#"{"kind": "text", "at": "not-a-date"}"#,
    );
    assert_eq!(v.as_record().unwrap()["at"].as_str().unwrap(), "not-a-date");

    // 10. JSONL framing with discriminated `oneOf` converts each line according to its branch.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-jsonl",
        "{\"kind\": \"event\", \"at\": \"2026-03-22T01:02:03Z\"}\n{\"kind\": \"count\", \"n\": 7}\n",
    );
    let rows = v.as_list().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].as_record().unwrap()["at"].as_date().is_ok());
    assert_eq!(rows[1].as_record().unwrap()["n"].as_int().unwrap(), 7);

    // 11. Draft 2020-12 `$ref` siblings merge properties, required, fills, and `x-nu`.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo ref-siblings",
        r#"{"id": 9, "took": 40}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(rec["id"].as_int().unwrap(), 9);
    assert_eq!(rec["took"].as_duration().unwrap(), 40_000_000);
    assert!(rec["note"].is_nothing());

    // 12. Blocker 3: Nullable row objects preserve `null` elements and convert non-null rows
    // without failing on `into datetime at` or `column_not_found`.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nullable-rows",
        r#"{"outer":[null,{"at":"2026-03-22T01:02:03Z"}]}"#,
    );
    let outer = v.as_record().unwrap()["outer"].as_list().unwrap();
    assert_eq!(outer.len(), 2);
    assert!(outer[0].is_nothing());
    assert!(outer[1].as_record().unwrap()["at"].as_date().is_ok());

    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo nullable-rows",
        r#"{"outer":[null,{"at":"2026-03-22T01:02:03Z","meta":{"tag":"a","when":"2026-03-23T01:02:03Z"}}]}"#,
    );
    let outer = v.as_record().unwrap()["outer"].as_list().unwrap();
    assert!(outer[0].is_nothing());
    assert!(
        outer[1].as_record().unwrap()["meta"].as_record().unwrap()["when"]
            .as_date()
            .is_ok()
    );

    // Nullable outer table with nested optional fills handles missing, null, empty, and mixed rows.
    for (input, expect_null, expect_len) in [
        ("{}", true, 0),
        (r#"{"outer": null}"#, true, 0),
        (r#"{"outer": []}"#, false, 0),
        (
            r#"{"outer": [{"id": 1}, {"id": 2, "meta": {"tag": "a"}}]}"#,
            false,
            2,
        ),
    ] {
        let v = run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nullable-table-nested-fills",
            input,
        );
        let field = &v.as_record().unwrap()["outer"];
        if expect_null {
            assert!(field.is_nothing(), "{input} => {v:?}");
        } else {
            let rows = field.as_list().unwrap();
            assert_eq!(rows.len(), expect_len, "{input} => {v:?}");
            if expect_len == 2 {
                assert!(rows[0].as_record().unwrap()["meta"].is_nothing());
                assert!(
                    rows[1].as_record().unwrap()["meta"].as_record().unwrap()["opt"].is_nothing()
                );
            }
        }
    }

    // 13. Blocker 4: `allOf` branch-local `items`+`prefixItems` and `properties`+`additionalProperties`.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo allof-scoped-array",
        r#"["2026-03-22T01:02:03Z", "2026-03-23T01:02:03Z"]"#,
    );
    let items = v.as_list().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[0].as_date().is_ok());
    assert!(items[1].as_date().is_ok());

    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo allof-scoped-object",
        r#"{"a": "2026-03-22T01:02:03Z", "b": "2026-03-23T01:02:03Z"}"#,
    );
    let rec = v.as_record().unwrap();
    assert!(rec["a"].as_date().is_ok());
    assert!(rec["b"].as_date().is_ok());

    // 14. Blocker 5: OpenAPI `discriminator.mapping` survives `"type": "object"` sibling constraint.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-mapping-sibling",
        r#"{"kind": "evt", "at": "2026-03-22T01:02:03Z"}"#,
    );
    assert!(v.as_record().unwrap()["at"].as_date().is_ok());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo disc-mapping-sibling",
        r#"{"kind": "cnt", "n": 42}"#,
    );
    assert_eq!(v.as_record().unwrap()["n"].as_int().unwrap(), 42);

    // 15. Blocker 6: JSONL nullable scalar duration and custom decoders (not sniffed by `--objects`).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo jsonl-nullable-duration",
        "1\nnull\n2\n",
    );
    let rows = v.as_list().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].as_duration().unwrap(), 1_000_000);
    assert!(rows[1].is_nothing());
    assert_eq!(rows[2].as_duration().unwrap(), 2_000_000);

    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo custom-non-jsonl-decoder",
        r#"{"at": "2026-03-22T01:02:03Z"}"#,
    );
    assert!(v.as_record().unwrap()["at"].as_date().is_ok());

    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo custom-jsonl-decoder",
        "{\"id\": 1, \"at\": \"2026-03-22T01:02:03Z\"}\n{\"id\": 2, \"at\": \"2026-03-23T01:02:03Z\"}\n",
    );
    let rows = v.as_list().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].as_record().unwrap()["at"].as_date().is_ok());
    assert!(rows[1].as_record().unwrap()["at"].as_date().is_ok());

    // 16. Non-blocking 2: Malformed base64url padding is rejected in Nu rather than over-stripped.
    for bad in [
        r#"{"ttl": "PT1S", "padded": "-_8===", "unpadded": "-_8"}"#,
        r#"{"ttl": "PT1S", "padded": "AQID=", "unpadded": "-_8"}"#,
        r#"{"ttl": "PT1S", "padded": "AQ=", "unpadded": "-_8"}"#,
    ] {
        let out = run_module_cmd_raw(&bin_dir, &module_path, "demo iso-and-b64url", bad);
        assert!(
            !out.status.success(),
            "malformed base64url padding should fail, but succeeded on {bad}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}
