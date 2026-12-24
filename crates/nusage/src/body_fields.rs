//! What a request body may hold, as the help of the command that sends it lists it: every field with its type, its allowed values and whether it is required.
//! The input type of the command names the required fields only, because a Nushell record type has no optional ones.

use serde_json::{Map, Value, json};

/// How long the list may be with the fields of nested records, which are left out level by level, from the innermost, until it is no longer than this.
/// The body's own fields are always there.
const LINES: usize = 60;

/// The lines about a body with this schema: its type, then its fields, those of a nested record indented below it.
pub fn body_fields(schema: &Value) -> Vec<String> {
    let mut bare = schema.clone();
    without_fields(&mut bare);
    let mut reader = Reader {
        root: schema,
        defs: bare.get_mut("$defs").map(Value::take),
    };
    let mut lines = |depth| {
        let mut lines = vec![format!("Body: {}", reader.kind(schema))];
        reader.list(schema, &[], 1, depth, &mut lines);
        lines
    };
    let mut listed = lines(1);
    for depth in 2.. {
        let deeper = lines(depth);
        if deeper.len() == listed.len() {
            break;
        }
        if deeper.len() > LINES {
            listed.push("The fields of deeper records are left out.".into());
            break;
        }
        listed = deeper;
    }
    listed
}

/// What a schema says about one field.
struct Field {
    schema: Value,
    required: bool,
}

/// The fields by their names, in the order of the schema.
type Fields = Vec<(String, Field)>;

struct Reader<'a> {
    root: &'a Value,
    /// The schema's `$defs` without the fields of any record, so that the type of a record is only `record`.
    defs: Option<Value>,
}

impl<'a> Reader<'a> {
    /// The fields of the records at one place, down to `depth`.
    /// `seen` has the references that led there, so a record in itself is listed once.
    fn list(
        &mut self,
        schema: &Value,
        seen: &[String],
        level: usize,
        depth: usize,
        lines: &mut Vec<String>,
    ) {
        if level > depth {
            return;
        }
        let mut seen = seen.to_vec();
        for (name, field) in self.fields(schema, &mut seen) {
            // A name of several lines would end the comment.
            let name = if name.contains(char::is_control) {
                Value::String(name).to_string()
            } else {
                name
            };
            let kind = self.kind(&field.schema);
            // OpenAPI asks for a `readOnly` field in answers only.
            let required = field.required && !self.read_only(&field.schema, &mut Vec::new());
            let required = if required { ", required" } else { "" };
            lines.push(format!("{}{name}: {kind}{required}", "  ".repeat(level)));
            self.list(&field.schema, &seen, level + 1, depth, lines);
        }
    }

    /// The type, spelled as in a signature, and the allowed values.
    fn kind(&mut self, schema: &Value) -> String {
        let mut bare = schema.clone();
        without_fields(&mut bare);
        let mut ty = "any".to_string();
        if let Value::Object(bare) = &mut bare {
            bare.extend(self.defs.take().map(|defs| ("$defs".to_string(), defs)));
        }
        if let Ok(shape) = nushell_schema::shape_of(&bare) {
            ty = shape.ty.0;
        }
        self.defs = bare.get_mut("$defs").map(Value::take);

        let mut each = "";
        let mut values = self.values(schema, &mut Vec::new());
        if values.is_none()
            && let Some(items) = self
                .parts(schema, &mut Vec::new())
                .iter()
                .find_map(|part| part.get("items"))
        {
            each = "each ";
            values = self.values(items, &mut Vec::new());
        }
        match values.as_deref() {
            None | Some([]) => ty,
            Some([only]) => format!("{ty}, {each}always {only}"),
            Some(several) => {
                let several: Vec<String> = several.iter().map(Value::to_string).collect();
                format!("{ty}, {each}one of {}", several.join(", "))
            }
        }
    }

    /// The schemas that hold where `schema` does: itself and what its `$ref` and `allOf` name in turn.
    fn parts<'s>(&self, schema: &'s Value, seen: &mut Vec<String>) -> Vec<&'s Map<String, Value>>
    where
        'a: 's,
    {
        let mut parts = Vec::new();
        let mut rest = vec![schema];
        while let Some(next) = rest.pop() {
            let Some(part) = next.as_object() else {
                continue;
            };
            rest.extend(members(part, "allOf").rev());
            if let Some(reference) = part.get("$ref").and_then(Value::as_str)
                && !seen.iter().any(|known| known == reference)
            {
                seen.push(reference.to_string());
                let target = reference.strip_prefix('#');
                rest.extend(target.and_then(|pointer| self.root.pointer(pointer)));
            }
            parts.push(part);
        }
        parts
    }

    /// The fields of a record, or of the records in a list.
    fn fields(&self, schema: &Value, seen: &mut Vec<String>) -> Fields {
        let mut fields = Fields::new();
        let parts = self.parts(schema, seen);
        let here = seen.clone();
        for part in &parts {
            for (name, schema) in part
                .get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                let schema = schema.clone();
                add(
                    &mut fields,
                    name,
                    Field {
                        schema,
                        required: false,
                    },
                    "allOf",
                );
            }
            for keyword in ["anyOf", "oneOf"] {
                let mut records: Vec<Fields> = Vec::new();
                for alternative in members(part, keyword) {
                    let mut followed = here.clone();
                    let fields = self.fields(alternative, &mut followed);
                    seen.extend(followed);
                    // One of another type, such as null, says nothing about the fields of a record.
                    let other = self
                        .parts(alternative, &mut Vec::new())
                        .iter()
                        .any(|part| !may_be_record(part));
                    if !(other && fields.is_empty()) {
                        records.push(fields);
                    }
                }
                let mut either = Fields::new();
                for (name, field) in records.iter().flatten() {
                    let required = records.iter().all(|fields| {
                        fields
                            .iter()
                            .any(|(known, field)| known == name && field.required)
                    });
                    let schema = field.schema.clone();
                    add(&mut either, name, Field { schema, required }, "anyOf");
                }
                for (name, field) in either {
                    add(&mut fields, &name, field, "allOf");
                }
            }
            if let Some(items) = part.get("items") {
                for (name, field) in self.fields(items, seen) {
                    add(&mut fields, &name, field, "allOf");
                }
            }
        }
        for name in parts.iter().flat_map(|part| members(part, "required")) {
            if let Some((_, field)) = fields.iter_mut().find(|(known, _)| name == known) {
                field.required = true;
            }
        }
        fields
    }

    /// Whether any of what holds here, also in an alternative, is `readOnly`.
    fn read_only(&self, schema: &Value, seen: &mut Vec<String>) -> bool {
        self.parts(schema, seen).into_iter().any(|part| {
            part.get("readOnly") == Some(&Value::Bool(true))
                || ["anyOf", "oneOf"]
                    .into_iter()
                    .flat_map(|keyword| members(part, keyword))
                    .any(|alternative| self.read_only(alternative, seen))
        })
    }

    /// The allowed values, when the schema has a list of them.
    fn values(&self, schema: &Value, seen: &mut Vec<String>) -> Option<Vec<Value>> {
        let parts = self.parts(schema, seen);
        let mut allowed: Option<Vec<Value>> = None;
        for part in parts {
            let own = match (part.get("const"), part.get("enum"), part.get("type")) {
                (Some(only), _, _) => Some(vec![only.clone()]),
                (_, Some(Value::Array(several)), _) => Some(several.clone()),
                (_, _, Some(ty)) if ty == "null" => Some(vec![Value::Null]),
                _ => None,
            };
            let either = ["anyOf", "oneOf"].into_iter().filter_map(|keyword| {
                let mut either = Vec::new();
                for alternative in members(part, keyword) {
                    for value in self.values(alternative, &mut seen.clone())? {
                        if !either.contains(&value) {
                            either.push(value);
                        }
                    }
                }
                (!either.is_empty()).then_some(either)
            });
            for values in own.into_iter().chain(either) {
                match &mut allowed {
                    Some(allowed) => allowed.retain(|value| values.contains(value)),
                    None => allowed = Some(values),
                }
            }
        }
        allowed
    }
}

/// Add what a schema says about a field to what others said: all of it with `allOf`, and either with `anyOf`.
fn add(fields: &mut Fields, name: &str, field: Field, keyword: &str) {
    match fields.iter_mut().find(|(known, _)| known == name) {
        None => fields.push((name.to_string(), field)),
        Some((_, known)) => {
            known.schema = json!({ keyword: [known.schema.take(), field.schema] });
            known.required |= field.required;
        }
    }
}

/// The members of a keyword that has a list.
fn members<'s>(schema: &'s Map<String, Value>, keyword: &str) -> std::slice::Iter<'s, Value> {
    match schema.get(keyword) {
        Some(Value::Array(members)) => members.iter(),
        _ => [].iter(),
    }
}

/// Whether the type that a schema names, if it does, has records.
fn may_be_record(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        None => true,
        Some(Value::Array(several)) => several.iter().any(|ty| ty == "object"),
        Some(only) => only == "object",
    }
}

/// Take out what a schema says about the fields of records.
fn without_fields(schema: &mut Value) {
    let Value::Object(object) = schema else {
        return;
    };
    let fields = [
        "properties",
        "patternProperties",
        "additionalProperties",
        "required",
    ]
    .map(|keyword| object.remove(keyword));
    if fields[0].is_some() && !object.contains_key("type") {
        object.insert("type".into(), "object".into());
    }
    for (keyword, member) in object {
        match (keyword.as_str(), member) {
            ("$defs", Value::Object(members)) => members.values_mut().for_each(without_fields),
            ("allOf" | "anyOf" | "oneOf" | "prefixItems", Value::Array(members)) => {
                members.iter_mut().for_each(without_fields);
            }
            ("items", items) => without_fields(items),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(schema: Value) -> String {
        body_fields(&schema).join("\n")
    }

    #[test]
    fn alternatives_and_inheritance_are_one_list() {
        let schema = json!({
            "$defs": {
                "Pet": {
                    "type": "object",
                    "required": ["kind"],
                    "properties": { "kind": { "type": "string" }, "friend": { "$ref": "#/$defs/Pet" } },
                    "oneOf": [{ "$ref": "#/$defs/Cat" }, { "$ref": "#/$defs/Dog" }]
                },
                "Cat": { "allOf": [{ "$ref": "#/$defs/Pet" }, {
                    "required": ["lives"],
                    "properties": { "kind": { "const": "cat" }, "lives": { "type": "integer" } }
                }] },
                "Dog": { "allOf": [{ "$ref": "#/$defs/Pet" }, {
                    "properties": { "kind": { "const": "dog" }, "tricks": { "type": "array", "items": { "enum": ["sit", "roll"] } } }
                }] }
            },
            "type": "array",
            "items": { "$ref": "#/$defs/Pet" }
        });
        assert_eq!(
            listed(schema),
            r#"Body: list<record>
  kind: string, one of "cat", "dog", required
  friend: record
  lives: int
  tricks: list<string>, each one of "sit", "roll""#
        );
    }

    #[test]
    fn a_free_alternative_allows_any_value() {
        let schema = json!({ "properties": {
            "model": { "anyOf": [{ "type": "string" }, { "type": "string", "enum": ["a"] }] },
            "size": { "anyOf": [{ "enum": ["s", "m"] }, { "type": "null" }] },
            "with\nbreak": {}
        } });
        assert_eq!(
            listed(schema),
            "Body: record\n  model: string\n  size: oneof<string, nothing>, one of \"s\", \"m\", null\n  \"with\\nbreak\": any"
        );
    }

    #[test]
    fn a_field_is_required_only_where_every_record_has_to_have_it() {
        let named = json!({ "type": "object", "required": ["a"], "properties": { "a": { "type": "integer" } } });
        let either = |other: Value| listed(json!({ "anyOf": [named, other] }));
        assert_eq!(
            either(json!({ "type": "null" })),
            "Body: oneof<record, nothing>\n  a: int, required"
        );
        for other in [json!({ "type": "object" }), json!({ "required": ["b"] })] {
            let listed = either(other);
            assert!(listed.ends_with("\n  a: int"), "{listed}");
        }
    }

    #[test]
    fn a_read_only_field_is_not_required() {
        let schema = json!({
            "$defs": {
                "Base": { "type": "object", "required": ["id", "at", "name"], "properties": {
                    "id": { "type": "integer" }, "at": { "$ref": "#/$defs/At" }, "name": { "type": "string" }
                } },
                "At": { "type": "string", "readOnly": true }
            },
            "allOf": [{ "$ref": "#/$defs/Base" }, { "properties": { "id": { "readOnly": true } } }]
        });
        assert_eq!(
            listed(schema),
            "Body: record\n  id: int\n  at: string\n  name: string, required"
        );
    }

    #[test]
    fn a_long_list_keeps_the_fields_of_the_body() {
        let wide = |field: Value| {
            let fields = (0..50).map(|i| (format!("f{i}"), field.clone())).collect();
            json!({ "type": "object", "properties": Value::Object(fields) })
        };
        let lines = body_fields(&wide(wide(json!({ "type": "integer" }))));
        assert_eq!(
            lines[50..],
            [
                "  f49: record",
                "The fields of deeper records are left out."
            ]
        );
    }
}
