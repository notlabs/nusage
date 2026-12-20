//! Documents held to a schema, and a schema to the dialect.
//!
//! A `format` is asserted, not only annotated as draft 2020-12 has it by default: a reader converts a `date-time` string to a datetime after decoding, so a string that is not one would fail the conversion, and a check that let it through would hold the document to less than the reader relies on.

use std::collections::HashMap;
use std::sync::LazyLock;

use jsonschema::{Registry, Resource, Validator};
use serde_json::Value;

use crate::dialect::{
    DIALECT_ID, DIALECT_SCHEMA, VOCABULARY_ID, VOCABULARY_META_ID, VOCABULARY_SCHEMA,
};

/// Why a schema cannot hold documents.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SchemaError {
    /// The schema is not written in the dialect: what its meta-schema found, at the path in the schema.
    #[error("not in the dialect: {path}: {what}")]
    Dialect {
        /// A JSON pointer into the schema.
        path: String,
        /// The meta-schema's finding.
        what: String,
    },
    /// The schema cannot be compiled into a validator.
    #[error("{0}")]
    Compile(String),
}

/// Something in a document the schema does not allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// A JSON pointer to the value in the document; empty for the whole document.
    pub path: String,
    /// What the schema found.
    pub what: String,
}

/// Registry carrying both the dialect meta-schema and its `x-nu` vocabulary meta-schema, so schemas declaring `"$schema": DIALECT_ID` compile without network fetches.
static REGISTRY: LazyLock<Registry<'static>> = LazyLock::new(|| {
    let vocabulary: Value =
        serde_json::from_str(VOCABULARY_SCHEMA).expect("the vocabulary is JSON");
    let dialect: Value = serde_json::from_str(DIALECT_SCHEMA).expect("the dialect is JSON");
    Registry::new()
        .add(VOCABULARY_META_ID, Resource::from_contents(vocabulary))
        .expect("the vocabulary names itself")
        .add(DIALECT_ID, Resource::from_contents(dialect))
        .expect("the dialect names itself")
        .prepare()
        .expect("the dialect and vocabulary are schemas")
});

/// The dialect's meta-schema as a validator: a schema is an instance of it.
static DIALECT: LazyLock<Validator> = LazyLock::new(|| {
    let dialect: Value = serde_json::from_str(DIALECT_SCHEMA).expect("the dialect is JSON");
    jsonschema::options()
        .with_registry(&REGISTRY)
        .build(&dialect)
        .expect("the dialect is a schema")
});

/// Whether the schema is written in the dialect: draft 2020-12, with `x-nu` where and as the vocabulary allows.
/// The first thing wrong with it when not.
pub fn conforms(schema: &Value) -> Result<(), SchemaError> {
    DIALECT
        .validate(schema)
        .map_err(|err| SchemaError::Dialect {
            path: err.instance_path().to_string(),
            what: err.to_string(),
        })
}

/// A schema that holds documents.
#[derive(Debug)]
pub struct Schema {
    validator: Validator,
}

impl Schema {
    /// The schema, held to the dialect first, since a faulty schema judges nothing.
    pub fn new(schema: &Value) -> Result<Self, SchemaError> {
        conforms(schema)?;
        let validator = jsonschema::options()
            .with_registry(&REGISTRY)
            .with_vocabulary(VOCABULARY_ID)
            .should_validate_formats(true)
            .build(schema)
            .map_err(|err| SchemaError::Compile(err.to_string()))?;
        Ok(Schema { validator })
    }

    /// Everything in the document the schema does not allow; empty when it conforms.
    pub fn findings(&self, document: &Value) -> Vec<Finding> {
        self.validator
            .iter_errors(document)
            .map(|err| Finding {
                path: err.instance_path().to_string(),
                what: err.to_string(),
            })
            .collect()
    }

    /// Whether the document conforms.
    pub fn is_valid(&self, document: &Value) -> bool {
        self.validator.is_valid(document)
    }
}

const FALLBACK_ROOT_URI: &str = "https://nusage.invalid/root.schema.json";

/// Percent-encode a raw JSON Pointer for use as a URI fragment per RFC 6901 section 6 and RFC 3986 section 3.5.
fn encode_uri_fragment(pointer: &str) -> String {
    let mut out = String::with_capacity(pointer.len());
    for byte in pointer.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(*byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Evaluates whether JSON instances satisfy individual subschemas inside a root schema document, addressed by JSON Pointer.
pub struct SubschemaValidator {
    base_uri: String,
    meta_schema: Option<Value>,
    root: Value,
    registry: Registry<'static>,
    cache: HashMap<String, Validator>,
}

impl SubschemaValidator {
    /// Prepare a validator registry anchored at `root` so any subschema pointer (including `$ref`s into `root`'s `$defs`) can be validated directly.
    pub fn new(root: &Value) -> Result<Self, SchemaError> {
        let base_uri = match root.get("$id").and_then(Value::as_str) {
            Some(id) => {
                let without_frag = id.split('#').next().unwrap_or("");
                if without_frag.contains("://") {
                    without_frag.to_string()
                } else if let Some(rest) = without_frag.strip_prefix('/') {
                    format!("https://nusage.invalid/{rest}")
                } else if !without_frag.is_empty() {
                    format!("https://nusage.invalid/{without_frag}")
                } else {
                    FALLBACK_ROOT_URI.to_string()
                }
            }
            None => FALLBACK_ROOT_URI.to_string(),
        };
        let vocabulary: Value =
            serde_json::from_str(VOCABULARY_SCHEMA).expect("the vocabulary is JSON");
        let dialect: Value = serde_json::from_str(DIALECT_SCHEMA).expect("the dialect is JSON");
        let registry = Registry::new()
            .add(VOCABULARY_META_ID, Resource::from_contents(vocabulary))
            .map_err(|err| SchemaError::Compile(err.to_string()))?
            .add(DIALECT_ID, Resource::from_contents(dialect))
            .map_err(|err| SchemaError::Compile(err.to_string()))?
            .add(base_uri.as_str(), Resource::from_contents(root.clone()))
            .map_err(|err| SchemaError::Compile(err.to_string()))?
            .prepare()
            .map_err(|err| SchemaError::Compile(err.to_string()))?;
        Ok(Self {
            base_uri,
            meta_schema: root.get("$schema").cloned(),
            root: root.clone(),
            registry,
            cache: HashMap::new(),
        })
    }

    /// Whether `instance` satisfies the subschema at JSON Pointer `pointer` inside the root schema.
    pub fn is_valid(&mut self, pointer: &str, instance: &Value) -> Result<bool, SchemaError> {
        let target = self.root.pointer(pointer).ok_or_else(|| {
            SchemaError::Compile(format!("JSON pointer `{pointer}` not found in root schema"))
        })?;
        if let Value::Bool(b) = target {
            return Ok(*b);
        }
        if !self.cache.contains_key(pointer) {
            let mut wrapper = serde_json::Map::new();
            if let Some(meta) = &self.meta_schema {
                wrapper.insert("$schema".into(), meta.clone());
            }
            let ref_uri = if pointer.is_empty() {
                self.base_uri.clone()
            } else {
                format!("{}#{}", self.base_uri, encode_uri_fragment(pointer))
            };
            wrapper.insert("$ref".into(), Value::String(ref_uri));
            let compiled = jsonschema::options()
                .with_registry(&self.registry)
                .with_vocabulary(VOCABULARY_ID)
                .should_validate_formats(true)
                .build(&Value::Object(wrapper))
                .map_err(|err| SchemaError::Compile(err.to_string()))?;
            self.cache.insert(pointer.to_string(), compiled);
        }
        Ok(self
            .cache
            .get(pointer)
            .expect("inserted above")
            .is_valid(instance))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn documents_are_held_to_the_schema() {
        let schema = Schema::new(&json!({
            "type": "object",
            "properties": {"ok": {"type": "boolean"}, "at": {"type": "string", "format": "date-time"}},
            "required": ["ok"],
            "additionalProperties": false
        }))
        .unwrap();
        assert!(schema.is_valid(&json!({"ok": true, "at": "2026-10-28T21:31:02+02:00"})));
        let findings = schema.findings(&json!({"ok": "yes", "at": "yesterday", "extra": 1}));
        let paths: Vec<&str> = findings.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["/ok", "/at", ""], "{findings:?}");
    }

    #[test]
    fn a_schema_is_held_to_the_dialect() {
        // Draft 2020-12 as it is.
        assert!(Schema::new(&json!({"type": "whatever"})).is_err());
        // The vocabulary: `x-nu` on a number, with a type and a unit of it, nested anywhere.
        let good = json!({"type": "object", "properties": {"took": {"type": "integer",
            "x-nu": {"type": "duration", "unit": "ms"}}}});
        assert_eq!(conforms(&good), Ok(()));
        for (bad, at) in [
            (
                json!({"type": "integer", "x-nu": {"type": "duration"}}),
                "/x-nu",
            ),
            (
                json!({"type": "integer", "x-nu": {"type": "duration", "unit": "parsecs"}}),
                "/x-nu/unit",
            ),
            (
                json!({"type": "string", "x-nu": {"type": "duration", "unit": "ms"}}),
                "/type",
            ),
            (
                json!({"type": "integer", "x-nu": {"type": "weight", "unit": "kg"}}),
                "/x-nu/type",
            ),
            (
                json!({"type": "object", "properties": {"size": {"type": "integer",
                "x-nu": {"type": "filesize", "unit": "lb"}}}}),
                "/properties/size/x-nu/unit",
            ),
            (
                json!({"type": "array", "items": {"anyOf": [{"type": "number",
                "x-nu": {"unit": "sec"}}]}}),
                "/items/anyOf/0/x-nu",
            ),
        ] {
            match conforms(&bad) {
                Err(SchemaError::Dialect { path, .. }) => assert_eq!(path, at, "{bad}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
    }

    #[test]
    fn the_units_are_the_vocabularys() {
        // The meta-schema spells the units the reader accepts, and no others.
        let vocabulary: Value = serde_json::from_str(VOCABULARY_SCHEMA).unwrap();
        let listed = |kind: &str| -> Vec<String> {
            vocabulary["properties"]["x-nu"]["allOf"]
                .as_array()
                .unwrap()
                .iter()
                .find(|rule| rule["if"]["properties"]["type"]["const"] == kind)
                .unwrap()["then"]["properties"]["unit"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .map(|unit| unit.as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(listed("duration"), crate::UNITS_OF_DURATION);
        assert_eq!(listed("datetime"), crate::UNITS_OF_DATETIME);
        assert_eq!(listed("filesize"), crate::UNITS_OF_FILESIZE);
    }

    #[test]
    fn schemas_declaring_dialect_id_compile_and_validate() {
        let schema = Schema::new(&json!({
            "$schema": DIALECT_ID,
            "type": "object",
            "required": ["took"],
            "properties": {
                "took": {
                    "type": ["integer", "null"],
                    "x-nu": {"type": "duration", "unit": "ms"}
                },
                "ttl": {
                    "type": "string",
                    "format": "duration"
                }
            }
        }))
        .unwrap();
        assert!(schema.is_valid(&json!({"took": 150, "ttl": "PT30S"})));
        assert!(schema.is_valid(&json!({"took": null, "ttl": "P1DT2H3M4S"})));
        assert!(schema.is_valid(&json!({"took": 0, "ttl": "P2W"})));
        assert!(!schema.is_valid(&json!({"took": "150ms"})));
        assert!(!schema.is_valid(&json!({"took": 10, "ttl": "not-a-duration"})));
    }

    #[test]
    fn nullable_x_nu_conforms_and_invalid_type_arrays_are_rejected() {
        for good in [
            json!({"type": ["integer", "null"], "x-nu": {"type": "duration", "unit": "ms"}}),
            json!({"type": ["null", "number"], "x-nu": {"type": "filesize", "unit": "kB"}}),
            json!({"type": ["integer", "number", "null"], "x-nu": {"type": "datetime", "unit": "sec"}}),
        ] {
            assert_eq!(conforms(&good), Ok(()), "{good}");
            assert!(Schema::new(&good).is_ok(), "{good}");
        }
        for bad in [
            json!({"type": ["null"], "x-nu": {"type": "duration", "unit": "ms"}}),
            json!({"type": ["string", "null"], "x-nu": {"type": "duration", "unit": "ms"}}),
            json!({"type": ["integer", "string"], "x-nu": {"type": "duration", "unit": "ms"}}),
            json!({"type": [], "x-nu": {"type": "duration", "unit": "ms"}}),
        ] {
            match conforms(&bad) {
                Err(SchemaError::Dialect { path, .. }) => assert_eq!(path, "/type", "{bad}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
    }

    #[test]
    fn subschema_validator_evaluates_union_branches_with_refs_and_dialect_id() {
        let root = json!({
            "$schema": DIALECT_ID,
            "$id": "https://example.com/schemas/union.json",
            "$defs": {
                "HasN": {
                    "type": "object",
                    "required": ["n"],
                    "properties": {"n": {"type": "integer"}}
                },
                "Empty": {
                    "type": "object",
                    "additionalProperties": false
                }
            },
            "oneOf": [
                {"$ref": "#/$defs/HasN"},
                {"$ref": "#/$defs/Empty"},
                false
            ]
        });
        let mut eval = SubschemaValidator::new(&root).unwrap();
        assert_eq!(eval.is_valid("/oneOf/0", &json!({"n": 1})), Ok(true));
        assert_eq!(eval.is_valid("/oneOf/1", &json!({"n": 1})), Ok(false));
        assert_eq!(eval.is_valid("/oneOf/1", &json!({})), Ok(true));
        assert_eq!(eval.is_valid("/oneOf/2", &json!({})), Ok(false));
        assert_eq!(eval.is_valid("", &json!({"n": 1})), Ok(true));
        assert_eq!(eval.is_valid("", &json!({"n": "bad"})), Ok(false));
        assert!(matches!(
            eval.is_valid("/does/not/exist", &json!({})),
            Err(SchemaError::Compile(_))
        ));
    }

    #[test]
    fn subschema_validator_percent_encodes_uri_unsafe_json_pointers() {
        let union = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["n"],
                    "properties": {"n": {"type": "integer"}}
                },
                {
                    "type": "object",
                    "additionalProperties": false
                }
            ]
        });
        let root = json!({
            "type": "object",
            "properties": {
                "a b": union,
                "a#b": union,
                "a%b": union,
                "a%20b": union,
                "a/b~c": union,
                "café": union
            }
        });
        let mut eval = SubschemaValidator::new(&root).unwrap();
        for ptr in [
            "/properties/a b/oneOf",
            "/properties/a#b/oneOf",
            "/properties/a%b/oneOf",
            "/properties/a%20b/oneOf",
            "/properties/a~1b~0c/oneOf",
            "/properties/café/oneOf",
        ] {
            assert_eq!(
                eval.is_valid(&format!("{ptr}/0"), &json!({"n": 1})),
                Ok(true),
                "{ptr}"
            );
            assert_eq!(
                eval.is_valid(&format!("{ptr}/1"), &json!({"n": 1})),
                Ok(false),
                "{ptr}"
            );
            assert_eq!(
                eval.is_valid(&format!("{ptr}/1"), &json!({})),
                Ok(true),
                "{ptr}"
            );
        }
    }

    #[test]
    fn ref_sibling_x_nu_dialect_matches_shape_of_on_both_boundaries() {
        let valid = json!({
            "$defs": {"Num": {"type": "integer", "minimum": 0}},
            "type": "object",
            "required": ["took"],
            "properties": {
                "took": {
                    "$ref": "#/$defs/Num",
                    "type": "integer",
                    "x-nu": {"type": "duration", "unit": "ms"}
                }
            }
        });
        assert!(Schema::new(&valid).is_ok());
        assert!(crate::shape_of(&valid).is_ok());

        let missing_local_type = json!({
            "$defs": {"Num": {"type": "integer", "minimum": 0}},
            "type": "object",
            "required": ["took"],
            "properties": {
                "took": {
                    "$ref": "#/$defs/Num",
                    "x-nu": {"type": "duration", "unit": "ms"}
                }
            }
        });
        assert!(matches!(
            Schema::new(&missing_local_type),
            Err(SchemaError::Dialect { .. })
        ));
        assert!(matches!(
            crate::shape_of(&missing_local_type),
            Err(crate::Error::Counted {
                why: crate::CountedError::NotANumber(_),
                ..
            })
        ));
    }

    #[test]
    fn subschema_validator_resolves_nested_id_resources_locally() {
        let root = json!({
            "$id": "https://example.test/outer",
            "$defs": {"N": true},
            "type": "object",
            "properties": {
                "sub": {
                    "$id": "https://example.test/inner",
                    "$defs": {"N": {"type": "integer"}},
                    "$ref": "#/$defs/N",
                    "oneOf": [
                        {"$ref": "#/$defs/N"},
                        {"type": "null"}
                    ]
                },
                "rel": {
                    "$id": "rel-inner.json",
                    "$defs": {"N": {"type": "string"}},
                    "$ref": "#/$defs/N"
                }
            }
        });
        let mut eval = SubschemaValidator::new(&root).unwrap();
        assert_eq!(eval.is_valid("/properties/sub", &json!(42)), Ok(true));
        assert_eq!(eval.is_valid("/properties/sub", &json!("bad")), Ok(false));
        assert_eq!(
            eval.is_valid("/properties/sub/oneOf/0", &json!(42)),
            Ok(true)
        );
        assert_eq!(
            eval.is_valid("/properties/sub/oneOf/0", &json!("bad")),
            Ok(false)
        );
        assert_eq!(eval.is_valid("/properties/rel", &json!("ok")), Ok(true));
        assert_eq!(eval.is_valid("/properties/rel", &json!(42)), Ok(false));
    }
}
