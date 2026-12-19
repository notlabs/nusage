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

/// Encode a native Nushell value back into the JSON wire document a schema validates.
///
/// Reverses [`decode_document`]: converts `datetime`, `duration`, `filesize`, and `binary` leaves according to `shape.conversions` (rejecting mismatched Nu value types), rejects non-JSON Nu leaf types where the schema specifies a plain JSON type without `x-nu`, and omits `null` entries for optional non-nullable properties in `shape.fills` so decoded Nu records round-trip back to valid JSON while required or undeclared `null`s stay intact.
pub fn encode_document(
    value: &Value,
    shape: &nusage_model::Shape,
    schema: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut doc = to_json(value).map_err(|e| e.to_string())?;
    for conversion in &shape.conversions {
        encode_conversion(value, &mut doc, conversion, 0, &conversion.tables)?;
    }
    let converted_paths: Vec<&[String]> = shape
        .conversions
        .iter()
        .map(|c| c.path.as_slice())
        .collect();
    let mut cur_path = Vec::new();
    check_unconverted_leaves(value, schema, schema, &converted_paths, &mut cur_path)?;
    for fill in shape.fills.iter().rev() {
        if !subschema_allows_null(schema, schema, &fill.path) {
            strip_null(&mut doc, &fill.path);
        }
    }
    Ok(doc)
}

fn encode_conversion(
    nu_val: &Value,
    json_val: &mut serde_json::Value,
    c: &Conversion,
    depth: usize,
    rows: &[usize],
) -> Result<(), String> {
    if nu_val.is_nothing() {
        *json_val = serde_json::Value::Null;
        return Ok(());
    }
    if let Value::List { vals, .. } = nu_val {
        let next = if rows.first() == Some(&depth) {
            &rows[1..]
        } else if depth == 0 && !c.path.is_empty() {
            rows
        } else {
            *json_val = encode_leaf(nu_val, &c.ty, c.unit.as_deref())?;
            return Ok(());
        };
        if let serde_json::Value::Array(items) = json_val {
            for (i, (row, item)) in vals.iter().zip(items.iter_mut()).enumerate() {
                encode_conversion(row, item, c, depth, next).map_err(|e| format!("[{i}]: {e}"))?;
            }
        }
    } else if let Some(key) = c.path.get(depth) {
        if let Value::Record { val, .. } = nu_val
            && let Some(field) = val.get(key)
            && let serde_json::Value::Object(fields) = json_val
            && let Some(json_field) = fields.get_mut(key)
        {
            encode_conversion(field, json_field, c, depth + 1, rows)
                .map_err(|e| format!("{key}: {e}"))?;
        }
    } else {
        *json_val = encode_leaf(nu_val, &c.ty, c.unit.as_deref())?;
    }
    Ok(())
}

fn encode_leaf(value: &Value, ty: &str, unit: Option<&str>) -> Result<serde_json::Value, String> {
    use serde_json::{Number, Value as Json};
    if value.is_nothing() {
        return Ok(Json::Null);
    }
    let number_from_scaled = |raw: i128, scale: i128| -> Result<Json, String> {
        if raw % scale == 0 {
            let quotient = raw / scale;
            if let Ok(n) = i64::try_from(quotient) {
                return Ok(Json::Number(n.into()));
            }
        }
        let f = (raw as f64) / (scale as f64);
        Number::from_f64(f)
            .map(Json::Number)
            .ok_or_else(|| format!("non-finite numeric value for {ty}"))
    };
    match (ty, unit) {
        ("datetime", None) => match value {
            Value::Date { val, .. } => Ok(Json::String(val.to_rfc3339())),
            other => Err(format!("expected datetime, got {}", other.get_type())),
        },
        ("datetime", Some(unit)) => match value {
            Value::Date { val, .. } => {
                let scale = datetime_unit_nanos(unit)?;
                let nanos = (val.timestamp() as i128) * 1_000_000_000
                    + (val.timestamp_subsec_nanos() as i128);
                number_from_scaled(nanos, scale)
            }
            other => Err(format!("expected datetime, got {}", other.get_type())),
        },
        ("duration", unit) => match value {
            Value::Duration { val, .. } => {
                let scale = duration_unit_nanos(unit.unwrap_or("ns"))?;
                number_from_scaled(*val as i128, scale)
            }
            other => Err(format!("expected duration, got {}", other.get_type())),
        },
        ("filesize", unit) => match value {
            Value::Filesize { val, .. } => {
                let scale = filesize_unit_bytes(unit.unwrap_or("b"))?;
                number_from_scaled(val.get() as i128, scale)
            }
            other => Err(format!("expected filesize, got {}", other.get_type())),
        },
        ("base64", None) => match value {
            Value::Binary { val, .. } => Ok(Json::String(data_encoding::BASE64.encode(val))),
            other => Err(format!("expected binary, got {}", other.get_type())),
        },
        ("binary", None) => match value {
            Value::Binary { val, .. } => {
                Ok(Json::Array(val.iter().map(|b| Json::from(*b)).collect()))
            }
            other => Err(format!("expected binary, got {}", other.get_type())),
        },
        _ => Err(format!("cannot encode {ty} from {}", value.get_type())),
    }
}

fn datetime_unit_nanos(unit: &str) -> Result<i128, String> {
    match unit {
        "ns" => Ok(1),
        "us" => Ok(1_000),
        "ms" => Ok(1_000_000),
        "sec" => Ok(1_000_000_000),
        other => Err(format!("invalid datetime unit {other:?}")),
    }
}

fn duration_unit_nanos(unit: &str) -> Result<i128, String> {
    match unit {
        "ns" => Ok(1),
        "us" => Ok(1_000),
        "ms" => Ok(1_000_000),
        "sec" => Ok(1_000_000_000),
        "min" => Ok(60 * 1_000_000_000),
        "hr" => Ok(3_600 * 1_000_000_000),
        "day" => Ok(86_400 * 1_000_000_000),
        "wk" => Ok(7 * 86_400 * 1_000_000_000),
        other => Err(format!("invalid duration unit {other:?}")),
    }
}

fn filesize_unit_bytes(unit: &str) -> Result<i128, String> {
    match unit {
        "b" | "B" => Ok(1),
        "kB" => Ok(1_000),
        "MB" => Ok(1_000_000),
        "GB" => Ok(1_000_000_000),
        "TB" => Ok(1_000_000_000_000),
        "PB" => Ok(1_000_000_000_000_000),
        "EB" => Ok(1_000_000_000_000_000_000),
        "KiB" => Ok(1_024),
        "MiB" => Ok(1_024_i128.pow(2)),
        "GiB" => Ok(1_024_i128.pow(3)),
        "TiB" => Ok(1_024_i128.pow(4)),
        "PiB" => Ok(1_024_i128.pow(5)),
        "EiB" => Ok(1_024_i128.pow(6)),
        other => Err(format!("invalid filesize unit {other:?}")),
    }
}

fn check_unconverted_leaves(
    value: &Value,
    root: &serde_json::Value,
    node: &serde_json::Value,
    converted_paths: &[&[String]],
    path: &mut Vec<String>,
) -> Result<(), String> {
    let resolved = resolve_local_ref(root, node);
    match value {
        Value::Record { val, .. } => {
            for (k, v) in val.iter() {
                path.push(k.clone());
                let child_schema = property_subschema(root, resolved, k);
                check_unconverted_leaves(v, root, child_schema, converted_paths, path)?;
                path.pop();
            }
        }
        Value::List { vals, .. } => {
            let item_schema = item_subschema(root, resolved);
            for v in vals.iter() {
                check_unconverted_leaves(v, root, item_schema, converted_paths, path)?;
            }
        }
        Value::Date { .. }
        | Value::Duration { .. }
        | Value::Filesize { .. }
        | Value::Binary { .. } => {
            let is_converted = converted_paths.contains(&path.as_slice());
            if !is_converted && schema_constrains_json_type(root, resolved) {
                let place = if path.is_empty() {
                    "value".to_string()
                } else {
                    path.join(".")
                };
                return Err(format!(
                    "{place}: expected plain JSON value, got {}",
                    value.get_type()
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

fn resolve_local_ref<'a>(
    root: &'a serde_json::Value,
    node: &'a serde_json::Value,
) -> &'a serde_json::Value {
    let mut cur = node;
    for _ in 0..16 {
        let Some(reference) = cur
            .as_object()
            .and_then(|o| o.get("$ref"))
            .and_then(|v| v.as_str())
        else {
            break;
        };
        let Some(pointer) = reference.strip_prefix('#') else {
            break;
        };
        let Some(target) = root.pointer(pointer) else {
            break;
        };
        cur = target;
    }
    cur
}

/// If `node` is a nullable `oneOf`/`anyOf` wrapper (one or more `null` arms plus one non-null arm), unwrap to that single non-null arm.
fn unwrap_nullable_arm<'a>(
    root: &'a serde_json::Value,
    node: &'a serde_json::Value,
) -> &'a serde_json::Value {
    let mut cur = resolve_local_ref(root, node);
    for _ in 0..8 {
        let Some(obj) = cur.as_object() else {
            break;
        };
        let branches = obj
            .get("oneOf")
            .or_else(|| obj.get("anyOf"))
            .and_then(|v| v.as_array());
        let Some(branches) = branches else {
            break;
        };
        let is_pure_null = |branch: &serde_json::Value| -> bool {
            let resolved = resolve_local_ref(root, branch);
            let Some(bobj) = resolved.as_object() else {
                return false;
            };
            bobj.get("type").and_then(|v| v.as_str()) == Some("null")
                || bobj.get("const").is_some_and(serde_json::Value::is_null)
                || bobj
                    .get("enum")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        !arr.is_empty() && arr.iter().all(serde_json::Value::is_null)
                    })
        };
        let mut saw_null = false;
        let mut non_null: Option<&serde_json::Value> = None;
        let mut multiple = false;
        for branch in branches {
            if is_pure_null(branch) {
                saw_null = true;
            } else if non_null.is_none() {
                non_null = Some(branch);
            } else {
                multiple = true;
                break;
            }
        }
        if saw_null
            && !multiple
            && let Some(inner) = non_null
        {
            cur = resolve_local_ref(root, inner);
        } else {
            break;
        }
    }
    cur
}

fn property_subschema<'a>(
    root: &'a serde_json::Value,
    node: &'a serde_json::Value,
    key: &str,
) -> &'a serde_json::Value {
    static ANY: serde_json::Value = serde_json::Value::Bool(true);
    let node = unwrap_nullable_arm(root, node);
    let Some(obj) = node.as_object() else {
        return &ANY;
    };
    if let Some(prop) = obj
        .get("properties")
        .and_then(|p| p.as_object())
        .and_then(|p| p.get(key))
    {
        return resolve_local_ref(root, prop);
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for branch in branches {
            let found = property_subschema(root, branch, key);
            if !matches!(found, serde_json::Value::Bool(true)) {
                return found;
            }
        }
    }
    if let Some(addl) = obj.get("additionalProperties")
        && addl.is_object()
    {
        return resolve_local_ref(root, addl);
    }
    &ANY
}

fn item_subschema<'a>(
    root: &'a serde_json::Value,
    node: &'a serde_json::Value,
) -> &'a serde_json::Value {
    static ANY: serde_json::Value = serde_json::Value::Bool(true);
    let node = unwrap_nullable_arm(root, node);
    let Some(obj) = node.as_object() else {
        return &ANY;
    };
    if let Some(items) = obj.get("items") {
        return resolve_local_ref(root, items);
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for branch in branches {
            let found = item_subschema(root, branch);
            if !matches!(found, serde_json::Value::Bool(true)) {
                return found;
            }
        }
    }
    &ANY
}

fn schema_constrains_json_type(root: &serde_json::Value, node: &serde_json::Value) -> bool {
    let node = resolve_local_ref(root, node);
    let Some(obj) = node.as_object() else {
        return false;
    };
    if obj.contains_key("type") || obj.contains_key("enum") || obj.contains_key("const") {
        return true;
    }
    for kw in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
            && branches
                .iter()
                .any(|b| schema_constrains_json_type(root, b))
        {
            return true;
        }
    }
    false
}

fn subschema_allows_null(
    root: &serde_json::Value,
    node: &serde_json::Value,
    path: &[String],
) -> bool {
    let node = resolve_local_ref(root, node);
    let Some((key, rest)) = path.split_first() else {
        return node_allows_null(root, node);
    };
    let unwrapped = unwrap_nullable_arm(root, node);
    if let Some(obj) = unwrapped.as_object() {
        let is_array = obj.get("type").and_then(|v| v.as_str()) == Some("array")
            || obj
                .get("type")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some("array")));
        if is_array && let Some(items) = obj.get("items") {
            return subschema_allows_null(root, items, path);
        }
        let next = property_subschema(root, unwrapped, key);
        return subschema_allows_null(root, next, rest);
    }
    false
}

fn node_allows_null(root: &serde_json::Value, node: &serde_json::Value) -> bool {
    let node = resolve_local_ref(root, node);
    match node {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Object(obj) => {
            if let Some(ty) = obj.get("type") {
                return match ty {
                    serde_json::Value::String(s) => s == "null",
                    serde_json::Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some("null")),
                    _ => false,
                };
            }
            if let Some(c) = obj.get("const") {
                return c.is_null();
            }
            if let Some(en) = obj.get("enum").and_then(|v| v.as_array()) {
                return en.iter().any(|v| v.is_null());
            }
            for kw in ["anyOf", "oneOf"] {
                if let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) {
                    return branches.iter().any(|b| node_allows_null(root, b));
                }
            }
            if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
                return branches.iter().all(|b| node_allows_null(root, b));
            }
            true
        }
        _ => false,
    }
}

fn strip_null(doc: &mut serde_json::Value, path: &[String]) {
    match doc {
        serde_json::Value::Array(rows) => rows.iter_mut().for_each(|row| strip_null(row, path)),
        serde_json::Value::Object(fields) => {
            if let Some((key, rest)) = path.split_first() {
                if rest.is_empty() {
                    if fields.get(key).is_some_and(serde_json::Value::is_null) {
                        fields.remove(key);
                    }
                } else if let Some(child) = fields.get_mut(key) {
                    strip_null(child, rest);
                }
            }
        }
        _ => {}
    }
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

    #[test]
    fn encode_document_reverses_x_nu_units_and_optional_fills() {
        let schema_text = r#"{
            "type": "object",
            "required": ["size", "took", "at", "epoch", "blob"],
            "additionalProperties": false,
            "properties": {
                "size": {"type": "integer", "minimum": 2, "x-nu": {"type": "filesize", "unit": "kB"}},
                "took": {"type": "number", "x-nu": {"type": "duration", "unit": "ms"}},
                "at": {"type": "string", "format": "date-time"},
                "epoch": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}},
                "blob": {"type": "string", "contentEncoding": "base64"},
                "extra": {"type": "string"},
                "nullable_opt": {"type": ["string", "null"]}
            }
        }"#;
        let schema_json: serde_json::Value = serde_json::from_str(schema_text).unwrap();
        let conv = |path: &str, ty: &str, unit: Option<&str>| Conversion {
            path: vec![path.into()],
            ty: ty.into(),
            unit: unit.map(str::to_string),
            nullable: Vec::new(),
            tables: Vec::new(),
        };
        let fill = |path: &str| nusage_model::Fill {
            path: vec![path.into()],
            nullable: Vec::new(),
        };
        let shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<size: filesize, took: duration, at: datetime, epoch: datetime, blob: binary, extra: oneof<string, nothing>, nullable_opt: oneof<string, nothing>>".into()),
            fills: vec![fill("extra"), fill("nullable_opt")],
            conversions: vec![
                conv("size", "filesize", Some("kB")),
                conv("took", "duration", Some("ms")),
                conv("at", "datetime", None),
                conv("epoch", "datetime", Some("sec")),
                conv("blob", "base64", None),
            ],
        };

        let decoded = decode_document(
            json!({
                "size": 8,
                "took": 1.5,
                "at": "2026-03-22T01:02:03Z",
                "epoch": 1700000000,
                "blob": "AQID"
            }),
            &shape,
        )
        .unwrap();
        let encoded = encode_document(&decoded, &shape, &schema_json).unwrap();
        assert_eq!(
            encoded,
            json!({
                "size": 8,
                "took": 1.5,
                "at": "2026-03-22T01:02:03+00:00",
                "epoch": 1700000000,
                "blob": "AQID",
                "nullable_opt": null
            })
        );

        // 1 kB encodes as integer 1 (not 1000 bytes), so minimum: 2 rejects it.
        let small = Value::test_record(nu_protocol::record! {
            "size" => Value::test_filesize(1000),
            "took" => Value::test_duration(2_000_000),
            "at" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
            "epoch" => Value::date("1970-01-01T00:00:05Z".parse().unwrap(), Span::test_data()),
            "blob" => Value::test_binary(vec![1, 2, 3]),
            "extra" => Value::test_nothing(),
        });
        let small_encoded = encode_document(&small, &shape, &schema_json).unwrap();
        assert_eq!(small_encoded["size"], json!(1));
        assert_eq!(small_encoded["took"], json!(2));
        assert_eq!(small_encoded["epoch"], json!(5));
        assert!(small_encoded.get("extra").is_none());

        // Fractional kB encodes as 1.5, failing JSON Schema integer check.
        let frac = Value::test_record(nu_protocol::record! {
            "size" => Value::test_filesize(1500),
            "took" => Value::test_duration(2_000_000),
            "at" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
            "epoch" => Value::date("1970-01-01T00:00:05Z".parse().unwrap(), Span::test_data()),
            "blob" => Value::test_binary(vec![1, 2, 3]),
        });
        assert_eq!(
            encode_document(&frac, &shape, &schema_json).unwrap()["size"],
            json!(1.5)
        );

        // Plain int passed where filesize is declared is rejected.
        let wrong_leaf = Value::test_record(nu_protocol::record! {
            "size" => Value::test_int(8),
            "took" => Value::test_duration(2_000_000),
            "at" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
            "epoch" => Value::date("1970-01-01T00:00:05Z".parse().unwrap(), Span::test_data()),
            "blob" => Value::test_binary(vec![1, 2, 3]),
        });
        assert!(encode_document(&wrong_leaf, &shape, &schema_json).is_err());

        // Filesize passed to plain integer field without x-nu is rejected.
        let plain_schema =
            r#"{"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}}"#;
        let plain_json: serde_json::Value = serde_json::from_str(plain_schema).unwrap();
        let plain_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<n: int>".into()),
            fills: Vec::new(),
            conversions: Vec::new(),
        };
        let sneaky = Value::test_record(nu_protocol::record! {
            "n" => Value::test_filesize(8000),
        });
        assert!(encode_document(&sneaky, &plain_shape, &plain_json).is_err());

        // Nullable oneOf/anyOf object wrappers still strip optional non-nullable filled nulls.
        let nullable_schema = r#"{
            "oneOf": [
                {"type": "null"},
                {
                    "type": "object",
                    "required": ["id"],
                    "additionalProperties": false,
                    "properties": {
                        "id": {"type": "integer"},
                        "note": {"type": "string"}
                    }
                }
            ]
        }"#;
        let nullable_json: serde_json::Value = serde_json::from_str(nullable_schema).unwrap();
        let nullable_shape = nusage_model::Shape {
            ty: nusage_model::NuType(
                "oneof<nothing, record<id: int, note: oneof<string, nothing>>>".into(),
            ),
            fills: vec![nusage_model::Fill {
                path: vec!["note".into()],
                nullable: vec![0],
            }],
            conversions: Vec::new(),
        };
        let dec_obj = decode_document(json!({"id": 1}), &nullable_shape).unwrap();
        let enc_obj = encode_document(&dec_obj, &nullable_shape, &nullable_json).unwrap();
        assert_eq!(enc_obj, json!({"id": 1}));
        let dec_null = decode_document(json!(null), &nullable_shape).unwrap();
        let enc_null = encode_document(&dec_null, &nullable_shape, &nullable_json).unwrap();
        assert_eq!(enc_null, json!(null));

        // Nested nullable object arm inside a parent object also strips optional non-nullable fields.
        let nested_nullable_schema = r#"{
            "type": "object",
            "properties": {
                "peer": {
                    "anyOf": [
                        {"type": "null"},
                        {
                            "type": "object",
                            "required": ["host"],
                            "properties": {
                                "host": {"type": "string"},
                                "port": {"type": "integer"}
                            }
                        }
                    ]
                }
            }
        }"#;
        let nested_json: serde_json::Value = serde_json::from_str(nested_nullable_schema).unwrap();
        let nested_shape = nusage_model::Shape {
            ty: nusage_model::NuType(
                "record<peer: oneof<nothing, record<host: string, port: oneof<int, nothing>>>>"
                    .into(),
            ),
            fills: vec![
                nusage_model::Fill {
                    path: vec!["peer".into()],
                    nullable: vec![],
                },
                nusage_model::Fill {
                    path: vec!["peer".into(), "port".into()],
                    nullable: vec![1],
                },
            ],
            conversions: Vec::new(),
        };
        let dec_nested = decode_document(json!({"peer": {"host": "a"}}), &nested_shape).unwrap();
        let enc_nested = encode_document(&dec_nested, &nested_shape, &nested_json).unwrap();
        assert_eq!(enc_nested, json!({"peer": {"host": "a"}}));
    }
}
