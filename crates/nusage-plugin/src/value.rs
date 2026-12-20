//! Values across the boundary: a JSON document as the value a command returns, and a value as the JSON document a schema is held to.
//! JSON is what the CLI reads and writes, so a plugin that answers as the CLI does meets it here.

use std::collections::HashSet;

use nu_protocol::{CompareTypes, FromValue, IntoValue, LabeledError, Span, Type, Unit, Value};
use nusage_model::{Conversion, Step};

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
        if conversion.steps.is_empty() {
            convert(&mut value, conversion, 0, &conversion.tables)?;
        } else {
            convert_steps(
                &mut value,
                &conversion.steps,
                &conversion.ty,
                conversion.unit.as_deref(),
            )?;
        }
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ConcreteSegment {
    Field(String),
    Index(usize),
}

fn format_concrete_path(path: &[ConcreteSegment]) -> String {
    if path.is_empty() {
        return "value".to_string();
    }
    let mut out = String::new();
    for seg in path {
        match seg {
            ConcreteSegment::Field(name) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(name);
            }
            ConcreteSegment::Index(idx) => {
                out.push_str(&format!("[{idx}]"));
            }
        }
    }
    out
}

/// Encode a native Nushell value back into the JSON wire document a schema validates.
///
/// Reverses [`decode_document`]: converts `datetime`, `duration`, `filesize`, and `binary` leaves according to `shape.conversions` (snapping to matching schema `enum`/`const` literals and rejecting mismatched Nu value types), omits `null` entries for optional non-nullable properties in `shape.fills`, and rejects non-JSON Nu leaf types against the exact schema branches that validate the encoded JSON document.
pub fn encode_document(
    value: &Value,
    shape: &nusage_model::Shape,
    schema: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut doc = to_json(value).map_err(|e| e.to_string())?;
    let mut converted_leaves: HashSet<Vec<ConcreteSegment>> = HashSet::new();
    let mut cur_path = Vec::new();
    for conversion in &shape.conversions {
        cur_path.clear();
        if conversion.steps.is_empty() {
            encode_conversion(
                value,
                &mut doc,
                value,
                schema,
                conversion,
                0,
                &conversion.tables,
                &mut cur_path,
                &mut converted_leaves,
            )?;
        } else {
            encode_steps(
                value,
                &mut doc,
                value,
                schema,
                &conversion.steps,
                &conversion.ty,
                conversion.unit.as_deref(),
                &mut cur_path,
                &mut converted_leaves,
            )?;
        }
    }
    for fill in shape.fills.iter().rev() {
        if !subschema_allows_null(schema, schema, &fill.path) {
            strip_null(&mut doc, &fill.path);
        }
    }
    let mut validator = nushell_schema::validate::SubschemaValidator::new(schema);
    cur_path.clear();
    check_unconverted_leaves(
        value,
        &doc,
        schema,
        &[SchemaNode::root(schema)],
        &converted_leaves,
        &mut cur_path,
        validator.as_mut(),
    )?;
    Ok(doc)
}

#[allow(clippy::too_many_arguments)]
fn encode_conversion(
    nu_val: &Value,
    json_val: &mut serde_json::Value,
    root_nu: &Value,
    root_schema: &serde_json::Value,
    c: &Conversion,
    depth: usize,
    rows: &[usize],
    cur_path: &mut Vec<ConcreteSegment>,
    converted: &mut HashSet<Vec<ConcreteSegment>>,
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
            *json_val = encode_leaf_for_schema(
                nu_val,
                root_nu,
                root_schema,
                cur_path,
                &c.ty,
                c.unit.as_deref(),
            )?;
            converted.insert(cur_path.clone());
            return Ok(());
        };
        if let serde_json::Value::Array(items) = json_val {
            for (i, (row, item)) in vals.iter().zip(items.iter_mut()).enumerate() {
                cur_path.push(ConcreteSegment::Index(i));
                let res = encode_conversion(
                    row,
                    item,
                    root_nu,
                    root_schema,
                    c,
                    depth,
                    next,
                    cur_path,
                    converted,
                );
                cur_path.pop();
                res.map_err(|e| format!("[{i}]: {e}"))?;
            }
        }
    } else if let Some(key) = c.path.get(depth) {
        if let Value::Record { val, .. } = nu_val
            && let Some(field) = val.get(key)
            && let serde_json::Value::Object(fields) = json_val
            && let Some(json_field) = fields.get_mut(key)
        {
            cur_path.push(ConcreteSegment::Field(key.clone()));
            let res = encode_conversion(
                field,
                json_field,
                root_nu,
                root_schema,
                c,
                depth + 1,
                rows,
                cur_path,
                converted,
            );
            cur_path.pop();
            res.map_err(|e| format!("{key}: {e}"))?;
        }
    } else {
        *json_val = encode_leaf_for_schema(
            nu_val,
            root_nu,
            root_schema,
            cur_path,
            &c.ty,
            c.unit.as_deref(),
        )?;
        converted.insert(cur_path.clone());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_steps(
    nu_val: &Value,
    json_val: &mut serde_json::Value,
    root_nu: &Value,
    root_schema: &serde_json::Value,
    steps: &[Step],
    ty: &str,
    unit: Option<&str>,
    cur_path: &mut Vec<ConcreteSegment>,
    converted: &mut HashSet<Vec<ConcreteSegment>>,
) -> Result<(), String> {
    let Some((step, rest)) = steps.split_first() else {
        if nu_val.is_nothing() {
            *json_val = serde_json::Value::Null;
            return Ok(());
        }
        *json_val = encode_leaf_for_schema(nu_val, root_nu, root_schema, cur_path, ty, unit)?;
        converted.insert(cur_path.clone());
        return Ok(());
    };
    if nu_val.is_nothing() {
        *json_val = serde_json::Value::Null;
        return Ok(());
    }
    match step {
        Step::IfNotNull => encode_steps(
            nu_val,
            json_val,
            root_nu,
            root_schema,
            rest,
            ty,
            unit,
            cur_path,
            converted,
        ),
        Step::Field { name, .. } => {
            if let Value::Record { val, .. } = nu_val
                && let Some(field) = val.get(name)
                && let serde_json::Value::Object(fields) = json_val
                && let Some(json_field) = fields.get_mut(name)
            {
                cur_path.push(ConcreteSegment::Field(name.clone()));
                let res = encode_steps(
                    field,
                    json_field,
                    root_nu,
                    root_schema,
                    rest,
                    ty,
                    unit,
                    cur_path,
                    converted,
                );
                cur_path.pop();
                res.map_err(|e| format!("{name}: {e}"))?;
            }
            Ok(())
        }
        Step::Each { from } => {
            if let Value::List { vals, .. } = nu_val
                && let serde_json::Value::Array(items) = json_val
            {
                for (i, (row, item)) in vals.iter().zip(items.iter_mut()).enumerate().skip(*from) {
                    cur_path.push(ConcreteSegment::Index(i));
                    let res = encode_steps(
                        row,
                        item,
                        root_nu,
                        root_schema,
                        rest,
                        ty,
                        unit,
                        cur_path,
                        converted,
                    );
                    cur_path.pop();
                    res.map_err(|e| format!("[{i}]: {e}"))?;
                }
            }
            Ok(())
        }
        Step::Index { index } => {
            if let Value::List { vals, .. } = nu_val
                && let serde_json::Value::Array(items) = json_val
                && let (Some(row), Some(item)) = (vals.get(*index), items.get_mut(*index))
            {
                cur_path.push(ConcreteSegment::Index(*index));
                let res = encode_steps(
                    row,
                    item,
                    root_nu,
                    root_schema,
                    rest,
                    ty,
                    unit,
                    cur_path,
                    converted,
                );
                cur_path.pop();
                res.map_err(|e| format!("[{index}]: {e}"))?;
            }
            Ok(())
        }
        Step::Values { exclude } => {
            if let Value::Record { val, .. } = nu_val
                && let serde_json::Value::Object(fields) = json_val
            {
                for (key, field) in val.iter() {
                    if exclude.iter().any(|fixed| fixed == key) {
                        continue;
                    }
                    if let Some(json_field) = fields.get_mut(key) {
                        cur_path.push(ConcreteSegment::Field(key.clone()));
                        let res = encode_steps(
                            field,
                            json_field,
                            root_nu,
                            root_schema,
                            rest,
                            ty,
                            unit,
                            cur_path,
                            converted,
                        );
                        cur_path.pop();
                        res.map_err(|e| format!("{key}: {e}"))?;
                    }
                }
            }
            Ok(())
        }
        Step::When { field, values } => {
            if let Value::Record { val, .. } = nu_val
                && let Some(tag) = val.get(field)
                && values
                    .iter()
                    .any(|expected| nu_value_matches_json(tag, expected))
            {
                encode_steps(
                    nu_val,
                    json_val,
                    root_nu,
                    root_schema,
                    rest,
                    ty,
                    unit,
                    cur_path,
                    converted,
                )?;
            }
            Ok(())
        }
    }
}

/// Encode a converted native leaf, selecting an allowed `enum`/`const` literal from the schema when one decodes to the same native value (preserving e.g. `"Z"` UTC timestamps, padded `base64url`, or non-canonical ISO 8601 durations).
fn encode_leaf_for_schema(
    value: &Value,
    root_nu: &Value,
    root_schema: &serde_json::Value,
    cur_path: &[ConcreteSegment],
    ty: &str,
    unit: Option<&str>,
) -> Result<serde_json::Value, String> {
    let default_encoded = encode_leaf(value, ty, unit)?;
    if value.is_nothing() {
        return Ok(default_encoded);
    }
    if let Some(literal) = select_allowed_literal(
        root_schema,
        &[root_schema],
        root_nu,
        cur_path,
        value,
        ty,
        unit,
    ) {
        return Ok(literal);
    }
    Ok(default_encoded)
}

fn select_allowed_literal(
    root: &serde_json::Value,
    nodes: &[&serde_json::Value],
    cur_nu: &Value,
    path: &[ConcreteSegment],
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
) -> Option<serde_json::Value> {
    if let Some((seg, rest)) = path.split_first() {
        let objs = effective_objects(root, nodes, true)?;
        let mut child_nodes: Vec<&serde_json::Value> = match seg {
            ConcreteSegment::Field(k) => collect_property_subschemas(&objs, k),
            ConcreteSegment::Index(i) => collect_item_subschemas(&objs, *i),
        };
        // Also follow any discriminated or nullable `oneOf`/`anyOf` branch matching `cur_nu`.
        for obj in &objs {
            for kw in ["oneOf", "anyOf"] {
                if let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) {
                    for branch in matching_union_branches_for_nu(root, obj, branches, cur_nu) {
                        if let Some(b_objs) = effective_objects(root, &[branch], true) {
                            let more = match seg {
                                ConcreteSegment::Field(k) => {
                                    collect_property_subschemas(&b_objs, k)
                                }
                                ConcreteSegment::Index(i) => collect_item_subschemas(&b_objs, *i),
                            };
                            child_nodes.extend(more);
                        }
                    }
                }
            }
        }
        if child_nodes.is_empty() {
            return None;
        }
        let child_nu = match (seg, cur_nu) {
            (ConcreteSegment::Field(k), Value::Record { val, .. }) => val.get(k)?,
            (ConcreteSegment::Index(i), Value::List { vals, .. }) => vals.get(*i)?,
            _ => return None,
        };
        return select_allowed_literal(root, &child_nodes, child_nu, rest, leaf_nu, ty, unit);
    }
    let candidates = allowed_literals_for_nodes(root, nodes, 0)?;
    let mut instant_match: Option<serde_json::Value> = None;
    for lit in candidates {
        match literal_matches_native(&lit, leaf_nu, ty, unit) {
            Some(true) => return Some(lit),
            Some(false) if instant_match.is_none() => {
                instant_match = Some(lit);
            }
            Some(false) | None => {}
        }
    }
    instant_match
}

fn matching_union_branches_for_nu<'a>(
    root: &'a serde_json::Value,
    parent_obj: &'a serde_json::Map<String, serde_json::Value>,
    branches: &'a [serde_json::Value],
    cur_nu: &Value,
) -> Vec<&'a serde_json::Value> {
    if !cur_nu.is_nothing()
        && let Some(inner) = single_non_null_branch(root, branches)
    {
        return vec![inner];
    }
    let Value::Record { val, .. } = cur_nu else {
        return Vec::new();
    };
    // Explicit OpenAPI `discriminator` matching.
    if let Some(disc) = parent_obj.get("discriminator").and_then(|v| v.as_object())
        && let Some(prop_name) = disc.get("propertyName").and_then(|v| v.as_str())
        && let Some(tag_str) = val.get(prop_name).and_then(|v| v.as_str().ok())
    {
        let mapping = disc.get("mapping").and_then(|v| v.as_object());
        let mut matched = Vec::new();
        for branch in branches {
            let raw_ref = branch.get("$ref").and_then(|v| v.as_str());
            let mut hit = false;
            if let Some(map) = mapping
                && let Some(reference) = raw_ref
                && let Some(target) = map.get(tag_str).and_then(|v| v.as_str())
                && (target == reference
                    || reference.rsplit('/').next().is_some_and(|n| n == target))
            {
                hit = true;
            }
            if !hit
                && let Some(reference) = raw_ref
                && reference.rsplit('/').next() == Some(tag_str)
            {
                hit = true;
            }
            if hit {
                matched.push(branch);
            }
        }
        if !matched.is_empty() {
            return matched;
        }
    }
    // Implicit discriminator / structural match on `required` and property `const`/`enum`.
    let mut matched = Vec::new();
    for branch in branches {
        let Some(b_objs) = effective_objects(root, &[branch], false) else {
            continue;
        };
        let mut ok = true;
        for bo in &b_objs {
            if let Some(req) = bo.get("required").and_then(|v| v.as_array())
                && !req
                    .iter()
                    .filter_map(|k| k.as_str())
                    .all(|k| val.get(k).is_some())
            {
                ok = false;
                break;
            }
            if let Some(props) = bo.get("properties").and_then(|v| v.as_object()) {
                for (k, prop_schema) in props {
                    if let Some(field_val) = val.get(k)
                        && !is_nu_only_leaf(field_val)
                        && let Some(prop_objs) = effective_objects(root, &[prop_schema], false)
                    {
                        for po in prop_objs {
                            if let Some(c) = po.get("const")
                                && !nu_value_matches_json(field_val, c)
                            {
                                ok = false;
                                break;
                            }
                            if let Some(en) = po.get("enum").and_then(|v| v.as_array())
                                && !en.iter().any(|e| nu_value_matches_json(field_val, e))
                            {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
        }
        if ok {
            matched.push(branch);
        }
    }
    matched
}

fn allowed_literals_for_nodes(
    root: &serde_json::Value,
    nodes: &[&serde_json::Value],
    depth: usize,
) -> Option<Vec<serde_json::Value>> {
    if depth > 16 {
        return None;
    }
    let objs = effective_objects(root, nodes, true)?;
    let mut allowed: Option<Vec<serde_json::Value>> = None;
    let intersect = |target: &mut Option<Vec<serde_json::Value>>,
                     incoming: Vec<serde_json::Value>| {
        match target {
            None => *target = Some(incoming),
            Some(prev) => {
                prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b)));
            }
        }
    };
    for obj in &objs {
        if let Some(c) = obj.get("const") {
            intersect(&mut allowed, vec![c.clone()]);
        }
        if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
            intersect(&mut allowed, arr.clone());
        }
        for kw in ["oneOf", "anyOf"] {
            if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
                && single_non_null_branch(root, branches).is_none()
            {
                let mut union_lits: Vec<serde_json::Value> = Vec::new();
                let mut all_constrained = true;
                for b in branches {
                    if is_pure_null_schema(root, b, 0) {
                        continue;
                    }
                    if let Some(lits) = allowed_literals_for_nodes(root, &[b], depth + 1) {
                        for lit in lits {
                            if !union_lits.iter().any(|prev| json_values_equal(prev, &lit)) {
                                union_lits.push(lit);
                            }
                        }
                    } else {
                        all_constrained = false;
                        break;
                    }
                }
                if all_constrained && !union_lits.is_empty() {
                    intersect(&mut allowed, union_lits);
                }
            }
        }
    }
    allowed
}

/// Check whether a candidate JSON literal decodes to the same native Nu value.
/// Returns `Some(true)` for an exact match (including exact timezone offset on `datetime`), `Some(false)` for a same-instant `datetime` with a different offset spelling, or `None` when it does not match.
fn literal_matches_native(
    lit: &serde_json::Value,
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
) -> Option<bool> {
    if lit.is_null() {
        return None;
    }
    let mut decoded = from_json(lit.clone(), Span::unknown());
    convert_leaf(&mut decoded, ty, unit).ok()?;
    match (&decoded, leaf_nu) {
        (Value::Date { val: a, .. }, Value::Date { val: b, .. }) => {
            if a == b {
                Some(a.offset() == b.offset())
            } else {
                None
            }
        }
        (a, b) if a == b => Some(true),
        _ => None,
    }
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
        ("iso-duration", None) => match value {
            Value::Duration { val, .. } => Ok(Json::String(format_iso_duration(*val))),
            other => Err(format!("expected duration, got {}", other.get_type())),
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
        ("base64url", None) => match value {
            Value::Binary { val, .. } => {
                Ok(Json::String(data_encoding::BASE64URL_NOPAD.encode(val)))
            }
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

fn format_iso_duration(nanos: i64) -> String {
    if nanos == 0 {
        return "PT0S".to_string();
    }
    let negative = nanos < 0;
    let abs: u128 = nanos.unsigned_abs() as u128;
    const NS_PER_SEC: u128 = 1_000_000_000;
    const NS_PER_MIN: u128 = 60 * NS_PER_SEC;
    const NS_PER_HR: u128 = 3_600 * NS_PER_SEC;
    const NS_PER_DAY: u128 = 86_400 * NS_PER_SEC;
    const NS_PER_WK: u128 = 7 * NS_PER_DAY;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push('P');
    if abs.is_multiple_of(NS_PER_WK) {
        out.push_str(&format!("{}W", abs / NS_PER_WK));
        return out;
    }
    let days = abs / NS_PER_DAY;
    let rem = abs % NS_PER_DAY;
    let hours = rem / NS_PER_HR;
    let rem = rem % NS_PER_HR;
    let minutes = rem / NS_PER_MIN;
    let rem = rem % NS_PER_MIN;
    let seconds = rem / NS_PER_SEC;
    let subsec = rem % NS_PER_SEC;

    if days > 0 {
        out.push_str(&format!("{days}D"));
    }
    if hours > 0 || minutes > 0 || seconds > 0 || subsec > 0 {
        out.push('T');
        if hours > 0 {
            out.push_str(&format!("{hours}H"));
        }
        if minutes > 0 {
            out.push_str(&format!("{minutes}M"));
        }
        if subsec > 0 {
            let frac = format!("{subsec:09}");
            let trimmed = frac.trim_end_matches('0');
            out.push_str(&format!("{seconds}.{trimmed}S"));
        } else if seconds > 0 {
            out.push_str(&format!("{seconds}S"));
        }
    }
    out
}

fn parse_iso_duration(input: &str) -> Result<i64, String> {
    let invalid = || format!("expected an ISO 8601 duration, got {input:?}");
    let bytes = input.as_bytes();
    let mut i = 0;
    let negative = match bytes.first() {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    if bytes.get(i) != Some(&b'P') {
        return Err(invalid());
    }
    i += 1;
    if i >= bytes.len() {
        return Err(invalid());
    }

    let mut in_time = false;
    let mut saw_any = false;
    let mut saw_time_component = false;
    let mut total_ns: i128 = 0;
    let mut seen_week = false;
    let mut last_date_order = 0u8;
    let mut last_time_order = 0u8;

    while i < bytes.len() {
        if bytes[i] == b'T' {
            if in_time || seen_week {
                return Err(invalid());
            }
            in_time = true;
            i += 1;
            if i >= bytes.len() {
                return Err(invalid());
            }
            continue;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            return Err(invalid());
        }
        let whole: i128 = input[num_start..i].parse().map_err(|_| invalid())?;
        let mut frac_ns: i128 = 0;
        let mut has_frac = false;
        if bytes[i] == b'.' || bytes[i] == b',' {
            has_frac = true;
            i += 1;
            let frac_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == frac_start || i >= bytes.len() {
                return Err(invalid());
            }
            let frac_str = &input[frac_start..i];
            let mut scale = 100_000_000_i128;
            for ch in frac_str.bytes().take(9) {
                frac_ns += ((ch - b'0') as i128) * scale;
                scale /= 10;
            }
        }
        let unit = bytes[i];
        i += 1;
        saw_any = true;

        if !in_time {
            if has_frac {
                return Err(invalid());
            }
            match unit {
                b'W' => {
                    if last_date_order > 0 || i != bytes.len() {
                        return Err(invalid());
                    }
                    seen_week = true;
                    total_ns = total_ns
                        .checked_add(
                            whole
                                .checked_mul(7 * 86_400 * 1_000_000_000)
                                .ok_or_else(|| format!("duration overflow: {input:?}"))?,
                        )
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                }
                b'Y' => {
                    if last_date_order >= 1 {
                        return Err(invalid());
                    }
                    last_date_order = 1;
                    if whole != 0 {
                        return Err(format!(
                            "ISO 8601 duration {input:?} with years has no fixed Nushell duration"
                        ));
                    }
                }
                b'M' => {
                    if last_date_order >= 2 {
                        return Err(invalid());
                    }
                    last_date_order = 2;
                    if whole != 0 {
                        return Err(format!(
                            "ISO 8601 duration {input:?} with months has no fixed Nushell duration"
                        ));
                    }
                }
                b'D' => {
                    if last_date_order >= 3 {
                        return Err(invalid());
                    }
                    last_date_order = 3;
                    total_ns = total_ns
                        .checked_add(
                            whole
                                .checked_mul(86_400 * 1_000_000_000)
                                .ok_or_else(|| format!("duration overflow: {input:?}"))?,
                        )
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                }
                _ => return Err(invalid()),
            }
        } else {
            saw_time_component = true;
            match unit {
                b'H' => {
                    if has_frac || last_time_order >= 1 {
                        return Err(invalid());
                    }
                    last_time_order = 1;
                    total_ns = total_ns
                        .checked_add(
                            whole
                                .checked_mul(3_600 * 1_000_000_000)
                                .ok_or_else(|| format!("duration overflow: {input:?}"))?,
                        )
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                }
                b'M' => {
                    if has_frac || last_time_order >= 2 {
                        return Err(invalid());
                    }
                    last_time_order = 2;
                    total_ns = total_ns
                        .checked_add(
                            whole
                                .checked_mul(60 * 1_000_000_000)
                                .ok_or_else(|| format!("duration overflow: {input:?}"))?,
                        )
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                }
                b'S' => {
                    if last_time_order >= 3 {
                        return Err(invalid());
                    }
                    last_time_order = 3;
                    let sec_ns = whole
                        .checked_mul(1_000_000_000)
                        .and_then(|s| s.checked_add(frac_ns))
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                    total_ns = total_ns
                        .checked_add(sec_ns)
                        .ok_or_else(|| format!("duration overflow: {input:?}"))?;
                }
                _ => return Err(invalid()),
            }
        }
    }

    if !saw_any || (in_time && !saw_time_component) {
        return Err(invalid());
    }
    let signed = if negative { -total_ns } else { total_ns };
    i64::try_from(signed).map_err(|_| format!("duration overflow: {input:?}"))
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

fn json_number_as_i128(n: &serde_json::Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        Some(i128::from(i))
    } else {
        n.as_u64().map(i128::from)
    }
}

fn exact_i128_eq_f64(i: i128, f: f64) -> bool {
    const MIN_I64_F64: f64 = i64::MIN as f64;
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
    f.is_finite() && f.fract() == 0.0 && (MIN_I64_F64..TWO_POW_64).contains(&f) && (f as i128) == i
}

fn json_values_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    match (a, b) {
        (serde_json::Value::Null, serde_json::Value::Null) => true,
        (serde_json::Value::Bool(x), serde_json::Value::Bool(y)) => x == y,
        (serde_json::Value::String(x), serde_json::Value::String(y)) => x == y,
        (serde_json::Value::Number(x), serde_json::Value::Number(y)) => {
            if x == y {
                return true;
            }
            match (json_number_as_i128(x), json_number_as_i128(y)) {
                (Some(ix), Some(iy)) => ix == iy,
                (Some(ix), None) => y.as_f64().is_some_and(|fy| exact_i128_eq_f64(ix, fy)),
                (None, Some(iy)) => x.as_f64().is_some_and(|fx| exact_i128_eq_f64(iy, fx)),
                (None, None) => match (x.as_f64(), y.as_f64()) {
                    (Some(fx), Some(fy)) => fx == fy,
                    _ => false,
                },
            }
        }
        (serde_json::Value::Array(xs), serde_json::Value::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_values_equal(x, y))
        }
        (serde_json::Value::Object(xs), serde_json::Value::Object(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .all(|(k, v)| ys.get(k).is_some_and(|w| json_values_equal(v, w)))
        }
        _ => false,
    }
}

fn nu_value_matches_json(val: &Value, expected: &serde_json::Value) -> bool {
    match (val, expected) {
        (Value::Nothing { .. }, serde_json::Value::Null) => true,
        (Value::Bool { val: a, .. }, serde_json::Value::Bool(b)) => a == b,
        (Value::String { val: a, .. }, serde_json::Value::String(b)) => a == b,
        (Value::Int { val: a, .. }, serde_json::Value::Number(b)) => {
            if let Some(bi) = json_number_as_i128(b) {
                i128::from(*a) == bi
            } else if let Some(bf) = b.as_f64() {
                exact_i128_eq_f64(i128::from(*a), bf)
            } else {
                false
            }
        }
        (Value::Float { val: a, .. }, serde_json::Value::Number(b)) => {
            if let Some(bi) = json_number_as_i128(b) {
                exact_i128_eq_f64(bi, *a)
            } else {
                b.as_f64().is_some_and(|bf| *a == bf)
            }
        }
        _ => false,
    }
}

/// Collect all effective schema objects applying simultaneously at `node`, preserving Draft 2020-12 `$ref` siblings and `allOf` branches.
/// Returns `None` if a boolean `false` schema makes the conjunction unsatisfiable.
fn effective_objects<'a>(
    root: &'a serde_json::Value,
    nodes: &[&'a serde_json::Value],
    unwrap_nullable: bool,
) -> Option<Vec<&'a serde_json::Map<String, serde_json::Value>>> {
    let mut out = Vec::new();
    let mut seen_refs: Vec<&'a str> = Vec::new();
    for &node in nodes {
        collect_effective_objects(root, node, unwrap_nullable, 0, &mut seen_refs, &mut out)?;
    }
    Some(out)
}

fn collect_effective_objects<'a>(
    root: &'a serde_json::Value,
    node: &'a serde_json::Value,
    unwrap_nullable: bool,
    depth: usize,
    seen_refs: &mut Vec<&'a str>,
    out: &mut Vec<&'a serde_json::Map<String, serde_json::Value>>,
) -> Option<()> {
    if depth > 32 {
        return Some(());
    }
    match node {
        serde_json::Value::Bool(false) => None,
        serde_json::Value::Bool(true) => Some(()),
        serde_json::Value::Object(obj) => {
            out.push(obj);
            if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
                && let Some(pointer) = reference.strip_prefix('#')
                && !seen_refs.contains(&reference)
                && let Some(target) = root.pointer(pointer)
            {
                seen_refs.push(reference);
                let res = collect_effective_objects(
                    root,
                    target,
                    unwrap_nullable,
                    depth + 1,
                    seen_refs,
                    out,
                );
                seen_refs.pop();
                res?;
            }
            if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
                for branch in branches {
                    collect_effective_objects(
                        root,
                        branch,
                        unwrap_nullable,
                        depth + 1,
                        seen_refs,
                        out,
                    )?;
                }
            }
            if unwrap_nullable {
                for kw in ["oneOf", "anyOf"] {
                    if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
                        && let Some(inner) = single_non_null_branch(root, branches)
                    {
                        collect_effective_objects(root, inner, true, depth + 1, seen_refs, out)?;
                    }
                }
            }
            Some(())
        }
        _ => Some(()),
    }
}

/// If `branches` is a nullable union of one or more pure-null arms and exactly one non-null arm, return that non-null arm.
fn single_non_null_branch<'a>(
    root: &'a serde_json::Value,
    branches: &'a [serde_json::Value],
) -> Option<&'a serde_json::Value> {
    let mut saw_null = false;
    let mut non_null: Option<&'a serde_json::Value> = None;
    for branch in branches {
        if is_pure_null_schema(root, branch, 0) {
            saw_null = true;
        } else if non_null.is_none() {
            non_null = Some(branch);
        } else {
            return None;
        }
    }
    if saw_null { non_null } else { None }
}

fn is_pure_null_schema(root: &serde_json::Value, node: &serde_json::Value, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(objs) = effective_objects(root, &[node], false) else {
        return false;
    };
    !objs.is_empty()
        && objs.iter().any(|obj| {
            obj.get("type").and_then(|v| v.as_str()) == Some("null")
                || obj.get("const").is_some_and(serde_json::Value::is_null)
                || obj
                    .get("enum")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| {
                        !arr.is_empty() && arr.iter().all(serde_json::Value::is_null)
                    })
        })
}

#[derive(Clone)]
struct SchemaNode<'a> {
    value: &'a serde_json::Value,
    pointer: String,
}

impl<'a> SchemaNode<'a> {
    fn root(value: &'a serde_json::Value) -> Self {
        Self {
            value,
            pointer: String::new(),
        }
    }
}

struct EffectiveObj<'a> {
    map: &'a serde_json::Map<String, serde_json::Value>,
    pointer: String,
}

fn escape_json_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn effective_nodes<'a>(
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
) -> Option<Vec<EffectiveObj<'a>>> {
    let mut out = Vec::new();
    let mut seen_refs: Vec<&'a str> = Vec::new();
    for node in nodes {
        collect_effective_nodes(root, node, 0, &mut seen_refs, &mut out)?;
    }
    Some(out)
}

fn collect_effective_nodes<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    depth: usize,
    seen_refs: &mut Vec<&'a str>,
    out: &mut Vec<EffectiveObj<'a>>,
) -> Option<()> {
    if depth > 32 {
        return Some(());
    }
    match node.value {
        serde_json::Value::Bool(false) => None,
        serde_json::Value::Bool(true) => Some(()),
        serde_json::Value::Object(obj) => {
            out.push(EffectiveObj {
                map: obj,
                pointer: node.pointer.clone(),
            });
            if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
                && let Some(pointer) = reference.strip_prefix('#')
                && !seen_refs.contains(&reference)
                && let Some(target) = root.pointer(pointer)
            {
                seen_refs.push(reference);
                let target_node = SchemaNode {
                    value: target,
                    pointer: pointer.to_string(),
                };
                let res = collect_effective_nodes(root, &target_node, depth + 1, seen_refs, out);
                seen_refs.pop();
                res?;
            }
            if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
                for (i, branch) in branches.iter().enumerate() {
                    let branch_node = SchemaNode {
                        value: branch,
                        pointer: format!("{}/allOf/{i}", node.pointer),
                    };
                    collect_effective_nodes(root, &branch_node, depth + 1, seen_refs, out)?;
                }
            }
            Some(())
        }
        _ => Some(()),
    }
}

fn collect_property_nodes<'a>(objs: &[EffectiveObj<'a>], key: &str) -> Vec<SchemaNode<'a>> {
    let mut out = Vec::new();
    let escaped = escape_json_pointer(key);
    for eff in objs {
        if let Some(prop) = eff
            .map
            .get("properties")
            .and_then(|p| p.as_object())
            .and_then(|p| p.get(key))
        {
            out.push(SchemaNode {
                value: prop,
                pointer: format!("{}/properties/{escaped}", eff.pointer),
            });
        } else if let Some(addl) = eff.map.get("additionalProperties")
            && addl.is_object()
        {
            out.push(SchemaNode {
                value: addl,
                pointer: format!("{}/additionalProperties", eff.pointer),
            });
        }
    }
    out
}

fn collect_item_nodes<'a>(objs: &[EffectiveObj<'a>], index: usize) -> Vec<SchemaNode<'a>> {
    let mut out = Vec::new();
    for eff in objs {
        if let Some(prefix) = eff.map.get("prefixItems").and_then(|v| v.as_array()) {
            if let Some(item) = prefix.get(index) {
                out.push(SchemaNode {
                    value: item,
                    pointer: format!("{}/prefixItems/{index}", eff.pointer),
                });
            } else if let Some(items) = eff.map.get("items")
                && items.is_object()
            {
                out.push(SchemaNode {
                    value: items,
                    pointer: format!("{}/items", eff.pointer),
                });
            }
        } else if let Some(items) = eff.map.get("items")
            && items.is_object()
        {
            out.push(SchemaNode {
                value: items,
                pointer: format!("{}/items", eff.pointer),
            });
        }
    }
    out
}

fn check_unconverted_leaves<'a>(
    value: &Value,
    doc_val: &serde_json::Value,
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
    converted: &HashSet<Vec<ConcreteSegment>>,
    path: &mut Vec<ConcreteSegment>,
    mut validator: Option<&mut nushell_schema::validate::SubschemaValidator>,
) -> Result<(), String> {
    let Some(objs) = effective_nodes(root, nodes) else {
        return Ok(());
    };

    // Check `oneOf`/`anyOf` against the exact branches that validate the encoded JSON value,
    // restoring `path` after each candidate so failed attempts never leak path segments.
    for eff in &objs {
        for kw in ["oneOf", "anyOf"] {
            if let Some(branches) = eff.map.get(kw).and_then(|v| v.as_array()) {
                let branch_nodes: Vec<SchemaNode<'a>> = branches
                    .iter()
                    .enumerate()
                    .map(|(i, b)| SchemaNode {
                        value: b,
                        pointer: format!("{}/{kw}/{i}", eff.pointer),
                    })
                    .collect();
                let valid_branches: Vec<&SchemaNode<'a>> =
                    if let Some(val) = validator.as_deref_mut() {
                        branch_nodes
                            .iter()
                            .filter(|b| val.is_valid(&b.pointer, doc_val) == Some(true))
                            .collect()
                    } else {
                        branch_nodes.iter().collect()
                    };
                if !valid_branches.is_empty() {
                    let mut first_err = None;
                    let mut any_ok = false;
                    for branch in valid_branches {
                        let saved_len = path.len();
                        let res = check_unconverted_leaves(
                            value,
                            doc_val,
                            root,
                            std::slice::from_ref(branch),
                            converted,
                            path,
                            validator.as_deref_mut(),
                        );
                        path.truncate(saved_len);
                        match res {
                            Ok(()) => {
                                any_ok = true;
                                break;
                            }
                            Err(err) => {
                                if first_err.is_none() {
                                    first_err = Some(err);
                                }
                            }
                        }
                    }
                    if !any_ok && let Some(err) = first_err {
                        return Err(err);
                    }
                } else if is_nu_only_leaf(value)
                    && !converted.contains(path.as_slice())
                    && branches
                        .iter()
                        .any(|b| schema_constrains_json_type(root, b, 0))
                {
                    return Err(format!(
                        "{}: expected plain JSON value, got {}",
                        format_concrete_path(path),
                        value.get_type()
                    ));
                }
            }
        }
        if eff.map.contains_key("if")
            && let Some(val) = validator.as_deref_mut()
            && let Some(cond) = val.is_valid(&format!("{}/if", eff.pointer), doc_val)
        {
            let target_kw = if cond { "then" } else { "else" };
            if let Some(target) = eff.map.get(target_kw) {
                let target_node = SchemaNode {
                    value: target,
                    pointer: format!("{}/{target_kw}", eff.pointer),
                };
                let saved_len = path.len();
                let res = check_unconverted_leaves(
                    value,
                    doc_val,
                    root,
                    &[target_node],
                    converted,
                    path,
                    validator.as_deref_mut(),
                );
                path.truncate(saved_len);
                res?;
            }
        }
        if let Some(deps) = eff.map.get("dependentSchemas").and_then(|v| v.as_object())
            && let Some(doc_obj) = doc_val.as_object()
        {
            for (k, dep_schema) in deps {
                if doc_obj.contains_key(k) {
                    let dep_node = SchemaNode {
                        value: dep_schema,
                        pointer: format!(
                            "{}/dependentSchemas/{}",
                            eff.pointer,
                            escape_json_pointer(k)
                        ),
                    };
                    let saved_len = path.len();
                    let res = check_unconverted_leaves(
                        value,
                        doc_val,
                        root,
                        &[dep_node],
                        converted,
                        path,
                        validator.as_deref_mut(),
                    );
                    path.truncate(saved_len);
                    res?;
                }
            }
        }
    }

    match value {
        Value::Record { val, .. } => {
            let doc_obj = doc_val.as_object();
            for (k, v) in val.iter() {
                if v.is_nothing() && doc_obj.is_some_and(|obj| !obj.contains_key(k)) {
                    continue;
                }
                let child_nodes = collect_property_nodes(&objs, k);
                if !child_nodes.is_empty() {
                    let child_doc = doc_obj
                        .and_then(|obj| obj.get(k))
                        .unwrap_or(&serde_json::Value::Null);
                    path.push(ConcreteSegment::Field(k.clone()));
                    let res = check_unconverted_leaves(
                        v,
                        child_doc,
                        root,
                        &child_nodes,
                        converted,
                        path,
                        validator.as_deref_mut(),
                    );
                    path.pop();
                    res?;
                }
            }
        }
        Value::List { vals, .. } => {
            let doc_arr = doc_val.as_array();
            for (i, v) in vals.iter().enumerate() {
                let item_nodes = collect_item_nodes(&objs, i);
                if !item_nodes.is_empty() {
                    let item_doc = doc_arr
                        .and_then(|arr| arr.get(i))
                        .unwrap_or(&serde_json::Value::Null);
                    path.push(ConcreteSegment::Index(i));
                    let res = check_unconverted_leaves(
                        v,
                        item_doc,
                        root,
                        &item_nodes,
                        converted,
                        path,
                        validator.as_deref_mut(),
                    );
                    path.pop();
                    res?;
                }
            }
        }
        _ if is_nu_only_leaf(value)
            && !converted.contains(path.as_slice())
            && objs.iter().any(|eff| {
                eff.map.contains_key("type")
                    || eff.map.contains_key("enum")
                    || eff.map.contains_key("const")
            }) =>
        {
            return Err(format!(
                "{}: expected plain JSON value, got {}",
                format_concrete_path(path),
                value.get_type()
            ));
        }
        _ => {}
    }
    Ok(())
}

fn is_nu_only_leaf(value: &Value) -> bool {
    matches!(
        value,
        Value::Date { .. } | Value::Duration { .. } | Value::Filesize { .. } | Value::Binary { .. }
    )
}

fn collect_property_subschemas<'a>(
    objs: &[&'a serde_json::Map<String, serde_json::Value>],
    key: &str,
) -> Vec<&'a serde_json::Value> {
    let mut out = Vec::new();
    for obj in objs {
        if let Some(prop) = obj
            .get("properties")
            .and_then(|p| p.as_object())
            .and_then(|p| p.get(key))
        {
            out.push(prop);
        } else if let Some(addl) = obj.get("additionalProperties")
            && addl.is_object()
        {
            out.push(addl);
        }
    }
    out
}

fn collect_item_subschemas<'a>(
    objs: &[&'a serde_json::Map<String, serde_json::Value>],
    index: usize,
) -> Vec<&'a serde_json::Value> {
    let mut out = Vec::new();
    for obj in objs {
        if let Some(prefix) = obj.get("prefixItems").and_then(|v| v.as_array()) {
            if let Some(item) = prefix.get(index) {
                out.push(item);
            } else if let Some(items) = obj.get("items")
                && items.is_object()
            {
                out.push(items);
            }
        } else if let Some(items) = obj.get("items")
            && items.is_object()
        {
            out.push(items);
        }
    }
    out
}

fn schema_constrains_json_type(
    root: &serde_json::Value,
    node: &serde_json::Value,
    depth: usize,
) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(objs) = effective_objects(root, &[node], false) else {
        return true;
    };
    for obj in objs {
        if obj.contains_key("type") || obj.contains_key("enum") || obj.contains_key("const") {
            return true;
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
                && branches
                    .iter()
                    .any(|b| schema_constrains_json_type(root, b, depth + 1))
            {
                return true;
            }
        }
    }
    false
}

fn subschema_allows_null(
    root: &serde_json::Value,
    node: &serde_json::Value,
    path: &[String],
) -> bool {
    subschemas_allow_null(root, &[node], path)
}

fn subschemas_allow_null(
    root: &serde_json::Value,
    nodes: &[&serde_json::Value],
    path: &[String],
) -> bool {
    let Some((key, rest)) = path.split_first() else {
        return nodes.iter().all(|n| node_allows_null(root, n, 0));
    };
    let Some(objs) = effective_objects(root, nodes, true) else {
        return false;
    };
    let is_array = objs.iter().any(|obj| {
        obj.get("type").and_then(|v| v.as_str()) == Some("array")
            || obj
                .get("type")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some("array")))
            || (obj.get("type").is_none()
                && obj.get("properties").is_none()
                && obj.contains_key("items"))
    });
    if is_array {
        let item_nodes: Vec<&serde_json::Value> = objs
            .iter()
            .filter_map(|obj| obj.get("items").filter(|items| items.is_object()))
            .collect();
        if !item_nodes.is_empty() {
            return subschemas_allow_null(root, &item_nodes, path);
        }
    }
    let child_nodes = collect_property_subschemas(&objs, key);
    if child_nodes.is_empty() {
        return true;
    }
    subschemas_allow_null(root, &child_nodes, rest)
}

fn node_allows_null(root: &serde_json::Value, node: &serde_json::Value, depth: usize) -> bool {
    if depth > 16 {
        return true;
    }
    let Some(objs) = effective_objects(root, &[node], false) else {
        return false;
    };
    for obj in objs {
        if let Some(ty) = obj.get("type") {
            let ok = match ty {
                serde_json::Value::String(s) => s == "null",
                serde_json::Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some("null")),
                _ => false,
            };
            if !ok {
                return false;
            }
        }
        if let Some(c) = obj.get("const")
            && !c.is_null()
        {
            return false;
        }
        if let Some(en) = obj.get("enum").and_then(|v| v.as_array())
            && !en.iter().any(serde_json::Value::is_null)
        {
            return false;
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
                && !branches
                    .iter()
                    .any(|b| node_allows_null(root, b, depth + 1))
            {
                return false;
            }
        }
    }
    true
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

fn convert_steps(
    value: &mut Value,
    steps: &[Step],
    ty: &str,
    unit: Option<&str>,
) -> Result<(), String> {
    let Some((step, rest)) = steps.split_first() else {
        if value.is_nothing() {
            return Ok(());
        }
        return convert_leaf(value, ty, unit);
    };
    if value.is_nothing() {
        return Ok(());
    }
    match step {
        Step::IfNotNull => convert_steps(value, rest, ty, unit),
        Step::Field { name, .. } => {
            if let Value::Record { val, .. } = value
                && let Some(field) = val.to_mut().get_mut(name)
            {
                convert_steps(field, rest, ty, unit).map_err(|e| format!("{name}: {e}"))?;
            }
            Ok(())
        }
        Step::Each { from } => {
            if let Value::List { vals, .. } = value {
                for (i, item) in vals.to_mut().iter_mut().enumerate().skip(*from) {
                    convert_steps(item, rest, ty, unit).map_err(|e| format!("[{i}]: {e}"))?;
                }
            }
            Ok(())
        }
        Step::Index { index } => {
            if let Value::List { vals, .. } = value
                && let Some(item) = vals.to_mut().get_mut(*index)
            {
                convert_steps(item, rest, ty, unit).map_err(|e| format!("[{index}]: {e}"))?;
            }
            Ok(())
        }
        Step::Values { exclude } => {
            if let Value::Record { val, .. } = value {
                let keys: Vec<String> = val
                    .columns()
                    .filter(|k| !exclude.iter().any(|fixed| fixed == *k))
                    .cloned()
                    .collect();
                for key in keys {
                    if let Some(field) = val.to_mut().get_mut(&key) {
                        convert_steps(field, rest, ty, unit).map_err(|e| format!("{key}: {e}"))?;
                    }
                }
            }
            Ok(())
        }
        Step::When { field, values } => {
            if let Value::Record { val, .. } = value
                && let Some(tag) = val.get(field)
                && values
                    .iter()
                    .any(|expected| nu_value_matches_json(tag, expected))
            {
                convert_steps(value, rest, ty, unit)?;
            }
            Ok(())
        }
    }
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
        ("iso-duration", None) => {
            let text = value.as_str().map_err(err)?;
            Value::duration(parse_iso_duration(text)?, span)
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
        ("base64url", None) => {
            let text = value.as_str().map_err(err)?;
            let codec = if text.contains('=') {
                data_encoding::BASE64URL
            } else {
                data_encoding::BASE64URL_NOPAD
            };
            let bytes = codec.decode(text.as_bytes()).map_err(|e| e.to_string())?;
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
            steps: Vec::new(),
        };
        let fill = |path: &str| nusage_model::Fill {
            path: vec![path.into()],
            nullable: Vec::new(),
            tables: Vec::new(),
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
                tables: Vec::new(),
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
                    tables: Vec::new(),
                },
                nusage_model::Fill {
                    path: vec!["peer".into(), "port".into()],
                    nullable: vec![1],
                    tables: Vec::new(),
                },
            ],
            conversions: Vec::new(),
        };
        let dec_nested = decode_document(json!({"peer": {"host": "a"}}), &nested_shape).unwrap();
        let enc_nested = encode_document(&dec_nested, &nested_shape, &nested_json).unwrap();
        assert_eq!(enc_nested, json!({"peer": {"host": "a"}}));
    }

    #[test]
    fn encode_and_decode_handle_ref_siblings_implicit_arrays_unions_and_new_conversions() {
        // 1. Draft 2020-12 `$ref` siblings: sibling property type checked and optional non-nullable null stripped.
        let ref_sib = json!({
            "$defs": {
                "Base": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {"id": {"type": "integer"}}
                }
            },
            "$ref": "#/$defs/Base",
            "properties": {
                "note": {"type": "string"},
                "n": {"type": "integer"}
            }
        });
        let ref_shape = nusage_model::Shape {
            ty: nusage_model::NuType(
                "record<id: int, note: oneof<string, nothing>, n: oneof<int, nothing>>".into(),
            ),
            fills: vec![
                nusage_model::Fill {
                    path: vec!["note".into()],
                    nullable: vec![],
                    tables: vec![],
                },
                nusage_model::Fill {
                    path: vec!["n".into()],
                    nullable: vec![],
                    tables: vec![],
                },
            ],
            conversions: vec![],
        };
        let dec = decode_document(json!({"id": 1}), &ref_shape).unwrap();
        assert_eq!(
            encode_document(&dec, &ref_shape, &ref_sib).unwrap(),
            json!({"id": 1})
        );
        let bad_sib = Value::test_record(nu_protocol::record! {
            "id" => Value::test_int(1),
            "n" => Value::test_filesize(1024),
        });
        assert!(encode_document(&bad_sib, &ref_shape, &ref_sib).is_err());

        // 2. Implicit `{"items": ...}` array without `"type": "array"` strips optional non-nullable nulls and checks leaves.
        let implicit_arr = json!({
            "items": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": {"type": "integer"},
                    "opt": {"type": "string"}
                }
            }
        });
        let implicit_shape = nusage_model::Shape {
            ty: nusage_model::NuType("table<id: int, opt: oneof<string, nothing>>".into()),
            fills: vec![nusage_model::Fill {
                path: vec!["opt".into()],
                nullable: vec![],
                tables: vec![],
            }],
            conversions: vec![],
        };
        let dec_arr = decode_document(json!([{"id": 1}]), &implicit_shape).unwrap();
        assert_eq!(
            encode_document(&dec_arr, &implicit_shape, &implicit_arr).unwrap(),
            json!([{"id": 1}])
        );
        let bad_arr = Value::test_list(vec![Value::test_record(nu_protocol::record! {
            "id" => Value::test_filesize(100),
        })]);
        assert!(encode_document(&bad_arr, &implicit_shape, &implicit_arr).is_err());

        // 3. Multi-branch `oneOf` rejects unconverted Nu leaves on the matching arm.
        let union_schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "n"],
                    "properties": {"kind": {"const": "plain"}, "n": {"type": "integer"}}
                },
                {
                    "type": "object",
                    "required": ["kind", "s"],
                    "properties": {"kind": {"const": "text"}, "s": {"type": "string"}}
                }
            ]
        });
        let union_shape = nusage_model::Shape {
            ty: nusage_model::NuType(
                "oneof<record<kind: string, n: int>, record<kind: string, s: string>>".into(),
            ),
            fills: vec![],
            conversions: vec![],
        };
        let bad_union = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("plain"),
            "n" => Value::test_filesize(4096),
        });
        assert!(encode_document(&bad_union, &union_shape, &union_schema).is_err());

        // 4. Discriminated `oneOf` with conversion on one branch only.
        let disc_schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "val"],
                    "properties": {
                        "kind": {"const": "time"},
                        "val": {"type": "string", "format": "date-time"}
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "val"],
                    "properties": {
                        "kind": {"const": "text"},
                        "val": {"type": "string"}
                    }
                }
            ]
        });
        let disc_shape = nusage_model::Shape {
            ty: nusage_model::NuType(
                "oneof<record<kind: string, val: datetime>, record<kind: string, val: string>>"
                    .into(),
            ),
            fills: vec![],
            conversions: vec![Conversion {
                path: vec!["val".into()],
                ty: "datetime".into(),
                unit: None,
                nullable: vec![],
                tables: vec![],
                steps: vec![
                    Step::When {
                        field: "kind".into(),
                        values: vec![json!("time")],
                    },
                    Step::Field {
                        name: "val".into(),
                        optional: false,
                    },
                ],
            }],
        };
        let dec_time = decode_document(
            json!({"kind": "time", "val": "2026-03-22T01:02:03Z"}),
            &disc_shape,
        )
        .unwrap();
        assert!(
            dec_time.as_record().unwrap()["val"].as_date().is_ok(),
            "{dec_time:?}"
        );
        assert_eq!(
            encode_document(&dec_time, &disc_shape, &disc_schema).unwrap(),
            json!({"kind": "time", "val": "2026-03-22T01:02:03+00:00"})
        );
        let dec_text =
            decode_document(json!({"kind": "text", "val": "hello"}), &disc_shape).unwrap();
        assert_eq!(
            dec_text.as_record().unwrap()["val"].as_str().unwrap(),
            "hello"
        );
        // Passing a datetime to the `text` arm is rejected as an unconverted leaf!
        let bad_disc = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("text"),
            "val" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
        });
        assert!(encode_document(&bad_disc, &disc_shape, &disc_schema).is_err());

        // 5. List of `base64url` and ISO 8601 `format: "duration"` round-trip cleanly.
        let new_conv_schema = json!({
            "type": "object",
            "required": ["blobs", "ttl"],
            "properties": {
                "blobs": {"type": "array", "items": {"type": "string", "contentEncoding": "base64url"}},
                "ttl": {"type": "string", "format": "duration"}
            }
        });
        let new_conv_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<blobs: list<binary>, ttl: duration>".into()),
            fills: vec![],
            conversions: vec![
                Conversion {
                    path: vec!["blobs".into()],
                    ty: "base64url".into(),
                    unit: None,
                    nullable: vec![],
                    tables: vec![],
                    steps: vec![
                        Step::Field {
                            name: "blobs".into(),
                            optional: false,
                        },
                        Step::Each { from: 0 },
                    ],
                },
                Conversion {
                    path: vec!["ttl".into()],
                    ty: "iso-duration".into(),
                    unit: None,
                    nullable: vec![],
                    tables: vec![],
                    steps: vec![],
                },
            ],
        };
        let dec_new = decode_document(
            json!({"blobs": ["-_8", "-_8="], "ttl": "P1DT2H3M4S"}),
            &new_conv_shape,
        )
        .unwrap();
        let rec = dec_new.as_record().unwrap();
        let blobs = rec["blobs"].as_list().unwrap();
        assert_eq!(blobs[0].as_binary().unwrap(), &[0xfb, 0xff]);
        assert_eq!(blobs[1].as_binary().unwrap(), &[0xfb, 0xff]);
        assert_eq!(
            rec["ttl"].as_duration().unwrap(),
            (86_400 + 7_200 + 180 + 4) * 1_000_000_000
        );
        assert_eq!(
            encode_document(&dec_new, &new_conv_shape, &new_conv_schema).unwrap(),
            json!({"blobs": ["-_8", "-_8"], "ttl": "P1DT2H3M4S"})
        );
    }

    #[test]
    fn encode_document_blocks_union_branch_bypass_and_reports_accurate_paths() {
        // Blocker 2a: `{n: 1ms}` must NOT bypass branch 1 via branch 2 (`additionalProperties: false`).
        let bypass_schema = json!({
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
        let bypass_shape = nushell_schema::shape_of(&bypass_schema).unwrap();
        let forged = Value::test_record(nu_protocol::record! {
            "n" => Value::test_duration(1_000_000),
        });
        let err = encode_document(&forged, &bypass_shape, &bypass_schema).unwrap_err();
        assert!(
            err.starts_with("n:") && err.contains("duration"),
            "expected error on `n`, got: {err}"
        );

        // An empty record validly matches branch 2.
        let empty = Value::test_record(nu_protocol::record! {});
        assert_eq!(
            encode_document(&empty, &bypass_shape, &bypass_schema).unwrap(),
            json!({})
        );

        // Blocker 2b: failed first candidate must not leak pushed segments onto `path` for subsequent
        // candidates (neither corrupting error paths nor breaking `converted_leaves` lookup).
        let path_schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "required": ["x", "y"],
                    "properties": {
                        "x": {"type": "integer"},
                        "y": {"type": "integer"}
                    }
                },
                {
                    "type": "object",
                    "required": ["x", "y"],
                    "properties": {
                        "x": {},
                        "y": {"type": "integer"}
                    }
                }
            ]
        });
        let path_shape = nushell_schema::shape_of(&path_schema).unwrap();
        let both_bad = Value::test_record(nu_protocol::record! {
            "x" => Value::test_duration(1_000_000),
            "y" => Value::test_duration(2_000_000),
        });
        let err = encode_document(&both_bad, &path_shape, &path_schema).unwrap_err();
        assert!(
            err.starts_with("x:") && !err.contains("x.y"),
            "expected clean path `x:` without leaked segment, got: {err}"
        );

        // Reverse branch order: branch 0 fails on `x` (pushing `x`), then branch 1 fails on `y` and
        // must report `y:` (not `x.y:`).
        let path_schema_rev = json!({
            "anyOf": [
                {
                    "type": "object",
                    "required": ["x", "y"],
                    "properties": {
                        "x": {"type": "integer"},
                        "y": {}
                    }
                },
                {
                    "type": "object",
                    "required": ["x", "y"],
                    "properties": {
                        "x": {},
                        "y": {"type": "integer"}
                    }
                }
            ]
        });
        // Here `{x: 1ms, y: 2ms}` fails branch 0 on `x` and branch 1 on `y`.
        // Verify when branch 0 fails on `x` and branch 1 passes (`y` is plain int), `encode_document` succeeds!
        let branch1_ok = Value::test_record(nu_protocol::record! {
            "x" => Value::test_duration(1_000_000),
            "y" => Value::test_int(2),
        });
        let rev_shape = nushell_schema::shape_of(&path_schema_rev).unwrap();
        assert_eq!(
            encode_document(&branch1_ok, &rev_shape, &path_schema_rev).unwrap(),
            json!({"x": 1_000_000, "y": 2})
        );

        // Nested object: branch 0 fails on `a.x` (leaking `a.x` if not truncated), and a later
        // sibling `b` outside the `anyOf` must still report `b:`, not `a.x.b:`.
        let sibling_leak_schema = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": {
                    "anyOf": [
                        {
                            "type": "object",
                            "required": ["x"],
                            "properties": {"x": {"type": "integer"}}
                        },
                        {
                            "type": "object",
                            "required": ["x"],
                            "properties": {"x": {}}
                        }
                    ]
                },
                "b": {"type": "integer"}
            }
        });
        let sibling_shape = nushell_schema::shape_of(&sibling_leak_schema).unwrap();
        let sibling_val = Value::test_record(nu_protocol::record! {
            "a" => Value::test_record(nu_protocol::record! {
                "x" => Value::test_duration(1_000_000),
            }),
            "b" => Value::test_duration(2_000_000),
        });
        let err = encode_document(&sibling_val, &sibling_shape, &sibling_leak_schema).unwrap_err();
        assert!(
            err.starts_with("b:") && !err.contains("a.x"),
            "expected clean path `b:` after earlier union candidate failure, got: {err}"
        );
    }

    #[test]
    fn converted_enum_and_const_round_trip_validates_against_schema() {
        // Blocker 7: `decode -> encode -> Schema::is_valid` via derived shapes for converted
        // `enum`/`const` literals (`"Z"` UTC timestamps, padded `base64url`, ISO durations).
        let cases: Vec<(serde_json::Value, serde_json::Value)> = vec![
            (
                json!({"type": "string", "format": "date-time", "const": "2026-01-01T00:00:00Z"}),
                json!("2026-01-01T00:00:00Z"),
            ),
            (
                json!({"type": "string", "format": "date-time", "enum": ["2026-01-01T00:00:00Z", "2026-06-01T12:30:00Z"]}),
                json!("2026-01-01T00:00:00Z"),
            ),
            (
                json!({"type": ["string", "null"], "format": "date-time", "enum": ["2026-01-01T00:00:00Z", null]}),
                json!("2026-01-01T00:00:00Z"),
            ),
            (
                json!({"type": ["string", "null"], "format": "date-time", "enum": ["2026-01-01T00:00:00Z", null]}),
                json!(null),
            ),
            (
                json!({"type": "string", "contentEncoding": "base64url", "const": "-_8="}),
                json!("-_8="),
            ),
            (
                json!({"type": "string", "contentEncoding": "base64url", "enum": ["AQ==", "-_8="]}),
                json!("AQ=="),
            ),
            (
                json!({"type": "string", "format": "duration", "enum": ["PT60S", "P7D"]}),
                json!("PT60S"),
            ),
            (
                json!({"type": "string", "format": "duration", "enum": ["PT60S", "P7D"]}),
                json!("P7D"),
            ),
            (
                json!({
                    "type": "object",
                    "required": ["at", "sig"],
                    "properties": {
                        "at": {"type": "string", "format": "date-time", "const": "2026-01-01T00:00:00Z"},
                        "sig": {"type": "string", "contentEncoding": "base64url", "const": "-_8="}
                    }
                }),
                json!({"at": "2026-01-01T00:00:00Z", "sig": "-_8="}),
            ),
            (
                json!({
                    "oneOf": [
                        {
                            "type": "object",
                            "required": ["kind", "at"],
                            "properties": {
                                "kind": {"const": "epoch"},
                                "at": {"type": "string", "format": "date-time", "const": "2026-01-01T00:00:00Z"}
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
                }),
                json!({"kind": "epoch", "at": "2026-01-01T00:00:00Z"}),
            ),
        ];

        for (schema_json, wire) in cases {
            let validator = nushell_schema::validate::Schema::new(&schema_json).unwrap();
            assert!(validator.is_valid(&wire), "input should be valid: {wire}");
            let shape = nushell_schema::shape_of(&schema_json).unwrap();
            let decoded = decode_document(wire.clone(), &shape).unwrap();
            let encoded = encode_document(&decoded, &shape, &schema_json).unwrap();
            assert_eq!(encoded, wire, "round-trip mismatch for {schema_json}");
            assert!(
                validator.is_valid(&encoded),
                "round-trip failed validation: {encoded} vs {schema_json}"
            );
        }

        // Same UTC instant with a different offset still matches `"2026-01-01T00:00:00Z"`, while a
        // different instant fails schema validation as expected.
        let dt_schema =
            json!({"type": "string", "format": "date-time", "const": "2026-01-01T00:00:00Z"});
        let dt_shape = nushell_schema::shape_of(&dt_schema).unwrap();
        let dt_validator = nushell_schema::validate::Schema::new(&dt_schema).unwrap();
        let same_instant = Value::date(
            "2026-01-01T02:00:00+02:00".parse().unwrap(),
            Span::test_data(),
        );
        let encoded_same = encode_document(&same_instant, &dt_shape, &dt_schema).unwrap();
        assert_eq!(encoded_same, json!("2026-01-01T00:00:00Z"));
        assert!(dt_validator.is_valid(&encoded_same));

        let other_instant = Value::date("2026-01-02T00:00:00Z".parse().unwrap(), Span::test_data());
        let encoded_other = encode_document(&other_instant, &dt_shape, &dt_schema).unwrap();
        assert!(!dt_validator.is_valid(&encoded_other));
    }
}
