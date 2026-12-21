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
    "Num": {"type": "integer", "minimum": 0}
  },
  "$ref": "#/$defs/Base",
  "required": ["took"],
  "properties": {
    "took": {"$ref": "#/$defs/Num", "type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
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
        "kind": {"const": "evt"},
        "at": {"type": "string", "format": "date-time"}
      }
    },
    "Count": {
      "type": "object",
      "required": ["kind", "n"],
      "properties": {
        "kind": {"const": "cnt"},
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

cmd "repeated-ref-allof" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "Base": {
      "type": "object",
      "required": ["at"],
      "properties": {"at": {"type": "string", "format": "date-time"}}
    }
  },
  "allOf": [
    {"$ref": "#/$defs/Base"},
    {
      "type": "object",
      "required": ["nested"],
      "properties": {"nested": {"$ref": "#/$defs/Base"}}
    }
  ]
}
"""#
    }
}

cmd "unsat-opt-prop" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "allOf": [
    {"properties": {"x": {"type": "integer"}}},
    {"additionalProperties": {"type": "string", "format": "date-time"}}
  ]
}
"""#
    }
}

cmd "unsat-tuple-pos" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "allOf": [
    {"prefixItems": [{"type": "integer"}]},
    {"items": {"type": "string", "format": "date-time"}}
  ]
}
"""#
    }
}

cmd "pattern-and-addl" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "patternProperties": {"^x": {"type": "integer"}, "^num_\\d+$": {"type": "integer"}},
  "additionalProperties": {"type": "string", "format": "date-time"}
}
"""#
    }
}

cmd "plain-tag-with-converted-kind" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "type": "object",
      "required": ["kind", "tag", "val"],
      "properties": {
        "kind": {"type": "integer", "const": 1, "x-nu": {"type": "duration", "unit": "ms"}},
        "tag": {"const": "a"},
        "val": {"type": "string", "format": "date-time"}
      }
    },
    {
      "type": "object",
      "required": ["kind", "tag", "val"],
      "properties": {
        "kind": {"type": "integer", "const": 2},
        "tag": {"const": "b"},
        "val": {"type": "integer"}
      }
    }
  ]
}
"""#
    }
}

cmd "ascii-digit-pattern" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "patternProperties": {"^\\d+$": true},
  "additionalProperties": {"type": "string", "format": "date-time"}
}
"""#
    }
}

cmd "nullable-x-nu-oneof" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": ["integer", "null"],
  "x-nu": {"type": "duration", "unit": "ms"},
  "oneOf": [{"type": "integer"}, {"type": "null"}]
}
"""#
    }
}

cmd "incompat-enum-opt" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"x": {"type": "integer", "enum": ["hello"]}}
}
"""#
    }
}

cmd "scoped-union-ab" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "allOf": [
    {"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]},
    {"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]}
  ]
}
"""#
    }
}

cmd "scoped-union-ba" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "allOf": [
    {"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]},
    {"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]}
  ]
}
"""#
    }
}

cmd "container-const-obj" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
  "const": {"n": 1}
}
"""#
    }
}

cmd "container-enum-obj" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
  "enum": [{"n": 1}]
}
"""#
    }
}

cmd "container-const-arr" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
  "const": [1]
}
"""#
    }
}

cmd "overlap-oneof-opt" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"x": {"oneOf": [{"type": ["string", "null"]}, {"type": "null"}]}}
}
"""#
    }
}

cmd "int-disc-union" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "type": "object",
      "required": ["kind", "n"],
      "properties": {
        "kind": {"const": 1},
        "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
      }
    },
    {
      "type": "object",
      "required": ["kind", "n"],
      "properties": {
        "kind": {"const": 2},
        "n": {"type": "integer"}
      }
    }
  ]
}
"""#
    }
}

cmd "const-empty-opt-nullable" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"x": {"type": ["string", "null"]}},
  "const": {}
}
"""#
    }
}

cmd "enum-n-opt-nullable" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {
    "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "x": {"type": ["string", "null"]}
  },
  "enum": [{"n": 1}]
}
"""#
    }
}

cmd "const-explicit-null" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {"x": {"type": ["string", "null"]}},
  "const": {"x": null}
}
"""#
    }
}

cmd "newline-disc-array" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "oneOf": [
      {
        "type": "object",
        "required": ["kind", "n"],
        "properties": {
          "kind": {"const": "a\nb"},
          "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
        }
      },
      {
        "type": "object",
        "required": ["kind", "n"],
        "properties": {
          "kind": {"const": "a b"},
          "n": {"type": "integer"}
        }
      }
    ]
  }
}
"""#
    }
}

cmd "flag-shaped-disc" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "type": "object",
      "required": ["--kind", "--n"],
      "properties": {
        "--kind": {"const": 1},
        "--n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
      }
    },
    {
      "type": "object",
      "required": ["--kind", "--n"],
      "properties": {
        "--kind": {"const": 2},
        "--n": {"type": "integer"}
      }
    }
  ]
}
"""#
    }
}

cmd "flag-shaped-opt-fill" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["--at"],
  "properties": {
    "--at": {"type": "string", "format": "date-time"},
    "--opt": {"type": ["string", "null"]}
  }
}
"""#
    }
}

cmd "angle-bracket-col" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["a>b"],
  "properties": {
    "a>b": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  }
}
"""#
    }
}

cmd "if-contains-enum" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "if": {"contains": {"enum": [{}, {"x": null}]}},
  "else": false
}
"""#
    }
}

cmd "root-contains-enum" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"enum": [{}, {"x": null}]}
}
"""#
    }
}

cmd "contains-not-enum" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"not": {"enum": [{"x": null}]}},
  "maxContains": 1
}
"""#
    }
}

cmd "dt-unique-contains-z" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "string", "format": "date-time"},
  "uniqueItems": true,
  "contains": {"pattern": "Z$"}
}
"""#
    }
}

cmd "dur-unique-contains-s" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "string", "format": "duration"},
  "uniqueItems": true,
  "contains": {"pattern": "S$"}
}
"""#
    }
}

cmd "dt-pattern-dot0z" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "string",
  "format": "date-time",
  "pattern": "\\.0Z$"
}
"""#
    }
}

cmd "dur-unique-only" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "string", "format": "duration"},
  "uniqueItems": true
}
"""#
    }
}

cmd "b64url-12-if-anyof" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "string", "contentEncoding": "base64url"},
  "contains": {"const": "AQ=="},
  "minContains": 6,
  "maxContains": 6,
  "if": {
    "anyOf": [
      {"prefixItems": [{"const": "AQ=="}]},
      {"prefixItems": [true, {"const": "AQ=="}]},
      {"prefixItems": [true, true, {"const": "AQ=="}]},
      {"prefixItems": [true, true, true, {"const": "AQ=="}]},
      {"prefixItems": [true, true, true, true, {"const": "AQ=="}]},
      {"prefixItems": [true, true, true, true, true, {"const": "AQ=="}]}
    ]
  },
  "then": false
}
"""#
    }
}

cmd "unique-injective" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["durs", "blobs"],
  "properties": {
    "durs": {
      "type": "array",
      "uniqueItems": true,
      "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
    },
    "blobs": {
      "type": "array",
      "uniqueItems": true,
      "items": {"type": "string", "contentEncoding": "base64"}
    }
  }
}
"""#
    }
}

cmd "benign-if-other-field" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["kind", "at"],
  "properties": {
    "kind": {"type": "string"},
    "at": {"type": "string", "format": "date-time"}
  },
  "if": {"properties": {"kind": {"const": "a"}}},
  "then": {"properties": {"at": {"type": "string", "format": "date-time"}}}
}
"""#
    }
}

cmd "contains-not-props-str" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"not": {"properties": {"x": {"type": "string"}}}},
  "maxContains": 1
}
"""#
    }
}

cmd "contains-props-str" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"properties": {"x": {"type": "string"}}},
  "maxContains": 1
}
"""#
    }
}

cmd "contains-props-false" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"properties": {"x": false}},
  "maxContains": 1
}
"""#
    }
}

cmd "contains-addl-false" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"additionalProperties": false},
  "maxContains": 1
}
"""#
    }
}

cmd "anchor-ref-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "p": {"$anchor": "ends", "pattern": "\\.0Z$"}
  },
  "type": "array",
  "items": {"type": "string", "format": "date-time"},
  "contains": {"$ref": "#ends"}
}
"""#
    }
}

cmd "dynref-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "p": {"pattern": "\\.0Z$"}
  },
  "type": "array",
  "items": {"type": "string", "format": "date-time"},
  "contains": {"$dynamicRef": "#/$defs/p"}
}
"""#
    }
}

cmd "dynref-anchor-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "p": {"$dynamicAnchor": "ends", "pattern": "\\.0Z$"}
  },
  "type": "array",
  "items": {"type": "string", "format": "date-time"},
  "contains": {"$dynamicRef": "#ends"}
}
"""#
    }
}

cmd "dynref-root" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "p": {"pattern": "\\.0Z$"}
  },
  "type": "string",
  "format": "date-time",
  "$dynamicRef": "#/$defs/p"
}
"""#
    }
}

cmd "unresolved-ref-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$id": "https://example.test/root",
  "$defs": {
    "ext": {
      "$id": "https://example.test/ext",
      "pattern": "\\.0Z$"
    }
  },
  "type": "array",
  "items": {"type": "string", "format": "date-time"},
  "contains": {"$ref": "https://example.test/ext"}
}
"""#
    }
}

cmd "unique-num-filesize" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["number", "null"],
    "x-nu": {"type": "filesize", "unit": "b"}
  }
}
"""#
    }
}

cmd "unique-num-duration" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["number", "null"],
    "x-nu": {"type": "duration", "unit": "ns"}
  }
}
"""#
    }
}

cmd "unique-num-datetime" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["number", "null"],
    "x-nu": {"type": "datetime", "unit": "ns"}
  }
}
"""#
    }
}

cmd "num-xnu-frac-min" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "minimum": 1.5,
  "x-nu": {"type": "filesize", "unit": "b"}
}
"""#
    }
}

cmd "num-xnu-multiple-of" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "multipleOf": 0.1,
  "x-nu": {"type": "filesize", "unit": "b"}
}
"""#
    }
}

cmd "unique-int-filesize" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["integer", "null"],
    "x-nu": {"type": "filesize", "unit": "b"}
  }
}
"""#
    }
}

cmd "plain-num-duration" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "x-nu": {"type": "duration", "unit": "sec"}
}
"""#
    }
}

cmd "presence-if-then-else" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {
    "x": {"type": ["string", "null"]},
    "y": {"type": ["string", "null"]}
  },
  "if": {"required": ["x"]},
  "then": {"maxProperties": 1},
  "else": {"required": ["y"]}
}
"""#
    }
}

cmd "presence-if-then-else-array" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {
      "x": {"type": ["string", "null"]},
      "y": {"type": ["string", "null"]}
    },
    "if": {"required": ["x"]},
    "then": {"maxProperties": 1},
    "else": {"required": ["y"]}
  }
}
"""#
    }
}

cmd "presence-dep-schemas" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {
    "x": {"type": ["string", "null"]},
    "y": {"type": ["string", "null"]}
  },
  "dependentSchemas": {
    "x": {"maxProperties": 1},
    "y": {"maxProperties": 1}
  }
}
"""#
    }
}

cmd "presence-min-max-one" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "properties": {
    "x": {"type": ["string", "null"]},
    "y": {"type": ["string", "null"]}
  },
  "minProperties": 1,
  "maxProperties": 1
}
"""#
    }
}

cmd "benign-req-id-opt-x" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["id"],
  "properties": {
    "id": {"type": "integer"},
    "x": {"type": ["string", "null"]}
  }
}
"""#
    }
}

cmd "unique-int-kb" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["integer", "null"],
    "x-nu": {"type": "filesize", "unit": "kB"}
  }
}
"""#
    }
}

cmd "unique-int-us-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["integer", "null"],
    "x-nu": {"type": "duration", "unit": "us"}
  }
}
"""#
    }
}

cmd "unique-int-us-dt" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": ["integer", "null"],
    "x-nu": {"type": "datetime", "unit": "us"}
  }
}
"""#
    }
}

cmd "num-xnu-big-min" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "minimum": 9007199254740971,
  "x-nu": {"type": "filesize", "unit": "kB"}
}
"""#
    }
}

cmd "contains-format-hostname" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {"type": "string", "contentEncoding": "base64url"},
  "contains": {"format": "hostname"},
  "maxContains": 1
}
"""#
    }
}

cmd "contains-anchor-format-hostname" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "$defs": {
    "h": {"$anchor": "ends", "format": "hostname"}
  },
  "type": "array",
  "items": {"type": "string", "contentEncoding": "base64url"},
  "contains": {"$ref": "#ends"},
  "maxContains": 1
}
"""#
    }
}

cmd "dt-allof-idn-hostname" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "string",
  "format": "date-time",
  "allOf": [{"format": "idn-hostname"}]
}
"""#
    }
}

cmd "dur-allof-hostname" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "string",
  "format": "duration",
  "allOf": [{"format": "hostname"}]
}
"""#
    }
}

cmd "plain-date-time" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "string",
  "format": "date-time"
}
"""#
    }
}

cmd "plain-iso-duration" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "string",
  "format": "duration"
}
"""#
    }
}

cmd "contains-enum-empty-or-str" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"enum": [{}, {"x": "s"}]},
  "maxContains": 1
}
"""#
    }
}

cmd "contains-const-empty" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "items": {
    "type": "object",
    "properties": {"x": {"type": ["string", "null"]}}
  },
  "contains": {"const": {}},
  "maxContains": 1
}
"""#
    }
}

cmd "unique-int-ns-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": "integer",
    "x-nu": {"type": "duration", "unit": "ns"}
  }
}
"""#
    }
}

cmd "unique-int-b-fs" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": "integer",
    "x-nu": {"type": "filesize", "unit": "b"}
  }
}
"""#
    }
}

cmd "unique-int-ns-dt" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {
    "type": "integer",
    "x-nu": {"type": "datetime", "unit": "ns"}
  }
}
"""#
    }
}

cmd "num-ms-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "x-nu": {"type": "duration", "unit": "ms"}
}
"""#
    }
}

cmd "num-kb-fs" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "number",
  "x-nu": {"type": "filesize", "unit": "kB"}
}
"""#
    }
}

cmd "implicit-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "items": {
    "type": "integer",
    "x-nu": {"type": "duration", "unit": "ms"}
  }
}
"""#
    }
}

cmd "implicit-prefix-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "prefixItems": [
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "implicit-addl-props" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "additionalProperties": {
    "type": "integer",
    "x-nu": {"type": "duration", "unit": "ms"}
  }
}
"""#
    }
}

cmd "implicit-props" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "properties": {
    "a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "opt": {"type": "string"}
  }
}
"""#
    }
}

cmd "implicit-props-req" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "required": ["a"],
  "properties": {
    "a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  }
}
"""#
    }
}

cmd "nested-implicit-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["v"],
  "properties": {
    "v": {
      "items": {
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"}
      }
    }
  }
}
"""#
    }
}

cmd "nested-implicit-props" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["v"],
  "properties": {
    "v": {
      "properties": {
        "a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
        "opt": {"type": "string"}
      }
    }
  }
}
"""#
    }
}

cmd "num-sec-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{"type":"number","x-nu":{"type":"duration","unit":"sec"}}
"""#
    }
}

cmd "num-us-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{"type":"number","x-nu":{"type":"duration","unit":"us"}}
"""#
    }
}

cmd "num-us-dt" {
    output "json" framing="json" default=#true {
        schema #"""
{"type":"number","x-nu":{"type":"datetime","unit":"us"}}
"""#
    }
}

cmd "contradictory-obj-addl-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "required": ["a"],
  "additionalProperties": false,
  "items": {
    "type": "integer",
    "x-nu": {"type": "duration", "unit": "ms"}
  }
}
"""#
    }
}

cmd "contradictory-obj-prop-false-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "required": ["a"],
  "properties": {"a": false},
  "items": {
    "type": "integer",
    "x-nu": {"type": "duration", "unit": "ms"}
  }
}
"""#
    }
}

cmd "contradictory-obj-addl-oneof-null" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "required": ["a"],
      "additionalProperties": false,
      "items": {
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"}
      }
    },
    {"type": "null"}
  ]
}
"""#
    }
}

cmd "contradictory-obj-prop-false-oneof-null" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "required": ["a"],
      "properties": {"a": false},
      "items": {
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"}
      }
    },
    {"type": "null"}
  ]
}
"""#
    }
}

cmd "contradictory-obj-addl-anyof-null" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "anyOf": [
    {
      "required": ["a"],
      "additionalProperties": false,
      "items": {
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"}
      }
    },
    {"type": "null"}
  ]
}
"""#
    }
}

cmd "contradictory-obj-not-null-oneof-null" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {
      "not": {"type": "null"},
      "required": ["a"],
      "additionalProperties": false,
      "items": {
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"}
      }
    },
    {"type": "null"}
  ]
}
"""#
    }
}

cmd "uneval-items-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "unevaluatedItems": {"type": "integer", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}
}
"""#
    }
}

cmd "uneval-items-allof-prefix" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "allOf": [{"prefixItems": [{"type": "string"}]}],
  "unevaluatedItems": {"type": "integer", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}
}
"""#
    }
}

cmd "uneval-items-if-true" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "if": true,
  "then": {"prefixItems": [{"type": "string"}]},
  "unevaluatedItems": {"type": "integer", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}
}
"""#
    }
}

cmd "uneval-props-dur" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "unevaluatedProperties": {"type": "integer", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}
}
"""#
    }
}

cmd "uneval-props-allof-if" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "allOf": [{"properties": {"head": {"type": "string"}}}],
  "if": {"properties": {"head": {"const": "ok"}}},
  "then": {"required": ["d"]},
  "unevaluatedProperties": {"type": "integer", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}
}
"""#
    }
}

cmd "contra-nullable-obj-oneof-addl" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": ["object", "null"], "required": ["a"], "additionalProperties": false},
    {"type": "array", "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
  ]
}
"""#
    }
}

cmd "contra-nullable-obj-anyof-prop-false" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "anyOf": [
    {"type": ["object", "null"], "required": ["a"], "properties": {"a": false}},
    {"type": "array", "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
  ]
}
"""#
    }
}

cmd "contra-nullable-obj-oneof-pat-false" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": ["object", "null"], "required": ["a"], "patternProperties": {"^a$": false}},
    {"type": "array", "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
  ]
}
"""#
    }
}

cmd "unique-num-fs-bytes" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "array",
  "uniqueItems": true,
  "items": {"type": "number", "x-nu": {"type": "filesize", "unit": "b"}}
}
"""#
    }
}

cmd "plain-number-sci" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "number"}
"""#
    }
}

cmd "ref-num-const-1" {
    output "json" framing="json" default=#true {
        schema #"""
{"$defs": {"n": {"type": "number"}}, "$ref": "#/$defs/n", "const": 1}
"""#
    }
}

cmd "ref-num-const-1-0" {
    output "json" framing="json" default=#true {
        schema #"""
{"$defs": {"n": {"type": "number"}}, "$ref": "#/$defs/n", "const": 1.0}
"""#
    }
}

cmd "ref-num-enum-1-2" {
    output "json" framing="json" default=#true {
        schema #"""
{"$defs": {"n": {"type": "number"}}, "$ref": "#/$defs/n", "enum": [1, 2]}
"""#
    }
}

cmd "int-const-1" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "integer", "const": 1}
"""#
    }
}

cmd "redir-prop-names" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "type": "object",
  "required": ["out>", "err>", "o>", "e>", "o+e>", "e+o>", "a>b", "a<b", "a|b", "a:b", "a,b", "a b", "123", "null", "true"],
  "properties": {
    "out>": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "err>": {"type": "string", "format": "date-time"},
    "o>": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "e>": {"type": "integer"},
    "o+e>": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "e+o>": {"type": "string"},
    "a>b": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "a<b": {"type": "integer"},
    "a|b": {"type": "string"},
    "a:b": {"type": "string"},
    "a,b": {"type": "string"},
    "a b": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "123": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
    "null": {"type": "string"},
    "true": {"type": "boolean"},
    "opt_out>": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  }
}
"""#
    }
}

cmd "num-max-safe-fs" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "number", "maximum": 9007199254740992, "x-nu": {"type": "filesize", "unit": "b"}}
"""#
    }
}

cmd "num-strict-err" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "number", "maximum": 9007199254740992, "x-nu": {"type": "filesize", "unit": "b"}}
"""#
    }
    nusage-error "Boom" code=10
}

cmd "contra-contains-false-oneof" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": ["array", "null"], "contains": false},
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "contra-contains-false-anyof" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "anyOf": [
    {"type": ["array", "null"], "contains": false},
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "contra-min-gt-max-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": ["array", "null"], "contains": {"type": "string"}, "minContains": 3, "maxContains": 2},
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "contra-min-contains-gt-max-items" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "oneOf": [
    {"type": ["array", "null"], "contains": {"type": "string"}, "minContains": 3, "maxItems": 2},
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "contra-nested-contains" {
    output "json" framing="json" default=#true {
        schema #"""
{
  "anyOf": [
    {"type": ["array", "null"], "contains": {"type": "array", "contains": false}},
    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
  ]
}
"""#
    }
}

cmd "plain-integer" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "integer"}
"""#
    }
}

cmd "uneval-items-int" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "array", "unevaluatedItems": {"type": "integer"}}
"""#
    }
}

cmd "rec-int-field" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}}
"""#
    }
}

cmd "uneval-props-int" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "object", "unevaluatedProperties": {"type": "integer"}}
"""#
    }
}

cmd "table-int-field" {
    output "json" framing="json" default=#true {
        schema #"""
{"type": "array", "items": {"type": "object", "required": ["id"], "properties": {"id": {"type": "integer"}}}}
"""#
    }
}

cmd "union-int-str" {
    output "json" framing="json" default=#true {
        schema #"""
{"oneOf": [{"type": "integer"}, {"type": "string"}]}
"""#
    }
}

cmd "union-int-list-str" {
    output "json" framing="json" default=#true {
        schema #"""
{"oneOf": [{"type": "array", "items": {"type": "integer"}}, {"type": "string"}]}
"""#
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

    // 17. Re-review blocker 1: Repeated `$ref` in `allOf` converts BOTH root `at` and `nested.at`.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo repeated-ref-allof",
        r#"{"at": "2026-03-22T01:02:03Z", "nested": {"at": "2026-03-23T04:05:06Z"}}"#,
    );
    let rec = v.as_record().unwrap();
    assert!(rec["at"].as_date().is_ok());
    assert!(rec["nested"].as_record().unwrap()["at"].as_date().is_ok());

    // 18. Re-review blocker 4: Unsatisfiable optional property and tuple position still decode
    // satisfiable documents (`{}`, `{"y": "..."}`, `[]`).
    let v = run_module_cmd(&bin_dir, &module_path, "demo unsat-opt-prop", "{}");
    assert!(v.as_record().unwrap().is_empty());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unsat-opt-prop",
        r#"{"y": "2026-03-22T01:02:03Z"}"#,
    );
    assert!(v.as_record().unwrap()["y"].as_date().is_ok());
    let v = run_module_cmd(&bin_dir, &module_path, "demo unsat-tuple-pos", "[]");
    assert!(v.as_list().unwrap().is_empty());

    // 19. Re-review blocker 8: `patternProperties` keys stay integers while other keys convert to datetime.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo pattern-and-addl",
        r#"{"x": 42}"#,
    );
    assert_eq!(v.as_record().unwrap()["x"].as_int().unwrap(), 42);
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo pattern-and-addl",
        r#"{"x": 42, "num_7": 9, "at": "2026-03-22T01:02:03Z"}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(rec["x"].as_int().unwrap(), 42);
    assert_eq!(rec["num_7"].as_int().unwrap(), 9);
    assert!(rec["at"].as_date().is_ok());

    // 20. Re-review blocker 5: Plain `tag` discriminator converts both `kind` (ms) and `val` (datetime).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo plain-tag-with-converted-kind",
        r#"{"kind": 1, "tag": "a", "val": "2026-03-22T01:02:03Z"}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(rec["kind"].as_duration().unwrap(), 1_000_000);
    assert!(rec["val"].as_date().is_ok());

    // 21. Re-review #2 blocker 3: ECMA-262 `\d` excludes ASCII `"7"` only; Arabic-Indic `"٢"`
    // converts via `additionalProperties` to datetime in Nu 0.117.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo ascii-digit-pattern",
        r#"{"٢": "2026-03-22T01:02:03Z", "7": 9}"#,
    );
    let rec = v.as_record().unwrap();
    assert!(rec["٢"].as_date().is_ok());
    assert_eq!(rec["7"].as_int().unwrap(), 9);

    // 22. Re-review #2 blocker 5: nullable `x-nu` narrowed by `oneOf` decodes both `5` and `null`.
    let v = run_module_cmd(&bin_dir, &module_path, "demo nullable-x-nu-oneof", "5");
    assert_eq!(v.as_duration().unwrap(), 5_000_000);
    let v = run_module_cmd(&bin_dir, &module_path, "demo nullable-x-nu-oneof", "null");
    assert!(v.is_nothing());

    // 23. Re-review #2 blocker 8: optional property with incompatible non-empty enum allows `{}`.
    let v = run_module_cmd(&bin_dir, &module_path, "demo incompat-enum-opt", "{}");
    assert!(v.as_record().unwrap().is_empty());

    // 24. Re-review #3 blocker 1: identical unions in different `$id` resources preserve
    // conversions in both `[a, b]` and `[b, a]` branch orders.
    let v = run_module_cmd(&bin_dir, &module_path, "demo scoped-union-ab", "1");
    assert_eq!(v.as_duration().unwrap(), 1_000_000);
    let v = run_module_cmd(&bin_dir, &module_path, "demo scoped-union-ba", "1");
    assert_eq!(v.as_duration().unwrap(), 1_000_000);

    // 25. Re-review #3 blocker 4: container-level `const` and `enum` preserve nested conversions.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo container-const-obj",
        r#"{"n": 1}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["n"].as_duration().unwrap(),
        1_000_000
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo container-enum-obj",
        r#"{"n": 1}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["n"].as_duration().unwrap(),
        1_000_000
    );
    let v = run_module_cmd(&bin_dir, &module_path, "demo container-const-arr", "[1]");
    assert_eq!(v.as_list().unwrap()[0].as_duration().unwrap(), 1_000_000);

    // 26. Re-review #3 blocker 5: optional field with overlapping `oneOf` arms decodes `{}` cleanly.
    let v = run_module_cmd(&bin_dir, &module_path, "demo overlap-oneof-opt", "{}");
    assert!(v.as_record().unwrap()["x"].is_nothing());

    // 27. Re-review #4 blocker 2: exact integer discriminator matches `1` and `1.0`, leaves `2`
    // unconverted, and refuses to conflate `1.0000000000000002` with `1` in Nu 0.117.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo int-disc-union",
        r#"{"kind": 1, "n": 5}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["n"].as_duration().unwrap(),
        5_000_000
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo int-disc-union",
        r#"{"kind": 1.0, "n": 5}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["n"].as_duration().unwrap(),
        5_000_000
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo int-disc-union",
        r#"{"kind": 2, "n": 5}"#,
    );
    assert_eq!(v.as_record().unwrap()["n"].as_int().unwrap(), 5);
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo int-disc-union",
        r#"{"kind": 1.0000000000000002, "n": 5}"#,
    );
    assert_eq!(v.as_record().unwrap()["n"].as_int().unwrap(), 5);

    // 28. Re-review #4 blocker 4: container literals omit forbidden synthetic nulls and keep
    // explicitly present `null`.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo const-empty-opt-nullable",
        "{}",
    );
    assert!(v.as_record().unwrap().is_empty());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo enum-n-opt-nullable",
        r#"{"n": 1}"#,
    );
    let rec = v.as_record().unwrap();
    assert_eq!(rec["n"].as_duration().unwrap(), 1_000_000);
    assert!(rec.get("x").is_none());
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo const-explicit-null",
        r#"{"x": null}"#,
    );
    assert!(v.as_record().unwrap()["x"].is_nothing());

    // 29. Re-review #5 blocker 4: string discriminator values with embedded newlines stay distinct
    // from space-separated tags after one-line step rendering (`[{"kind":"a\nb","n":5},{"kind":"a b","n":5}]` -> `[5ms, 5]`).
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo newline-disc-array",
        r#"[{"kind":"a\nb","n":5},{"kind":"a b","n":5}]"#,
    );
    let items = v.as_list().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].as_record().unwrap()["n"].as_duration().unwrap(),
        5_000_000
    );
    assert_eq!(items[1].as_record().unwrap()["n"].as_int().unwrap(), 5);

    // 30. Re-review #5 blocker 5: flag-shaped discriminator (`--kind`), converted field (`--n`),
    // and optional fill (`--opt`) parse and execute cleanly in Nu 0.117.
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo flag-shaped-disc",
        r#"{"--kind": 1, "--n": 5}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["--n"].as_duration().unwrap(),
        5_000_000
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo flag-shaped-disc",
        r#"{"--kind": 2, "--n": 5}"#,
    );
    assert_eq!(v.as_record().unwrap()["--n"].as_int().unwrap(), 5);

    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo flag-shaped-opt-fill",
        r#"{"--at": "2026-03-22T01:02:03Z"}"#,
    );
    let rec = v.as_record().unwrap();
    assert!(rec["--at"].as_date().is_ok());
    assert!(rec["--opt"].is_nothing());

    // Re-review #6 note: angle-bracket column names (`a>b`) quote cleanly in `record<"a>b": duration>`
    // and execute through Nushell without syntax errors.
    assert!(
        module.contains(
            r#"export def "demo angle-bracket-col" []: nothing -> record<"a>b": duration>"#
        ),
        "{module}"
    );
    let v = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo angle-bracket-col",
        r#"{"a>b": 25}"#,
    );
    assert_eq!(
        v.as_record().unwrap()["a>b"].as_duration().unwrap(),
        25_000_000
    );

    // Re-review #9 blocker 2: generated Nu preserves absent vs explicit `null` for `if.contains`
    // and root `contains` container enums (`[{}, {"x": null}]` stays `[{}, {x: null}]`).
    for cmd_name in ["demo if-contains-enum", "demo root-contains-enum"] {
        let v = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"[{}, {"x": null}]"#);
        let items = v.as_list().unwrap();
        assert_eq!(items.len(), 2, "{cmd_name}: {items:?}");
        assert!(
            items[0].as_record().unwrap().is_empty(),
            "{cmd_name}: expected absent `x` on row 0, got {:?}",
            items[0]
        );
        let row1 = items[1].as_record().unwrap();
        assert_eq!(row1.len(), 1, "{cmd_name}: {row1:?}");
        assert!(row1["x"].is_nothing(), "{cmd_name}: {row1:?}");
    }

    // Re-review #10 blocker 1: `contains.not.enum` preserves absent vs explicit `null` in BOTH
    // element orders (`[{"x":null},{}]` and `[{},{"x":null}]`) in generated Nu 0.117.
    let v_first = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo contains-not-enum",
        r#"[{"x": null}, {}]"#,
    );
    let first_items = v_first.as_list().unwrap();
    assert_eq!(first_items.len(), 2);
    assert!(first_items[0].as_record().unwrap()["x"].is_nothing());
    assert!(first_items[1].as_record().unwrap().is_empty());

    let v_second = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo contains-not-enum",
        r#"[{}, {"x": null}]"#,
    );
    let second_items = v_second.as_list().unwrap();
    assert_eq!(second_items.len(), 2);
    assert!(second_items[0].as_record().unwrap().is_empty());
    assert!(second_items[1].as_record().unwrap()["x"].is_nothing());

    // Re-review #10 blockers 2, 3, 4, 5: wire-spelling-sensitive many-to-one string schemas
    // decode as exact lossless `string` / `list<string>` in generated Nu 0.117.
    let v_dt_uc = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dt-unique-contains-z",
        r#"["2024-01-01T00:00:00Z","2024-01-01T00:00:00.000Z"]"#,
    );
    let dt_uc_strs: Vec<&str> = v_dt_uc
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        dt_uc_strs,
        vec!["2024-01-01T00:00:00Z", "2024-01-01T00:00:00.000Z"]
    );

    let v_dur_uc = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dur-unique-contains-s",
        r#"["PT60S","PT1M0S"]"#,
    );
    let dur_uc_strs: Vec<&str> = v_dur_uc
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(dur_uc_strs, vec!["PT60S", "PT1M0S"]);

    let v_dot0z = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dt-pattern-dot0z",
        r#""2024-01-01T00:00:00.0Z""#,
    );
    assert_eq!(v_dot0z.as_str().unwrap(), "2024-01-01T00:00:00.0Z");

    let v_dur4 = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dur-unique-only",
        r#"["PT1S","PT0M1S","P0DT1S","PT0H0M1S"]"#,
    );
    let dur4_strs: Vec<&str> = v_dur4
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(dur4_strs, vec!["PT1S", "PT0M1S", "P0DT1S", "PT0H0M1S"]);

    let v_b64_12 = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo b64url-12-if-anyof",
        r#"["AQ","AQ","AQ","AQ","AQ","AQ","AQ==","AQ==","AQ==","AQ==","AQ==","AQ=="]"#,
    );
    let b64_12_strs: Vec<&str> = v_b64_12
        .as_list()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        b64_12_strs,
        vec![
            "AQ", "AQ", "AQ", "AQ", "AQ", "AQ", "AQ==", "AQ==", "AQ==", "AQ==", "AQ==", "AQ=="
        ]
    );

    // Precision checks in generated Nu 0.117: injective `x-nu` integer and strict `base64` still
    // convert under `uniqueItems: true`, and benign `if`/`then` on `kind` still converts `at`.
    let v_inj = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-injective",
        r#"{"durs":[1,2],"blobs":["AQ==","Ag=="]}"#,
    );
    let inj_rec = v_inj.as_record().unwrap();
    assert_eq!(
        inj_rec["durs"].as_list().unwrap()[0].as_duration().unwrap(),
        1_000_000
    );
    assert_eq!(
        inj_rec["blobs"].as_list().unwrap()[1].as_binary().unwrap(),
        &[2u8]
    );

    let v_benign = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo benign-if-other-field",
        r#"{"kind":"a","at":"2024-01-01T00:00:00Z"}"#,
    );
    assert!(v_benign.as_record().unwrap()["at"].as_date().is_ok());

    // Re-review #11 blocker 1: `contains.not.properties.x: {type: string}`,
    // `contains.properties.x: {type: string}`, `contains.properties.x: false`, and
    // `contains.additionalProperties: false` preserve absent vs explicit `null` in BOTH element
    // orders (`[{"x": null}, {}]` and `[{}, {"x": null}]`) in generated Nu 0.117.
    for cmd_name in [
        "demo contains-not-props-str",
        "demo contains-props-str",
        "demo contains-props-false",
        "demo contains-addl-false",
    ] {
        let v_first = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"[{"x": null}, {}]"#);
        let first_items = v_first.as_list().unwrap();
        assert_eq!(first_items.len(), 2, "{cmd_name}: {first_items:?}");
        assert!(
            first_items[0].as_record().unwrap()["x"].is_nothing(),
            "{cmd_name}: {first_items:?}"
        );
        assert!(
            first_items[1].as_record().unwrap().is_empty(),
            "{cmd_name}: {first_items:?}"
        );

        let v_second = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"[{}, {"x": null}]"#);
        let second_items = v_second.as_list().unwrap();
        assert_eq!(second_items.len(), 2, "{cmd_name}: {second_items:?}");
        assert!(
            second_items[0].as_record().unwrap().is_empty(),
            "{cmd_name}: {second_items:?}"
        );
        assert!(
            second_items[1].as_record().unwrap()["x"].is_nothing(),
            "{cmd_name}: {second_items:?}"
        );
    }

    // Re-review #11 blocker 2: `$anchor`, `$dynamicRef` (root & under `contains`), and
    // unresolved cross-resource `$ref` preserve `.0Z` verbatim in generated Nu 0.117.
    for cmd_name in [
        "demo anchor-ref-contains",
        "demo dynref-contains",
        "demo dynref-anchor-contains",
        "demo unresolved-ref-contains",
    ] {
        let v = run_module_cmd(
            &bin_dir,
            &module_path,
            cmd_name,
            r#"["2024-01-01T00:00:00.0Z"]"#,
        );
        let strs: Vec<&str> = v
            .as_list()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap())
            .collect();
        assert_eq!(strs, vec!["2024-01-01T00:00:00.0Z"], "{cmd_name}");
    }
    let v_dyn_root = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dynref-root",
        r#""2024-01-01T00:00:00.0Z""#,
    );
    assert_eq!(v_dyn_root.as_str().unwrap(), "2024-01-01T00:00:00.0Z");

    // Re-review #11 blocker 3: fractional `type: "number"` `x-nu` stays lossless `number` under
    // `uniqueItems: true` and fractional `minimum`/`multipleOf`, while integer `x-nu` under
    // `uniqueItems: true` and plain `number` `x-nu` still convert natively in generated Nu 0.117.
    for cmd_name in [
        "demo unique-num-filesize",
        "demo unique-num-duration",
        "demo unique-num-datetime",
    ] {
        let v = run_module_cmd(&bin_dir, &module_path, cmd_name, "[1.1, 1.2, null]");
        let items = v.as_list().unwrap();
        assert_eq!(items.len(), 3, "{cmd_name}: {items:?}");
        assert!((items[0].as_float().unwrap() - 1.1).abs() < 1e-12);
        assert!((items[1].as_float().unwrap() - 1.2).abs() < 1e-12);
        assert!(items[2].is_nothing());
    }
    let v_fmin = run_module_cmd(&bin_dir, &module_path, "demo num-xnu-frac-min", "1.5");
    assert!((v_fmin.as_float().unwrap() - 1.5).abs() < 1e-12);
    let v_mul = run_module_cmd(&bin_dir, &module_path, "demo num-xnu-multiple-of", "1.1");
    assert!((v_mul.as_float().unwrap() - 1.1).abs() < 1e-12);

    let v_int_fs = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-int-filesize",
        "[1, 2, null]",
    );
    let int_items = v_int_fs.as_list().unwrap();
    assert_eq!(int_items.len(), 3);
    assert_eq!(int_items[0].as_filesize().unwrap().get(), 1);
    assert_eq!(int_items[1].as_filesize().unwrap().get(), 2);
    assert!(int_items[2].is_nothing());

    let v_plain_dur = run_module_cmd(&bin_dir, &module_path, "demo plain-num-duration", "1.5");
    assert_eq!(v_plain_dur.as_duration().unwrap(), 1_500_000_000);

    // Re-review #12 blocker 1: conditional (`if.required` + `then.maxProperties` + `else.required`,
    // `dependentSchemas`) and unconditional (`minProperties: 1, maxProperties: 1`) presence
    // constraints preserve `{"x": null}` and `{"y": null}` distinctly in generated Nu 0.117, while
    // benign `required: ["id"]` still fills optional nullable `x`.
    for cmd_name in [
        "demo presence-if-then-else",
        "demo presence-dep-schemas",
        "demo presence-min-max-one",
    ] {
        let vx = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"{"x": null}"#);
        let rx = vx.as_record().unwrap();
        assert_eq!(rx.len(), 1, "{cmd_name}: {rx:?}");
        assert!(rx["x"].is_nothing(), "{cmd_name}: {rx:?}");

        let vy = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"{"y": null}"#);
        let ry = vy.as_record().unwrap();
        assert_eq!(ry.len(), 1, "{cmd_name}: {ry:?}");
        assert!(ry["y"].is_nothing(), "{cmd_name}: {ry:?}");
    }
    let v_arr_xy = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo presence-if-then-else-array",
        r#"[{"x": null}, {"y": null}]"#,
    );
    let arr_xy = v_arr_xy.as_list().unwrap();
    assert_eq!(arr_xy.len(), 2);
    assert_eq!(arr_xy[0].as_record().unwrap().len(), 1);
    assert!(arr_xy[0].as_record().unwrap()["x"].is_nothing());
    assert_eq!(arr_xy[1].as_record().unwrap().len(), 1);
    assert!(arr_xy[1].as_record().unwrap()["y"].is_nothing());

    let v_benign_req = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo benign-req-id-opt-x",
        r#"{"id": 7}"#,
    );
    let benign_rec = v_benign_req.as_record().unwrap();
    assert_eq!(benign_rec["id"].as_int().unwrap(), 7);
    assert!(benign_rec["x"].is_nothing());

    // Re-review #12 blocker 2: exact integral JSON floats `[9007199254740971.0, 9007199254740970.0]`
    // scale cleanly via exact `i64` arithmetic in generated Nu 0.117 for `filesize/kB`,
    // `duration/us`, and `datetime/us`, while `type: "number"` with `minimum: 9007199254740971`
    // stays plain lossless `number`.
    let v_kb = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-int-kb",
        "[9007199254740971.0, 9007199254740970.0, null]",
    );
    let kb_items = v_kb.as_list().unwrap();
    assert_eq!(
        kb_items[0].as_filesize().unwrap().get(),
        9_007_199_254_740_971_000
    );
    assert_eq!(
        kb_items[1].as_filesize().unwrap().get(),
        9_007_199_254_740_970_000
    );
    assert!(kb_items[2].is_nothing());

    let v_us_dur = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-int-us-dur",
        "[9007199254740971.0, 9007199254740970.0, null]",
    );
    let us_dur_items = v_us_dur.as_list().unwrap();
    assert_eq!(
        us_dur_items[0].as_duration().unwrap(),
        9_007_199_254_740_971_000
    );
    assert_eq!(
        us_dur_items[1].as_duration().unwrap(),
        9_007_199_254_740_970_000
    );
    assert!(us_dur_items[2].is_nothing());

    let v_us_dt = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-int-us-dt",
        "[9007199254740971.0, 9007199254740970.0, null]",
    );
    let us_dt_items = v_us_dt.as_list().unwrap();
    assert_eq!(
        us_dt_items[0].as_date().unwrap().to_rfc3339(),
        "2255-06-05T23:47:34.740971+00:00"
    );
    assert_eq!(
        us_dt_items[1].as_date().unwrap().to_rfc3339(),
        "2255-06-05T23:47:34.740970+00:00"
    );
    assert!(us_dt_items[2].is_nothing());

    let v_big_min = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo num-xnu-big-min",
        "9007199254740971.0",
    );
    assert_eq!(v_big_min.as_float().unwrap(), 9_007_199_254_740_971.0);

    // Re-review #12 blocker 3: `contains: {"format": "hostname"}` (direct and via `$ref: "#ends"`)
    // preserves both element orders as plain `list<string>`, multi-format `allOf` derives plain
    // `string`, and plain `format: "date-time"` / `format: "duration"` still convert natively.
    for cmd_name in [
        "demo contains-format-hostname",
        "demo contains-anchor-format-hostname",
    ] {
        for (raw, expected) in [
            (r#"["AQ","AQ=="]"#, vec!["AQ", "AQ=="]),
            (r#"["AQ==","AQ"]"#, vec!["AQ==", "AQ"]),
        ] {
            let v = run_module_cmd(&bin_dir, &module_path, cmd_name, raw);
            let strs: Vec<&str> = v
                .as_list()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap())
                .collect();
            assert_eq!(strs, expected, "{cmd_name} {raw}");
        }
    }
    assert!(
        module.contains(r#"export def "demo dt-allof-idn-hostname" []: nothing -> string"#),
        "{module}"
    );
    let v_dt_idn = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dt-allof-idn-hostname",
        r#""2024-01-01T00:00:00Z""#,
    );
    assert_eq!(v_dt_idn.as_str().unwrap(), "2024-01-01T00:00:00Z");
    let v_dur_host = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo dur-allof-hostname",
        r#""PT1S""#,
    );
    assert_eq!(v_dur_host.as_str().unwrap(), "PT1S");

    let v_plain_dt = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo plain-date-time",
        r#""2024-01-01T00:00:00Z""#,
    );
    assert!(v_plain_dt.as_date().is_ok());

    let v_plain_iso = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo plain-iso-duration",
        r#""PT5S""#,
    );
    assert_eq!(v_plain_iso.as_duration().unwrap(), 5_000_000_000);

    // Re-review #13 blocker 1: `contains.enum: [{}, {"x": "s"}]` and `contains.const: {}` preserve
    // both `[{}, {"x": null}]` and `[{"x": null}, {}]` distinctly in generated Nu 0.117.
    for cmd_name in [
        "demo contains-enum-empty-or-str",
        "demo contains-const-empty",
    ] {
        let v_a = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"[{},{"x":null}]"#);
        let a_items = v_a.as_list().unwrap();
        assert_eq!(a_items.len(), 2, "{cmd_name}: {a_items:?}");
        assert!(a_items[0].as_record().unwrap().is_empty(), "{cmd_name}");
        assert_eq!(a_items[1].as_record().unwrap().len(), 1, "{cmd_name}");
        assert!(
            a_items[1].as_record().unwrap()["x"].is_nothing(),
            "{cmd_name}"
        );

        let v_b = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"[{"x":null},{}]"#);
        let b_items = v_b.as_list().unwrap();
        assert_eq!(b_items.len(), 2, "{cmd_name}: {b_items:?}");
        assert_eq!(b_items[0].as_record().unwrap().len(), 1, "{cmd_name}");
        assert!(
            b_items[0].as_record().unwrap()["x"].is_nothing(),
            "{cmd_name}"
        );
        assert!(b_items[1].as_record().unwrap().is_empty(), "{cmd_name}");
    }

    // Re-review #13/#14 blocker 1/2: out-of-range and inexact floats (`|f| >= 2^53`, including
    // `-9223372036854775809`, `-9223372036854775809.0`, `-9223372036854775808.0`,
    // `9223372036854775808.0`, and `9007199254740993.0`) reject in generated Nu 0.117 instead of
    // silently rounding/saturating, while exact `i64` integers (`-9223372036854775808`,
    // `9223372036854775807`) and exact floats strictly inside `(-2^53, 2^53)`
    // (`9007199254740971.0`, `9007199254740970.0`) succeed identically.
    for (cmd_name, kind) in [
        ("demo unique-int-ns-dur", "duration"),
        ("demo unique-int-b-fs", "filesize"),
        ("demo unique-int-ns-dt", "datetime"),
    ] {
        for bad_json in [
            "[9223372036854775808.0, 9223372036854775807]",
            "[-9223372036854777856.0]",
            "[-9223372036854775809, 9223372036854775807]",
            "[-9223372036854775809.0, 9223372036854775807]",
            "[-9223372036854775808.0, 9223372036854775807]",
            "[9007199254740993.0, 9007199254740992]",
        ] {
            let rej = run_module_cmd_raw(&bin_dir, &module_path, cmd_name, bad_json);
            assert!(
                !rej.status.success(),
                "{cmd_name} should reject {bad_json} instead of rounding/saturating"
            );
        }
        let ok_min = run_module_cmd(
            &bin_dir,
            &module_path,
            cmd_name,
            "[-9223372036854775808, 9223372036854775807]",
        );
        let items = ok_min.as_list().unwrap();
        match kind {
            "duration" => {
                assert_eq!(items[0].as_duration().unwrap(), i64::MIN);
                assert_eq!(items[1].as_duration().unwrap(), i64::MAX);
            }
            "filesize" => {
                assert_eq!(items[0].as_filesize().unwrap().get(), i64::MIN);
                assert_eq!(items[1].as_filesize().unwrap().get(), i64::MAX);
            }
            "datetime" => {
                assert_eq!(
                    items[0].as_date().unwrap().to_rfc3339(),
                    "1677-09-21T00:12:43.145224192+00:00"
                );
                assert_eq!(
                    items[1].as_date().unwrap().to_rfc3339(),
                    "2262-04-11T23:47:16.854775807+00:00"
                );
            }
            _ => unreachable!(),
        }
        let ok_safe_floats = run_module_cmd(
            &bin_dir,
            &module_path,
            cmd_name,
            "[9007199254740971.0, 9007199254740970.0]",
        );
        let safe_items = ok_safe_floats.as_list().unwrap();
        match kind {
            "duration" => {
                assert_eq!(safe_items[0].as_duration().unwrap(), 9_007_199_254_740_971);
                assert_eq!(safe_items[1].as_duration().unwrap(), 9_007_199_254_740_970);
            }
            "filesize" => {
                assert_eq!(
                    safe_items[0].as_filesize().unwrap().get(),
                    9_007_199_254_740_971
                );
                assert_eq!(
                    safe_items[1].as_filesize().unwrap().get(),
                    9_007_199_254_740_970
                );
            }
            "datetime" => {
                assert_eq!(
                    safe_items[0]
                        .as_date()
                        .unwrap()
                        .timestamp_nanos_opt()
                        .unwrap(),
                    9_007_199_254_740_971
                );
                assert_eq!(
                    safe_items[1]
                        .as_date()
                        .unwrap()
                        .timestamp_nanos_opt()
                        .unwrap(),
                    9_007_199_254_740_970
                );
            }
            _ => unreachable!(),
        }
    }

    // Scaled float overflows reject in generated Nu 0.117 while in-range fractional floats work.
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo num-ms-dur",
            "9223372036854775.0",
        )
        .status
        .success()
    );
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo num-ms-dur",
            "9223372036854.775",
        )
        .status
        .success()
    );
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo num-ms-dur",
            "-9223372036854.777",
        )
        .status
        .success()
    );
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo num-ms-dur", "1.5")
            .as_duration()
            .unwrap(),
        1_500_000
    );
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo num-kb-fs",
            "9223372036854776.0",
        )
        .status
        .success()
    );
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo num-kb-fs", "1.5")
            .as_filesize()
            .unwrap()
            .get(),
        1_500
    );

    // Re-review #14 blocker 3: implicit untyped container schemas (`items`, `prefixItems`,
    // `additionalProperties`, `properties`, and nested inside a required property) pass valid
    // scalars (`42`, `"ok"`, `true`, `null`) through untouched in generated Nu 0.117 while
    // converting matching container values identically to the CLI.
    for cmd_name in [
        "demo implicit-items",
        "demo implicit-prefix-items",
        "demo implicit-addl-props",
        "demo implicit-props",
        "demo implicit-props-req",
    ] {
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "42")
                .as_int()
                .unwrap(),
            42,
            "{cmd_name} should leave 42 untouched"
        );
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, r#""ok""#)
                .as_str()
                .unwrap(),
            "ok",
            "{cmd_name} should leave \"ok\" untouched"
        );
        assert!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "null").is_nothing(),
            "{cmd_name} should leave null untouched"
        );
    }
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo implicit-items", "[42]")
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo implicit-prefix-items", "[42]")
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo implicit-addl-props",
            r#"{"k": 42}"#
        )
        .as_record()
        .unwrap()["k"]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo implicit-props",
            r#"{"a": 42}"#
        )
        .as_record()
        .unwrap()["a"]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert!(
        run_module_cmd(&bin_dir, &module_path, "demo implicit-props", "{}")
            .as_record()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo implicit-props-req",
            r#"{"a": 42}"#
        )
        .as_record()
        .unwrap()["a"]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert!(
        !run_module_cmd_raw(&bin_dir, &module_path, "demo implicit-props-req", "{}")
            .status
            .success(),
        "empty record violates required `a` on implicit-props-req"
    );

    // Nested inside a required object property (`{"v": 42}`, `{"v": "ok"}`, `{"v": [42]}`,
    // `{"v": {"a": 42}}`, `{"v": {}}`).
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nested-implicit-items",
            r#"{"v": 42}"#
        )
        .as_record()
        .unwrap()["v"]
            .as_int()
            .unwrap(),
        42
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nested-implicit-items",
            r#"{"v": "ok"}"#
        )
        .as_record()
        .unwrap()["v"]
            .as_str()
            .unwrap(),
        "ok"
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nested-implicit-items",
            r#"{"v": [42]}"#
        )
        .as_record()
        .unwrap()["v"]
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        42_000_000
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nested-implicit-props",
            r#"{"v": 42}"#
        )
        .as_record()
        .unwrap()["v"]
            .as_int()
            .unwrap(),
        42
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo nested-implicit-props",
            r#"{"v": {"a": 42}}"#
        )
        .as_record()
        .unwrap()["v"]
            .as_record()
            .unwrap()["a"]
            .as_duration()
            .unwrap(),
        42_000_000
    );

    // Re-review #15 blocker 1: adjacent representable float encodings (`1.0010000000000001` /
    // `-1.0010000000000001`) decode back to exact native durations and datetimes in Nu 0.117.
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo num-sec-dur",
            "1.0010000000000001"
        )
        .as_duration()
        .unwrap(),
        1_001_000_000
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo num-sec-dur",
            "-1.0010000000000001"
        )
        .as_duration()
        .unwrap(),
        -1_001_000_000
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo num-us-dur",
            "1.0010000000000001"
        )
        .as_duration()
        .unwrap(),
        1_001
    );
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo num-us-dt",
            "1.0010000000000001"
        )
        .as_date()
        .unwrap()
        .to_rfc3339(),
        "1970-01-01T00:00:00.000001001+00:00"
    );

    // Re-review #15 blocker 2: untyped schemas with contradictory object constraints
    // (`required: ["a"]` + `additionalProperties: false` or `properties: {"a": false}`), both
    // standalone and inside `oneOf`/`anyOf` with `{"type": "null"}`, pass `42` -> `42`, convert
    // `[42]` -> `[42000000ns]`, and leave `null` -> `null` cleanly in generated Nu 0.117.
    for cmd_name in [
        "demo contradictory-obj-addl-items",
        "demo contradictory-obj-prop-false-items",
        "demo contradictory-obj-addl-oneof-null",
        "demo contradictory-obj-prop-false-oneof-null",
        "demo contradictory-obj-addl-anyof-null",
        "demo contradictory-obj-not-null-oneof-null",
    ] {
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "42")
                .as_int()
                .unwrap(),
            42,
            "{cmd_name} 42"
        );
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "[42]")
                .as_list()
                .unwrap()[0]
                .as_duration()
                .unwrap(),
            42_000_000,
            "{cmd_name} [42]"
        );
        assert!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "null").is_nothing(),
            "{cmd_name} null"
        );
    }

    // Re-review #16 blocker 1: `unevaluatedItems` and `unevaluatedProperties` decode cleanly in
    // generated Nu 0.117 (standalone, with `allOf` + `prefixItems`/`properties`, and `if`/`then`).
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo uneval-items-dur", "[1000]")
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        1_000_000_000
    );
    for cmd_name in [
        "demo uneval-items-allof-prefix",
        "demo uneval-items-if-true",
    ] {
        let v = run_module_cmd(&bin_dir, &module_path, cmd_name, r#"["head", 1000]"#);
        let items = v.as_list().unwrap();
        assert_eq!(items[0].as_str().unwrap(), "head", "{cmd_name}");
        assert_eq!(items[1].as_duration().unwrap(), 1_000_000_000, "{cmd_name}");
    }
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            "demo uneval-props-dur",
            r#"{"a": 1000}"#
        )
        .as_record()
        .unwrap()["a"]
            .as_duration()
            .unwrap(),
        1_000_000_000
    );
    let v_up = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo uneval-props-allof-if",
        r#"{"head": "ok", "d": 1000}"#,
    );
    let r_up = v_up.as_record().unwrap();
    assert_eq!(r_up["head"].as_str().unwrap(), "ok");
    assert_eq!(r_up["d"].as_duration().unwrap(), 1_000_000_000);

    // Re-review #16 blocker 2: contradictory nullable object branches inside `oneOf`/`anyOf`
    // decode both `null` and `[42]` cleanly in generated Nu 0.117.
    for cmd_name in [
        "demo contra-nullable-obj-oneof-addl",
        "demo contra-nullable-obj-anyof-prop-false",
        "demo contra-nullable-obj-oneof-pat-false",
    ] {
        assert!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "null").is_nothing(),
            "{cmd_name} null"
        );
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "[42]")
                .as_list()
                .unwrap()[0]
                .as_duration()
                .unwrap(),
            42_000_000,
            "{cmd_name} [42]"
        );
    }

    // Re-review #16 blocker 3: generated Nu 0.117 rejects integers outside `i64` range
    // (`[9223372036854775808,9223372036854775809]`, `[9223372036854775808]`,
    // `[-9223372036854775809]`) instead of silently collapsing them to `f64`, while accepting
    // exact `i64` controls and scientific-notation floats like `1e20`.
    for bad_big in [
        "[9223372036854775808,9223372036854775809]",
        "[9223372036854775808]",
        "[-9223372036854775809]",
    ] {
        let out = run_module_cmd_raw(&bin_dir, &module_path, "demo unique-num-fs-bytes", bad_big);
        assert!(
            !out.status.success(),
            "generated Nu must reject {bad_big}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    let ok_i64 = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-num-fs-bytes",
        "[9223372036854775807,9223372036854775806]",
    );
    assert_eq!(
        ok_i64.as_list().unwrap()[0].as_int().unwrap(),
        9_223_372_036_854_775_807
    );
    assert_eq!(
        ok_i64.as_list().unwrap()[1].as_int().unwrap(),
        9_223_372_036_854_775_806
    );
    assert_eq!(
        run_module_cmd(&bin_dir, &module_path, "demo plain-number-sci", "1e20")
            .as_float()
            .unwrap(),
        1e20
    );

    // Re-review #16 blocker 4: numeric `const`/`enum` schemas generate `nothing -> number` so
    // BOTH `1` (`int`) and `1.0` (`float`) pipe cleanly into downstream typed Nu commands.
    for cmd_name in [
        "demo ref-num-const-1",
        "demo ref-num-const-1-0",
        "demo ref-num-enum-1-2",
        "demo int-const-1",
    ] {
        assert!(
            module.contains(&format!(r#"export def "{cmd_name}" []: nothing -> number"#)),
            "expected `nothing -> number` for {cmd_name}"
        );
        for json_num in ["1", "1.0"] {
            let invoke =
                format!("def add-one []: number -> number {{ $in + 1 }}; {cmd_name} | add-one");
            let out = run_module_cmd(&bin_dir, &module_path, &invoke, json_num);
            if json_num == "1" {
                assert_eq!(out.as_int().unwrap(), 2, "{cmd_name} {json_num}");
            } else {
                assert_eq!(out.as_float().unwrap(), 2.0, "{cmd_name} {json_num}");
            }
        }
    }

    // Re-review #16 blocker 5: redirection-shaped, delimiter, numeric, and keyword property names
    // generate valid Nu 0.117 that compiles and executes cleanly.
    let redir_json = r#"{
        "out>": 10,
        "err>": "2026-03-22T01:02:03Z",
        "o>": 20,
        "e>": 3,
        "o+e>": 30,
        "e+o>": "x",
        "a>b": 40,
        "a<b": 4,
        "a|b": "p",
        "a:b": "c",
        "a,b": "m",
        "a b": 50,
        "123": 60,
        "null": "n",
        "true": true
    }"#;
    // Project fields onto safe test keys before `to nuon` (Nu's own `to nuon` omits quotes on
    // `out>` record keys), verifying every single converted value and optional fill in live Nu 0.117.
    let redir_invoke = r#"let r = (demo redir-prop-names); {
        out: ($r | get "out>"),
        err: ($r | get "err>"),
        o: ($r | get "o>"),
        e: ($r | get "e>"),
        oe: ($r | get "o+e>"),
        eo: ($r | get "e+o>"),
        gt: ($r | get "a>b"),
        lt: ($r | get "a<b"),
        pipe: ($r | get "a|b"),
        colon: ($r | get "a:b"),
        comma: ($r | get "a,b"),
        space: ($r | get "a b"),
        num: ($r | get "123"),
        kw_null: ($r | get "null"),
        kw_true: ($r | get "true"),
        opt_out: ($r | get "opt_out>")
    }"#;
    let v_redir = run_module_cmd(&bin_dir, &module_path, redir_invoke, redir_json);
    let r_redir = v_redir.as_record().unwrap();
    assert_eq!(r_redir["out"].as_duration().unwrap(), 10_000_000);
    assert!(r_redir["err"].as_date().is_ok());
    assert_eq!(r_redir["o"].as_duration().unwrap(), 20_000_000);
    assert_eq!(r_redir["e"].as_int().unwrap(), 3);
    assert_eq!(r_redir["oe"].as_duration().unwrap(), 30_000_000);
    assert_eq!(r_redir["eo"].as_str().unwrap(), "x");
    assert_eq!(r_redir["gt"].as_duration().unwrap(), 40_000_000);
    assert_eq!(r_redir["lt"].as_int().unwrap(), 4);
    assert_eq!(r_redir["pipe"].as_str().unwrap(), "p");
    assert_eq!(r_redir["colon"].as_str().unwrap(), "c");
    assert_eq!(r_redir["comma"].as_str().unwrap(), "m");
    assert_eq!(r_redir["space"].as_duration().unwrap(), 50_000_000);
    assert_eq!(r_redir["num"].as_duration().unwrap(), 60_000_000);
    assert_eq!(r_redir["kw_null"].as_str().unwrap(), "n");
    assert!(r_redir["kw_true"].as_bool().unwrap());
    assert!(r_redir["opt_out"].is_nothing());

    // Re-review #17 blocker 1: decimal and exponent JSON spellings are validated identically to
    // pure integer tokens in generated Nu 0.117 (both `nus decoded` and `nus decoded-strict`).
    // `9007199254740993` is an exact `i64` whose `maximum: 9007199254740992` bound is enforced by
    // `nus decoded-strict` (`^nus validate`), while every lossy decimal/exponent spelling is
    // rejected unconditionally by both `nus decoded` and `nus decoded-strict`.
    let strict_over_max = run_module_cmd_raw(
        &bin_dir,
        &module_path,
        "demo num-strict-err",
        "9007199254740993",
    );
    assert!(
        !strict_over_max.status.success(),
        "generated Nu `nus decoded-strict` must reject 9007199254740993, stdout={}",
        String::from_utf8_lossy(&strict_over_max.stdout)
    );
    for bad_num in [
        "9007199254740993.0",
        "9007199254740993e0",
        "9.007199254740993e15",
        "9007199254740992.5",
        "-9007199254740993.0",
        "1e-400",
        "1e400",
        "1e23",
    ] {
        let out = run_module_cmd_raw(&bin_dir, &module_path, "demo num-max-safe-fs", bad_num);
        assert!(
            !out.status.success(),
            "generated Nu `nus decoded` must reject {bad_num}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let out_strict = run_module_cmd_raw(&bin_dir, &module_path, "demo num-strict-err", bad_num);
        assert!(
            !out_strict.status.success(),
            "generated Nu `nus decoded-strict` must reject {bad_num}, stdout={}",
            String::from_utf8_lossy(&out_strict.stdout)
        );
    }
    for ok_num in ["9007199254740992.0", "9007199254740992e0", "0.1", "1.5"] {
        let v = run_module_cmd(&bin_dir, &module_path, "demo num-max-safe-fs", ok_num);
        assert!(v.as_float().is_ok(), "{ok_num}: {v:?}");
    }
    for ok_sci in [
        "1e20",
        "1.5e20",
        "-1e20",
        "9007199254740992.0",
        "9007199254740992e0",
        "9223372036854775808.0",
        "0.1",
        "3.14",
        "1e-5",
        "-0.25",
        "1.5",
    ] {
        let v = run_module_cmd(&bin_dir, &module_path, "demo plain-number-sci", ok_sci);
        assert!(v.as_float().is_ok(), "{ok_sci}: {v:?}");
    }
    for bad_arr in [
        "[9223372036854775808.0,9223372036854775809.0]",
        "[9223372036854775809e0]",
    ] {
        let out = run_module_cmd_raw(&bin_dir, &module_path, "demo unique-num-fs-bytes", bad_arr);
        assert!(
            !out.status.success(),
            "generated Nu must reject {bad_arr}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    let ok_exact_2_63 = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo unique-num-fs-bytes",
        "[9223372036854775808.0]",
    );
    assert_eq!(
        ok_exact_2_63.as_list().unwrap()[0].as_float().unwrap(),
        9_223_372_036_854_775_808.0
    );

    // Re-review #17 blocker 2: contradictory `contains` nullable array branches in `oneOf`/`anyOf`
    // prune cleanly in generated Nu 0.117 without `ConvertedInUnion`.
    for cmd_name in [
        "demo contra-contains-false-oneof",
        "demo contra-contains-false-anyof",
        "demo contra-min-gt-max-contains",
        "demo contra-min-contains-gt-max-items",
        "demo contra-nested-contains",
    ] {
        assert!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "null").is_nothing(),
            "{cmd_name} null"
        );
        assert_eq!(
            run_module_cmd(&bin_dir, &module_path, cmd_name, "42")
                .as_duration()
                .unwrap(),
            42_000_000,
            "{cmd_name} 42"
        );
    }

    // Re-review #17 blocker 3: integer schemas normalize exact integral floats (`1.0` -> `1`) to
    // `int`, reject out-of-`i64`-range floats (`9223372036854775808.0`), and pipe cleanly into
    // strictly typed downstream Nu 0.117 commands.
    assert!(module.contains(r#"export def "demo plain-integer" []: nothing -> int"#));
    assert!(module.contains(r#"export def "demo uneval-items-int" []: nothing -> list<int>"#));
    assert!(module.contains(r#"export def "demo rec-int-field" []: nothing -> record<n: int>"#));
    assert!(module.contains(r#"export def "demo table-int-field" []: nothing -> table<id: int>"#));
    assert!(
        module.contains(r#"export def "demo union-int-str" []: nothing -> oneof<number, string>"#)
    );
    assert!(module.contains(
        r#"export def "demo union-int-list-str" []: nothing -> oneof<list<number>, string>"#
    ));

    for json_num in ["1", "1.0", "-9223372036854775808.0"] {
        let invoke = "def accept []: int -> string { $in | describe }; demo plain-integer | accept";
        let out = run_module_cmd(&bin_dir, &module_path, invoke, json_num);
        assert_eq!(out.as_str().unwrap(), "int", "plain-integer {json_num}");
    }
    let bad_2_63 = run_module_cmd_raw(
        &bin_dir,
        &module_path,
        "demo plain-integer",
        "9223372036854775808.0",
    );
    assert!(
        !bad_2_63.status.success(),
        "9223372036854775808.0 under type: integer must reject, stdout={}",
        String::from_utf8_lossy(&bad_2_63.stdout)
    );

    for json_arr in ["[1]", "[1.0]", "[1, 2.0]"] {
        let invoke =
            "def accept []: list<int> -> string { $in | describe }; demo uneval-items-int | accept";
        let out = run_module_cmd(&bin_dir, &module_path, invoke, json_arr);
        assert_eq!(
            out.as_str().unwrap(),
            "list<int>",
            "uneval-items-int {json_arr}"
        );
    }
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo uneval-items-int",
            "[9223372036854775808.0]",
        )
        .status
        .success()
    );

    for json_rec in [r#"{"n": 1}"#, r#"{"n": 1.0}"#] {
        let invoke = "def accept []: record<n: int> -> string { $in | describe }; demo rec-int-field | accept";
        let out = run_module_cmd(&bin_dir, &module_path, invoke, json_rec);
        assert_eq!(
            out.as_str().unwrap(),
            "record<n: int>",
            "rec-int-field {json_rec}"
        );
    }

    let v_up_int = run_module_cmd(
        &bin_dir,
        &module_path,
        "demo uneval-props-int",
        r#"{"a": 1.0, "b": 2}"#,
    );
    let r_up_int = v_up_int.as_record().unwrap();
    assert_eq!(r_up_int["a"].as_int().unwrap(), 1);
    assert_eq!(r_up_int["b"].as_int().unwrap(), 2);
    assert!(
        !run_module_cmd_raw(
            &bin_dir,
            &module_path,
            "demo uneval-props-int",
            r#"{"a": 9223372036854775808.0}"#,
        )
        .status
        .success()
    );

    let invoke_tbl =
        "def accept []: table<id: int> -> string { $in | describe }; demo table-int-field | accept";
    assert_eq!(
        run_module_cmd(
            &bin_dir,
            &module_path,
            invoke_tbl,
            r#"[{"id": 1}, {"id": 2.0}]"#
        )
        .as_str()
        .unwrap(),
        "table<id: int>"
    );

    for json_u in ["1", "1.0", r#""hi""#] {
        let invoke = "def accept []: oneof<number, string> -> string { $in | describe }; demo union-int-str | accept";
        let out = run_module_cmd(&bin_dir, &module_path, invoke, json_u);
        assert!(!out.as_str().unwrap().is_empty(), "union-int-str {json_u}");
    }
    for json_ul in ["[1]", "[1.0]", r#""hi""#] {
        let invoke = "def accept []: oneof<list<number>, string> -> string { $in | describe }; demo union-int-list-str | accept";
        let out = run_module_cmd(&bin_dir, &module_path, invoke, json_ul);
        assert!(
            !out.as_str().unwrap().is_empty(),
            "union-int-list-str {json_ul}"
        );
    }
}

fn run_schema_value_from_json(schema: &str, json_input: &str) -> std::process::Output {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let schema_path = dir.path().join("schema.json");
    fs::write(&schema_path, schema).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "schema-value",
            "--schema",
            schema_path.to_str().unwrap(),
            "--from-json",
            "--emit",
            "nuon",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nus schema-value --from-json");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(json_input.as_bytes())
        .unwrap();
    child
        .wait_with_output()
        .expect("wait nus schema-value --from-json")
}

fn run_schema_value(schema: &str, nuon_input: &str) -> std::process::Output {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let schema_path = dir.path().join("schema.json");
    fs::write(&schema_path, schema).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nus"))
        .args([
            "schema-value",
            "--schema",
            schema_path.to_str().unwrap(),
            "--emit",
            "json",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn nus schema-value");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(nuon_input.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait nus schema-value")
}

#[test]
fn schema_value_cli_enforces_all_soundness_boundaries() {
    // Blocker 1: repeated `$ref` in `allOf` round-trips both root `at` and `nested.at`.
    let repeated_ref = r##"{
        "$defs": {
            "Base": {
                "type": "object",
                "required": ["at"],
                "properties": {"at": {"type": "string", "format": "date-time"}}
            }
        },
        "allOf": [
            {"$ref": "#/$defs/Base"},
            {
                "type": "object",
                "required": ["nested"],
                "properties": {"nested": {"$ref": "#/$defs/Base"}}
            }
        ]
    }"##;
    let out = run_schema_value(
        repeated_ref,
        "{at: 2026-03-22T01:02:03Z, nested: {at: 2026-03-23T04:05:06Z}}",
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["at"], "2026-03-22T01:02:03+00:00");
    assert_eq!(doc["nested"]["at"], "2026-03-23T04:05:06+00:00");

    // Blocker 2: URI-unsafe property names cannot bypass union validation.
    for (key, nuon_key) in [
        ("a b", r#""a b""#),
        ("a#b", r#""a#b""#),
        ("a%b", r#""a%b""#),
        ("a/b~c", r#""a/b~c""#),
    ] {
        let schema = serde_json::json!({
            "type": "object",
            "required": [key],
            "properties": {
                key: {
                    "oneOf": [
                        {"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}},
                        {"type": "object", "additionalProperties": false}
                    ]
                }
            }
        })
        .to_string();
        let bad = run_schema_value(&schema, &format!("{{{nuon_key}: {{n: 1ms}}}}"));
        assert_eq!(
            bad.status.code(),
            Some(1),
            "expected violation for key {key:?}, got stdout={} stderr={}",
            String::from_utf8_lossy(&bad.stdout),
            String::from_utf8_lossy(&bad.stderr)
        );
        let ok = run_schema_value(&schema, &format!("{{{nuon_key}: {{n: 1}}}}"));
        assert!(
            ok.status.success(),
            "key {key:?}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
    }

    // Blocker 3 & Re-review #3 blocker 3:
    // (a) Ambiguous open-string discriminator is rejected at shape derivation (`ConvertedInUnion`)
    //     by both `nusage::generate` and `nus schema-value`.
    let ambiguous_disc = r##"{
        "$defs": {
            "A": {
                "type": "object",
                "required": ["kind", "n", "extra"],
                "properties": {
                    "kind": {"type": "string"},
                    "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                    "extra": {"type": "integer"}
                }
            },
            "B": {
                "type": "object",
                "required": ["kind", "n"],
                "additionalProperties": false,
                "properties": {
                    "kind": {"type": "string"},
                    "n": {"type": "integer"}
                }
            }
        },
        "discriminator": {
            "propertyName": "kind",
            "mapping": {"a": "#/$defs/A", "b": "#/$defs/B"}
        },
        "oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}]
    }"##;
    let ambig_dir = tempfile::tempdir().unwrap();
    let ambig_spec = ambig_dir.path().join("ambig-disc.usage.kdl");
    fs::write(
        &ambig_spec,
        format!(
            "name \"ambig\"\nbin \"ambig\"\ncmd \"x\" {{\n  output \"json\" framing=\"json\" default=#true {{\n    schema #\"\"\"\n{ambiguous_disc}\n\"\"\"#\n  }}\n}}\n"
        ),
    )
    .unwrap();
    assert!(nusage::generate(&ambig_spec, None).is_err());
    assert_eq!(
        run_schema_value(ambiguous_disc, r#"{kind: "a", n: 1}"#)
            .status
            .code(),
        Some(2)
    );

    // (b) Unambiguous discriminated union (disjoint `const` tags) accepts valid A/B and rejects
    //     invalid branch combinations.
    let disc_schema = r##"{
        "$defs": {
            "A": {
                "type": "object",
                "required": ["kind", "n", "extra"],
                "properties": {
                    "kind": {"const": "a"},
                    "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                    "extra": {"type": "integer"}
                }
            },
            "B": {
                "type": "object",
                "required": ["kind", "n"],
                "additionalProperties": false,
                "properties": {
                    "kind": {"const": "b"},
                    "n": {"type": "integer"}
                }
            }
        },
        "discriminator": {
            "propertyName": "kind",
            "mapping": {"a": "#/$defs/A", "b": "#/$defs/B"}
        },
        "oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}]
    }"##;
    assert_eq!(
        run_schema_value(disc_schema, r#"{kind: "a", n: 1ms}"#)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value(disc_schema, r#"{kind: "b", n: 1ms}"#)
            .status
            .code(),
        Some(1)
    );
    let ok_a = run_schema_value(disc_schema, r#"{kind: "a", n: 1ms, extra: 1}"#);
    assert!(
        ok_a.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_a.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_a.stdout).unwrap(),
        serde_json::json!({"kind": "a", "n": 1, "extra": 1})
    );
    let ok_b = run_schema_value(disc_schema, r#"{kind: "b", n: 1}"#);
    assert!(
        ok_b.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_b.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_b.stdout).unwrap(),
        serde_json::json!({"kind": "b", "n": 1})
    );

    // Blocker 5: converted discriminator is consistently rejected by both `nusage::generate` and
    // `nus schema-value`.
    let converted_disc = r#"{
        "oneOf": [
            {
                "type": "object",
                "required": ["kind", "val"],
                "properties": {
                    "kind": {"type": "integer", "const": 1, "x-nu": {"type": "duration", "unit": "ms"}},
                    "val": {"type": "string", "format": "date-time"}
                }
            },
            {
                "type": "object",
                "required": ["kind", "val"],
                "properties": {
                    "kind": {"type": "integer", "const": 2},
                    "val": {"type": "integer"}
                }
            }
        ]
    }"#;
    let dir = tempfile::tempdir().unwrap();
    let bad_spec = dir.path().join("bad-disc.usage.kdl");
    fs::write(
        &bad_spec,
        format!(
            "name \"bad\"\nbin \"bad\"\ncmd \"x\" {{\n  output \"json\" framing=\"json\" default=#true {{\n    schema #\"\"\"\n{converted_disc}\n\"\"\"#\n  }}\n}}\n"
        ),
    )
    .unwrap();
    assert!(nusage::generate(&bad_spec, None).is_err());
    let bad_sv = run_schema_value(converted_disc, "{kind: 1ms, val: 2026-03-22T01:02:03Z}");
    assert_eq!(
        bad_sv.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&bad_sv.stderr)
    );

    // Blocker 6: wire-spelling-constrained many-to-one string schemas (`minLength`, `pattern`,
    // colliding `enum`) stay plain lossless `string` and reject native Nu leaves.
    let b64_minlen =
        r#"{"type":"string","contentEncoding":"base64url","enum":["AQ","AQ=="],"minLength":4}"#;
    let out = run_schema_value(b64_minlen, r#""AQ==""#);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), r#""AQ==""#);
    assert_eq!(
        run_schema_value(b64_minlen, "0x[01]").status.code(),
        Some(1)
    );

    let dt_pattern = r#"{"type":"string","format":"date-time","enum":["2026-01-01T00:00:00+00:00","2026-01-01T00:00:00Z"],"pattern":"Z$"}"#;
    let out = run_schema_value(dt_pattern, r#""2026-01-01T00:00:00Z""#);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        r#""2026-01-01T00:00:00Z""#
    );
    assert_eq!(
        run_schema_value(dt_pattern, "2026-01-01T00:00:00Z")
            .status
            .code(),
        Some(1)
    );

    // Blocker 7: ISO duration encoding emits RFC 3339-valid `PT1H0M1S` for `3601sec`.
    let iso_dur = r#"{"type":"string","format":"duration"}"#;
    let out = run_schema_value(iso_dur, "3601sec");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), r#""PT1H0M1S""#);

    // Blocker 8: `patternProperties` + `additionalProperties` reverse-encodes cleanly and rejects
    // native leaves on pattern-matched plain integer keys.
    let pat_addl = r#"{
        "type": "object",
        "patternProperties": {"^x": {"type": "integer"}},
        "additionalProperties": {"type": "string", "format": "date-time"}
    }"#;
    let ok = run_schema_value(pat_addl, "{x: 42, at: 2026-03-22T01:02:03Z}");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
        serde_json::json!({"x": 42, "at": "2026-03-22T01:02:03+00:00"})
    );
    assert_eq!(
        run_schema_value(pat_addl, "{x: 1ms}").status.code(),
        Some(1)
    );

    // Non-blocking dialect alignment: `$ref` sibling with `x-nu` requires local numeric `type`.
    let ref_with_type = r##"{
        "$defs": {"Num": {"type": "integer", "minimum": 0}},
        "type": "object",
        "required": ["took"],
        "properties": {
            "took": {"$ref": "#/$defs/Num", "type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
        }
    }"##;
    let ok_ref = run_schema_value(ref_with_type, "{took: 40ms}");
    assert!(
        ok_ref.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ref.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_ref.stdout).unwrap(),
        serde_json::json!({"took": 40})
    );

    let ref_missing_type = r##"{
        "$defs": {"Num": {"type": "integer", "minimum": 0}},
        "type": "object",
        "required": ["took"],
        "properties": {
            "took": {"$ref": "#/$defs/Num", "x-nu": {"type": "duration", "unit": "ms"}}
        }
    }"##;
    assert_eq!(
        run_schema_value(ref_missing_type, "{took: 40ms}")
            .status
            .code(),
        Some(2)
    );

    // Re-review #2 blocker 1: recursive union and conditional terminate cleanly without stack overflow.
    let rec_union = r##"{"anyOf":[{"$ref":"#"},{"type":"integer"}]}"##;
    let ok_rec = run_schema_value(rec_union, "1");
    assert!(
        ok_rec.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_rec.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_rec.stdout).trim(), "1");
    assert_eq!(run_schema_value(rec_union, "1ms").status.code(), Some(1));

    let rec_cond = r##"{"type":"object","if":true,"then":{"$ref":"#"}}"##;
    let ok_cond = run_schema_value(rec_cond, "{}");
    assert!(
        ok_cond.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_cond.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_cond.stdout).trim(), "{}");

    // Re-review #2 blocker 2: 40 nested `allOf` wrappers still reject `1ms`.
    let mut deep = serde_json::json!({"type": "integer"});
    for _ in 0..40 {
        deep = serde_json::json!({"allOf": [deep]});
    }
    let deep_str = deep.to_string();
    assert!(run_schema_value(&deep_str, "7").status.success());
    assert_eq!(run_schema_value(&deep_str, "1ms").status.code(), Some(1));

    // Re-review #2 blocker 3: ECMA-262 `\d` matches ASCII digits only, so `"٢"` hits
    // `additionalProperties`.
    let arabic_int = r#"{"type":"object","patternProperties":{"^\\d+$":true},"additionalProperties":{"type":"integer"}}"#;
    assert_eq!(
        run_schema_value(arabic_int, r#"{"٢": 1ms}"#).status.code(),
        Some(1)
    );
    assert!(
        run_schema_value(arabic_int, r#"{"٢": 42}"#)
            .status
            .success()
    );

    let arabic_dt = r#"{"type":"object","patternProperties":{"^\\d+$":true},"additionalProperties":{"type":"string","format":"date-time"}}"#;
    let ok_arabic_dt = run_schema_value(arabic_dt, r#"{"٢": 2026-03-22T01:02:03Z, "7": 9}"#);
    assert!(
        ok_arabic_dt.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_arabic_dt.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_arabic_dt.stdout).unwrap(),
        serde_json::json!({"٢": "2026-03-22T01:02:03+00:00", "7": 9})
    );

    // Re-review #2 blocker 4: nested `$id` resolves `#/$defs/N` locally against inner resource.
    let nested_id = r##"{
        "$id":"https://example.test/outer",
        "$defs":{"N":true},
        "type":"object",
        "properties":{
            "sub":{
                "$id":"https://example.test/inner",
                "$defs":{"N":{"type":"integer"}},
                "$ref":"#/$defs/N"
            }
        }
    }"##;
    assert_eq!(
        run_schema_value(nested_id, "{sub: 1ms}").status.code(),
        Some(1)
    );
    let ok_id = run_schema_value(nested_id, "{sub: 42}");
    assert!(
        ok_id.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_id.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_id.stdout).unwrap(),
        serde_json::json!({"sub": 42})
    );

    // Re-review #2 blocker 5: nullable `x-nu` narrowed to null by `oneOf` or `allOf`.
    let nullable_oneof = r#"{"type":["integer","null"],"x-nu":{"type":"duration","unit":"ms"},"oneOf":[{"type":"integer"},{"type":"null"}]}"#;
    let ok_ms = run_schema_value(nullable_oneof, "5ms");
    assert!(
        ok_ms.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ms.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_ms.stdout).trim(), "5");
    let ok_null = run_schema_value(nullable_oneof, "null");
    assert!(
        ok_null.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_null.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_null.stdout).trim(), "null");

    // Re-review #2 blocker 6: double-nested `oneOf` restores padded base64url `const: "AQ=="`.
    let nested_b64url = r#"{"oneOf":[{"oneOf":[{"type":"object","required":["data"],"properties":{"data":{"type":"string","contentEncoding":"base64url","const":"AQ=="}}}]}]}"#;
    let ok_b64 = run_schema_value(nested_b64url, "{data: 0x[01]}");
    assert!(
        ok_b64.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_b64.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_b64.stdout).unwrap(),
        serde_json::json!({"data": "AQ=="})
    );

    // Re-review #2 blocker 7: sibling `oneOf` conversion authorizes child `anyOf` leaf.
    let sibling_auth = r#"{
        "type":"object",
        "properties":{"n":{"anyOf":[{"type":"integer"},{"type":"null"}]}},
        "oneOf":[{"properties":{"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}}]
    }"#;
    let ok_auth = run_schema_value(sibling_auth, "{n: 1ms}");
    assert!(
        ok_auth.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_auth.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_auth.stdout).unwrap(),
        serde_json::json!({"n": 1})
    );

    // Re-review #2 blocker 8: incompatible non-empty enum on optional property allows `{}`.
    let opt_incompat =
        r#"{"type":"object","properties":{"x":{"type":"integer","enum":["hello"]}}}"#;
    let ok_empty = run_schema_value(opt_incompat, "{}");
    assert!(
        ok_empty.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_empty.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_empty.stdout).trim(), "{}");

    // Non-blocking RFC 3339 `format: "duration"` rejects fractional and negative durations.
    assert_eq!(run_schema_value(iso_dur, "500ms").status.code(), Some(1));
    assert_eq!(run_schema_value(iso_dur, "-1sec").status.code(), Some(1));

    // Re-review #3 blocker 1: identical unions in different `$id` resources in both orders.
    let scoped_ab = r##"{"allOf":[{"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]},{"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]}]}"##;
    let scoped_ba = r##"{"allOf":[{"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]},{"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]}]}"##;
    for s in [scoped_ab, scoped_ba] {
        let ok = run_schema_value(s, "1ms");
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "1");
        assert_eq!(run_schema_value(s, "1").status.code(), Some(1));
    }

    // Re-review #3 blocker 2: conditional `base64url` leaves stay lossless `string` while
    // injective sibling `x-nu` duration leaves still convert.
    let b64_if = r#"{"type":"string","contentEncoding":"base64url","if":{"type":"string"},"then":{"const":"AQ=="}}"#;
    let ok_b64_if = run_schema_value(b64_if, r#""AQ==""#);
    assert!(
        ok_b64_if.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_b64_if.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ok_b64_if.stdout).trim(),
        r#""AQ==""#
    );

    let sibling_dur_if = r#"{"type":"object","required":["ms","tok"],"properties":{"ms":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"tok":{"type":"string","contentEncoding":"base64url"}},"if":{"properties":{"ms":{"const":5}}},"then":{"properties":{"tok":{"const":"AQ=="}}}}"#;
    let ok_sib_if = run_schema_value(sibling_dur_if, r#"{ms: 5ms, tok: "AQ=="}"#);
    assert!(
        ok_sib_if.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_sib_if.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_sib_if.stdout).unwrap(),
        serde_json::json!({"ms": 5, "tok": "AQ=="})
    );

    // Re-review #3 blocker 4: container-level `const`/`enum` preserve nested conversions.
    for container_obj in [
        r#"{"type":"object","properties":{"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"const":{"n":1}}"#,
        r#"{"type":"object","properties":{"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"enum":[{"n":1}]}"#,
    ] {
        let ok = run_schema_value(container_obj, "{n: 1ms}");
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
            serde_json::json!({"n": 1})
        );
        assert_eq!(
            run_schema_value(container_obj, "{n: 1}").status.code(),
            Some(1)
        );
    }
    let container_arr = r#"{"type":"array","items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"const":[1]}"#;
    let ok_arr = run_schema_value(container_arr, "[1ms]");
    assert!(
        ok_arr.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_arr.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_arr.stdout).unwrap(),
        serde_json::json!([1])
    );

    // Re-review #3 blocker 5: optional field with overlapping `oneOf` strips synthetic `null`.
    let overlap_oneof = r#"{"type":"object","properties":{"x":{"oneOf":[{"type":["string","null"]},{"type":"null"}]}}}"#;
    let ok_overlap = run_schema_value(overlap_oneof, "{x: null}");
    assert!(
        ok_overlap.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_overlap.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_overlap.stdout).trim(), "{}");

    // Re-review #3 blocker 6: 100 rows of `{x: 1ms, y: 1ms}` against `items.anyOf` rejects promptly.
    let items_anyof = r#"{"type":"array","items":{"anyOf":[{"properties":{"x":{"type":"integer"}}},{"properties":{"y":{"type":"integer"}}}]}}"#;
    let rows_nuon = format!("[{}]", vec!["{x: 1ms, y: 1ms}"; 100].join(", "));
    let start = std::time::Instant::now();
    assert_eq!(
        run_schema_value(items_anyof, &rows_nuon).status.code(),
        Some(1)
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "100-row schema-value took {:?}",
        start.elapsed()
    );

    // Re-review #4 blocker 1: mixed-type discriminator enum (`["a", {}]`) is rejected at shape
    // derivation by both `nusage::generate` and `nus schema-value`.
    let mixed_disc = r#"{
        "oneOf": [
            {
                "type": "object",
                "required": ["kind", "n"],
                "properties": {
                    "kind": {"enum": ["a", {}]},
                    "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                }
            },
            {
                "type": "object",
                "required": ["kind", "n"],
                "properties": {
                    "kind": {"const": "b"},
                    "n": {"type": "integer"}
                }
            }
        ]
    }"#;
    let mixed_dir = tempfile::tempdir().unwrap();
    let mixed_spec = mixed_dir.path().join("mixed-disc.usage.kdl");
    fs::write(
        &mixed_spec,
        format!(
            "name \"mixed\"\nbin \"mixed\"\ncmd \"x\" {{\n  output \"json\" framing=\"json\" default=#true {{\n    schema #\"\"\"\n{mixed_disc}\n\"\"\"#\n  }}\n}}\n"
        ),
    )
    .unwrap();
    assert!(nusage::generate(&mixed_spec, None).is_err());
    assert_eq!(
        run_schema_value(mixed_disc, r#"{kind: "a", n: 1ms}"#)
            .status
            .code(),
        Some(2)
    );

    // Re-review #4 blocker 2: float discriminators (`1.0` vs `1.0000000000000002`, and `1` vs
    // `1.0000000000000002`) are rejected cleanly at shape derivation.
    for float_disc in [
        r#"{"oneOf":[{"type":"object","required":["kind","n"],"properties":{"kind":{"const":1.0},"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}},{"type":"object","required":["kind","n"],"properties":{"kind":{"const":1.0000000000000002},"n":{"type":"integer"}}}]}"#,
        r#"{"oneOf":[{"type":"object","required":["kind","n"],"properties":{"kind":{"const":1},"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}},{"type":"object","required":["kind","n"],"properties":{"kind":{"const":1.0000000000000002},"n":{"type":"integer"}}}]}"#,
    ] {
        let f_dir = tempfile::tempdir().unwrap();
        let f_spec = f_dir.path().join("float-disc.usage.kdl");
        fs::write(
            &f_spec,
            format!(
                "name \"fl\"\nbin \"fl\"\ncmd \"x\" {{\n  output \"json\" framing=\"json\" default=#true {{\n    schema #\"\"\"\n{float_disc}\n\"\"\"#\n  }}\n}}\n"
            ),
        )
        .unwrap();
        assert!(nusage::generate(&f_spec, None).is_err());
        assert_eq!(
            run_schema_value(float_disc, "{kind: 1, n: 1ms}")
                .status
                .code(),
            Some(2)
        );
    }

    // Re-review #4 blocker 3: 3-field conditional literal chain stays lossless `string`.
    let chain3 = r#"{"type":"object","required":["a","b","c"],"properties":{"a":{"type":"string","contentEncoding":"base64url"},"b":{"type":"string","contentEncoding":"base64url"},"c":{"type":"string","contentEncoding":"base64url","const":"AQ=="}},"allOf":[{"if":{"properties":{"c":{"const":"AQ=="}}},"then":{"properties":{"b":{"const":"AQ=="}}}},{"if":{"properties":{"b":{"const":"AQ=="}}},"then":{"properties":{"a":{"const":"AQ=="}}}}]}"#;
    let ok_chain = run_schema_value(chain3, r#"{a: "AQ==", b: "AQ==", c: "AQ=="}"#);
    assert!(
        ok_chain.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_chain.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_chain.stdout).unwrap(),
        serde_json::json!({"a": "AQ==", "b": "AQ==", "c": "AQ=="})
    );

    // Re-review #4 blocker 4: container literals strip forbidden synthetic nulls and keep `{"x": null}`.
    let const_empty =
        r#"{"type":"object","properties":{"x":{"type":["string","null"]}},"const":{}}"#;
    let ok_ce = run_schema_value(const_empty, "{}");
    assert!(
        ok_ce.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ce.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_ce.stdout).trim(), "{}");

    let enum_n_opt = r#"{"type":"object","properties":{"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"x":{"type":["string","null"]}},"enum":[{"n":1}]}"#;
    let ok_en = run_schema_value(enum_n_opt, "{n: 1ms}");
    assert!(
        ok_en.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_en.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_en.stdout).unwrap(),
        serde_json::json!({"n": 1})
    );

    let const_null =
        r#"{"type":"object","properties":{"x":{"type":["string","null"]}},"const":{"x":null}}"#;
    let ok_cn = run_schema_value(const_null, "{x: null}");
    assert!(
        ok_cn.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_cn.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_cn.stdout).unwrap(),
        serde_json::json!({"x": null})
    );

    // Re-review #4 blocker 5: 50 `allOf` conditionals finish promptly without exponential blowup.
    let conds: Vec<serde_json::Value> = (0..50)
        .map(|_| serde_json::json!({"if": {"minimum": 1}, "then": {}, "else": {}}))
        .collect();
    let fifty_allof = serde_json::json!({
        "type": "integer",
        "x-nu": {"type": "duration", "unit": "ms"},
        "allOf": conds
    })
    .to_string();
    let start = std::time::Instant::now();
    let ok_fifty = run_schema_value(&fifty_allof, "5ms");
    assert!(
        ok_fifty.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_fifty.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_fifty.stdout).trim(), "5");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "50-allOf schema-value took {:?}",
        start.elapsed()
    );

    // Re-review #5 blocker 1: `enum: [{"n":1,"z":null},{"n":2,"x":null,"y":null}]` and
    // `enum: [{}, {"x":null}]` round-trip faithfully through `nus schema-value`.
    let enum_n_xyz = r#"{"type":"object","properties":{"n":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"x":{"type":["string","null"]},"y":{"type":["string","null"]},"z":{"type":["string","null"]}},"enum":[{"n":1,"z":null},{"n":2,"x":null,"y":null}]}"#;
    let ok_xyz1 = run_schema_value(enum_n_xyz, "{n: 1ms, z: null}");
    assert!(
        ok_xyz1.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_xyz1.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_xyz1.stdout).unwrap(),
        serde_json::json!({"n": 1, "z": null})
    );
    let ok_xyz2 = run_schema_value(enum_n_xyz, "{n: 2ms, x: null, y: null}");
    assert!(
        ok_xyz2.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_xyz2.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_xyz2.stdout).unwrap(),
        serde_json::json!({"n": 2, "x": null, "y": null})
    );

    let enum_empty_or_null =
        r#"{"type":"object","properties":{"x":{"type":["string","null"]}},"enum":[{},{"x":null}]}"#;
    let ok_e = run_schema_value(enum_empty_or_null, "{}");
    assert!(
        ok_e.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_e.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_e.stdout).unwrap(),
        serde_json::json!({})
    );
    let ok_n = run_schema_value(enum_empty_or_null, "{x: null}");
    assert!(
        ok_n.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_n.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_n.stdout).unwrap(),
        serde_json::json!({"x": null})
    );

    // Re-review #5 blocker 2: colliding container enum on `base64url` stays lossless `string`.
    let atomic_enum = r#"{"type":"object","required":["id","a","b"],"properties":{"id":{"type":"integer"},"a":{"type":"string","contentEncoding":"base64url"},"b":{"type":"string","contentEncoding":"base64url"}},"enum":[{"id":2,"a":"AQ","b":"AQ"},{"id":1,"a":"AQ==","b":"AQ=="}]}"#;
    let ok_atomic = run_schema_value(atomic_enum, r#"{id: 1, a: "AQ==", b: "AQ=="}"#);
    assert!(
        ok_atomic.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_atomic.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_atomic.stdout).unwrap(),
        serde_json::json!({"id": 1, "a": "AQ==", "b": "AQ=="})
    );

    // Re-review #5 blocker 3 & Re-review #12 blocker 1: presence-sensitive `maxProperties: 1` +
    // `if.required` suppresses synthetic `x: null` fill, so `{a: "AQ=="}` round-trips cleanly and
    // extra `{a: "AQ==", x: null}` is rejected.
    let joint_cond = r#"{"type":"object","required":["a"],"properties":{"a":{"type":"string","contentEncoding":"base64url"},"x":{"type":["string","null"]}},"maxProperties":1,"if":{"required":["x"]},"else":{"properties":{"a":{"const":"AQ=="}}}}"#;
    let ok_joint = run_schema_value(joint_cond, r#"{a: "AQ=="}"#);
    assert!(
        ok_joint.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_joint.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_joint.stdout).unwrap(),
        serde_json::json!({"a": "AQ=="})
    );
    assert_eq!(
        run_schema_value(joint_cond, r#"{a: "AQ==", x: null}"#)
            .status
            .code(),
        Some(1)
    );

    // Re-review #6 blocker 1 & Re-review #12 blocker 1: presence-sensitive `maxProperties: 5` +
    // conditional `required: ["b", "d", "f", "h"]` suppresses synthetic fills for `b..h`, so valid
    // `{a, b, d, f, h}` round-trips cleanly and records with extra nulls are rejected.
    let seven_opt = r#"{"type":"object","required":["a"],"properties":{"a":{"type":"string","contentEncoding":"base64url"},"b":{"type":["string","null"]},"c":{"type":["string","null"]},"d":{"type":["string","null"]},"e":{"type":["string","null"]},"f":{"type":["string","null"]},"g":{"type":["string","null"]},"h":{"type":["string","null"]}},"maxProperties":5,"if":{"required":["a"]},"then":{"required":["b","d","f","h"],"properties":{"a":{"const":"AQ=="}}}}"#;
    let ok_seven = run_schema_value(
        seven_opt,
        r#"{a: "AQ==", b: null, d: null, f: null, h: null}"#,
    );
    assert!(
        ok_seven.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_seven.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_seven.stdout).unwrap(),
        serde_json::json!({"a": "AQ==", "b": null, "d": null, "f": null, "h": null})
    );
    assert_eq!(
        run_schema_value(
            seven_opt,
            r#"{a: "AQ==", b: null, c: null, d: null, e: null, f: null, g: null, h: null}"#,
        )
        .status
        .code(),
        Some(1)
    );

    // Re-review #6 blocker 2: conditional `if: true` -> `then: {enum: [{}, {"x": null}]}` keeps
    // `{}` and `{"x": null}` distinct through `nus schema-value`.
    let cond_enum = r#"{"type":"object","properties":{"x":{"type":["string","null"]}},"if":true,"then":{"enum":[{},{"x":null}]}}"#;
    let ok_ce_empty = run_schema_value(cond_enum, "{}");
    assert!(
        ok_ce_empty.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ce_empty.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_ce_empty.stdout).unwrap(),
        serde_json::json!({})
    );
    let ok_ce_null = run_schema_value(cond_enum, "{x: null}");
    assert!(
        ok_ce_null.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ce_null.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_ce_null.stdout).unwrap(),
        serde_json::json!({"x": null})
    );

    // Re-review #6 blocker 3: discriminated `oneOf` restores correlated sibling `base64url`
    // literals together regardless of branch order.
    let oneof_sibs = r#"{"type":"object","required":["id","a","b"],"properties":{"id":{"type":"integer"},"a":{"type":"string","contentEncoding":"base64url"},"b":{"type":"string","contentEncoding":"base64url"}},"oneOf":[{"properties":{"id":{"const":2},"a":{"const":"AQ"},"b":{"const":"AQ"}}},{"properties":{"id":{"const":1},"a":{"const":"AQ=="},"b":{"const":"AQ=="}}}]}"#;
    let ok_oneof = run_schema_value(oneof_sibs, "{id: 1, a: 0x[01], b: 0x[01]}");
    assert!(
        ok_oneof.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_oneof.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_oneof.stdout).unwrap(),
        serde_json::json!({"id": 1, "a": "AQ==", "b": "AQ=="})
    );

    // Re-review #9 blocker 1: conditional `if`/`else` on `base64url` stays lossless `list<string>`.
    let if_else_arr = r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"if":{"prefixItems":[{"const":"AQ=="}]},"then":{"maxItems":1},"else":{"prefixItems":[true,{"const":"AQ=="}]}}"#;
    let ok_ie = run_schema_value(if_else_arr, r#"["AQ", "AQ=="]"#);
    assert!(
        ok_ie.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ie.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_ie.stdout).unwrap(),
        serde_json::json!(["AQ", "AQ=="])
    );

    // Re-review #9 blocker 2: `if.contains` and root `contains` container enums keep absent vs
    // explicit `null` distinct through `nus schema-value`.
    for contains_enum in [
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"if":{"contains":{"enum":[{},{"x":null}]}},"else":false}"#,
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"enum":[{},{"x":null}]}}"#,
    ] {
        let ok_ce = run_schema_value(contains_enum, "[{}, {x: null}]");
        assert!(
            ok_ce.status.success(),
            "{}",
            String::from_utf8_lossy(&ok_ce.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok_ce.stdout).unwrap(),
            serde_json::json!([{}, {"x": null}])
        );
    }

    // Re-review #9 blocker 3: `contains: {"const": "AQ"}, maxContains: 1` stays lossless `list<string>`.
    let max_contains_unpadded = r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"const":"AQ"},"maxContains":1}"#;
    for nuon_arr in [r#"["AQ", "AQ=="]"#, r#"["AQ==", "AQ"]"#] {
        let ok_mc = run_schema_value(max_contains_unpadded, nuon_arr);
        assert!(
            ok_mc.status.success(),
            "{}",
            String::from_utf8_lossy(&ok_mc.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok_mc.stdout).unwrap(),
            serde_json::from_str::<serde_json::Value>(nuon_arr).unwrap()
        );
    }

    // Re-review #9 blocker 4: `uniqueItems: true` + `contains: {"enum": ["AQ==", "Ag=="]}` stays
    // lossless `list<string>` preserving exact element order and spelling.
    let unique_contains = r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"uniqueItems":true,"contains":{"enum":["AQ==","Ag=="]},"minContains":2,"maxContains":2}"#;
    let ok_uc = run_schema_value(unique_contains, r#"["AQ==", "AQ", "Ag==", "Ag"]"#);
    assert!(
        ok_uc.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_uc.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_uc.stdout).unwrap(),
        serde_json::json!(["AQ==", "AQ", "Ag==", "Ag"])
    );

    // Re-review #10 blocker 1: `contains.not.enum` preserves BOTH `[{"x": null}, {}]` and
    // `[{}, {"x": null}]` through `nus schema-value`.
    let contains_not_enum = r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"not":{"enum":[{"x":null}]}},"maxContains":1}"#;
    for (nuon, expected) in [
        ("[{x: null}, {}]", serde_json::json!([{"x": null}, {}])),
        ("[{}, {x: null}]", serde_json::json!([{}, {"x": null}])),
    ] {
        let ok = run_schema_value(contains_not_enum, nuon);
        assert!(
            ok.status.success(),
            "{nuon}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
            expected
        );
    }

    // Re-review #10 blocker 2: `uniqueItems` + `contains.pattern` on `date-time` and `duration`.
    let dt_unique_z = r#"{"type":"array","items":{"type":"string","format":"date-time"},"uniqueItems":true,"contains":{"pattern":"Z$"}}"#;
    let ok_dt_z = run_schema_value(
        dt_unique_z,
        r#"["2024-01-01T00:00:00Z", "2024-01-01T00:00:00.000Z"]"#,
    );
    assert!(
        ok_dt_z.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dt_z.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_dt_z.stdout).unwrap(),
        serde_json::json!(["2024-01-01T00:00:00Z", "2024-01-01T00:00:00.000Z"])
    );

    let dur_unique_s = r#"{"type":"array","items":{"type":"string","format":"duration"},"uniqueItems":true,"contains":{"pattern":"S$"}}"#;
    let ok_dur_s = run_schema_value(dur_unique_s, r#"["PT60S", "PT1M0S"]"#);
    assert!(
        ok_dur_s.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dur_s.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_dur_s.stdout).unwrap(),
        serde_json::json!(["PT60S", "PT1M0S"])
    );

    // Re-review #10 blocker 3: `pattern: "\\.0Z$"` on `date-time` and 4-spelling `uniqueItems` duration.
    let dt_dot0z = r#"{"type":"string","format":"date-time","pattern":"\\.0Z$"}"#;
    let ok_dot0z = run_schema_value(dt_dot0z, r#""2024-01-01T00:00:00.0Z""#);
    assert!(
        ok_dot0z.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dot0z.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ok_dot0z.stdout).trim(),
        r#""2024-01-01T00:00:00.0Z""#
    );

    let dur_unique =
        r#"{"type":"array","items":{"type":"string","format":"duration"},"uniqueItems":true}"#;
    let ok_dur4 = run_schema_value(dur_unique, r#"["PT1S", "PT0M1S", "P0DT1S", "PT0H0M1S"]"#);
    assert!(
        ok_dur4.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dur4.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_dur4.stdout).unwrap(),
        serde_json::json!(["PT1S", "PT0M1S", "P0DT1S", "PT0H0M1S"])
    );

    // Re-review #10 blocker 4: 12-element `base64url` + `contains` + `if.anyOf` + `then: false`.
    let b64_12 = r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"const":"AQ=="},"minContains":6,"maxContains":6,"if":{"anyOf":[{"prefixItems":[{"const":"AQ=="}]},{"prefixItems":[true,{"const":"AQ=="}]},{"prefixItems":[true,true,{"const":"AQ=="}]},{"prefixItems":[true,true,true,{"const":"AQ=="}]},{"prefixItems":[true,true,true,true,{"const":"AQ=="}]},{"prefixItems":[true,true,true,true,true,{"const":"AQ=="}]}]},"then":false}"#;
    let b64_12_input =
        r#"["AQ","AQ","AQ","AQ","AQ","AQ","AQ==","AQ==","AQ==","AQ==","AQ==","AQ=="]"#;
    let ok_b64_12 = run_schema_value(b64_12, b64_12_input);
    assert!(
        ok_b64_12.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_b64_12.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_b64_12.stdout).unwrap(),
        serde_json::from_str::<serde_json::Value>(b64_12_input).unwrap()
    );

    // Re-review #10 blocker 5: 36-element `uniqueItems: true` + `contains: {"pattern": "Z$"}` on
    // `date-time` completes fast without timeout and preserves every element byte-for-byte.
    let elems36: Vec<String> = (0..36)
        .map(|i| {
            let sec = i / 2;
            if i % 2 == 0 {
                format!(r#""2024-01-01T00:00:{sec:02}Z""#)
            } else {
                format!(r#""2024-01-01T00:00:{sec:02}.000Z""#)
            }
        })
        .collect();
    let arr36_str = format!("[{}]", elems36.join(", "));
    let start = std::time::Instant::now();
    let ok_36 = run_schema_value(dt_unique_z, &arr36_str);
    let elapsed = start.elapsed();
    assert!(
        ok_36.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_36.stderr)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "36-element schema-value CLI took {elapsed:?}"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_36.stdout).unwrap(),
        serde_json::from_str::<serde_json::Value>(&arr36_str).unwrap()
    );

    // Re-review #11 blocker 1: `contains.not.properties.x: {type: string}`,
    // `contains.properties.x: {type: string}`, `contains.properties.x: false`, and
    // `contains.additionalProperties: false` preserve BOTH element orders through `nus schema-value`.
    for contains_prop_schema in [
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"not":{"properties":{"x":{"type":"string"}}}},"maxContains":1}"#,
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"properties":{"x":{"type":"string"}}},"maxContains":1}"#,
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"properties":{"x":false}},"maxContains":1}"#,
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"additionalProperties":false},"maxContains":1}"#,
    ] {
        for (nuon, expected) in [
            ("[{x: null}, {}]", serde_json::json!([{"x": null}, {}])),
            ("[{}, {x: null}]", serde_json::json!([{}, {"x": null}])),
        ] {
            let ok = run_schema_value(contains_prop_schema, nuon);
            assert!(
                ok.status.success(),
                "{contains_prop_schema} {nuon}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
                expected
            );
        }
    }

    // Re-review #11 blocker 2: `$anchor`, `$dynamicRef` (at root and under `contains`), and
    // unresolved cross-resource `$ref` preserve `.0Z` verbatim through `nus schema-value`.
    for ref_arr_schema in [
        r##"{"$defs":{"p":{"$anchor":"ends","pattern":"\\.0Z$"}},"type":"array","items":{"type":"string","format":"date-time"},"contains":{"$ref":"#ends"}}"##,
        r##"{"$defs":{"p":{"pattern":"\\.0Z$"}},"type":"array","items":{"type":"string","format":"date-time"},"contains":{"$dynamicRef":"#/$defs/p"}}"##,
        r##"{"$defs":{"p":{"$dynamicAnchor":"ends","pattern":"\\.0Z$"}},"type":"array","items":{"type":"string","format":"date-time"},"contains":{"$dynamicRef":"#ends"}}"##,
        r##"{"$id":"https://example.test/root","$defs":{"ext":{"$id":"https://example.test/ext","pattern":"\\.0Z$"}},"type":"array","items":{"type":"string","format":"date-time"},"contains":{"$ref":"https://example.test/ext"}}"##,
    ] {
        let ok = run_schema_value(ref_arr_schema, r#"["2024-01-01T00:00:00.0Z"]"#);
        assert!(
            ok.status.success(),
            "{ref_arr_schema}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
            serde_json::json!(["2024-01-01T00:00:00.0Z"])
        );
    }
    let dynref_root_schema = r##"{"$defs":{"p":{"pattern":"\\.0Z$"}},"type":"string","format":"date-time","$dynamicRef":"#/$defs/p"}"##;
    let ok_dyn_root = run_schema_value(dynref_root_schema, r#""2024-01-01T00:00:00.0Z""#);
    assert!(
        ok_dyn_root.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dyn_root.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ok_dyn_root.stdout).trim(),
        r#""2024-01-01T00:00:00.0Z""#
    );
    assert_eq!(
        run_schema_value(dynref_root_schema, "2024-01-01T00:00:00Z")
            .status
            .code(),
        Some(1)
    );

    // Re-review #11 blocker 3: fractional `type: "number"` `x-nu` under `uniqueItems: true` or
    // fractional `minimum`/`multipleOf` stays lossless `number`, while integer `x-nu` under
    // `uniqueItems: true` still converts cleanly.
    for unique_num_schema in [
        r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"filesize","unit":"b"}}}"#,
        r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"duration","unit":"ns"}}}"#,
        r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"datetime","unit":"ns"}}}"#,
    ] {
        let ok = run_schema_value(unique_num_schema, "[1.1, 1.2, null]");
        assert!(
            ok.status.success(),
            "{unique_num_schema}: {}",
            String::from_utf8_lossy(&ok.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
            serde_json::json!([1.1, 1.2, null])
        );
    }
    let num_frac_min = r#"{"type":"number","minimum":1.5,"x-nu":{"type":"filesize","unit":"b"}}"#;
    let ok_fmin = run_schema_value(num_frac_min, "1.5");
    assert!(
        ok_fmin.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_fmin.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_fmin.stdout).unwrap(),
        serde_json::json!(1.5)
    );
    let num_mul_of = r#"{"type":"number","multipleOf":0.1,"x-nu":{"type":"filesize","unit":"b"}}"#;
    let ok_mul = run_schema_value(num_mul_of, "1.1");
    assert!(
        ok_mul.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_mul.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_mul.stdout).unwrap(),
        serde_json::json!(1.1)
    );

    let unique_int_fs = r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"filesize","unit":"b"}}}"#;
    let ok_int_fs = run_schema_value(unique_int_fs, "[1b, 2b, null]");
    assert!(
        ok_int_fs.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_int_fs.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_int_fs.stdout).unwrap(),
        serde_json::json!([1, 2, null])
    );

    // Re-review #12 blocker 1: conditional (`if.required` + `then.maxProperties` + `else.required`,
    // `dependentSchemas`) and unconditional (`minProperties: 1, maxProperties: 1`) presence
    // constraints preserve `{"x": null}` and `{"y": null}` cleanly through `nus schema-value`.
    for presence_schema in [
        r#"{"type":"object","properties":{"x":{"type":["string","null"]},"y":{"type":["string","null"]}},"if":{"required":["x"]},"then":{"maxProperties":1},"else":{"required":["y"]}}"#,
        r#"{"type":"object","properties":{"x":{"type":["string","null"]},"y":{"type":["string","null"]}},"dependentSchemas":{"x":{"maxProperties":1},"y":{"maxProperties":1}}}"#,
        r#"{"type":"object","properties":{"x":{"type":["string","null"]},"y":{"type":["string","null"]}},"minProperties":1,"maxProperties":1}"#,
    ] {
        for (nuon, expected) in [
            ("{x: null}", serde_json::json!({"x": null})),
            ("{y: null}", serde_json::json!({"y": null})),
        ] {
            let ok = run_schema_value(presence_schema, nuon);
            assert!(
                ok.status.success(),
                "{presence_schema} {nuon}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
                expected
            );
        }
    }
    let presence_arr = r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]},"y":{"type":["string","null"]}},"if":{"required":["x"]},"then":{"maxProperties":1},"else":{"required":["y"]}}}"#;
    let ok_p_arr = run_schema_value(presence_arr, "[{x: null}, {y: null}]");
    assert!(
        ok_p_arr.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_p_arr.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_p_arr.stdout).unwrap(),
        serde_json::json!([{"x": null}, {"y": null}])
    );

    // Re-review #12 blocker 2: exact scaled `i64` values round-trip cleanly for `filesize/kB`,
    // `duration/us`, and `datetime/us`, while `type: "number"` `x-nu` with
    // `minimum: 9007199254740971` accepts plain lossless `number` and rejects native filesize.
    let big_kb = r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"filesize","unit":"kB"}}}"#;
    let ok_big_kb = run_schema_value(big_kb, "[9007199254740971000b, 9007199254740970000b, null]");
    assert!(
        ok_big_kb.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_big_kb.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_big_kb.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
    );

    let big_dur_us = r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"duration","unit":"us"}}}"#;
    let ok_big_dur = run_schema_value(
        big_dur_us,
        "[9007199254740971000ns, 9007199254740970000ns, null]",
    );
    assert!(
        ok_big_dur.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_big_dur.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_big_dur.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
    );

    let big_dt_us = r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"datetime","unit":"us"}}}"#;
    let ok_big_dt = run_schema_value(
        big_dt_us,
        "[2255-06-05T23:47:34.740971+00:00, 2255-06-05T23:47:34.740970+00:00, null]",
    );
    assert!(
        ok_big_dt.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_big_dt.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_big_dt.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
    );

    let big_num_min =
        r#"{"type":"number","minimum":9007199254740971,"x-nu":{"type":"filesize","unit":"kB"}}"#;
    let ok_big_num = run_schema_value(big_num_min, "9007199254740971.0");
    assert!(
        ok_big_num.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_big_num.stderr)
    );
    assert_eq!(
        run_schema_value(big_num_min, "9007199254740971000b")
            .status
            .code(),
        Some(1)
    );

    // Re-review #12 blocker 3: `contains: {"format": "hostname"}` (direct and via `$ref: "#ends"`)
    // preserves both element orders losslessly, and multi-format `allOf` keeps plain `string`.
    for fmt_schema in [
        r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"format":"hostname"},"maxContains":1}"#,
        r##"{"$defs":{"h":{"$anchor":"ends","format":"hostname"}},"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"$ref":"#ends"},"maxContains":1}"##,
    ] {
        for nuon in [r#"["AQ", "AQ=="]"#, r#"["AQ==", "AQ"]"#] {
            let ok = run_schema_value(fmt_schema, nuon);
            assert!(
                ok.status.success(),
                "{fmt_schema} {nuon}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
                serde_json::from_str::<serde_json::Value>(nuon).unwrap()
            );
        }
    }

    let dt_idn = r#"{"type":"string","format":"date-time","allOf":[{"format":"idn-hostname"}]}"#;
    let ok_dt_idn = run_schema_value(dt_idn, r#""2024-01-01T00:00:00Z""#);
    assert!(
        ok_dt_idn.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dt_idn.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ok_dt_idn.stdout).trim(),
        r#""2024-01-01T00:00:00Z""#
    );
    assert_eq!(
        run_schema_value(dt_idn, "2024-01-01T00:00:00Z")
            .status
            .code(),
        Some(1)
    );

    let dur_host = r#"{"type":"string","format":"duration","allOf":[{"format":"hostname"}]}"#;
    let ok_dh = run_schema_value(dur_host, r#""PT1S""#);
    assert!(
        ok_dh.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dh.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok_dh.stdout).trim(), r#""PT1S""#);

    // Re-review #13 blocker 1: `contains.enum: [{}, {"x": "s"}]` and `contains.const: {}` preserve
    // both `[{}, {"x": null}]` and `[{"x": null}, {}]` through `nus schema-value` (both native
    // encoding and `--from-json` decoding).
    for contains_lit_schema in [
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"enum":[{},{"x":"s"}]},"maxContains":1}"#,
        r#"{"type":"array","items":{"type":"object","properties":{"x":{"type":["string","null"]}}},"contains":{"const":{}},"maxContains":1}"#,
    ] {
        for (nuon, json_raw, expected) in [
            (
                "[{}, {x: null}]",
                r#"[{},{"x":null}]"#,
                serde_json::json!([{}, {"x": null}]),
            ),
            (
                "[{x: null}, {}]",
                r#"[{"x":null},{}]"#,
                serde_json::json!([{"x": null}, {}]),
            ),
        ] {
            let ok = run_schema_value(contains_lit_schema, nuon);
            assert!(
                ok.status.success(),
                "{contains_lit_schema} {nuon}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&ok.stdout).unwrap(),
                expected
            );
            let dec = run_schema_value_from_json(contains_lit_schema, json_raw);
            assert!(
                dec.status.success(),
                "{contains_lit_schema} --from-json {json_raw}: {}",
                String::from_utf8_lossy(&dec.stderr)
            );
            let nu_val =
                nuon::from_nuon(&String::from_utf8_lossy(&dec.stdout), Some(Span::unknown()))
                    .unwrap();
            let items = nu_val.as_list().unwrap();
            assert_eq!(items.len(), 2);
            if expected[0].as_object().unwrap().is_empty() {
                assert!(items[0].as_record().unwrap().is_empty());
                assert_eq!(items[1].as_record().unwrap().len(), 1);
            } else {
                assert_eq!(items[0].as_record().unwrap().len(), 1);
                assert!(items[1].as_record().unwrap().is_empty());
            }
        }
    }

    // Re-review #13/#14 blocker 1/2: `nus schema-value --from-json` rejects out-of-range and
    // inexact floats (`|f| >= 2^53`, including `-9223372036854775809`, `-9223372036854775809.0`,
    // `-9223372036854775808.0`, `9223372036854775808.0`, and `9007199254740993.0`), while
    // accepting exact `i64::MIN`/`i64::MAX` integers and exact floats strictly inside
    // `(-2^53, 2^53)`.
    for (ty, unit) in [("duration", "ns"), ("filesize", "b"), ("datetime", "ns")] {
        let s = format!(
            r#"{{"type":"array","uniqueItems":true,"items":{{"type":"integer","x-nu":{{"type":"{ty}","unit":"{unit}"}}}}}}"#
        );
        for bad_json in [
            "[9223372036854775808.0, 9223372036854775807]",
            "[-9223372036854775809, 9223372036854775807]",
            "[-9223372036854775809.0, 9223372036854775807]",
            "[-9223372036854775808.0, 9223372036854775807]",
            "[9007199254740993.0, 9007199254740992]",
        ] {
            let rej = run_schema_value_from_json(&s, bad_json);
            assert_eq!(
                rej.status.code(),
                Some(1),
                "{ty}/{unit} expected rejection for {bad_json}, stdout={}, stderr={}",
                String::from_utf8_lossy(&rej.stdout),
                String::from_utf8_lossy(&rej.stderr)
            );
        }
        let ok_int = run_schema_value_from_json(&s, "[-9223372036854775808, 9223372036854775807]");
        assert!(
            ok_int.status.success(),
            "{ty}/{unit} exact i64::MIN failed: {}",
            String::from_utf8_lossy(&ok_int.stderr)
        );
        let ok_float = run_schema_value_from_json(&s, "[9007199254740971.0, 9007199254740970.0]");
        assert!(
            ok_float.status.success(),
            "{ty}/{unit} safe floats failed: {}",
            String::from_utf8_lossy(&ok_float.stderr)
        );
    }
    let ms_overflow_schema = r#"{"type":"number","x-nu":{"type":"duration","unit":"ms"}}"#;
    assert_eq!(
        run_schema_value_from_json(ms_overflow_schema, "9223372036854775.0")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value_from_json(ms_overflow_schema, "9223372036854.775")
            .status
            .code(),
        Some(1)
    );

    // Re-review #13 blocker 3: integer-only `x-nu` schemas reject non-exact multiples instead of
    // rounding through `f64` past `maximum`, reject exact multiples exceeding `maximum`, accept
    // in-bounds exact multiples, and preserve fractional division for `type: "number"`.
    let fs_max = r#"{"type":"array","items":{"type":["integer","null"],"maximum":9007199254740970,"x-nu":{"type":"filesize","unit":"kB"}}}"#;
    assert_eq!(
        run_schema_value(fs_max, "[9007199254740971001b, null]")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value(fs_max, "[9007199254740971000b, null]")
            .status
            .code(),
        Some(1)
    );
    let ok_fs_max = run_schema_value(fs_max, "[9007199254740970000b, null]");
    assert!(
        ok_fs_max.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_fs_max.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_fs_max.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_970_i64, null])
    );

    let dur_max = r#"{"type":"array","items":{"type":["integer","null"],"maximum":9007199254740970,"x-nu":{"type":"duration","unit":"us"}}}"#;
    assert_eq!(
        run_schema_value(dur_max, "[9007199254740971001ns, null]")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value(dur_max, "[9007199254740971000ns, null]")
            .status
            .code(),
        Some(1)
    );
    let ok_dur_max = run_schema_value(dur_max, "[9007199254740970000ns, null]");
    assert!(
        ok_dur_max.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dur_max.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_dur_max.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_970_i64, null])
    );

    let dt_max = r#"{"type":"array","items":{"type":["integer","null"],"maximum":9007199254740970,"x-nu":{"type":"datetime","unit":"us"}}}"#;
    assert_eq!(
        run_schema_value(dt_max, "[2255-06-05T23:47:34.740971001+00:00, null]")
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value(dt_max, "[2255-06-05T23:47:34.740971+00:00, null]")
            .status
            .code(),
        Some(1)
    );
    let ok_dt_max = run_schema_value(dt_max, "[2255-06-05T23:47:34.740970+00:00, null]");
    assert!(
        ok_dt_max.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_dt_max.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_dt_max.stdout).unwrap(),
        serde_json::json!([9_007_199_254_740_970_i64, null])
    );

    // `type: "number"` fractional control still succeeds.
    let num_frac_fs = r#"{"type":"array","items":{"type":["number","null"],"x-nu":{"type":"filesize","unit":"kB"}}}"#;
    let ok_num_frac = run_schema_value(num_frac_fs, "[1500b, null]");
    assert!(
        ok_num_frac.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_num_frac.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_num_frac.stdout).unwrap(),
        serde_json::json!([1.5, null])
    );

    // Re-review #14 blocker 2: enclosing container `enum` and `const` cannot be bypassed via lossy
    // float division on `type: ["number", "null"]` `x-nu` leaves (`filesize`, `duration`,
    // `datetime`), while exact fractional encodings (`1.5sec`, `1.25kB`, `1.001kB`) succeed.
    let fs_arr_enum = r#"{"type":"array","items":{"type":["number","null"],"x-nu":{"type":"filesize","unit":"kB"}},"enum":[[9007199254740970,null]]}"#;
    assert_eq!(
        run_schema_value(fs_arr_enum, "[9007199254740971001b, null]")
            .status
            .code(),
        Some(1)
    );
    assert!(
        run_schema_value(fs_arr_enum, "[9007199254740970000b, null]")
            .status
            .success()
    );

    let dur_arr_const = r#"{"type":"array","items":{"type":["number","null"],"x-nu":{"type":"duration","unit":"us"}},"const":[9007199254740970,null]}"#;
    assert_eq!(
        run_schema_value(dur_arr_const, "[9007199254740971001ns, null]")
            .status
            .code(),
        Some(1)
    );
    assert!(
        run_schema_value(dur_arr_const, "[9007199254740970000ns, null]")
            .status
            .success()
    );

    let dt_obj_const = r#"{"type":"object","required":["at"],"properties":{"at":{"type":["number","null"],"x-nu":{"type":"datetime","unit":"us"}}},"const":{"at":9007199254740970}}"#;
    assert_eq!(
        run_schema_value(dt_obj_const, "{at: 2255-06-05T23:47:34.740971001+00:00}")
            .status
            .code(),
        Some(1)
    );
    assert!(
        run_schema_value(dt_obj_const, "{at: 2255-06-05T23:47:34.740970+00:00}")
            .status
            .success()
    );

    let sec_num = r#"{"type":"number","x-nu":{"type":"duration","unit":"sec"}}"#;
    let ok_sec = run_schema_value(sec_num, "1500ms");
    assert!(ok_sec.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_sec.stdout).unwrap(),
        serde_json::json!(1.5)
    );
    let kb_num = r#"{"type":"number","x-nu":{"type":"filesize","unit":"kB"}}"#;
    let ok_kb1 = run_schema_value(kb_num, "1250b");
    assert!(ok_kb1.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_kb1.stdout).unwrap(),
        serde_json::json!(1.25)
    );
    let ok_kb2 = run_schema_value(kb_num, "1001b");
    assert!(ok_kb2.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_kb2.stdout).unwrap(),
        serde_json::json!(1.001)
    );

    // Re-review #14 blocker 3: CLI `--from-json` parity on implicit untyped containers (`items`,
    // `prefixItems`, `additionalProperties`, `properties`, and nested inside a required property).
    for schema in [
        r#"{"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
        r#"{"prefixItems":[{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"additionalProperties":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
        r#"{"properties":{"a":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"opt":{"type":"string"}}}"#,
    ] {
        let out_int = run_schema_value_from_json(schema, "42");
        assert!(out_int.status.success(), "{schema}");
        assert_eq!(String::from_utf8_lossy(&out_int.stdout).trim(), "42");
        let out_str = run_schema_value_from_json(schema, r#""ok""#);
        assert!(out_str.status.success(), "{schema}");
        assert_eq!(
            nuon::from_nuon(String::from_utf8_lossy(&out_str.stdout).trim(), None)
                .unwrap()
                .as_str()
                .unwrap(),
            "ok"
        );
    }
    let nested_schema = r#"{"type":"object","required":["v"],"properties":{"v":{"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}}}"#;
    let nested_scalar = run_schema_value_from_json(nested_schema, r#"{"v":42}"#);
    assert!(nested_scalar.status.success());
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&nested_scalar.stdout).trim(), None)
            .unwrap()
            .as_record()
            .unwrap()["v"]
            .as_int()
            .unwrap(),
        42
    );
    let nested_list = run_schema_value_from_json(nested_schema, r#"{"v":[42]}"#);
    assert!(nested_list.status.success());
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&nested_list.stdout).trim(), None)
            .unwrap()
            .as_record()
            .unwrap()["v"]
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        42_000_000
    );

    // Re-review #15 blocker 1: exact native durations and datetimes whose nearest float quotient
    // truncates (`1001ms` under `duration/sec`, `1001ns` under `duration/us`, and matching
    // `datetime/us` values) encode via adjacent representable floats and round-trip losslessly
    // through `--from-json`, while genuinely unrepresentable `9007199254740971001b` (`filesize/kB`)
    // still exits with code 1.
    for (schema, nuon_in, expected_ns_or_rfc) in [
        (
            r#"{"type":"number","x-nu":{"type":"duration","unit":"sec"}}"#,
            "1001ms",
            "1001000000",
        ),
        (
            r#"{"type":"number","x-nu":{"type":"duration","unit":"sec"}}"#,
            "-1001ms",
            "-1001000000",
        ),
        (
            r#"{"type":"number","x-nu":{"type":"duration","unit":"us"}}"#,
            "1001ns",
            "1001",
        ),
        (
            r#"{"type":"number","x-nu":{"type":"datetime","unit":"us"}}"#,
            "1970-01-01T00:00:00.000001001+00:00",
            "1970-01-01T00:00:00.000001001+00:00",
        ),
        (
            r#"{"type":"number","x-nu":{"type":"datetime","unit":"us"}}"#,
            "1969-12-31T23:59:59.999998999+00:00",
            "1969-12-31T23:59:59.999998999+00:00",
        ),
    ] {
        let enc = run_schema_value(schema, nuon_in);
        assert!(
            enc.status.success(),
            "{schema} {nuon_in}: {}",
            String::from_utf8_lossy(&enc.stderr)
        );
        let json_out = String::from_utf8_lossy(&enc.stdout).trim().to_string();
        let dec = run_schema_value_from_json(schema, &json_out);
        assert!(
            dec.status.success(),
            "{schema} --from-json {json_out}: {}",
            String::from_utf8_lossy(&dec.stderr)
        );
        let decoded = nuon::from_nuon(String::from_utf8_lossy(&dec.stdout).trim(), None).unwrap();
        if schema.contains("datetime") {
            assert_eq!(decoded.as_date().unwrap().to_rfc3339(), expected_ns_or_rfc);
        } else {
            assert_eq!(
                decoded.as_duration().unwrap(),
                expected_ns_or_rfc.parse::<i64>().unwrap()
            );
        }
    }
    assert_eq!(
        run_schema_value(
            r#"{"type":"number","x-nu":{"type":"filesize","unit":"kB"}}"#,
            "9007199254740971001b",
        )
        .status
        .code(),
        Some(1)
    );

    // Re-review #15 blocker 2: CLI parity for untyped schemas with contradictory object
    // constraints (standalone, `properties: {"a": false}`, `oneOf`/`anyOf` with `{"type": "null"}`).
    for (schema, accepts_null) in [
        (
            r#"{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            true,
        ),
        (
            r#"{"required":["a"],"properties":{"a":false},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            true,
        ),
        (
            r#"{"oneOf":[{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            false,
        ),
        (
            r#"{"oneOf":[{"required":["a"],"properties":{"a":false},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            false,
        ),
        (
            r#"{"anyOf":[{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            true,
        ),
        (
            r#"{"oneOf":[{"not":{"type":"null"},"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            true,
        ),
    ] {
        let dec_42 = run_schema_value_from_json(schema, "42");
        assert!(dec_42.status.success(), "{schema} 42");
        assert_eq!(String::from_utf8_lossy(&dec_42.stdout).trim(), "42");
        let enc_42 = run_schema_value(schema, "42");
        assert!(enc_42.status.success(), "{schema} enc 42");
        assert_eq!(String::from_utf8_lossy(&enc_42.stdout).trim(), "42");

        let dec_list = run_schema_value_from_json(schema, "[42]");
        assert!(dec_list.status.success(), "{schema} [42]");
        let list_val =
            nuon::from_nuon(String::from_utf8_lossy(&dec_list.stdout).trim(), None).unwrap();
        assert_eq!(
            list_val.as_list().unwrap()[0].as_duration().unwrap(),
            42_000_000
        );
        let enc_list = run_schema_value(schema, "[42ms]");
        assert!(enc_list.status.success(), "{schema} enc [42ms]");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&enc_list.stdout).unwrap(),
            serde_json::json!([42])
        );

        let dec_null = run_schema_value_from_json(schema, "null");
        assert_eq!(dec_null.status.success(), accepts_null, "{schema} null");
        if accepts_null {
            assert_eq!(String::from_utf8_lossy(&dec_null.stdout).trim(), "null");
        }
        assert_eq!(
            run_schema_value_from_json(schema, "{}").status.code(),
            Some(1)
        );
    }

    // Re-review #15 blocker 3: numeric `x-nu` datetime encoding rejects leap seconds (`23:59:60`)
    // under standalone `const: 1483228800` and enclosing array `const: [1483228800]` instead of
    // aliasing them to `2017-01-01T00:00:00+00:00`, while `2017-01-01T00:00:00+00:00` succeeds.
    let leap_const =
        r#"{"type":"integer","x-nu":{"type":"datetime","unit":"sec"},"const":1483228800}"#;
    let leap_rej = run_schema_value(leap_const, "2016-12-31T23:59:60+00:00");
    assert_eq!(
        leap_rej.status.code(),
        Some(1),
        "leap second must reject: stdout={} stderr={}",
        String::from_utf8_lossy(&leap_rej.stdout),
        String::from_utf8_lossy(&leap_rej.stderr)
    );
    let midnight_ok = run_schema_value(leap_const, "2017-01-01T00:00:00+00:00");
    assert!(
        midnight_ok.status.success(),
        "midnight must succeed: {}",
        String::from_utf8_lossy(&midnight_ok.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&midnight_ok.stdout).trim(),
        "1483228800"
    );

    let leap_arr_const = r#"{"type":"array","items":{"type":"integer","x-nu":{"type":"datetime","unit":"sec"}},"const":[1483228800]}"#;
    assert_eq!(
        run_schema_value(leap_arr_const, "[2016-12-31T23:59:60+00:00]")
            .status
            .code(),
        Some(1)
    );
    let arr_midnight_ok = run_schema_value(leap_arr_const, "[2017-01-01T00:00:00+00:00]");
    assert!(
        arr_midnight_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&arr_midnight_ok.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&arr_midnight_ok.stdout).unwrap(),
        serde_json::json!([1_483_228_800_i64])
    );

    // Re-review #16 blocker 1: `unevaluatedItems` and `unevaluatedProperties` encode/decode with
    // bounds enforced, and unauthorized native Nu leaves fail closed instead of emitting raw
    // nanoseconds/bytes.
    let uneval_items = r#"{"type":"array","unevaluatedItems":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#;
    assert_eq!(
        run_schema_value(uneval_items, "[42ms]").status.code(),
        Some(1)
    );
    let ok_ui = run_schema_value(uneval_items, "[1000ms]");
    assert!(
        ok_ui.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_ui.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_ui.stdout).unwrap(),
        serde_json::json!([1000])
    );
    let dec_ui = run_schema_value_from_json(uneval_items, "[1000]");
    assert!(
        dec_ui.status.success(),
        "{}",
        String::from_utf8_lossy(&dec_ui.stderr)
    );
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&dec_ui.stdout).trim(), None)
            .unwrap()
            .as_list()
            .unwrap()[0]
            .as_duration()
            .unwrap(),
        1_000_000_000
    );
    assert_eq!(
        run_schema_value_from_json(uneval_items, "[42]")
            .status
            .code(),
        Some(1)
    );

    let uneval_props = r#"{"type":"object","unevaluatedProperties":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#;
    assert_eq!(
        run_schema_value(uneval_props, "{a: 42ms}").status.code(),
        Some(1)
    );
    let ok_up = run_schema_value(uneval_props, "{a: 1000ms}");
    assert!(
        ok_up.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_up.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_up.stdout).unwrap(),
        serde_json::json!({"a": 1000})
    );
    let dec_up = run_schema_value_from_json(uneval_props, r#"{"a": 1000}"#);
    assert!(
        dec_up.status.success(),
        "{}",
        String::from_utf8_lossy(&dec_up.stderr)
    );
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&dec_up.stdout).trim(), None)
            .unwrap()
            .as_record()
            .unwrap()["a"]
            .as_duration()
            .unwrap(),
        1_000_000_000
    );

    let uneval_allof_if = r#"{"type":"object","allOf":[{"properties":{"head":{"type":"string"}}}],"if":{"properties":{"head":{"const":"ok"}}},"then":{"required":["d"]},"unevaluatedProperties":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#;
    assert_eq!(
        run_schema_value(uneval_allof_if, r#"{head: "ok", d: 42ms}"#)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        run_schema_value(uneval_allof_if, r#"{head: 1000ms, d: 1000ms}"#)
            .status
            .code(),
        Some(1)
    );
    let ok_uai = run_schema_value(uneval_allof_if, r#"{head: "ok", d: 1000ms}"#);
    assert!(
        ok_uai.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_uai.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&ok_uai.stdout).unwrap(),
        serde_json::json!({"head": "ok", "d": 1000})
    );

    // Fail closed on unauthorized native leaves under unconstrained / open schemas.
    for (schema, nuon_in) in [
        ("{}", "42ms"),
        (r#"{"type":"array"}"#, "[42ms]"),
        (r#"{"type":"object"}"#, "{a: 42ms}"),
        (
            r#"{"type":"array","unevaluatedItems":{"type":"number","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
            "[42ms]",
        ),
    ] {
        assert_eq!(
            run_schema_value(schema, nuon_in).status.code(),
            Some(1),
            "{schema} {nuon_in} must fail closed"
        );
    }

    // Re-review #16 blocker 2: contradictory nullable object branches inside `oneOf` / `anyOf`
    // work in BOTH CLI decode and encode.
    for union_schema in [
        r#"{"oneOf":[{"type":["object","null"],"required":["a"],"additionalProperties":false},{"type":"array","items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}]}"#,
        r#"{"anyOf":[{"type":["object","null"],"required":["a"],"properties":{"a":false}},{"type":"array","items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}]}"#,
        r#"{"oneOf":[{"type":["object","null"],"required":["a"],"patternProperties":{"^a$":false}},{"type":"array","items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}]}"#,
    ] {
        let dec_null = run_schema_value_from_json(union_schema, "null");
        assert!(dec_null.status.success(), "{union_schema} null");
        assert_eq!(String::from_utf8_lossy(&dec_null.stdout).trim(), "null");
        let dec_arr = run_schema_value_from_json(union_schema, "[42]");
        assert!(dec_arr.status.success(), "{union_schema} [42]");
        assert_eq!(
            nuon::from_nuon(String::from_utf8_lossy(&dec_arr.stdout).trim(), None)
                .unwrap()
                .as_list()
                .unwrap()[0]
                .as_duration()
                .unwrap(),
            42_000_000
        );
        let enc_arr = run_schema_value(union_schema, "[42ms]");
        assert!(enc_arr.status.success(), "{union_schema} [42ms]");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&enc_arr.stdout).unwrap(),
            serde_json::json!([42])
        );
        let enc_null = run_schema_value(union_schema, "null");
        assert!(enc_null.status.success(), "{union_schema} enc null");
        assert_eq!(String::from_utf8_lossy(&enc_null.stdout).trim(), "null");
    }

    // Re-review #16 blocker 3: CLI `--from-json` rejects integers outside `i64` range instead of
    // silently rounding them to colliding `f64` values, while accepting `i64` controls and `1e20`.
    let unique_fs = r#"{"type":"array","uniqueItems":true,"items":{"type":"number","x-nu":{"type":"filesize","unit":"b"}}}"#;
    for bad_big in [
        "[9223372036854775808,9223372036854775809]",
        "[9223372036854775808]",
        "[-9223372036854775809]",
    ] {
        assert_eq!(
            run_schema_value_from_json(unique_fs, bad_big).status.code(),
            Some(1),
            "CLI must reject {bad_big}"
        );
    }
    let ok_big = run_schema_value_from_json(unique_fs, "[9223372036854775807,9223372036854775806]");
    assert!(
        ok_big.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_big.stderr)
    );
    let ok_sci = run_schema_value_from_json(r#"{"type":"number"}"#, "1e20");
    assert!(
        ok_sci.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_sci.stderr)
    );

    // Re-review #17 blocker 1: CLI `--from-json` and `nus validate` reject lossy decimal/exponent
    // JSON spellings while preserving exact `f64` integers and normal finite floats.
    let max_safe_fs =
        r#"{"type":"number","maximum":9007199254740992,"x-nu":{"type":"filesize","unit":"b"}}"#;
    for bad_num in [
        "9007199254740993",
        "9007199254740993.0",
        "9007199254740993e0",
        "9.007199254740993e15",
        "9007199254740992.5",
        "-9007199254740993.0",
        "1e-400",
        "1e23",
    ] {
        assert_eq!(
            run_schema_value_from_json(max_safe_fs, bad_num)
                .status
                .code(),
            Some(1),
            "CLI must reject {bad_num}"
        );
    }
    for ok_num in ["9007199254740992.0", "9007199254740992e0", "0.1", "1.5"] {
        assert!(
            run_schema_value_from_json(max_safe_fs, ok_num)
                .status
                .success(),
            "CLI must accept {ok_num}"
        );
    }
    for bad_arr in [
        "[9223372036854775808.0,9223372036854775809.0]",
        "[9223372036854775809e0]",
    ] {
        assert_eq!(
            run_schema_value_from_json(unique_fs, bad_arr).status.code(),
            Some(1),
            "CLI must reject {bad_arr}"
        );
    }
    for ok_num in [
        "1e20",
        "1.5e20",
        "-1e20",
        "9007199254740992.0",
        "9007199254740992e0",
        "9223372036854775808.0",
        "0.1",
        "3.14",
        "1e-5",
        "-0.25",
        "1.5",
    ] {
        assert!(
            run_schema_value_from_json(r#"{"type":"number"}"#, ok_num)
                .status
                .success(),
            "CLI must accept {ok_num}"
        );
    }

    // Re-review #17 blocker 2: contradictory `contains` nullable array branches in `oneOf`/`anyOf`
    // decode and encode cleanly via CLI, while `minContains: 0` and `minContains` without
    // `contains` remain unpruned (`ConvertedInUnion`, exit 2).
    for contra_contains in [
        r#"{"oneOf":[{"type":["array","null"],"contains":false},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"anyOf":[{"type":["array","null"],"contains":false},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"oneOf":[{"type":["array","null"],"contains":{"type":"string"},"minContains":3,"maxContains":2},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"oneOf":[{"type":["array","null"],"contains":{"type":"string"},"minContains":3,"maxItems":2},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"anyOf":[{"type":["array","null"],"contains":{"type":"object","required":["a"],"additionalProperties":false}},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"oneOf":[{"type":["array","null"],"contains":{"type":"array","contains":false}},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
    ] {
        let dec_null = run_schema_value_from_json(contra_contains, "null");
        assert!(dec_null.status.success(), "{contra_contains} null");
        assert_eq!(String::from_utf8_lossy(&dec_null.stdout).trim(), "null");
        let dec_dur = run_schema_value_from_json(contra_contains, "42");
        assert!(dec_dur.status.success(), "{contra_contains} 42");
        assert_eq!(
            nuon::from_nuon(String::from_utf8_lossy(&dec_dur.stdout).trim(), None)
                .unwrap()
                .as_duration()
                .unwrap(),
            42_000_000
        );
        let enc_dur = run_schema_value(contra_contains, "42ms");
        assert!(enc_dur.status.success(), "{contra_contains} enc 42ms");
        assert_eq!(String::from_utf8_lossy(&enc_dur.stdout).trim(), "42");
        let enc_null = run_schema_value(contra_contains, "null");
        assert!(enc_null.status.success(), "{contra_contains} enc null");
        assert_eq!(String::from_utf8_lossy(&enc_null.stdout).trim(), "null");
        // Integer-only `x-nu` bound enforcement still rejects non-exact multiples (`42500000ns`).
        assert_eq!(
            run_schema_value(contra_contains, "42500000ns")
                .status
                .code(),
            Some(1),
            "{contra_contains} must reject fractional ms"
        );
    }
    for unpruned_contains in [
        r#"{"oneOf":[{"type":["array","null"],"contains":false,"minContains":0},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        r#"{"oneOf":[{"type":["array","null"],"minContains":3,"maxContains":1,"maxItems":2},{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
    ] {
        assert_eq!(
            run_schema_value(unpruned_contains, "42ms").status.code(),
            Some(2),
            "satisfiable array branch must not be pruned: {unpruned_contains}"
        );
    }

    // Re-review #17 blocker 3: CLI `--from-json` normalizes exact integral floats to `int` for
    // `type: "integer"` schemas and rejects `9223372036854775808.0` as out of `i64` range.
    let int_dec = run_schema_value_from_json(r#"{"type":"integer"}"#, "1.0");
    assert!(int_dec.status.success());
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&int_dec.stdout).trim(), None)
            .unwrap()
            .as_int()
            .unwrap(),
        1
    );
    let int_min_dec = run_schema_value_from_json(r#"{"type":"integer"}"#, "-9223372036854775808.0");
    assert!(int_min_dec.status.success());
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&int_min_dec.stdout).trim(), None)
            .unwrap()
            .as_int()
            .unwrap(),
        i64::MIN
    );
    assert_eq!(
        run_schema_value_from_json(r#"{"type":"integer"}"#, "9223372036854775808.0")
            .status
            .code(),
        Some(1)
    );
    let arr_int_dec = run_schema_value_from_json(
        r#"{"type":"array","unevaluatedItems":{"type":"integer"}}"#,
        "[1.0, 2]",
    );
    assert!(arr_int_dec.status.success());
    let arr_int_vals = nuon::from_nuon(String::from_utf8_lossy(&arr_int_dec.stdout).trim(), None)
        .unwrap()
        .into_list()
        .unwrap();
    assert_eq!(arr_int_vals[0].as_int().unwrap(), 1);
    assert_eq!(arr_int_vals[1].as_int().unwrap(), 2);
    let obj_int_dec = run_schema_value_from_json(
        r#"{"type":"object","unevaluatedProperties":{"type":"integer"}}"#,
        r#"{"a": 1.0}"#,
    );
    assert!(obj_int_dec.status.success());
    assert_eq!(
        nuon::from_nuon(String::from_utf8_lossy(&obj_int_dec.stdout).trim(), None)
            .unwrap()
            .as_record()
            .unwrap()["a"]
            .as_int()
            .unwrap(),
        1
    );
    let union_int_dec =
        run_schema_value_from_json(r#"{"oneOf":[{"type":"integer"},{"type":"string"}]}"#, "1.0");
    assert!(union_int_dec.status.success());
}
