//! Values across the boundary: a JSON document as the value a command returns, and a value as the JSON document a schema is held to.
//! JSON is what the CLI reads and writes, so a plugin that answers as the CLI does meets it here.

use nu_protocol::{CompareTypes, FromValue, IntoValue, LabeledError, Span, Type, Unit, Value};
use nusage_model::Conversion;

/// A JSON document as a value: an object a record with the document's key order, an array a list, a number an int when it is one.
pub fn from_json(json: serde_json::Value, span: Span) -> Value {
    serde_json::from_value::<nu_json::Value>(json)
        .expect("every JSON value has a Nu JSON representation")
        .into_value(span)
}

/// Use Nu's `to json` representation for datetimes, durations, filesizes and binary values.
pub fn to_json(value: &Value) -> Result<serde_json::Value, LabeledError> {
    let json = nu_json::Value::from_value(value.clone())?;
    serde_json::to_value(json).map_err(|e| LabeledError::new(e.to_string()))
}

/// Restore a saved field using the handler's declared type, including repeated values.
pub fn decode_binding(json: serde_json::Value, ty: &Type) -> Result<Value, String> {
    let mut value = from_json(json, Span::unknown());
    restore(&mut value, ty)?;
    Ok(value)
}

fn restore(value: &mut Value, ty: &Type) -> Result<(), String> {
    if value.is_nothing() {
        return Ok(());
    }
    if let Some(into) = nusage_model::nu_conversion(ty) {
        return convert_leaf(value, into, None);
    }
    match (ty, value) {
        (Type::OneOf(members), value) => {
            let mut types = members.iter().filter(|ty| **ty != Type::Nothing);
            if let Some(inner) = types.next()
                && types.next().is_none()
            {
                return restore(value, inner);
            }
            // A timestamp can denote either a string or a datetime. JSON has
            // erased that distinction, so only accept a unique reconstruction.
            let mut decoded = None;
            for member in members.iter() {
                let mut candidate = value.clone();
                if restore(&mut candidate, member).is_ok() && candidate.is_assignable_to(member) {
                    if decoded.as_ref().is_some_and(|v| v != &candidate) {
                        return Err(format!("ambiguous JSON value for {ty}"));
                    }
                    decoded = Some(candidate);
                }
            }
            *value = decoded.ok_or_else(|| format!("expected {ty}, got {}", value.get_type()))?;
        }
        (Type::Record(columns), Value::Record { val, .. }) => {
            for (key, field) in columns.iter() {
                if let Some(v) = val.to_mut().get_mut(key) {
                    restore(v, field).map_err(|why| format!("{key}: {why}"))?;
                }
            }
        }
        (Type::Table(columns), Value::List { vals, .. }) => {
            restore_items(vals.to_mut(), &Type::Record(columns.clone()))?;
        }
        (Type::List(inner), Value::List { vals, .. }) => restore_items(vals.to_mut(), inner)?,
        _ => {}
    }
    Ok(())
}

fn restore_items(items: &mut [Value], ty: &Type) -> Result<(), String> {
    for (i, item) in items.iter_mut().enumerate() {
        restore(item, ty).map_err(|why| format!("[{i}]: {why}"))?;
    }
    Ok(())
}

/// Restore the values described by a schema.
/// The caller validates the wire document before conversion and the bound type afterwards.
pub fn decode(json: serde_json::Value, conversions: &[Conversion]) -> Result<Value, String> {
    let mut value = from_json(json, Span::unknown());
    for conversion in conversions {
        convert(&mut value, conversion, 0, &conversion.tables)?;
    }
    Ok(value)
}

/// Apply the same optional-field defaults as the generated Nu decoder.
pub fn decode_document(
    mut json: serde_json::Value,
    shape: &nusage_model::Shape,
) -> Result<Value, String> {
    use serde_json::Value as Json;
    fn fill(doc: &mut Json, path: &[String]) {
        match doc {
            Json::Array(rows) => rows.iter_mut().for_each(|row| fill(row, path)),
            Json::Object(fields) => {
                if let Some((key, rest)) = path.split_first() {
                    if rest.is_empty() {
                        fields.entry(key).or_insert(Json::Null);
                    } else if let Some(child) = fields.get_mut(key) {
                        fill(child, rest);
                    }
                }
            }
            _ => {}
        }
    }
    for default in &shape.fills {
        fill(&mut json, &default.path);
    }
    decode(json, &shape.conversions)
}

fn convert(value: &mut Value, c: &Conversion, depth: usize, rows: &[usize]) -> Result<(), String> {
    if value.is_nothing() {
        return Ok(());
    }
    // Top-level tables use ordinary Nu column paths. Nested tables consume a row step.
    if let Value::List { vals, .. } = value {
        let next = if rows.first() == Some(&depth) {
            &rows[1..]
        } else if depth == 0 && !c.path.is_empty() {
            rows
        } else {
            return convert_leaf(value, &c.ty, c.unit.as_deref());
        };
        for (i, row) in vals.to_mut().iter_mut().enumerate() {
            convert(row, c, depth, next).map_err(|e| format!("[{i}]: {e}"))?;
        }
    } else if let Some(key) = c.path.get(depth) {
        if let Value::Record { val, .. } = value
            && let Some(field) = val.to_mut().get_mut(key)
        {
            convert(field, c, depth + 1, rows).map_err(|e| format!("{key}: {e}"))?;
        }
    } else {
        convert_leaf(value, &c.ty, c.unit.as_deref())?;
    }
    Ok(())
}

fn convert_leaf(value: &mut Value, ty: &str, unit: Option<&str>) -> Result<(), String> {
    let span = value.span();
    let err = |e: nu_protocol::ShellError| e.to_string();
    *value = match (ty, unit) {
        ("datetime", None) => {
            let text = value.as_str().map_err(err)?;
            Value::date(
                text.parse()
                    .map_err(|_| format!("expected an RFC 3339 datetime, got {text:?}"))?,
                span,
            )
        }
        ("binary", None) if matches!(value, Value::List { .. }) => {
            Value::binary(Vec::<u8>::from_value(value.clone()).map_err(err)?, span)
        }
        ("base64", None) => {
            let bytes = data_encoding::BASE64
                .decode(value.as_str().map_err(err)?.as_bytes())
                .map_err(|e| e.to_string())?;
            Value::binary(bytes, span)
        }
        ("duration" | "filesize" | "datetime", unit) => {
            let name = match unit {
                None if ty == "filesize" => "B",
                Some("b") => "B",
                Some(unit) => unit,
                None => "ns",
            };
            let scaled = name
                .parse::<Unit>()
                .map_err(|_| format!("invalid unit {name:?}"))?;
            let count = match value {
                Value::Int { val, .. } => scaled.build_value(*val, span),
                Value::Float { .. } if unit.is_some() => scaled
                    .build_value(1, span)
                    .map_err(err)?
                    .mul(span, value, span),
                _ => return Err(format!("invalid {ty} count, got {}", value.get_type())),
            }
            .map_err(err)?;
            if ty == "datetime" {
                let epoch = Value::date("1970-01-01T00:00:00Z".parse().unwrap(), span);
                epoch.add(span, &count, span).map_err(err)?
            } else {
                count
            }
        }
        _ => return Err(format!("cannot decode {ty} from {}", value.get_type())),
    };
    Ok(())
}

/// A JSON document in one spelling for one value: object keys sorted, so that two documents that say the same thing are the same text, as a key or a hash wants.
pub fn canonical(json: &serde_json::Value) -> String {
    fn sorted(json: &serde_json::Value) -> serde_json::Value {
        match json {
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sorted).collect())
            }
            serde_json::Value::Object(fields) => {
                let mut keys: Vec<&String> = fields.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for key in keys {
                    out.insert(key.clone(), sorted(&fields[key]));
                }
                serde_json::Value::Object(out)
            }
            other => other.clone(),
        }
    }
    sorted(json).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_round_trip_through_json() {
        let json = json!({"ok": true, "n": 3, "x": 1.5, "s": "a", "l": [1, null], "r": {"b": "c"}});
        let value = from_json(json.clone(), Span::test_data());
        assert_eq!(to_json(&value).unwrap(), json);
        assert_eq!(to_json(&Value::test_filesize(2048)).unwrap(), json!(2048));
        assert!(
            to_json(&Value::test_closure(nu_protocol::engine::Closure {
                block_id: nu_protocol::BlockId::new(0),
                captures: Vec::new(),
            }))
            .is_err()
        );
    }

    #[test]
    fn typed_values_round_trip_without_guessing_from_strings() {
        let ty = nusage_model::nu_type(&nusage_model::NuType(
            "record<at: list<datetime>, size: filesize, took: duration, blob: binary, label: string>".into()
        )).unwrap();
        let at = "2026-03-22T01:02:03.123456789-03:30";
        let json = json!({"at": [at], "size": 2048, "took": 5, "blob": [0, 255], "label": at});
        let restored = decode_binding(json.clone(), &ty).unwrap();
        assert_eq!(to_json(&restored).unwrap(), json);
        let row = restored.as_record().unwrap();
        assert_eq!(
            row["at"].as_list().unwrap()[0]
                .as_date()
                .unwrap()
                .to_rfc3339(),
            at
        );
        assert_eq!(row["blob"].as_binary().unwrap(), &[0, 255]);
        assert_eq!(row["size"].as_filesize().unwrap().get(), 2048);
        assert_eq!(row["took"].as_duration().unwrap(), 5);
        assert_eq!(row["label"].as_str().unwrap(), at);
        assert!(decode_binding(json!({"blob": [256]}), &ty).is_err());
        assert!(decode_binding(json!({"took": "5ns"}), &ty).is_err());
    }

    #[test]
    fn union_bindings_require_a_unique_native_value() {
        let ty = |s: &str| nusage_model::nu_type(&nusage_model::NuType(s.into())).unwrap();
        let at = "2026-01-01T00:00:00Z";
        let list = ty("list<oneof<datetime, nothing>>");
        let dates = decode_binding(json!([null, at]), &list).unwrap();
        let items = dates.as_list().unwrap();
        assert!(items[0].is_nothing() && items[1].as_date().is_ok());
        let either = ty("oneof<datetime, int>");
        assert!(
            decode_binding(json!(at), &either)
                .unwrap()
                .as_date()
                .is_ok()
        );
        assert_eq!(
            decode_binding(json!(7), &either).unwrap().as_int().unwrap(),
            7
        );
        let either = ty("oneof<datetime, string>");
        assert!(
            decode_binding(json!(at), &either)
                .unwrap_err()
                .contains("ambiguous")
        );
        assert_eq!(
            decode_binding(json!("hello"), &either)
                .unwrap()
                .as_str()
                .unwrap(),
            "hello"
        );
        assert!(decode_binding(json!(5), &ty("oneof<duration, int>")).is_err());
    }

    #[test]
    fn canonical_sorts_keys_at_every_depth() {
        let a = json!({"b": {"y": 1, "x": [{"q": 1, "p": 2}]}, "a": 0});
        let b = json!({"a": 0, "b": {"x": [{"p": 2, "q": 1}], "y": 1}});
        assert_eq!(canonical(&a), canonical(&b));
        assert_eq!(canonical(&a), r#"{"a":0,"b":{"x":[{"p":2,"q":1}],"y":1}}"#);
    }
}
