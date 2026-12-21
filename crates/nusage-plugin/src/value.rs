//! Values across the boundary: a JSON document as the value a command returns, and a value as the JSON document a schema is held to.
//! JSON is what the CLI reads and writes, so a plugin that answers as the CLI does meets it here.

use std::collections::{BTreeMap, HashMap, HashSet};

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

/// Verify that raw JSON text contains no numeric literal that loses precision or overflows when decoded into Nushell (`i64` for pure integers, IEEE-754 `f64` for decimal/exponent spellings):
///
/// - Pure integer tokens (no `.` or `e`/`E`) must fit in `i64::MIN..=i64::MAX`.
/// - Decimal/exponent tokens representing exact mathematical integers (`e >= 0` after normalizing `±d * 10^e` with stripped leading/trailing zeros) must be bit-for-bit representable in finite IEEE-754 `f64` (`odd_part(d) * 5^e < 2^53` and finite).
/// - Decimal/exponent tokens with a nonzero fractional part (`e < 0`) must parse to a finite `f64` that retains a nonzero fractional part (`f.fract() != 0.0`), rejecting silent rounding onto an integer (e.g., `9007199254740992.5 -> 9007199254740992.0`) or underflow to `0.0` (e.g., `1e-400`).
pub fn check_raw_json_integers(raw: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                if bytes[i] == b'-' {
                    i += 1;
                }
                let digits_start = i;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i > digits_start {
                    let is_float = i < len && matches!(bytes[i], b'.' | b'e' | b'E');
                    if is_float {
                        if i < len && bytes[i] == b'.' {
                            i += 1;
                            while i < len && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                        }
                        if i < len && matches!(bytes[i], b'e' | b'E') {
                            i += 1;
                            if i < len && matches!(bytes[i], b'+' | b'-') {
                                i += 1;
                            }
                            while i < len && bytes[i].is_ascii_digit() {
                                i += 1;
                            }
                        }
                        check_json_float_token(&raw[start..i])?;
                    } else if i - digits_start >= 19 {
                        let tok = &raw[start..i];
                        if tok.parse::<i64>().is_err() {
                            return Err(format!(
                                "JSON integer `{tok}` is outside Nushell's exact 64-bit signed integer range"
                            ));
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn check_json_float_token(tok: &str) -> Result<(), String> {
    const MAX_EXACT_F64_ODD: u64 = 9_007_199_254_740_991; // 2^53 - 1
    let f = tok
        .parse::<f64>()
        .map_err(|_| format!("JSON number `{tok}` cannot be represented as IEEE-754 float64"))?;
    if !f.is_finite() {
        return Err(format!("JSON number `{tok}` overflows IEEE-754 float64"));
    }
    let body = tok.strip_prefix('-').unwrap_or(tok);
    let (mantissa, exp_opt) = match body.find(['e', 'E']) {
        Some(pos) => (&body[..pos], Some(&body[pos + 1..])),
        None => (body, None),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((int_p, frac_p)) => (int_p, frac_p),
        None => (mantissa, ""),
    };
    let mut digits = Vec::with_capacity(int_part.len() + frac_part.len());
    digits.extend_from_slice(int_part.as_bytes());
    digits.extend_from_slice(frac_part.as_bytes());
    let first_nonzero = digits.iter().position(|&b| b != b'0');
    let Some(first_nz) = first_nonzero else {
        // Exact mathematical zero (`0.0`, `-0.0`, `0e400`, ...).
        return Ok(());
    };
    let last_nonzero = digits
        .iter()
        .rposition(|&b| b != b'0')
        .expect("at least one nonzero digit");
    let trailing_zeros = (digits.len() - 1 - last_nonzero) as i128;
    let mut significant = digits[first_nz..=last_nonzero].to_vec();

    let raw_exp: i128 = match exp_opt {
        None => 0,
        Some(exp_str) => {
            let neg_exp = exp_str.starts_with('-');
            let abs_str = exp_str
                .trim_start_matches(['+', '-'])
                .trim_start_matches('0');
            if abs_str.is_empty() {
                0
            } else {
                let mag = abs_str.parse::<i128>().unwrap_or(1_000_000_000_000);
                if neg_exp { -mag } else { mag }
            }
        }
    };
    let exp = raw_exp
        .saturating_sub(frac_part.len() as i128)
        .saturating_add(trailing_zeros);

    if exp < 0 {
        if f.fract() == 0.0 {
            return Err(format!(
                "JSON number `{tok}` loses fractional precision in IEEE-754 float64"
            ));
        }
        return Ok(());
    }

    // Exact mathematical integer written with `.` or `e`/`E`: `significant * 10^exp`.
    // `5^23 = 11_920_928_955_078_125 > 2^53 - 1`, so `exp > 22` is never exact in `f64`.
    if exp > 22 {
        return Err(format!(
            "JSON number `{tok}` loses integer precision in IEEE-754 float64"
        ));
    }
    while let Some(&last) = significant.last()
        && (last - b'0').is_multiple_of(2)
    {
        let mut carry = 0u8;
        let mut write = 0usize;
        for read in 0..significant.len() {
            let v = carry * 10 + (significant[read] - b'0');
            let q = v / 2;
            carry = v % 2;
            if write > 0 || q > 0 {
                significant[write] = b'0' + q;
                write += 1;
            }
        }
        significant.truncate(write);
    }
    if significant.len() > 16 {
        return Err(format!(
            "JSON number `{tok}` loses integer precision in IEEE-754 float64"
        ));
    }
    let mut odd_part = 0u64;
    for &b in &significant {
        odd_part = odd_part * 10 + u64::from(b - b'0');
    }
    let pow5 = 5u64.pow(exp as u32);
    if odd_part
        .checked_mul(pow5)
        .is_none_or(|prod| prod > MAX_EXACT_F64_ODD)
    {
        return Err(format!(
            "JSON number `{tok}` loses integer precision in IEEE-754 float64"
        ));
    }
    Ok(())
}

/// Reject any `serde_json::Value` integer outside `i64` range (`u64 > i64::MAX`) so decoding never silently casts distinct large unsigned integers onto the same IEEE-754 `f64`.
fn check_json_exact_integers(json: &serde_json::Value) -> Result<(), String> {
    match json {
        serde_json::Value::Number(n) => {
            if n.is_u64() && !n.is_i64() {
                return Err(format!(
                    "JSON integer `{n}` is outside Nushell's exact 64-bit signed integer range"
                ));
            }
            Ok(())
        }
        serde_json::Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                check_json_exact_integers(item).map_err(|e| format!("[{i}]: {e}"))?;
            }
            Ok(())
        }
        serde_json::Value::Object(fields) => {
            for (k, v) in fields {
                check_json_exact_integers(v).map_err(|e| format!("{k}: {e}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Restore a saved field using the handler's declared type, including repeated values.
pub fn decode_binding(json: serde_json::Value, ty: &Type) -> Result<Value, String> {
    check_json_exact_integers(&json)?;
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
    check_json_exact_integers(&json)?;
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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

type ConvertedLeaves = BTreeMap<Vec<ConcreteSegment>, (String, Option<String>)>;

/// Encode a native Nushell value back into the JSON wire document a schema validates.
///
/// Reverses [`decode_document`]: converts `datetime`, `duration`, `filesize`, and `binary` leaves according to `shape.conversions`, omits synthetic `null` entries for optional properties whose subschema rejects `null`, restores matching schema `enum`/`const` literals against the provisional wire JSON document, and rejects non-JSON Nu leaf types unless authorized by the exact schema branches that validate the encoded JSON document.
pub fn encode_document(
    value: &Value,
    shape: &nusage_model::Shape,
    schema: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut validator = nushell_schema::validate::SubschemaValidator::new(schema)
        .map_err(|e| format!("failed to compile schema validator: {e}"))?;
    let mut doc = to_json(value).map_err(|e| e.to_string())?;
    let mut converted_leaves: ConvertedLeaves = BTreeMap::new();
    let mut converted_order: Vec<Vec<ConcreteSegment>> = Vec::new();
    let mut cur_path = Vec::new();

    // Phase 1: encode all converted leaves into the provisional wire JSON document.
    for conversion in &shape.conversions {
        if conversion.ty == "int" {
            continue;
        }
        cur_path.clear();
        if conversion.steps.is_empty() {
            encode_conversion(
                value,
                &mut doc,
                schema,
                conversion,
                0,
                &conversion.tables,
                &mut cur_path,
                &mut converted_leaves,
                &mut converted_order,
            )?;
        } else {
            encode_steps(
                value,
                &mut doc,
                schema,
                &conversion.steps,
                &conversion.ty,
                conversion.unit.as_deref(),
                &mut cur_path,
                &mut converted_leaves,
                &mut converted_order,
            )?;
        }
    }

    // Phase 1a: fail closed on any native Nu-only leaf (`duration`, `filesize`, `datetime`,
    // `binary`) that was not converted by an applicable schema conversion, so raw `to_json`
    // serialization (raw nanoseconds/bytes/RFC3339/byte-arrays) can never bypass schema bounds or
    // influence conditionals and literal restoration.
    cur_path.clear();
    if let Some((leaf_path, leaf_ty)) =
        first_unconverted_nu_leaf(value, &converted_leaves, &mut cur_path)
    {
        return Err(format!(
            "{}: expected plain JSON value, got {leaf_ty}",
            format_concrete_path(&leaf_path)
        ));
    }

    // Phase 1b: strip synthetic `null` entries for optional properties whose subschema rejects `null`.
    for fill in shape.fills.iter().rev() {
        if !subschema_allows_null(
            schema,
            &SchemaNode::root(schema),
            &fill.path,
            &mut validator,
        )? {
            strip_null(&mut doc, &fill.path);
        }
    }

    // Collect remaining synthetic optional-null fill paths still present in the provisional doc.
    let mut null_paths_ordered: Vec<Vec<ConcreteSegment>> = Vec::new();
    let mut prefix = Vec::new();
    for fill in shape.fills.iter().rev() {
        prefix.clear();
        collect_null_fill_paths(&doc, &fill.path, &mut prefix, &mut null_paths_ordered);
    }
    let synthetic_null_paths: HashSet<Vec<ConcreteSegment>> =
        null_paths_ordered.iter().cloned().collect();

    let has_container_literals = schema_has_container_literals(schema);
    let has_any_literals = has_container_literals || schema_has_any_literals(schema);
    let base_doc = if !null_paths_ordered.is_empty() {
        Some(doc.clone())
    } else {
        None
    };

    // Phase 2: restore container and leaf `enum`/`const` literals against the provisional wire
    // JSON document until the document validates, reaches a fixed point, or repeats a prior state.
    let is_valid = restore_literals(
        schema,
        value,
        &mut doc,
        &converted_leaves,
        &converted_order,
        &synthetic_null_paths,
        has_container_literals,
        has_any_literals,
        &mut validator,
    )?;

    // Phase 2b: when the document is still invalid and carries synthetic optional `null` fills,
    // jointly evaluate stripping subsets of synthetic optional `null` keys together with literal
    // restoration so stripping a synthetic `null` that triggered an `if: {required: [...]}` branch
    // or violated `maxProperties` allows the active branch's literals to restore cleanly.
    if !is_valid && let Some(base) = base_doc {
        let _ = strip_invalid_optional_nulls_with_restore(
            schema,
            value,
            &base,
            &mut doc,
            &null_paths_ordered,
            &converted_leaves,
            &converted_order,
            &synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            &mut validator,
        )?;
    }

    // Phase 3: audit leaf authorizations top-down without cross-child Cartesian blowup.
    cur_path.clear();
    let root_pending = [(SchemaNode::root(schema), Vec::new())];
    match audit_at_path(
        value,
        &doc,
        schema,
        PathAuditState::default(),
        &root_pending,
        &converted_leaves,
        &mut cur_path,
        &mut validator,
    )? {
        AuditOutcome::Ok { .. } => Ok(doc),
        AuditOutcome::Fail { err, .. } => Err(err),
    }
}

fn record_converted_leaf(
    cur_path: &[ConcreteSegment],
    ty: &str,
    unit: Option<&str>,
    converted: &mut ConvertedLeaves,
    order: &mut Vec<Vec<ConcreteSegment>>,
) {
    let key = cur_path.to_vec();
    if !converted.contains_key(&key) {
        order.push(key.clone());
    }
    converted.insert(key, (ty.to_string(), unit.map(str::to_string)));
}

#[allow(clippy::too_many_arguments)]
fn encode_conversion(
    nu_val: &Value,
    json_val: &mut serde_json::Value,
    schema: &serde_json::Value,
    c: &Conversion,
    depth: usize,
    rows: &[usize],
    cur_path: &mut Vec<ConcreteSegment>,
    converted: &mut ConvertedLeaves,
    order: &mut Vec<Vec<ConcreteSegment>>,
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
            let require_integer = schema_path_requires_integer(schema, cur_path)?;
            *json_val = encode_leaf(nu_val, &c.ty, c.unit.as_deref(), require_integer)?;
            record_converted_leaf(cur_path, &c.ty, c.unit.as_deref(), converted, order);
            return Ok(());
        };
        if let serde_json::Value::Array(items) = json_val {
            for (i, (row, item)) in vals.iter().zip(items.iter_mut()).enumerate() {
                cur_path.push(ConcreteSegment::Index(i));
                let res = encode_conversion(
                    row, item, schema, c, depth, next, cur_path, converted, order,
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
                schema,
                c,
                depth + 1,
                rows,
                cur_path,
                converted,
                order,
            );
            cur_path.pop();
            res.map_err(|e| format!("{key}: {e}"))?;
        }
    } else {
        let require_integer = schema_path_requires_integer(schema, cur_path)?;
        *json_val = encode_leaf(nu_val, &c.ty, c.unit.as_deref(), require_integer)?;
        record_converted_leaf(cur_path, &c.ty, c.unit.as_deref(), converted, order);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_steps(
    nu_val: &Value,
    json_val: &mut serde_json::Value,
    schema: &serde_json::Value,
    steps: &[Step],
    ty: &str,
    unit: Option<&str>,
    cur_path: &mut Vec<ConcreteSegment>,
    converted: &mut ConvertedLeaves,
    order: &mut Vec<Vec<ConcreteSegment>>,
) -> Result<(), String> {
    let Some((step, rest)) = steps.split_first() else {
        if nu_val.is_nothing() {
            *json_val = serde_json::Value::Null;
            return Ok(());
        }
        let require_integer = schema_path_requires_integer(schema, cur_path)?;
        *json_val = encode_leaf(nu_val, ty, unit, require_integer)?;
        record_converted_leaf(cur_path, ty, unit, converted, order);
        return Ok(());
    };
    if nu_val.is_nothing() {
        *json_val = serde_json::Value::Null;
        return Ok(());
    }
    match step {
        Step::IfNotNull => encode_steps(
            nu_val, json_val, schema, rest, ty, unit, cur_path, converted, order,
        ),
        Step::Field { name, .. } => {
            if let Value::Record { val, .. } = nu_val
                && let Some(field) = val.get(name)
                && let serde_json::Value::Object(fields) = json_val
                && let Some(json_field) = fields.get_mut(name)
            {
                cur_path.push(ConcreteSegment::Field(name.clone()));
                let res = encode_steps(
                    field, json_field, schema, rest, ty, unit, cur_path, converted, order,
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
                        row, item, schema, rest, ty, unit, cur_path, converted, order,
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
                    row, item, schema, rest, ty, unit, cur_path, converted, order,
                );
                cur_path.pop();
                res.map_err(|e| format!("[{index}]: {e}"))?;
            }
            Ok(())
        }
        Step::Values {
            exclude,
            exclude_patterns,
        } => {
            if let Value::Record { val, .. } = nu_val
                && let serde_json::Value::Object(fields) = json_val
            {
                for (key, field) in val.iter() {
                    if exclude.iter().any(|fixed| fixed == key) {
                        continue;
                    }
                    let mut excluded_by_pat = false;
                    for pat in exclude_patterns {
                        if pattern_matches(pat, key)? {
                            excluded_by_pat = true;
                            break;
                        }
                    }
                    if excluded_by_pat {
                        continue;
                    }
                    if let Some(json_field) = fields.get_mut(key) {
                        cur_path.push(ConcreteSegment::Field(key.clone()));
                        let res = encode_steps(
                            field, json_field, schema, rest, ty, unit, cur_path, converted, order,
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
                    nu_val, json_val, schema, rest, ty, unit, cur_path, converted, order,
                )?;
            }
            Ok(())
        }
    }
}

fn nu_at_path<'a>(mut cur: &'a Value, path: &[ConcreteSegment]) -> Option<&'a Value> {
    for seg in path {
        cur = match (seg, cur) {
            (ConcreteSegment::Field(k), Value::Record { val, .. }) => val.get(k)?,
            (ConcreteSegment::Index(i), Value::List { vals, .. }) => vals.get(*i)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn doc_at_path<'a>(
    mut cur: &'a serde_json::Value,
    path: &[ConcreteSegment],
) -> Option<&'a serde_json::Value> {
    for seg in path {
        cur = match (seg, cur) {
            (ConcreteSegment::Field(k), serde_json::Value::Object(map)) => map.get(k)?,
            (ConcreteSegment::Index(i), serde_json::Value::Array(arr)) => arr.get(*i)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn doc_at_path_mut<'a>(
    mut cur: &'a mut serde_json::Value,
    path: &[ConcreteSegment],
) -> Option<&'a mut serde_json::Value> {
    for seg in path {
        cur = match (seg, cur) {
            (ConcreteSegment::Field(k), serde_json::Value::Object(map)) => map.get_mut(k)?,
            (ConcreteSegment::Index(i), serde_json::Value::Array(arr)) => arr.get_mut(*i)?,
            _ => return None,
        };
    }
    Some(cur)
}

#[derive(Clone, PartialEq, Eq)]
struct CondGuard {
    prefix_len: usize,
    pointer: String,
    expected: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LiteralReach {
    Unconditional,
    ActiveConditional,
    FallbackConditional,
    Union,
}

struct LiteralCandidate {
    lit: serde_json::Value,
    exact: bool,
    source_leaf_ptr: Option<String>,
    guards: Vec<CondGuard>,
}

struct LiteralCollection {
    unconditional_leaf_ptrs: Vec<String>,
    guarded_leaf_ptrs: Vec<(Vec<CondGuard>, String)>,
    candidates: Vec<LiteralCandidate>,
    saw_guarded_revisit: bool,
    saw_union: bool,
    saw_conditional: bool,
}

fn schema_has_container_literals(schema: &serde_json::Value) -> bool {
    match schema {
        serde_json::Value::Object(map) => {
            if map
                .get("const")
                .is_some_and(|v| v.is_object() || v.is_array())
            {
                return true;
            }
            if map
                .get("enum")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|v| v.is_object() || v.is_array()))
            {
                return true;
            }
            map.values().any(schema_has_container_literals)
        }
        serde_json::Value::Array(arr) => arr.iter().any(schema_has_container_literals),
        _ => false,
    }
}

fn schema_has_any_literals(schema: &serde_json::Value) -> bool {
    match schema {
        serde_json::Value::Object(map) => {
            if map.contains_key("const")
                || map
                    .get("enum")
                    .and_then(|v| v.as_array())
                    .is_some_and(|arr| !arr.is_empty())
            {
                return true;
            }
            map.values().any(schema_has_any_literals)
        }
        serde_json::Value::Array(arr) => arr.iter().any(schema_has_any_literals),
        _ => false,
    }
}

/// Restore container-level and leaf-level schema `const`/`enum` literals (and valid alternate wire spellings when canonical encoding fails validation) until the document validates, reaches a fixed point, or repeats a previously seen state.
#[allow(clippy::too_many_arguments)]
fn restore_literals(
    schema: &serde_json::Value,
    value: &Value,
    doc: &mut serde_json::Value,
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    has_container_literals: bool,
    has_any_literals: bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    let has_alt_spellings = !converted_order.is_empty()
        && converted_leaves_have_alternate_spellings(value, converted_leaves, converted_order);
    if (!has_any_literals && !has_alt_spellings)
        || (converted_order.is_empty() && !has_container_literals)
    {
        return validator
            .is_valid("", doc)
            .map_err(|e| format!("failed to validate document: {e}"));
    }
    if (converted_order.is_empty() || !has_any_literals)
        && validator
            .is_valid("", doc)
            .map_err(|e| format!("failed to validate document: {e}"))?
    {
        return Ok(true);
    }
    let max_passes = converted_order.len().saturating_mul(2).saturating_add(4);
    let mut seen_docs: Option<HashSet<String>> = None;
    for _ in 0..max_passes {
        let mut changed = false;
        if has_container_literals
            && restore_container_literals_pass(
                schema,
                value,
                doc,
                converted_leaves,
                synthetic_null_paths,
                validator,
            )?
        {
            changed = true;
            if validator
                .is_valid("", doc)
                .map_err(|e| format!("failed to validate document: {e}"))?
            {
                return Ok(true);
            }
        }
        if !converted_order.is_empty()
            && restore_correlated_literals_pass(
                schema,
                value,
                doc,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                validator,
            )?
        {
            changed = true;
            if validator
                .is_valid("", doc)
                .map_err(|e| format!("failed to validate document: {e}"))?
            {
                return Ok(true);
            }
        }
        for leaf_path in converted_order {
            let Some((ty, unit)) = converted_leaves.get(leaf_path) else {
                continue;
            };
            let Some(leaf_nu) = nu_at_path(value, leaf_path) else {
                continue;
            };
            if leaf_nu.is_nothing() {
                continue;
            }
            if let Some(literal) = select_allowed_literal(
                schema,
                value,
                doc,
                leaf_path,
                leaf_nu,
                ty,
                unit.as_deref(),
                converted_leaves,
                synthetic_null_paths,
                validator,
            )? && let Some(slot) = doc_at_path_mut(doc, leaf_path)
                && *slot != literal
            {
                *slot = literal;
                changed = true;
            }
        }
        let valid_now = validator
            .is_valid("", doc)
            .map_err(|e| format!("failed to validate document: {e}"))?;
        if valid_now {
            return Ok(true);
        }
        if !changed {
            return Ok(false);
        }
        if !seen_docs
            .get_or_insert_with(HashSet::new)
            .insert(canonical(doc))
        {
            return Ok(false);
        }
    }
    validator
        .is_valid("", doc)
        .map_err(|e| format!("failed to validate document: {e}"))
}

#[derive(Clone, PartialEq, Eq)]
struct ContainerCondGuard {
    path: Vec<ConcreteSegment>,
    pointer: String,
    expected: bool,
}

struct ContainerCandidate {
    path: Vec<ConcreteSegment>,
    lit: serde_json::Value,
    exact: bool,
    source_ptr: String,
    guards: Vec<ContainerCondGuard>,
}

struct ContainerCollection {
    unconditional_ptrs: BTreeMap<Vec<ConcreteSegment>, Vec<String>>,
    guarded_ptrs: BTreeMap<Vec<ConcreteSegment>, Vec<(Vec<ContainerCondGuard>, String)>>,
    candidates: Vec<ContainerCandidate>,
    saw_guarded_revisit: bool,
    saw_conditional: bool,
}

/// Check whether candidate JSON literal `cand` at `cur_path` matches `nu_val` under decoded native equivalence for converted leaves, exact equality for plain leaves, and omission of synthetic optional `null` fills in `synthetic_null_paths`.
fn literal_subtree_matches_native(
    cand: &serde_json::Value,
    nu_val: &Value,
    cur_path: &mut Vec<ConcreteSegment>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
) -> Option<bool> {
    if let Some((ty, unit)) = converted_leaves.get(cur_path.as_slice()) {
        if nu_val.is_nothing() {
            return cand.is_null().then_some(true);
        }
        return literal_matches_native(cand, nu_val, ty, unit.as_deref());
    }
    match (cand, nu_val) {
        (serde_json::Value::Object(cand_map), Value::Record { val: nu_rec, .. }) => {
            let mut all_exact = true;
            for (k, cand_v) in cand_map {
                let nu_child = nu_rec.get(k)?;
                cur_path.push(ConcreteSegment::Field(k.clone()));
                let child_match = literal_subtree_matches_native(
                    cand_v,
                    nu_child,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                );
                cur_path.pop();
                all_exact &= child_match?;
            }
            for (k, nu_child) in nu_rec.iter() {
                if cand_map.contains_key(k) {
                    continue;
                }
                if !nu_child.is_nothing() {
                    return None;
                }
                cur_path.push(ConcreteSegment::Field(k.clone()));
                let is_synthetic = synthetic_null_paths.contains(cur_path.as_slice());
                cur_path.pop();
                if !is_synthetic {
                    return None;
                }
            }
            Some(all_exact)
        }
        (serde_json::Value::Array(cand_arr), Value::List { vals: nu_list, .. }) => {
            if cand_arr.len() != nu_list.len() {
                return None;
            }
            let mut all_exact = true;
            for (i, (cand_item, nu_item)) in cand_arr.iter().zip(nu_list.iter()).enumerate() {
                cur_path.push(ConcreteSegment::Index(i));
                let item_match = literal_subtree_matches_native(
                    cand_item,
                    nu_item,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                );
                cur_path.pop();
                all_exact &= item_match?;
            }
            Some(all_exact)
        }
        _ => nu_value_matches_json(nu_val, cand).then_some(true),
    }
}

/// Atomically match and adopt container-level `const`/`enum` object and array literals against the native Nu value so sibling converted leaves and exact synthetic-null subsets restore together.
fn restore_container_literals_pass(
    root: &serde_json::Value,
    value: &Value,
    root_doc: &mut serde_json::Value,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if !matches!(value, Value::Record { .. } | Value::List { .. }) {
        return Ok(false);
    }
    if validator
        .is_valid("", root_doc)
        .map_err(|e| format!("failed to validate document: {e}"))?
    {
        return Ok(false);
    }
    let root_node = SchemaNode::root(root);
    let mut collected = collect_container_candidates(
        root,
        &root_node,
        value,
        root_doc,
        converted_leaves,
        synthetic_null_paths,
        None,
    )?;
    if collected.candidates.is_empty() && !collected.saw_guarded_revisit {
        return Ok(false);
    }
    if collected.saw_guarded_revisit || collected.saw_conditional {
        collected = collect_container_candidates(
            root,
            &root_node,
            value,
            root_doc,
            converted_leaves,
            synthetic_null_paths,
            Some(validator),
        )?;
        if collected.candidates.is_empty() {
            return Ok(false);
        }
    }

    let mut by_path: BTreeMap<Vec<ConcreteSegment>, Vec<ContainerCandidate>> = BTreeMap::new();
    for cand in collected.candidates {
        by_path.entry(cand.path.clone()).or_default().push(cand);
    }

    let mut changed = false;
    for (path, cands) in by_path {
        if validator
            .is_valid("", root_doc)
            .map_err(|e| format!("failed to validate document: {e}"))?
        {
            break;
        }
        let uncond_ptrs = collected
            .unconditional_ptrs
            .get(&path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let guarded_ptrs = collected
            .guarded_ptrs
            .get(&path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut best: Option<((bool, bool, bool), serde_json::Value)> = None;
        for cand in cands {
            let mut satisfies_container = true;
            for ptr in uncond_ptrs {
                if !validator
                    .is_valid(ptr, &cand.lit)
                    .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
                {
                    satisfies_container = false;
                    break;
                }
            }
            if !satisfies_container {
                continue;
            }
            if !validator
                .is_valid(&cand.source_ptr, &cand.lit)
                .map_err(|e| {
                    format!(
                        "failed to validate literal against `{}`: {e}",
                        cand.source_ptr
                    )
                })?
            {
                continue;
            }

            let mut saved = cand.lit.clone();
            let swapped = if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                std::mem::swap(slot, &mut saved);
                true
            } else {
                false
            };
            let eval_res = (|| -> Result<(bool, bool, bool), String> {
                for guard in &cand.guards {
                    let Some(guard_doc) = doc_at_path(root_doc, &guard.path) else {
                        return Ok((false, false, false));
                    };
                    let ok = validator.is_valid(&guard.pointer, guard_doc).map_err(|e| {
                        format!(
                            "failed to validate conditional guard `{}`: {e}",
                            guard.pointer
                        )
                    })?;
                    if ok != guard.expected {
                        return Ok((false, false, false));
                    }
                }
                let full_valid = validator
                    .is_valid("", root_doc)
                    .map_err(|e| format!("failed to validate candidate document: {e}"))?;
                let active_guarded_ok = if full_valid {
                    true
                } else {
                    let mut ok_all = true;
                    for (container_guards, ptr) in guarded_ptrs {
                        let mut guards_hold = true;
                        for g in container_guards {
                            let Some(g_doc) = doc_at_path(root_doc, &g.path) else {
                                guards_hold = false;
                                break;
                            };
                            let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                                format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                            })?;
                            if cond != g.expected {
                                guards_hold = false;
                                break;
                            }
                        }
                        if guards_hold
                            && !validator.is_valid(ptr, &cand.lit).map_err(|e| {
                                format!("failed to validate literal against `{ptr}`: {e}")
                            })?
                        {
                            ok_all = false;
                            break;
                        }
                    }
                    ok_all
                };
                Ok((true, full_valid, active_guarded_ok))
            })();
            if swapped && let Some(slot) = doc_at_path_mut(root_doc, &path) {
                std::mem::swap(slot, &mut saved);
            }
            let (guards_ok, full_valid, active_guarded_ok) = eval_res?;
            if !guards_ok {
                continue;
            }
            let score = (full_valid, active_guarded_ok, cand.exact);
            if score == (true, true, true) {
                best = Some((score, cand.lit));
                break;
            }
            if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
                best = Some((score, cand.lit));
            }
        }
        if let Some((_, best_lit)) = best
            && let Some(slot) = doc_at_path_mut(root_doc, &path)
            && *slot != best_lit
        {
            *slot = best_lit;
            changed = true;
            if validator
                .is_valid("", root_doc)
                .map_err(|e| format!("failed to validate document: {e}"))?
            {
                return Ok(true);
            }
        }
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn collect_container_candidates<'a>(
    root: &'a serde_json::Value,
    root_node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &serde_json::Value,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    mut validator: Option<&mut nushell_schema::validate::SubschemaValidator>,
) -> Result<ContainerCollection, String> {
    let mut out = ContainerCollection {
        unconditional_ptrs: BTreeMap::new(),
        guarded_ptrs: BTreeMap::new(),
        candidates: Vec::new(),
        saw_guarded_revisit: false,
        saw_conditional: false,
    };
    let mut cur_path = Vec::new();
    let mut guards = Vec::new();
    let mut active_stack = HashSet::new();
    let mut visited = HashSet::new();
    let mut cond_cache = HashMap::new();
    collect_container_candidates_inner(
        root,
        root_node,
        value,
        value,
        root_doc,
        &mut cur_path,
        converted_leaves,
        synthetic_null_paths,
        LiteralReach::Unconditional,
        &mut guards,
        &mut active_stack,
        &mut visited,
        &mut cond_cache,
        &mut validator,
        &mut out,
    )?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_container_candidates_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    root_value: &Value,
    cur_nu: &Value,
    root_doc: &serde_json::Value,
    cur_path: &mut Vec<ConcreteSegment>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    reach: LiteralReach,
    guards: &mut Vec<ContainerCondGuard>,
    active_stack: &mut HashSet<(Vec<ConcreteSegment>, String)>,
    visited: &mut HashSet<(Vec<ConcreteSegment>, String, LiteralReach)>,
    cond_cache: &mut HashMap<(Vec<ConcreteSegment>, String), bool>,
    validator: &mut Option<&mut nushell_schema::validate::SubschemaValidator>,
    out: &mut ContainerCollection,
) -> Result<(), String> {
    if matches!(node.value, serde_json::Value::Bool(false)) && reach == LiteralReach::Unconditional
    {
        let entry = out.unconditional_ptrs.entry(cur_path.clone()).or_default();
        if !entry.contains(&node.pointer) {
            entry.push(node.pointer.clone());
        }
        return Ok(());
    }
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    let stack_key = (cur_path.clone(), node.pointer.clone());
    if !visited.insert((cur_path.clone(), node.pointer.clone(), reach)) {
        if !guards.is_empty() && !active_stack.contains(&stack_key) {
            out.saw_guarded_revisit = true;
        }
        return Ok(());
    }
    active_stack.insert(stack_key.clone());

    let res = (|| -> Result<(), String> {
        let active_res = if embedded_resource_id(obj).is_some() {
            node.pointer.as_str()
        } else {
            node.resource_ptr.as_str()
        };

        if reach == LiteralReach::Unconditional && !obj.is_empty() {
            let entry = out.unconditional_ptrs.entry(cur_path.clone()).or_default();
            if !entry.contains(&node.pointer) {
                entry.push(node.pointer.clone());
            }
        } else if matches!(
            reach,
            LiteralReach::ActiveConditional | LiteralReach::FallbackConditional
        ) && !obj.is_empty()
        {
            out.guarded_ptrs
                .entry(cur_path.clone())
                .or_default()
                .push((guards.clone(), node.pointer.clone()));
        }

        let mut push_candidate = |lit: &serde_json::Value, guards: &[ContainerCondGuard]| {
            if !lit.is_object() && !lit.is_array() {
                return;
            }
            let mut path_buf = cur_path.clone();
            let Some(exact) = literal_subtree_matches_native(
                lit,
                cur_nu,
                &mut path_buf,
                converted_leaves,
                synthetic_null_paths,
            ) else {
                return;
            };
            if out.candidates.iter().any(|prev| {
                prev.path == *cur_path
                    && json_values_equal(&prev.lit, lit)
                    && prev.source_ptr == node.pointer
                    && prev.guards == guards
            }) {
                return;
            }
            out.candidates.push(ContainerCandidate {
                path: cur_path.clone(),
                lit: lit.clone(),
                exact,
                source_ptr: node.pointer.clone(),
                guards: guards.to_vec(),
            });
        };

        if let Some(c) = obj.get("const") {
            push_candidate(c, guards);
        }
        if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
            for item in arr {
                push_candidate(item, guards);
            }
        }

        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
        {
            let local_pointer = decode_uri_fragment(raw_frag);
            if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer) {
                collect_container_candidates_inner(
                    root,
                    &target_node,
                    root_value,
                    cur_nu,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
        }

        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, branch) in branches.iter().enumerate() {
                let branch_node =
                    SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
                collect_container_candidates_inner(
                    root,
                    &branch_node,
                    root_value,
                    cur_nu,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
        }

        if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object())
            && let Some(doc_obj) = doc_at_path(root_doc, cur_path).and_then(|v| v.as_object())
        {
            for (k, dep_schema) in deps {
                if doc_obj.contains_key(k) {
                    let dep_node = SchemaNode::child(
                        dep_schema,
                        format!(
                            "{}/dependentSchemas/{}",
                            node.pointer,
                            escape_json_pointer(k)
                        ),
                        active_res,
                    );
                    collect_container_candidates_inner(
                        root,
                        &dep_node,
                        root_value,
                        cur_nu,
                        root_doc,
                        cur_path,
                        converted_leaves,
                        synthetic_null_paths,
                        reach,
                        guards,
                        active_stack,
                        visited,
                        cond_cache,
                        validator,
                        out,
                    )?;
                }
            }
        }

        if let Some(if_val) = obj.get("if") {
            match if_val {
                serde_json::Value::Bool(b) => {
                    let kw = if *b { "then" } else { "else" };
                    if let Some(target) = obj.get(kw) {
                        let target_node =
                            SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
                        collect_container_candidates_inner(
                            root,
                            &target_node,
                            root_value,
                            cur_nu,
                            root_doc,
                            cur_path,
                            converted_leaves,
                            synthetic_null_paths,
                            reach,
                            guards,
                            active_stack,
                            visited,
                            cond_cache,
                            validator,
                            out,
                        )?;
                    }
                }
                _ => {
                    if obj.contains_key("then") || obj.contains_key("else") {
                        out.saw_conditional = true;
                    }
                    let cond_ptr = format!("{}/if", node.pointer);
                    let (then_compat, else_compat) = if let Some(val) = validator.as_deref_mut() {
                        let tc = match obj.get("then") {
                            Some(serde_json::Value::Bool(false)) => false,
                            Some(tv) if !matches!(tv, serde_json::Value::Bool(true)) => {
                                let then_node = SchemaNode::child(
                                    tv,
                                    format!("{}/then", node.pointer),
                                    active_res,
                                );
                                branch_compatible_with_plain_doc(
                                    root,
                                    &then_node,
                                    root_value,
                                    root_doc,
                                    cur_path,
                                    converted_leaves,
                                    synthetic_null_paths,
                                    val,
                                )?
                            }
                            _ => true,
                        };
                        let ec = match obj.get("else") {
                            Some(serde_json::Value::Bool(false)) => false,
                            Some(ev) if !matches!(ev, serde_json::Value::Bool(true)) => {
                                let else_node = SchemaNode::child(
                                    ev,
                                    format!("{}/else", node.pointer),
                                    active_res,
                                );
                                branch_compatible_with_plain_doc(
                                    root,
                                    &else_node,
                                    root_value,
                                    root_doc,
                                    cur_path,
                                    converted_leaves,
                                    synthetic_null_paths,
                                    val,
                                )?
                            }
                            _ => true,
                        };
                        (tc, ec)
                    } else {
                        (
                            obj.get("then") != Some(&serde_json::Value::Bool(false)),
                            obj.get("else") != Some(&serde_json::Value::Bool(false)),
                        )
                    };
                    let branches_to_visit: [(&str, bool, LiteralReach); 2] = if let Some(val) =
                        validator.as_deref_mut()
                        && let Some(cur_doc) = doc_at_path(root_doc, cur_path)
                    {
                        let cache_key = (cur_path.clone(), cond_ptr.clone());
                        let cond = if let Some(&cached) = cond_cache.get(&cache_key) {
                            cached
                        } else {
                            let evaluated = val.is_valid(&cond_ptr, cur_doc).map_err(|e| {
                                format!("failed to validate condition `{cond_ptr}`: {e}")
                            })?;
                            cond_cache.insert(cache_key, evaluated);
                            evaluated
                        };
                        let active_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            LiteralReach::FallbackConditional => LiteralReach::FallbackConditional,
                            _ => LiteralReach::ActiveConditional,
                        };
                        let fallback_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            _ => LiteralReach::FallbackConditional,
                        };
                        if cond {
                            [
                                ("then", true, active_reach),
                                ("else", false, fallback_reach),
                            ]
                        } else {
                            [
                                ("else", false, active_reach),
                                ("then", true, fallback_reach),
                            ]
                        }
                    } else {
                        let cond_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            LiteralReach::FallbackConditional => LiteralReach::FallbackConditional,
                            _ => LiteralReach::ActiveConditional,
                        };
                        [("then", true, cond_reach), ("else", false, cond_reach)]
                    };
                    let if_reach = branches_to_visit
                        .iter()
                        .find(|(kw, _, _)| *kw == "then")
                        .map_or(reach, |(_, _, r)| *r);
                    if then_compat && (obj.contains_key("then") || obj.contains_key("else")) {
                        let if_node = SchemaNode::child(if_val, cond_ptr.clone(), active_res);
                        guards.push(ContainerCondGuard {
                            path: cur_path.clone(),
                            pointer: cond_ptr.clone(),
                            expected: true,
                        });
                        let if_res = collect_container_candidates_inner(
                            root,
                            &if_node,
                            root_value,
                            cur_nu,
                            root_doc,
                            cur_path,
                            converted_leaves,
                            synthetic_null_paths,
                            if_reach,
                            guards,
                            active_stack,
                            visited,
                            cond_cache,
                            validator,
                            out,
                        );
                        guards.pop();
                        if_res?;
                    }
                    for (kw, expected, branch_reach) in branches_to_visit {
                        if (expected && !then_compat) || (!expected && !else_compat) {
                            continue;
                        }
                        if let Some(target) = obj.get(kw) {
                            let target_node = SchemaNode::child(
                                target,
                                format!("{}/{kw}", node.pointer),
                                active_res,
                            );
                            guards.push(ContainerCondGuard {
                                path: cur_path.clone(),
                                pointer: cond_ptr.clone(),
                                expected,
                            });
                            let branch_res = collect_container_candidates_inner(
                                root,
                                &target_node,
                                root_value,
                                cur_nu,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                synthetic_null_paths,
                                branch_reach,
                                guards,
                                active_stack,
                                visited,
                                cond_cache,
                                validator,
                                out,
                            );
                            guards.pop();
                            branch_res?;
                        }
                    }
                }
            }
        }

        for kw in ["oneOf", "anyOf"] {
            let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) else {
                continue;
            };
            if let Some(inner_node) =
                single_non_null_branch_indexed(root, active_res, &node.pointer, kw, branches)
            {
                collect_container_candidates_inner(
                    root,
                    &inner_node,
                    root_value,
                    cur_nu,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            } else {
                for (idx, branch) in branches.iter().enumerate() {
                    let branch_node = SchemaNode::child(
                        branch,
                        format!("{}/{kw}/{idx}", node.pointer),
                        active_res,
                    );
                    collect_container_candidates_inner(
                        root,
                        &branch_node,
                        root_value,
                        cur_nu,
                        root_doc,
                        cur_path,
                        converted_leaves,
                        synthetic_null_paths,
                        LiteralReach::Union,
                        guards,
                        active_stack,
                        visited,
                        cond_cache,
                        validator,
                        out,
                    )?;
                }
            }
        }

        // Descend into child containers (records and lists).
        let eff = EffectiveObj {
            map: obj,
            pointer: node.pointer.clone(),
            resource_ptr: active_res.to_string(),
        };
        match cur_nu {
            Value::Record { val, .. } => {
                let doc_obj = doc_at_path(root_doc, cur_path).and_then(|v| v.as_object());
                for (k, child_nu) in val.iter() {
                    if !matches!(child_nu, Value::Record { .. } | Value::List { .. }) {
                        continue;
                    }
                    if doc_obj.is_some_and(|m| !m.contains_key(k)) {
                        continue;
                    }
                    let cur_doc = doc_at_path(root_doc, cur_path);
                    let child_nodes = match (validator.as_deref_mut(), cur_doc) {
                        (Some(val), Some(doc)) => collect_property_nodes_for_doc(
                            root,
                            std::slice::from_ref(&eff),
                            k,
                            doc,
                            val,
                        )?,
                        _ => collect_property_nodes(root, std::slice::from_ref(&eff), k)?,
                    };
                    cur_path.push(ConcreteSegment::Field(k.clone()));
                    let child_res = (|| -> Result<(), String> {
                        for child in child_nodes {
                            collect_container_candidates_inner(
                                root,
                                &child,
                                root_value,
                                child_nu,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                synthetic_null_paths,
                                reach,
                                guards,
                                active_stack,
                                visited,
                                cond_cache,
                                validator,
                                out,
                            )?;
                        }
                        Ok(())
                    })();
                    cur_path.pop();
                    child_res?;
                }
            }
            Value::List { vals, .. } => {
                for (i, child_nu) in vals.iter().enumerate() {
                    if !matches!(child_nu, Value::Record { .. } | Value::List { .. }) {
                        continue;
                    }
                    let cur_doc = doc_at_path(root_doc, cur_path);
                    let item_nodes = match (validator.as_deref_mut(), cur_doc) {
                        (Some(val), Some(doc)) => collect_item_nodes_for_doc(
                            root,
                            std::slice::from_ref(&eff),
                            i,
                            doc,
                            val,
                        )?,
                        _ => collect_item_nodes(root, std::slice::from_ref(&eff), i),
                    };
                    cur_path.push(ConcreteSegment::Index(i));
                    let child_res = (|| -> Result<(), String> {
                        for child in item_nodes {
                            collect_container_candidates_inner(
                                root,
                                &child,
                                root_value,
                                child_nu,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                synthetic_null_paths,
                                reach,
                                guards,
                                active_stack,
                                visited,
                                cond_cache,
                                validator,
                                out,
                            )?;
                        }
                        if let Some(contains_val) = obj.get("contains")
                            && contains_val.is_object()
                        {
                            let contains_node = SchemaNode::child(
                                contains_val,
                                format!("{}/contains", node.pointer),
                                active_res,
                            );
                            collect_container_candidates_inner(
                                root,
                                &contains_node,
                                root_value,
                                child_nu,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                synthetic_null_paths,
                                LiteralReach::Union,
                                guards,
                                active_stack,
                                visited,
                                cond_cache,
                                validator,
                                out,
                            )?;
                        }
                        Ok(())
                    })();
                    cur_path.pop();
                    child_res?;
                }
            }
            _ => {}
        }
        Ok(())
    })();

    active_stack.remove(&stack_key);
    res
}

fn has_synthetic_null_under(
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    prefix: &[ConcreteSegment],
) -> bool {
    synthetic_null_paths.iter().any(|p| p.starts_with(prefix))
}

/// Check whether a `oneOf`/`anyOf` branch `node` at `cur_path` is compatible with the immutable plain parts of `root_doc` and native values of converted leaves.
/// Returns `Ok(false)` only when `node` provably contradicts `root_doc` regardless of how converted leaves are spelled or which synthetic optional `null` fills are later stripped.
#[allow(clippy::too_many_arguments)]
fn branch_compatible_with_plain_doc<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &serde_json::Value,
    cur_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    let mut memo = HashMap::new();
    let mut active_stack = HashSet::new();
    branch_compatible_with_plain_doc_inner(
        root,
        node,
        value,
        root_doc,
        cur_path,
        converted_leaves,
        synthetic_null_paths,
        &mut memo,
        &mut active_stack,
        validator,
    )
}

#[allow(clippy::too_many_arguments)]
fn branch_compatible_with_plain_doc_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &serde_json::Value,
    cur_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    memo: &mut HashMap<(Vec<ConcreteSegment>, String), bool>,
    active_stack: &mut HashSet<(Vec<ConcreteSegment>, String)>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    let Some(cur_doc) = doc_at_path(root_doc, cur_path) else {
        return Ok(true);
    };
    let key = (cur_path.to_vec(), node.pointer.clone());
    if let Some(&cached) = memo.get(&key) {
        return Ok(cached);
    }
    if !active_stack.insert(key.clone()) {
        return Ok(true);
    }
    let res = (|| -> Result<bool, String> {
        if first_converted_under(converted_leaves, cur_path).is_none()
            && !has_synthetic_null_under(synthetic_null_paths, cur_path)
        {
            return validator
                .is_valid(&node.pointer, cur_doc)
                .map_err(|e| format!("failed to validate branch `{}`: {e}", node.pointer));
        }

        if let Some((ty, unit)) = converted_leaves.get(cur_path) {
            let Some(leaf_nu) = nu_at_path(value, cur_path) else {
                return Ok(true);
            };
            let Some(effs) = effective_nodes(root, std::slice::from_ref(node)) else {
                return Ok(false);
            };
            let leaf_matches = |lit: &serde_json::Value| -> bool {
                if leaf_nu.is_nothing() {
                    lit.is_null()
                } else {
                    literal_matches_native(lit, leaf_nu, ty, unit.as_deref()).is_some()
                }
            };
            let expected_json_type = if leaf_nu.is_nothing() {
                "null"
            } else if matches!(
                ty.as_str(),
                "datetime" | "iso-duration" | "base64" | "base64url"
            ) && unit.is_none()
            {
                "string"
            } else if ty == "binary" && unit.is_none() {
                "array"
            } else {
                "number"
            };
            let allows_ty = |t: &str| {
                t == expected_json_type || (expected_json_type == "number" && t == "integer")
            };
            for eff in &effs {
                if let Some(c) = eff.map.get("const")
                    && !leaf_matches(c)
                {
                    return Ok(false);
                }
                if let Some(arr) = eff.map.get("enum").and_then(|v| v.as_array())
                    && !arr.iter().any(leaf_matches)
                {
                    return Ok(false);
                }
                if let Some(ty_val) = eff.map.get("type") {
                    let ok_ty = match ty_val {
                        serde_json::Value::String(s) => allows_ty(s),
                        serde_json::Value::Array(arr) => {
                            arr.iter().filter_map(|v| v.as_str()).any(allows_ty)
                        }
                        _ => true,
                    };
                    if !ok_ty {
                        return Ok(false);
                    }
                }
            }
            return Ok(true);
        }

        let Some(effs) = effective_nodes(root, std::slice::from_ref(node)) else {
            return Ok(false);
        };
        let doc_json_type = match cur_doc {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        let is_json_integer = cur_doc.as_number().is_some_and(|n| {
            n.is_i64()
                || n.is_u64()
                || n.as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        });
        for eff in &effs {
            if let Some(ty_val) = eff.map.get("type") {
                let allows = |t: &str| {
                    t == doc_json_type
                        || (doc_json_type == "number" && t == "integer" && is_json_integer)
                };
                let ok_ty = match ty_val {
                    serde_json::Value::String(s) => allows(s),
                    serde_json::Value::Array(arr) => {
                        arr.iter().filter_map(|v| v.as_str()).any(allows)
                    }
                    _ => true,
                };
                if !ok_ty {
                    return Ok(false);
                }
            }
            if let Some(cur_nu) = nu_at_path(value, cur_path) {
                if let Some(c) = eff.map.get("const") {
                    let mut path_buf = cur_path.to_vec();
                    if literal_subtree_matches_native(
                        c,
                        cur_nu,
                        &mut path_buf,
                        converted_leaves,
                        synthetic_null_paths,
                    )
                    .is_none()
                    {
                        return Ok(false);
                    }
                }
                if let Some(arr) = eff.map.get("enum").and_then(|v| v.as_array())
                    && !arr.iter().any(|item| {
                        let mut path_buf = cur_path.to_vec();
                        literal_subtree_matches_native(
                            item,
                            cur_nu,
                            &mut path_buf,
                            converted_leaves,
                            synthetic_null_paths,
                        )
                        .is_some()
                    })
                {
                    return Ok(false);
                }
            }
            if let Some(serde_json::Value::Bool(b)) = eff.map.get("if") {
                let kw = if *b { "then" } else { "else" };
                if let Some(target) = eff.map.get(kw) {
                    let target_node = SchemaNode::child(
                        target,
                        format!("{}/{kw}", eff.pointer),
                        &eff.resource_ptr,
                    );
                    if !branch_compatible_with_plain_doc_inner(
                        root,
                        &target_node,
                        value,
                        root_doc,
                        cur_path,
                        converted_leaves,
                        synthetic_null_paths,
                        memo,
                        active_stack,
                        validator,
                    )? {
                        return Ok(false);
                    }
                }
            }
            for kw in ["oneOf", "anyOf"] {
                if let Some(branches) = eff.map.get(kw).and_then(|v| v.as_array())
                    && !branches.is_empty()
                {
                    let mut any_ok = false;
                    for (idx, b) in branches.iter().enumerate() {
                        let b_node = SchemaNode::child(
                            b,
                            format!("{}/{kw}/{idx}", eff.pointer),
                            &eff.resource_ptr,
                        );
                        if branch_compatible_with_plain_doc_inner(
                            root,
                            &b_node,
                            value,
                            root_doc,
                            cur_path,
                            converted_leaves,
                            synthetic_null_paths,
                            memo,
                            active_stack,
                            validator,
                        )? {
                            any_ok = true;
                            break;
                        }
                    }
                    if !any_ok {
                        return Ok(false);
                    }
                }
            }

            match cur_doc {
                serde_json::Value::Object(doc_map) => {
                    if let Some(min) = eff.map.get("minProperties").and_then(|v| v.as_u64())
                        && (doc_map.len() as u64) < min
                    {
                        return Ok(false);
                    }
                    if let Some(max) = eff.map.get("maxProperties").and_then(|v| v.as_u64()) {
                        let non_synthetic = doc_map
                            .keys()
                            .filter(|k| {
                                let mut child_path = cur_path.to_vec();
                                child_path.push(ConcreteSegment::Field((*k).clone()));
                                !synthetic_null_paths.contains(&child_path)
                            })
                            .count();
                        if (non_synthetic as u64) > max {
                            return Ok(false);
                        }
                    }
                    if let Some(reqs) = eff.map.get("required").and_then(|v| v.as_array()) {
                        for req in reqs.iter().filter_map(|v| v.as_str()) {
                            if !doc_map.contains_key(req) {
                                return Ok(false);
                            }
                        }
                    }
                    if let Some(dep_reqs) =
                        eff.map.get("dependentRequired").and_then(|v| v.as_object())
                    {
                        for (trigger, reqs) in dep_reqs {
                            if !doc_map.contains_key(trigger) {
                                continue;
                            }
                            let mut trigger_path = cur_path.to_vec();
                            trigger_path.push(ConcreteSegment::Field(trigger.clone()));
                            if synthetic_null_paths.contains(&trigger_path) {
                                continue;
                            }
                            if let Some(arr) = reqs.as_array() {
                                for req in arr.iter().filter_map(|v| v.as_str()) {
                                    if !doc_map.contains_key(req) {
                                        return Ok(false);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(deps) = eff.map.get("dependentSchemas").and_then(|v| v.as_object())
                    {
                        for (trigger, dep) in deps {
                            if !doc_map.contains_key(trigger) {
                                continue;
                            }
                            let mut trigger_path = cur_path.to_vec();
                            trigger_path.push(ConcreteSegment::Field(trigger.clone()));
                            if synthetic_null_paths.contains(&trigger_path) {
                                continue;
                            }
                            let dep_node = SchemaNode::child(
                                dep,
                                format!(
                                    "{}/dependentSchemas/{}",
                                    eff.pointer,
                                    escape_json_pointer(trigger)
                                ),
                                &eff.resource_ptr,
                            );
                            if !branch_compatible_with_plain_doc_inner(
                                root,
                                &dep_node,
                                value,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                synthetic_null_paths,
                                memo,
                                active_stack,
                                validator,
                            )? {
                                return Ok(false);
                            }
                        }
                    }
                    let addl_false = eff.map.get("additionalProperties")
                        == Some(&serde_json::Value::Bool(false));
                    let pn_ptr = eff
                        .map
                        .contains_key("propertyNames")
                        .then(|| format!("{}/propertyNames", eff.pointer));
                    for k in doc_map.keys() {
                        let mut child_path = cur_path.to_vec();
                        child_path.push(ConcreteSegment::Field(k.clone()));
                        if synthetic_null_paths.contains(&child_path) {
                            continue;
                        }
                        if let Some(ref ptr) = pn_ptr
                            && !validator
                                .is_valid(ptr, &serde_json::Value::String(k.clone()))
                                .map_err(|e| {
                                    format!("failed to validate `propertyNames` at `{ptr}`: {e}")
                                })?
                        {
                            return Ok(false);
                        }
                        if addl_false {
                            let in_props = eff
                                .map
                                .get("properties")
                                .and_then(|v| v.as_object())
                                .is_some_and(|p| p.contains_key(k));
                            let mut in_pat = false;
                            if let Some(pats) =
                                eff.map.get("patternProperties").and_then(|v| v.as_object())
                            {
                                for pat in pats.keys() {
                                    if pattern_matches(pat, k)? {
                                        in_pat = true;
                                        break;
                                    }
                                }
                            }
                            if !in_props && !in_pat {
                                return Ok(false);
                            }
                        }
                        let child_nodes = collect_property_nodes_for_doc(
                            root,
                            std::slice::from_ref(eff),
                            k,
                            cur_doc,
                            validator,
                        )?;
                        for child in child_nodes {
                            if !branch_compatible_with_plain_doc_inner(
                                root,
                                &child,
                                value,
                                root_doc,
                                &child_path,
                                converted_leaves,
                                synthetic_null_paths,
                                memo,
                                active_stack,
                                validator,
                            )? {
                                return Ok(false);
                            }
                        }
                    }
                }
                serde_json::Value::Array(doc_arr) => {
                    if let Some(min) = eff.map.get("minItems").and_then(|v| v.as_u64())
                        && (doc_arr.len() as u64) < min
                    {
                        return Ok(false);
                    }
                    if let Some(max) = eff.map.get("maxItems").and_then(|v| v.as_u64())
                        && (doc_arr.len() as u64) > max
                    {
                        return Ok(false);
                    }
                    if eff.map.get("items") == Some(&serde_json::Value::Bool(false)) {
                        let prefix_len = eff
                            .map
                            .get("prefixItems")
                            .and_then(|v| v.as_array())
                            .map_or(0, Vec::len);
                        if doc_arr.len() > prefix_len {
                            return Ok(false);
                        }
                    }
                    for i in 0..doc_arr.len() {
                        let mut child_path = cur_path.to_vec();
                        child_path.push(ConcreteSegment::Index(i));
                        let child_nodes = collect_item_nodes_for_doc(
                            root,
                            std::slice::from_ref(eff),
                            i,
                            cur_doc,
                            validator,
                        )?;
                        for child in child_nodes {
                            if !branch_compatible_with_plain_doc_inner(
                                root,
                                &child,
                                value,
                                root_doc,
                                &child_path,
                                converted_leaves,
                                synthetic_null_paths,
                                memo,
                                active_stack,
                                validator,
                            )? {
                                return Ok(false);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(true)
    })();
    active_stack.remove(&key);
    if let Ok(ok) = res {
        memo.insert(key, ok);
    }
    res
}

/// Atomically collect and test correlated sibling and array leaf literal restorations across root constraints, `oneOf`/`anyOf`, `if`/`then`/`else`, `allOf`, and `dependentSchemas`, trying uniform candidate restoration before bounded Cartesian enumeration.
#[allow(clippy::too_many_arguments)]
fn restore_correlated_literals_pass(
    root: &serde_json::Value,
    value: &Value,
    root_doc: &mut serde_json::Value,
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if validator
        .is_valid("", root_doc)
        .map_err(|e| format!("failed to validate document: {e}"))?
    {
        return Ok(false);
    }
    let root_node = SchemaNode::root(root);
    let mut changed = false;
    // Fast root-level joint restoration (only commits if the entire document becomes valid).
    if let Some(((true, _, _, _), best_assign)) = try_restore_joint_literals_for_scope(
        root,
        &root_node,
        std::slice::from_ref(&root_node),
        value,
        root_doc,
        &[],
        converted_leaves,
        converted_order,
        synthetic_null_paths,
        &[],
        false,
        validator,
    )? {
        for (path, lit) in best_assign {
            if let Some(slot) = doc_at_path_mut(root_doc, &path)
                && *slot != lit
            {
                *slot = lit;
                changed = true;
            }
        }
        if validator
            .is_valid("", root_doc)
            .map_err(|e| format!("failed to validate document: {e}"))?
        {
            return Ok(changed);
        }
    }

    let mut cur_path = Vec::new();
    let mut cond_guards = Vec::new();
    let mut visited = HashSet::new();
    let _ = restore_correlated_literals_walk(
        root,
        &root_node,
        value,
        root_doc,
        &mut cur_path,
        converted_leaves,
        converted_order,
        synthetic_null_paths,
        &mut cond_guards,
        &mut visited,
        &mut changed,
        validator,
    )?;
    Ok(changed)
}

const MAX_BRANCH_LEAF_COMBOS: usize = 32;
const MAX_UNIFORM_CANDIDATES: usize = 64;

type LeafLiteralChoices = (Vec<ConcreteSegment>, Vec<(serde_json::Value, bool)>);
type LeafAssignment = Vec<(Vec<ConcreteSegment>, serde_json::Value, bool)>;
type PlainLeafAssignment = Vec<(Vec<ConcreteSegment>, serde_json::Value)>;
type ScoredBranchAssignment = ((bool, bool, bool, bool), PlainLeafAssignment);
type ScoredContainsAssignment = ((bool, bool, bool), PlainLeafAssignment);
#[derive(Clone)]
struct JointCondGuard {
    path: Vec<ConcreteSegment>,
    pointer: String,
    resource_ptr: String,
    expected: bool,
}

fn not_contains_pointer<'a>(root: &'a serde_json::Value, node: &SchemaNode<'a>) -> Option<String> {
    let mut cur = node.clone();
    let mut seen = HashSet::new();
    loop {
        let obj = cur.value.as_object()?;
        if !seen.insert(cur.pointer.clone()) {
            return None;
        }
        let active_res = if embedded_resource_id(obj).is_some() {
            cur.pointer.as_str()
        } else {
            cur.resource_ptr.as_str()
        };
        if obj.contains_key("contains") {
            if obj.contains_key("maxContains") {
                return None;
            }
            if let Some(min_c) = obj.get("minContains")
                && min_c.as_u64() != Some(1)
            {
                return None;
            }
            let pure_contains = obj.iter().all(|(k, v)| match k.as_str() {
                "contains" | "minContains" | "title" | "description" | "default" | "examples"
                | "$comment" | "$id" | "$schema" | "$defs" | "definitions" | "readOnly"
                | "writeOnly" | "deprecated" | "$anchor" | "$dynamicAnchor" => true,
                "type" => match v {
                    serde_json::Value::String(s) => s == "array",
                    serde_json::Value::Array(arr) => {
                        arr.iter().any(|item| item.as_str() == Some("array"))
                    }
                    _ => false,
                },
                _ => false,
            });
            if pure_contains {
                return Some(format!("{}/contains", cur.pointer));
            }
            return None;
        }
        let only_ref = obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "$ref"
                    | "title"
                    | "description"
                    | "default"
                    | "examples"
                    | "$comment"
                    | "$id"
                    | "$schema"
                    | "$defs"
                    | "definitions"
            )
        });
        if only_ref
            && let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
        {
            let local_pointer = decode_uri_fragment(raw_frag);
            cur = resolve_local_ref(root, active_res, &local_pointer)?;
            continue;
        }
        return None;
    }
}

/// Collect unconditional leaf validation pointers and enclosing `not: {contains: ...}` element-forbidding pointers applicable to `full_path` starting from `start_node` at `start_depth`.
#[allow(clippy::too_many_arguments)]
fn collect_unconditional_leaf_constraints<'a>(
    root: &'a serde_json::Value,
    start_node: &SchemaNode<'a>,
    root_doc: &serde_json::Value,
    full_path: &[ConcreteSegment],
    start_depth: usize,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut leaf_ptrs = Vec::new();
    let mut forbidden_ptrs = Vec::new();
    let mut visited = HashSet::new();
    collect_unconditional_leaf_constraints_inner(
        root,
        start_node,
        root_doc,
        full_path,
        start_depth,
        synthetic_null_paths,
        &mut visited,
        &mut leaf_ptrs,
        &mut forbidden_ptrs,
    )?;
    Ok((leaf_ptrs, forbidden_ptrs))
}

#[allow(clippy::too_many_arguments)]
fn collect_unconditional_leaf_constraints_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    root_doc: &serde_json::Value,
    full_path: &[ConcreteSegment],
    depth: usize,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    visited: &mut HashSet<(usize, String)>,
    leaf_ptrs: &mut Vec<String>,
    forbidden_ptrs: &mut Vec<String>,
) -> Result<(), String> {
    if matches!(node.value, serde_json::Value::Bool(false)) {
        if depth == full_path.len() && !leaf_ptrs.contains(&node.pointer) {
            leaf_ptrs.push(node.pointer.clone());
        }
        return Ok(());
    }
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    if !visited.insert((depth, node.pointer.clone())) {
        return Ok(());
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };

    if depth == full_path.len() && !obj.is_empty() && !leaf_ptrs.contains(&node.pointer) {
        leaf_ptrs.push(node.pointer.clone());
    }
    if depth + 1 == full_path.len()
        && matches!(full_path[depth], ConcreteSegment::Index(_))
        && let Some(not_val) = obj.get("not")
    {
        let not_node = SchemaNode::child(not_val, format!("{}/not", node.pointer), active_res);
        if let Some(contains_ptr) = not_contains_pointer(root, &not_node)
            && !forbidden_ptrs.contains(&contains_ptr)
        {
            forbidden_ptrs.push(contains_ptr);
        }
    }

    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer) {
            collect_unconditional_leaf_constraints_inner(
                root,
                &target_node,
                root_doc,
                full_path,
                depth,
                synthetic_null_paths,
                visited,
                leaf_ptrs,
                forbidden_ptrs,
            )?;
        }
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, branch) in branches.iter().enumerate() {
            let branch_node =
                SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
            collect_unconditional_leaf_constraints_inner(
                root,
                &branch_node,
                root_doc,
                full_path,
                depth,
                synthetic_null_paths,
                visited,
                leaf_ptrs,
                forbidden_ptrs,
            )?;
        }
    }
    if let Some(if_val) = obj.get("if") {
        match if_val {
            serde_json::Value::Bool(b) => {
                let kw = if *b { "then" } else { "else" };
                if let Some(target) = obj.get(kw) {
                    let target_node =
                        SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
                    collect_unconditional_leaf_constraints_inner(
                        root,
                        &target_node,
                        root_doc,
                        full_path,
                        depth,
                        synthetic_null_paths,
                        visited,
                        leaf_ptrs,
                        forbidden_ptrs,
                    )?;
                }
            }
            _ => {
                let then_is_false = obj.get("then") == Some(&serde_json::Value::Bool(false));
                let else_is_false = obj.get("else") == Some(&serde_json::Value::Bool(false));
                if else_is_false && !then_is_false {
                    let if_node =
                        SchemaNode::child(if_val, format!("{}/if", node.pointer), active_res);
                    collect_unconditional_leaf_constraints_inner(
                        root,
                        &if_node,
                        root_doc,
                        full_path,
                        depth,
                        synthetic_null_paths,
                        visited,
                        leaf_ptrs,
                        forbidden_ptrs,
                    )?;
                    if let Some(then_val) = obj.get("then") {
                        let then_node = SchemaNode::child(
                            then_val,
                            format!("{}/then", node.pointer),
                            active_res,
                        );
                        collect_unconditional_leaf_constraints_inner(
                            root,
                            &then_node,
                            root_doc,
                            full_path,
                            depth,
                            synthetic_null_paths,
                            visited,
                            leaf_ptrs,
                            forbidden_ptrs,
                        )?;
                    }
                } else if then_is_false
                    && !else_is_false
                    && let Some(else_val) = obj.get("else")
                {
                    let else_node =
                        SchemaNode::child(else_val, format!("{}/else", node.pointer), active_res);
                    collect_unconditional_leaf_constraints_inner(
                        root,
                        &else_node,
                        root_doc,
                        full_path,
                        depth,
                        synthetic_null_paths,
                        visited,
                        leaf_ptrs,
                        forbidden_ptrs,
                    )?;
                }
            }
        }
    }
    if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object())
        && let Some(doc_obj) =
            doc_at_path(root_doc, &full_path[..depth]).and_then(|v| v.as_object())
    {
        for (k, dep_schema) in deps {
            if !doc_obj.contains_key(k) {
                continue;
            }
            let mut trigger_path = full_path[..depth].to_vec();
            trigger_path.push(ConcreteSegment::Field(k.clone()));
            if synthetic_null_paths.contains(&trigger_path) {
                continue;
            }
            let dep_node = SchemaNode::child(
                dep_schema,
                format!(
                    "{}/dependentSchemas/{}",
                    node.pointer,
                    escape_json_pointer(k)
                ),
                active_res,
            );
            collect_unconditional_leaf_constraints_inner(
                root,
                &dep_node,
                root_doc,
                full_path,
                depth,
                synthetic_null_paths,
                visited,
                leaf_ptrs,
                forbidden_ptrs,
            )?;
        }
    }
    let cur_non_null = doc_at_path(root_doc, &full_path[..depth]).is_some_and(|v| !v.is_null());
    for kw in ["oneOf", "anyOf"] {
        if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
            && let Some(inner_node) = single_viable_union_branch_indexed(
                root,
                active_res,
                &node.pointer,
                kw,
                branches,
                cur_non_null,
            )
        {
            collect_unconditional_leaf_constraints_inner(
                root,
                &inner_node,
                root_doc,
                full_path,
                depth,
                synthetic_null_paths,
                visited,
                leaf_ptrs,
                forbidden_ptrs,
            )?;
        }
    }
    if let Some(seg) = full_path.get(depth) {
        let eff = EffectiveObj {
            map: obj,
            pointer: node.pointer.clone(),
            resource_ptr: active_res.to_string(),
        };
        let child_nodes = match seg {
            ConcreteSegment::Field(k) => collect_property_nodes(root, &[eff], k)?,
            ConcreteSegment::Index(i) => collect_item_nodes(root, &[eff], *i),
        };
        for child in child_nodes {
            collect_unconditional_leaf_constraints_inner(
                root,
                &child,
                root_doc,
                full_path,
                depth + 1,
                synthetic_null_paths,
                visited,
                leaf_ptrs,
                forbidden_ptrs,
            )?;
        }
    }
    Ok(())
}

fn enumerate_leaf_assignments(
    leaf_choices: &[LeafLiteralChoices],
    idx: usize,
    current: &mut LeafAssignment,
    out: &mut Vec<LeafAssignment>,
) {
    if out.len() >= MAX_BRANCH_LEAF_COMBOS {
        return;
    }
    if idx == leaf_choices.len() {
        out.push(current.clone());
        return;
    }
    let (path, choices) = &leaf_choices[idx];
    for (lit, exact) in choices {
        current.push((path.clone(), lit.clone(), *exact));
        enumerate_leaf_assignments(leaf_choices, idx + 1, current, out);
        current.pop();
        if out.len() >= MAX_BRANCH_LEAF_COMBOS {
            break;
        }
    }
}

fn enumerate_group_assignments(
    groups: &[Vec<usize>],
    leaf_choices: &[LeafLiteralChoices],
    g_idx: usize,
    chosen_idx: &mut Vec<usize>,
    out: &mut Vec<LeafAssignment>,
) {
    if out.len() >= MAX_BRANCH_LEAF_COMBOS {
        return;
    }
    if g_idx == groups.len() {
        let mut assign: LeafAssignment = Vec::with_capacity(leaf_choices.len());
        let mut per_leaf: Vec<usize> = vec![0; leaf_choices.len()];
        for (gi, members) in groups.iter().enumerate() {
            let pick = chosen_idx[gi];
            for &leaf_i in members {
                per_leaf[leaf_i] = pick;
            }
        }
        for (leaf_i, (path, choices)) in leaf_choices.iter().enumerate() {
            let (lit, exact) = &choices[per_leaf[leaf_i]];
            assign.push((path.clone(), lit.clone(), *exact));
        }
        out.push(assign);
        return;
    }
    let rep_choices = &leaf_choices[groups[g_idx][0]].1;
    for choice_i in 0..rep_choices.len() {
        chosen_idx.push(choice_i);
        enumerate_group_assignments(groups, leaf_choices, g_idx + 1, chosen_idx, out);
        chosen_idx.pop();
        if out.len() >= MAX_BRANCH_LEAF_COMBOS {
            break;
        }
    }
}

/// Build joint candidate assignments starting with value-uniform, choice-index-uniform, and group-uniform candidates before bounded Cartesian enumeration so large arrays and homogeneous sibling fields never truncate before reaching uniform valid spellings.
fn build_joint_leaf_assignments(leaf_choices: &[LeafLiteralChoices]) -> Vec<LeafAssignment> {
    if leaf_choices.is_empty() {
        return Vec::new();
    }
    if leaf_choices.iter().all(|(_, choices)| choices.len() == 1) {
        return vec![
            leaf_choices
                .iter()
                .map(|(path, choices)| (path.clone(), choices[0].0.clone(), choices[0].1))
                .collect(),
        ];
    }

    let mut out = Vec::new();
    let mut seen: HashSet<Vec<String>> = HashSet::new();
    let mut push_unique = |assign: LeafAssignment| {
        let key: Vec<String> = assign.iter().map(|(_, lit, _)| canonical(lit)).collect();
        if seen.insert(key) {
            out.push(assign);
        }
    };

    // 1. Value-uniform restoration: apply each distinct candidate literal uniformly to every leaf
    // for which it is a valid equivalent candidate.
    let mut distinct_lits: Vec<serde_json::Value> = Vec::new();
    for (_, choices) in leaf_choices {
        for (lit, _) in choices {
            if !distinct_lits
                .iter()
                .any(|prev| json_values_equal(prev, lit))
            {
                distinct_lits.push(lit.clone());
                if distinct_lits.len() >= MAX_UNIFORM_CANDIDATES {
                    break;
                }
            }
        }
        if distinct_lits.len() >= MAX_UNIFORM_CANDIDATES {
            break;
        }
    }
    for cand_lit in &distinct_lits {
        let mut assign = Vec::with_capacity(leaf_choices.len());
        for (path, choices) in leaf_choices {
            if let Some((lit, exact)) = choices.iter().find(|(l, _)| json_values_equal(l, cand_lit))
            {
                assign.push((path.clone(), lit.clone(), *exact));
            } else {
                assign.push((path.clone(), choices[0].0.clone(), choices[0].1));
            }
        }
        push_unique(assign);
    }

    // 2. Choice-index-uniform restoration across leaves (handles homogeneous multi-value arrays
    // whose elements share consistent candidate ordering, e.g. `[unpadded, padded]`).
    let max_k = leaf_choices
        .iter()
        .map(|(_, c)| c.len())
        .max()
        .unwrap_or(0)
        .min(MAX_BRANCH_LEAF_COMBOS);
    for k in 0..max_k {
        let assign = leaf_choices
            .iter()
            .map(|(path, choices)| {
                let (lit, exact) = &choices[k.min(choices.len() - 1)];
                (path.clone(), lit.clone(), *exact)
            })
            .collect();
        push_unique(assign);
    }

    // 3. Group-uniform Cartesian enumeration when multiple leaves share identical candidate sets.
    let mut group_keys: Vec<Vec<String>> = Vec::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, (_, choices)) in leaf_choices.iter().enumerate() {
        let key: Vec<String> = choices.iter().map(|(lit, _)| canonical(lit)).collect();
        if let Some(pos) = group_keys.iter().position(|k| k == &key) {
            groups[pos].push(i);
        } else {
            group_keys.push(key);
            groups.push(vec![i]);
        }
    }
    if groups.len() > 1 && groups.len() < leaf_choices.len() {
        let mut group_assigns = Vec::new();
        let mut g_buf = Vec::with_capacity(groups.len());
        enumerate_group_assignments(&groups, leaf_choices, 0, &mut g_buf, &mut group_assigns);
        for assign in group_assigns {
            push_unique(assign);
        }
    }

    // 4. Bounded full Cartesian fallback for small heterogeneous leaf sets.
    let mut cartesian = Vec::new();
    let mut buf = Vec::with_capacity(leaf_choices.len());
    enumerate_leaf_assignments(leaf_choices, 0, &mut buf, &mut cartesian);
    for assign in cartesian {
        push_unique(assign);
    }
    out
}

fn push_unique_pointer(dst: &mut Vec<String>, ptr: String) {
    if !dst.contains(&ptr) {
        dst.push(ptr);
    }
}

/// Collect per-position leaf validation pointers and negated-`contains` pointers from `root`, every active scope node, and every active positive conditional guard.
#[allow(clippy::too_many_arguments)]
fn collect_scope_leaf_constraints<'a>(
    root: &'a serde_json::Value,
    scope_nodes: &[SchemaNode<'a>],
    root_doc: &serde_json::Value,
    cur_path: &[ConcreteSegment],
    leaf_path: &[ConcreteSegment],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
) -> Result<(Vec<String>, Vec<String>, bool), String> {
    let root_node = SchemaNode::root(root);
    let (mut leaf_ptrs, mut forbidden_ptrs) = collect_unconditional_leaf_constraints(
        root,
        &root_node,
        root_doc,
        leaf_path,
        0,
        synthetic_null_paths,
    )?;
    for s_node in scope_nodes {
        if s_node.pointer.is_empty() && cur_path.is_empty() {
            continue;
        }
        let (s_leaf, s_forb) = collect_unconditional_leaf_constraints(
            root,
            s_node,
            root_doc,
            leaf_path,
            cur_path.len(),
            synthetic_null_paths,
        )?;
        for ptr in s_leaf {
            push_unique_pointer(&mut leaf_ptrs, ptr);
        }
        for ptr in s_forb {
            push_unique_pointer(&mut forbidden_ptrs, ptr);
        }
    }
    let mut guard_constrained = false;
    for g in cond_guards {
        if !g.expected || !leaf_path.starts_with(&g.path) {
            continue;
        }
        let Some(g_val) = (if g.pointer.is_empty() {
            Some(root)
        } else {
            root.pointer(&g.pointer)
        }) else {
            continue;
        };
        let g_node = SchemaNode::child(g_val, g.pointer.clone(), &g.resource_ptr);
        let (g_leaf, g_forb) = collect_unconditional_leaf_constraints(
            root,
            &g_node,
            root_doc,
            leaf_path,
            g.path.len(),
            synthetic_null_paths,
        )?;
        if !g_leaf.is_empty() || !g_forb.is_empty() {
            guard_constrained = true;
        }
        for ptr in g_leaf {
            push_unique_pointer(&mut leaf_ptrs, ptr);
        }
        for ptr in g_forb {
            push_unique_pointer(&mut forbidden_ptrs, ptr);
        }
    }
    Ok((leaf_ptrs, forbidden_ptrs, guard_constrained))
}

#[allow(clippy::too_many_arguments)]
/// Check whether `lit` satisfies all `leaf_ptrs` and violates none of `forbidden_ptrs`.
fn leaf_literal_satisfies_constraints(
    lit: &serde_json::Value,
    leaf_ptrs: &[String],
    forbidden_ptrs: &[String],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    for ptr in leaf_ptrs {
        if !validator
            .is_valid(ptr, lit)
            .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
        {
            return Ok(false);
        }
    }
    for f_ptr in forbidden_ptrs {
        if validator
            .is_valid(f_ptr, lit)
            .map_err(|e| format!("failed to validate negated contains `{f_ptr}`: {e}"))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Collect valid wire spellings (canonical, current document value if distinct and equivalent, and decoder-supported alternate wire spellings) that satisfy `leaf_ptrs` and `forbidden_ptrs`.
#[allow(clippy::too_many_arguments)]
fn collect_valid_wire_spellings(
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
    cur_doc_val: Option<&serde_json::Value>,
    leaf_ptrs: &[String],
    forbidden_ptrs: &[String],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Vec<(serde_json::Value, bool)>, String> {
    let mut raw: Vec<(serde_json::Value, bool)> = Vec::new();
    if let Ok(canonical_lit) = encode_leaf(leaf_nu, ty, unit, false) {
        raw.push((canonical_lit, true));
    }
    if let Some(cur) = cur_doc_val
        && !raw.iter().any(|(prev, _)| json_values_equal(prev, cur))
        && let Some(exact) = literal_matches_native(cur, leaf_nu, ty, unit)
    {
        raw.push((cur.clone(), exact));
    }
    for (alt, exact) in alternate_wire_spellings(leaf_nu, ty, unit) {
        if !raw.iter().any(|(prev, _)| json_values_equal(prev, &alt)) {
            raw.push((alt, exact));
        }
    }
    let mut valid = Vec::with_capacity(raw.len());
    for (lit, exact) in raw {
        if leaf_literal_satisfies_constraints(&lit, leaf_ptrs, forbidden_ptrs, validator)? {
            valid.push((lit, exact));
        }
    }
    Ok(valid)
}

/// Collect leaf-level constraint pointers from negated conditional guards (`!g.expected`) that apply directly to `leaf_path`, including array-level `contains` on an immediate parent array guard.
fn collect_negated_guard_leaf_ptrs(
    root: &serde_json::Value,
    root_doc: &serde_json::Value,
    leaf_path: &[ConcreteSegment],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for g in cond_guards {
        if g.expected || !leaf_path.starts_with(&g.path) {
            continue;
        }
        let Some(g_val) = (if g.pointer.is_empty() {
            Some(root)
        } else {
            root.pointer(&g.pointer)
        }) else {
            continue;
        };
        let g_node = SchemaNode::child(g_val, g.pointer.clone(), &g.resource_ptr);
        let (g_leaf, _) = collect_unconditional_leaf_constraints(
            root,
            &g_node,
            root_doc,
            leaf_path,
            g.path.len(),
            synthetic_null_paths,
        )?;
        for ptr in g_leaf {
            push_unique_pointer(&mut out, ptr);
        }
        if g.path.len() + 1 == leaf_path.len()
            && matches!(leaf_path[g.path.len()], ConcreteSegment::Index(_))
            && let Some(g_obj) = g_val.as_object()
            && g_obj.get("contains").is_some_and(|v| v.is_object())
        {
            push_unique_pointer(&mut out, format!("{}/contains", g.pointer));
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn try_restore_joint_literals_for_scope<'a>(
    root: &'a serde_json::Value,
    container_node: &SchemaNode<'a>,
    scope_nodes: &[SchemaNode<'a>],
    value: &Value,
    root_doc: &mut serde_json::Value,
    cur_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    allow_branch_only: bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Option<ScoredBranchAssignment>, String> {
    let root_node = SchemaNode::root(root);
    let scope_is_root =
        scope_nodes.len() == 1 && scope_nodes[0].pointer.is_empty() && cur_path.is_empty();
    let mut leaf_choices: Vec<LeafLiteralChoices> = Vec::new();
    for leaf_path in converted_order {
        if !leaf_path.starts_with(cur_path) {
            continue;
        }
        let Some((ty, unit)) = converted_leaves.get(leaf_path) else {
            continue;
        };
        let Some(leaf_nu) = nu_at_path(value, leaf_path) else {
            continue;
        };
        if leaf_nu.is_nothing() {
            continue;
        }
        let mut raw_cands: Vec<(bool, LiteralCandidate)> = Vec::new();
        let mut extra_uncond_ptrs: Vec<String> = Vec::new();
        for s_node in scope_nodes {
            let collected = collect_literal_candidates_from(
                root,
                s_node,
                value,
                root_doc,
                leaf_path,
                cur_path.len(),
                leaf_nu,
                ty,
                unit.as_deref(),
                converted_leaves,
                synthetic_null_paths,
                Some(validator),
            )?;
            for ptr in collected.unconditional_leaf_ptrs {
                push_unique_pointer(&mut extra_uncond_ptrs, ptr);
            }
            for cand in collected.candidates {
                raw_cands.push((true, cand));
            }
        }
        if !scope_is_root {
            let root_collected = collect_literal_candidates_from(
                root,
                &root_node,
                value,
                root_doc,
                leaf_path,
                0,
                leaf_nu,
                ty,
                unit.as_deref(),
                converted_leaves,
                synthetic_null_paths,
                Some(validator),
            )?;
            for ptr in root_collected.unconditional_leaf_ptrs {
                push_unique_pointer(&mut extra_uncond_ptrs, ptr);
            }
            for cand in root_collected.candidates {
                raw_cands.push((false, cand));
            }
        }

        let (mut leaf_ptrs, forbidden_ptrs, _) = collect_scope_leaf_constraints(
            root,
            scope_nodes,
            root_doc,
            cur_path,
            leaf_path,
            synthetic_null_paths,
            cond_guards,
        )?;
        for ptr in extra_uncond_ptrs {
            push_unique_pointer(&mut leaf_ptrs, ptr);
        }
        let neg_guard_ptrs = collect_negated_guard_leaf_ptrs(
            root,
            root_doc,
            leaf_path,
            synthetic_null_paths,
            cond_guards,
        )?;
        let cur_doc_val = doc_at_path(root_doc, leaf_path).cloned();
        let cur_leaf_invalid = match &cur_doc_val {
            Some(cur) => {
                !leaf_literal_satisfies_constraints(cur, &leaf_ptrs, &forbidden_ptrs, validator)?
            }
            None => false,
        };
        if raw_cands.is_empty() && neg_guard_ptrs.is_empty() && !cur_leaf_invalid {
            continue;
        }

        // `(no_guard_conflict, from_scope, guards_ok, prefer_non_triggering_or_unchanged, exact)`
        type CandScore = (bool, bool, bool, bool, bool);
        let mut valid_cands: Vec<(CandScore, serde_json::Value)> = Vec::new();
        for (from_scope, cand) in raw_cands {
            if !leaf_literal_satisfies_constraints(
                &cand.lit,
                &leaf_ptrs,
                &forbidden_ptrs,
                validator,
            )? {
                continue;
            }
            if let Some(ptr) = &cand.source_leaf_ptr
                && !validator
                    .is_valid(ptr, &cand.lit)
                    .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
            {
                continue;
            }
            let no_guard_conflict = !cand.guards.iter().any(|g| {
                cond_guards.iter().any(|cg| {
                    g.prefix_len == cg.path.len()
                        && g.pointer == cg.pointer
                        && g.expected != cg.expected
                })
            });
            let mut guards_ok = true;
            for guard in &cand.guards {
                let Some(g_doc) = doc_at_path(root_doc, &leaf_path[..guard.prefix_len]) else {
                    guards_ok = false;
                    break;
                };
                let cond = validator.is_valid(&guard.pointer, g_doc).map_err(|e| {
                    format!(
                        "failed to validate conditional guard `{}`: {e}",
                        guard.pointer
                    )
                })?;
                if cond != guard.expected {
                    guards_ok = false;
                    break;
                }
            }
            let prefer = if !neg_guard_ptrs.is_empty() {
                let mut breaks = false;
                for ptr in &neg_guard_ptrs {
                    if !validator.is_valid(ptr, &cand.lit).map_err(|e| {
                        format!("failed to validate negated guard leaf `{ptr}`: {e}")
                    })? {
                        breaks = true;
                        break;
                    }
                }
                breaks
            } else {
                from_scope
            };
            let cand_score: CandScore =
                (no_guard_conflict, from_scope, guards_ok, prefer, cand.exact);
            if let Some((prev_score, _)) = valid_cands
                .iter_mut()
                .find(|(_, prev)| json_values_equal(prev, &cand.lit))
            {
                if cand_score > *prev_score {
                    *prev_score = cand_score;
                }
            } else {
                valid_cands.push((cand_score, cand.lit));
            }
        }
        // Always retain valid canonical, current, and decoder-supported alternate wire spellings
        // alongside schema-derived candidates so guard-conflicting or out-of-scope literals never
        // crowd out valid spellings during guarded assignment search.
        let wire_spellings = collect_valid_wire_spellings(
            leaf_nu,
            ty,
            unit.as_deref(),
            cur_doc_val.as_ref(),
            &leaf_ptrs,
            &forbidden_ptrs,
            validator,
        )?;
        for (wire_lit, wire_exact) in wire_spellings {
            if valid_cands
                .iter()
                .any(|(_, prev)| json_values_equal(prev, &wire_lit))
            {
                continue;
            }
            let prefer = if !neg_guard_ptrs.is_empty() {
                let mut breaks = false;
                for ptr in &neg_guard_ptrs {
                    if !validator.is_valid(ptr, &wire_lit).map_err(|e| {
                        format!("failed to validate negated guard leaf `{ptr}`: {e}")
                    })? {
                        breaks = true;
                        break;
                    }
                }
                breaks
            } else {
                true
            };
            valid_cands.push(((true, false, true, prefer, wire_exact), wire_lit));
        }
        if !valid_cands.is_empty() {
            valid_cands.sort_by_key(|a| std::cmp::Reverse(a.0));
            leaf_choices.push((
                leaf_path.clone(),
                valid_cands
                    .into_iter()
                    .map(|((_, _, _, _, exact), lit)| (lit, exact))
                    .collect(),
            ));
        }
    }
    if leaf_choices.is_empty() {
        return Ok(None);
    }

    let assignments = build_joint_leaf_assignments(&leaf_choices);
    let mut best: Option<ScoredBranchAssignment> = None;
    for assign in assignments {
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
            Vec::with_capacity(assign.len());
        for (path, lit, _) in &assign {
            if let Some(slot) = doc_at_path_mut(root_doc, path) {
                let old = std::mem::replace(slot, lit.clone());
                saved.push((path.clone(), old));
            }
        }
        let eval_res = (|| -> Result<(bool, bool, bool, bool), String> {
            for g in cond_guards {
                let Some(g_doc) = doc_at_path(root_doc, &g.path) else {
                    return Ok((false, false, false, false));
                };
                let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                    format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                })?;
                if cond != g.expected {
                    return Ok((false, false, false, false));
                }
            }
            let full_valid = validator
                .is_valid("", root_doc)
                .map_err(|e| format!("failed to validate candidate document: {e}"))?;
            let container_valid = if full_valid {
                true
            } else if let Some(cur_doc) = doc_at_path(root_doc, cur_path) {
                validator
                    .is_valid(&container_node.pointer, cur_doc)
                    .map_err(|e| {
                        format!(
                            "failed to validate subschema `{}`: {e}",
                            container_node.pointer
                        )
                    })?
            } else {
                false
            };
            let branch_valid = if container_valid {
                true
            } else if allow_branch_only
                && !scope_nodes.is_empty()
                && let Some(cur_doc) = doc_at_path(root_doc, cur_path)
            {
                let mut all_ok = true;
                for s_node in scope_nodes {
                    if !validator.is_valid(&s_node.pointer, cur_doc).map_err(|e| {
                        format!("failed to validate branch `{}`: {e}", s_node.pointer)
                    })? {
                        all_ok = false;
                        break;
                    }
                }
                all_ok
            } else {
                false
            };
            Ok((true, full_valid, container_valid, branch_valid))
        })();
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                *slot = old;
            }
        }
        let (guards_ok, full_valid, container_valid, branch_valid) = eval_res?;
        if !guards_ok || !(full_valid || container_valid || branch_valid) {
            continue;
        }
        let all_exact = assign.iter().all(|(_, _, ex)| *ex);
        let score = (full_valid, container_valid, branch_valid, all_exact);
        let plain_assign: PlainLeafAssignment = assign
            .into_iter()
            .map(|(path, lit, _)| (path, lit))
            .collect();
        if score == (true, true, true, true) {
            return Ok(Some((score, plain_assign)));
        }
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, plain_assign));
        }
    }
    Ok(best)
}

/// Find a leaf assignment under `elem_path` making that element match (or stop matching) `contains_node` while respecting root and active guard constraints.
#[allow(clippy::too_many_arguments)]
fn find_element_assignment_for_contains<'a>(
    root: &'a serde_json::Value,
    contains_node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &mut serde_json::Value,
    elem_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    want_match: bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Option<(bool, bool, PlainLeafAssignment)>, String> {
    let root_node = SchemaNode::root(root);
    let scope_slice: &[SchemaNode<'a>] = if want_match {
        std::slice::from_ref(contains_node)
    } else {
        &[]
    };
    let mut leaf_choices: Vec<LeafLiteralChoices> = Vec::new();
    let mut any_currently_invalid = false;
    let mut any_guard_constrained = false;
    for leaf_path in converted_order {
        if !leaf_path.starts_with(elem_path) {
            continue;
        }
        let Some((ty, unit)) = converted_leaves.get(leaf_path) else {
            continue;
        };
        let Some(leaf_nu) = nu_at_path(value, leaf_path) else {
            continue;
        };
        if leaf_nu.is_nothing() {
            continue;
        }
        let mut raw_cands: Vec<(bool, LiteralCandidate)> = Vec::new();
        let mut extra_uncond_ptrs: Vec<String> = Vec::new();
        if want_match {
            let collected = collect_literal_candidates_from(
                root,
                contains_node,
                value,
                root_doc,
                leaf_path,
                elem_path.len(),
                leaf_nu,
                ty,
                unit.as_deref(),
                converted_leaves,
                synthetic_null_paths,
                Some(validator),
            )?;
            for ptr in collected.unconditional_leaf_ptrs {
                push_unique_pointer(&mut extra_uncond_ptrs, ptr);
            }
            for cand in collected.candidates {
                raw_cands.push((true, cand));
            }
        }
        let root_collected = collect_literal_candidates_from(
            root,
            &root_node,
            value,
            root_doc,
            leaf_path,
            0,
            leaf_nu,
            ty,
            unit.as_deref(),
            converted_leaves,
            synthetic_null_paths,
            Some(validator),
        )?;
        for ptr in root_collected.unconditional_leaf_ptrs {
            push_unique_pointer(&mut extra_uncond_ptrs, ptr);
        }
        for cand in root_collected.candidates {
            raw_cands.push((false, cand));
        }

        let (mut leaf_ptrs, forbidden_ptrs, guard_constrained) = collect_scope_leaf_constraints(
            root,
            scope_slice,
            root_doc,
            elem_path,
            leaf_path,
            synthetic_null_paths,
            cond_guards,
        )?;
        any_guard_constrained |= guard_constrained;
        for ptr in extra_uncond_ptrs {
            push_unique_pointer(&mut leaf_ptrs, ptr);
        }
        if !any_currently_invalid && let Some(cur_leaf_val) = doc_at_path(root_doc, leaf_path) {
            for ptr in &leaf_ptrs {
                if ptr != &contains_node.pointer
                    && !ptr.starts_with(&format!("{}/", contains_node.pointer))
                    && !validator
                        .is_valid(ptr, cur_leaf_val)
                        .map_err(|e| format!("failed to validate leaf against `{ptr}`: {e}"))?
                {
                    any_currently_invalid = true;
                    break;
                }
            }
        }

        let cur_doc_val = doc_at_path(root_doc, leaf_path).cloned();
        let mut valid_cands: Vec<((bool, bool, bool), serde_json::Value)> = Vec::new();
        for (from_contains, cand) in raw_cands {
            if !leaf_literal_satisfies_constraints(
                &cand.lit,
                &leaf_ptrs,
                &forbidden_ptrs,
                validator,
            )? {
                continue;
            }
            if let Some(ptr) = &cand.source_leaf_ptr
                && !validator
                    .is_valid(ptr, &cand.lit)
                    .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
            {
                continue;
            }
            let prefer_unchanged = !want_match
                && cur_doc_val
                    .as_ref()
                    .is_some_and(|cur| json_values_equal(cur, &cand.lit));
            let score = (from_contains, prefer_unchanged, cand.exact);
            if let Some((prev_score, _)) = valid_cands
                .iter_mut()
                .find(|(_, prev)| json_values_equal(prev, &cand.lit))
            {
                if score > *prev_score {
                    *prev_score = score;
                }
            } else {
                valid_cands.push((score, cand.lit));
            }
        }
        // Always supply valid canonical, current, and decoder-supported alternate wire spellings
        // (e.g. padded `base64url` `"AQ=="` when `"AQ"` matches `contains`) for both matching and
        // nonmatching element restoration.
        let wire_spellings = collect_valid_wire_spellings(
            leaf_nu,
            ty,
            unit.as_deref(),
            cur_doc_val.as_ref(),
            &leaf_ptrs,
            &forbidden_ptrs,
            validator,
        )?;
        for (wire_lit, wire_exact) in wire_spellings {
            if valid_cands
                .iter()
                .any(|(_, prev)| json_values_equal(prev, &wire_lit))
            {
                continue;
            }
            let prefer_unchanged = !want_match
                && cur_doc_val
                    .as_ref()
                    .is_some_and(|cur| json_values_equal(cur, &wire_lit));
            valid_cands.push(((false, prefer_unchanged, wire_exact), wire_lit));
        }
        if !valid_cands.is_empty() {
            valid_cands.sort_by_key(|a| std::cmp::Reverse(a.0));
            leaf_choices.push((
                leaf_path.clone(),
                valid_cands
                    .into_iter()
                    .map(|((_, _, exact), lit)| (lit, exact))
                    .collect(),
            ));
        }
    }
    if leaf_choices.is_empty() {
        return Ok(None);
    }

    let assignments = build_joint_leaf_assignments(&leaf_choices);
    let mut best: Option<(bool, PlainLeafAssignment)> = None;
    for assign in assignments {
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
            Vec::with_capacity(assign.len());
        for (path, lit, _) in &assign {
            if let Some(slot) = doc_at_path_mut(root_doc, path) {
                let old = std::mem::replace(slot, lit.clone());
                saved.push((path.clone(), old));
            }
        }
        let matches = if let Some(elem_doc) = doc_at_path(root_doc, elem_path) {
            validator
                .is_valid(&contains_node.pointer, elem_doc)
                .map_err(|e| {
                    format!(
                        "failed to validate `contains` at `{}`: {e}",
                        contains_node.pointer
                    )
                })?
        } else {
            false
        };
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                *slot = old;
            }
        }
        if matches != want_match {
            continue;
        }
        let all_exact = assign.iter().all(|(_, _, ex)| *ex);
        let plain: PlainLeafAssignment = assign
            .into_iter()
            .map(|(path, lit, _)| (path, lit))
            .collect();
        if all_exact {
            return Ok(Some((
                any_currently_invalid || any_guard_constrained,
                true,
                plain,
            )));
        }
        if best.is_none() {
            best = Some((false, plain));
        }
    }
    Ok(best.map(|(ex, plain)| (any_currently_invalid || any_guard_constrained, ex, plain)))
}

const MAX_CONTAINS_PLANS: usize = 128;
const MAX_CONTAINS_VISITED_STATES: usize = 4096;

struct EligibleContainsElem {
    triggers_forbid: bool,
    guard_constrained: bool,
    exact: bool,
    array_idx: usize,
    old_key: String,
    new_key: String,
    assign: PlainLeafAssignment,
}

/// Collect JSON pointers to subschemas (`if` with `then: false`, or `not`) that forbid `cur_path` when they evaluate to `true`.
fn collect_forbid_guard_pointers<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    target_path: &[ConcreteSegment],
    depth: usize,
    cond_guards: &[JointCondGuard],
    visited: &mut HashSet<(usize, String)>,
    out: &mut Vec<String>,
) {
    let Some(obj) = node.value.as_object() else {
        return;
    };
    if !visited.insert((depth, node.pointer.clone())) {
        return;
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };
    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target) = resolve_local_ref(root, active_res, &local_pointer) {
            collect_forbid_guard_pointers(
                root,
                &target,
                target_path,
                depth,
                cond_guards,
                visited,
                out,
            );
        }
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, b) in branches.iter().enumerate() {
            let child = SchemaNode::child(b, format!("{}/allOf/{i}", node.pointer), active_res);
            collect_forbid_guard_pointers(
                root,
                &child,
                target_path,
                depth,
                cond_guards,
                visited,
                out,
            );
        }
    }
    if depth == target_path.len() {
        if obj.contains_key("if") && obj.get("then") == Some(&serde_json::Value::Bool(false)) {
            push_unique_pointer(out, format!("{}/if", node.pointer));
        }
        if obj.contains_key("not") {
            push_unique_pointer(out, format!("{}/not", node.pointer));
        }
        for g in cond_guards {
            if g.path == target_path && !g.expected {
                push_unique_pointer(out, g.pointer.clone());
            }
        }
        return;
    }
    if let Some(seg) = target_path.get(depth) {
        let eff = EffectiveObj {
            map: obj,
            pointer: node.pointer.clone(),
            resource_ptr: active_res.to_string(),
        };
        let child_nodes = match seg {
            ConcreteSegment::Field(k) => {
                collect_property_nodes(root, &[eff], k).unwrap_or_default()
            }
            ConcreteSegment::Index(i) => collect_item_nodes(root, &[eff], *i),
        };
        for child in child_nodes {
            collect_forbid_guard_pointers(
                root,
                &child,
                target_path,
                depth + 1,
                cond_guards,
                visited,
                out,
            );
        }
    }
}

/// Whether applying `assign` alone to `root_doc` makes any forbid guard pointer evaluate to `true` at `cur_path`.
fn assignment_triggers_forbid(
    root_doc: &mut serde_json::Value,
    cur_path: &[ConcreteSegment],
    assign: &PlainLeafAssignment,
    forbid_ptrs: &[String],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if forbid_ptrs.is_empty() {
        return Ok(false);
    }
    let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
        Vec::with_capacity(assign.len());
    for (path, lit) in assign {
        if let Some(slot) = doc_at_path_mut(root_doc, path) {
            let old = std::mem::replace(slot, lit.clone());
            saved.push((path.clone(), old));
        }
    }
    let triggered = (|| -> Result<bool, String> {
        let Some(cur_doc) = doc_at_path(root_doc, cur_path) else {
            return Ok(false);
        };
        for ptr in forbid_ptrs {
            if validator
                .is_valid(ptr, cur_doc)
                .map_err(|e| format!("failed to validate forbid guard `{ptr}`: {e}"))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    for (path, old) in saved.into_iter().rev() {
        if let Some(slot) = doc_at_path_mut(root_doc, &path) {
            *slot = old;
        }
    }
    triggered
}

/// Check whether `uniqueItems: true` applies unconditionally to the array at `target_path` from `node` (following `$ref`, `allOf`, boolean `if`, active `dependentSchemas`, and `properties`/`items`).
fn array_has_unique_items<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    root_doc: &serde_json::Value,
    target_path: &[ConcreteSegment],
    depth: usize,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    visited: &mut HashSet<(usize, String)>,
) -> Result<bool, String> {
    let Some(obj) = node.value.as_object() else {
        return Ok(false);
    };
    if !visited.insert((depth, node.pointer.clone())) {
        return Ok(false);
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };
    if depth == target_path.len() && obj.get("uniqueItems") == Some(&serde_json::Value::Bool(true))
    {
        return Ok(true);
    }
    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer)
            && array_has_unique_items(
                root,
                &target_node,
                root_doc,
                target_path,
                depth,
                synthetic_null_paths,
                visited,
            )?
        {
            return Ok(true);
        }
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, branch) in branches.iter().enumerate() {
            let branch_node =
                SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
            if array_has_unique_items(
                root,
                &branch_node,
                root_doc,
                target_path,
                depth,
                synthetic_null_paths,
                visited,
            )? {
                return Ok(true);
            }
        }
    }
    if let Some(serde_json::Value::Bool(b)) = obj.get("if") {
        let kw = if *b { "then" } else { "else" };
        if let Some(target) = obj.get(kw) {
            let target_node =
                SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
            if array_has_unique_items(
                root,
                &target_node,
                root_doc,
                target_path,
                depth,
                synthetic_null_paths,
                visited,
            )? {
                return Ok(true);
            }
        }
    }
    if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object())
        && let Some(doc_obj) =
            doc_at_path(root_doc, &target_path[..depth]).and_then(|v| v.as_object())
    {
        for (k, dep_schema) in deps {
            if !doc_obj.contains_key(k) {
                continue;
            }
            let mut trigger_path = target_path[..depth].to_vec();
            trigger_path.push(ConcreteSegment::Field(k.clone()));
            if synthetic_null_paths.contains(&trigger_path) {
                continue;
            }
            let dep_node = SchemaNode::child(
                dep_schema,
                format!(
                    "{}/dependentSchemas/{}",
                    node.pointer,
                    escape_json_pointer(k)
                ),
                active_res,
            );
            if array_has_unique_items(
                root,
                &dep_node,
                root_doc,
                target_path,
                depth,
                synthetic_null_paths,
                visited,
            )? {
                return Ok(true);
            }
        }
    }
    if let Some(seg) = target_path.get(depth) {
        let eff = EffectiveObj {
            map: obj,
            pointer: node.pointer.clone(),
            resource_ptr: active_res.to_string(),
        };
        let child_nodes = match seg {
            ConcreteSegment::Field(k) => collect_property_nodes(root, &[eff], k)?,
            ConcreteSegment::Index(i) => collect_item_nodes(root, &[eff], *i),
        };
        for child in child_nodes {
            if array_has_unique_items(
                root,
                &child,
                root_doc,
                target_path,
                depth + 1,
                synthetic_null_paths,
                visited,
            )? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Greedily pick `k` elements from `eligible` in O(N) time prioritizing duplicate-breaking elements that map to unused resulting wire values so `uniqueItems` and distinct value classes are satisfied without combinatorial search.
fn select_distinct_class_plan(
    eligible: &[EligibleContainsElem],
    old_counts: &HashMap<String, usize>,
    k: usize,
    reverse: bool,
) -> Vec<usize> {
    if k == 0 || eligible.len() < k {
        return Vec::new();
    }
    let mut counts = old_counts.clone();
    let mut picked = vec![false; eligible.len()];
    let mut chosen_new_keys: HashSet<&str> = HashSet::new();
    let mut plan = Vec::with_capacity(k);
    let order: Vec<usize> = if reverse {
        (0..eligible.len()).rev().collect()
    } else {
        (0..eligible.len()).collect()
    };

    for phase in 0..5u8 {
        if plan.len() == k {
            break;
        }
        for &j in &order {
            if plan.len() == k {
                break;
            }
            if picked[j] {
                continue;
            }
            let e = &eligible[j];
            let old_c = counts.get(&e.old_key).copied().unwrap_or(0);
            let new_c = counts.get(&e.new_key).copied().unwrap_or(0);
            let new_unused_in_plan = !chosen_new_keys.contains(e.new_key.as_str());
            let take = match phase {
                0 => old_c > 1 && new_c == 0,
                1 => new_c == 0,
                2 => old_c > 1 && new_unused_in_plan,
                3 => new_unused_in_plan,
                _ => true,
            };
            if take {
                picked[j] = true;
                chosen_new_keys.insert(e.new_key.as_str());
                if let Some(c) = counts.get_mut(&e.old_key) {
                    *c = c.saturating_sub(1);
                }
                *counts.entry(e.new_key.clone()).or_insert(0) += 1;
                plan.push(j);
            }
        }
    }
    plan.sort_unstable();
    plan
}

/// Enumerate bounded noncontiguous `k`-subsets of `eligible`, pruning dead-end states when remaining distinct value classes cannot satisfy `unique_items` and capping total visited states.
#[allow(clippy::too_many_arguments)]
fn enumerate_contains_k_subsets(
    eligible: &[EligibleContainsElem],
    k: usize,
    start: usize,
    unique_items: bool,
    require_globally_unused_new: bool,
    counts: &mut HashMap<String, usize>,
    chosen_new_keys: &mut HashSet<String>,
    current: &mut Vec<usize>,
    visited_states: &mut usize,
    plans: &mut Vec<Vec<usize>>,
) {
    if plans.len() >= MAX_CONTAINS_PLANS || *visited_states >= MAX_CONTAINS_VISITED_STATES {
        return;
    }
    *visited_states += 1;
    if current.len() == k {
        if !plans.contains(current) {
            plans.push(current.clone());
        }
        return;
    }
    let remaining_needed = k - current.len();
    if eligible.len().saturating_sub(start) < remaining_needed {
        return;
    }
    if unique_items {
        // Prune immediately when fewer than `remaining_needed` distinct usable `new_key` classes
        // remain in `eligible[start..]`.
        let mut avail_classes: HashSet<&str> = HashSet::with_capacity(remaining_needed);
        for e in &eligible[start..] {
            if chosen_new_keys.contains(&e.new_key) {
                continue;
            }
            if require_globally_unused_new && counts.get(&e.new_key).copied().unwrap_or(0) > 0 {
                continue;
            }
            avail_classes.insert(e.new_key.as_str());
            if avail_classes.len() >= remaining_needed {
                break;
            }
        }
        if avail_classes.len() < remaining_needed {
            return;
        }
    }
    for j in start..=(eligible.len() - remaining_needed) {
        if plans.len() >= MAX_CONTAINS_PLANS || *visited_states >= MAX_CONTAINS_VISITED_STATES {
            return;
        }
        let e = &eligible[j];
        if unique_items {
            if chosen_new_keys.contains(&e.new_key) {
                continue;
            }
            if require_globally_unused_new && counts.get(&e.new_key).copied().unwrap_or(0) > 0 {
                continue;
            }
        }
        if let Some(c) = counts.get_mut(&e.old_key) {
            *c = c.saturating_sub(1);
        }
        *counts.entry(e.new_key.clone()).or_insert(0) += 1;
        let inserted_new = chosen_new_keys.insert(e.new_key.clone());
        current.push(j);
        enumerate_contains_k_subsets(
            eligible,
            k,
            j + 1,
            unique_items,
            require_globally_unused_new,
            counts,
            chosen_new_keys,
            current,
            visited_states,
            plans,
        );
        current.pop();
        if inserted_new {
            chosen_new_keys.remove(&e.new_key);
        }
        if let Some(c) = counts.get_mut(&e.new_key) {
            *c = c.saturating_sub(1);
        }
        *counts.entry(e.old_key.clone()).or_insert(0) += 1;
    }
}

/// Find distinct valid element assignments (with their resulting canonical element JSON key) for the array element at `elem_path` using schema candidates plus canonical and alternate wire spellings.
#[allow(clippy::too_many_arguments)]
fn find_distinct_element_assignments(
    root: &serde_json::Value,
    value: &Value,
    root_doc: &mut serde_json::Value,
    elem_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    preserve_contains_match: Option<(&str, bool)>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Vec<(String, bool, PlainLeafAssignment)>, String> {
    let root_node = SchemaNode::root(root);
    let mut leaf_choices: Vec<LeafLiteralChoices> = Vec::new();
    for leaf_path in converted_order {
        if !leaf_path.starts_with(elem_path) {
            continue;
        }
        let Some((ty, unit)) = converted_leaves.get(leaf_path) else {
            continue;
        };
        let Some(leaf_nu) = nu_at_path(value, leaf_path) else {
            continue;
        };
        if leaf_nu.is_nothing() {
            continue;
        }
        let root_collected = collect_literal_candidates_from(
            root,
            &root_node,
            value,
            root_doc,
            leaf_path,
            0,
            leaf_nu,
            ty,
            unit.as_deref(),
            converted_leaves,
            synthetic_null_paths,
            Some(validator),
        )?;
        let (mut leaf_ptrs, forbidden_ptrs, _) = collect_scope_leaf_constraints(
            root,
            &[],
            root_doc,
            elem_path,
            leaf_path,
            synthetic_null_paths,
            cond_guards,
        )?;
        for ptr in root_collected.unconditional_leaf_ptrs {
            push_unique_pointer(&mut leaf_ptrs, ptr);
        }
        let cur_doc_val = doc_at_path(root_doc, leaf_path).cloned();
        let mut choices = collect_valid_wire_spellings(
            leaf_nu,
            ty,
            unit.as_deref(),
            cur_doc_val.as_ref(),
            &leaf_ptrs,
            &forbidden_ptrs,
            validator,
        )?;
        for cand in root_collected.candidates {
            if choices
                .iter()
                .any(|(prev, _)| json_values_equal(prev, &cand.lit))
            {
                continue;
            }
            if !leaf_literal_satisfies_constraints(
                &cand.lit,
                &leaf_ptrs,
                &forbidden_ptrs,
                validator,
            )? {
                continue;
            }
            if let Some(ptr) = &cand.source_leaf_ptr
                && !validator
                    .is_valid(ptr, &cand.lit)
                    .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
            {
                continue;
            }
            choices.push((cand.lit, cand.exact));
        }
        if !choices.is_empty() {
            leaf_choices.push((leaf_path.clone(), choices));
        }
    }
    if leaf_choices.is_empty() {
        return Ok(Vec::new());
    }
    let assignments = build_joint_leaf_assignments(&leaf_choices);
    let mut out: Vec<(String, bool, PlainLeafAssignment)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for assign in assignments {
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
            Vec::with_capacity(assign.len());
        for (path, lit, _) in &assign {
            if let Some(slot) = doc_at_path_mut(root_doc, path) {
                let old = std::mem::replace(slot, lit.clone());
                saved.push((path.clone(), old));
            }
        }
        let elem_eval = (|| -> Result<Option<String>, String> {
            let Some(elem_doc) = doc_at_path(root_doc, elem_path) else {
                return Ok(None);
            };
            if let Some((c_ptr, want)) = preserve_contains_match {
                let m = validator
                    .is_valid(c_ptr, elem_doc)
                    .map_err(|e| format!("failed to validate `contains` at `{c_ptr}`: {e}"))?;
                if m != want {
                    return Ok(None);
                }
            }
            Ok(Some(canonical(elem_doc)))
        })();
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                *slot = old;
            }
        }
        if let Some(elem_key) = elem_eval?
            && seen_keys.insert(elem_key.clone())
        {
            let all_exact = assign.iter().all(|(_, _, ex)| *ex);
            let plain: PlainLeafAssignment = assign
                .into_iter()
                .map(|(path, lit, _)| (path, lit))
                .collect();
            out.push((elem_key, all_exact, plain));
        }
    }
    Ok(out)
}

/// Deduplicate duplicate elements of the array at `cur_path` (optionally skipping `locked_indices` and preserving `contains_ptr` match status), applying changes directly to `root_doc` and appending rollback entries to `saved` and `combined`.
#[allow(clippy::too_many_arguments)]
fn deduplicate_array_elements_in_place(
    root: &serde_json::Value,
    value: &Value,
    root_doc: &mut serde_json::Value,
    cur_path: &[ConcreteSegment],
    locked_indices: &HashSet<usize>,
    keep_last: bool,
    contains_ptr: Option<&str>,
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    combined: &mut PlainLeafAssignment,
    saved: &mut Vec<(Vec<ConcreteSegment>, serde_json::Value)>,
    all_exact: &mut bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    let elem_keys: Vec<String> = match doc_at_path(root_doc, cur_path) {
        Some(serde_json::Value::Array(arr)) => arr.iter().map(canonical).collect(),
        _ => return Ok(false),
    };
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, k) in elem_keys.iter().enumerate() {
        groups.entry(k.clone()).or_default().push(i);
    }
    if groups.values().all(|v| v.len() <= 1) {
        return Ok(false);
    }
    let mut used_keys: HashSet<String> = elem_keys.iter().cloned().collect();
    let mut elem_path = cur_path.to_vec();
    let mut changed_any = false;
    let mut dup_groups: Vec<Vec<usize>> = groups.into_values().filter(|v| v.len() > 1).collect();
    dup_groups.sort_by_key(|g| g[0]);

    for mut indices in dup_groups {
        // Choose which index stays untouched: prefer a locked index if one is in the group,
        // otherwise keep either the first or last index.
        let keep_pos = indices
            .iter()
            .position(|idx| locked_indices.contains(idx))
            .unwrap_or(if keep_last { indices.len() - 1 } else { 0 });
        indices.remove(keep_pos);
        for idx in indices {
            if locked_indices.contains(&idx) {
                continue;
            }
            elem_path.push(ConcreteSegment::Index(idx));
            let has_conv = first_converted_under(converted_leaves, &elem_path).is_some();
            if has_conv {
                let preserve_match = if let Some(c_ptr) = contains_ptr {
                    let cur_match = if let Some(elem_doc) = doc_at_path(root_doc, &elem_path) {
                        validator.is_valid(c_ptr, elem_doc).map_err(|e| {
                            format!("failed to validate `contains` at `{c_ptr}`: {e}")
                        })?
                    } else {
                        false
                    };
                    Some((c_ptr, cur_match))
                } else {
                    None
                };
                let cands = find_distinct_element_assignments(
                    root,
                    value,
                    root_doc,
                    &elem_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    preserve_match,
                    validator,
                )?;
                if let Some((new_key, exact, assign)) =
                    cands.into_iter().find(|(k, _, _)| !used_keys.contains(k))
                {
                    used_keys.insert(new_key);
                    *all_exact &= exact;
                    for (path, lit) in assign {
                        if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                            let old = std::mem::replace(slot, lit.clone());
                            saved.push((path.clone(), old));
                            combined.push((path, lit));
                            changed_any = true;
                        }
                    }
                }
            }
            elem_path.pop();
        }
    }
    Ok(changed_any)
}

/// Restore array elements to satisfy a positive `contains` constraint (including `minContains`, `maxContains`, and `uniqueItems`) by prioritizing O(N) distinct-value-class selection, fast prefix/suffix plans, and bounded noncontiguous subset enumeration against root and guard validation.
#[allow(clippy::too_many_arguments)]
fn try_restore_contains_for_node<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    contains_val: &'a serde_json::Value,
    active_res: &'a str,
    value: &Value,
    root_doc: &mut serde_json::Value,
    cur_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Option<ScoredContainsAssignment>, String> {
    let Some(obj) = node.value.as_object() else {
        return Ok(None);
    };
    let old_elem_keys: Vec<String> = match doc_at_path(root_doc, cur_path) {
        Some(serde_json::Value::Array(arr)) => arr.iter().map(canonical).collect(),
        _ => return Ok(None),
    };
    let arr_len = old_elem_keys.len();
    let mut old_counts: HashMap<String, usize> = HashMap::new();
    for key in &old_elem_keys {
        *old_counts.entry(key.clone()).or_insert(0) += 1;
    }
    let unique_items = obj.get("uniqueItems") == Some(&serde_json::Value::Bool(true))
        || array_has_unique_items(
            root,
            &SchemaNode::root(root),
            root_doc,
            cur_path,
            0,
            synthetic_null_paths,
            &mut HashSet::new(),
        )?;

    let contains_node = SchemaNode::child(
        contains_val,
        format!("{}/contains", node.pointer),
        active_res,
    );
    let min_contains = obj.get("minContains").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
    let max_contains = obj
        .get("maxContains")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let mut matching_indices = Vec::new();
    let mut non_matching_indices = Vec::new();
    for i in 0..arr_len {
        let Some(elem_doc) = doc_at_path(root_doc, cur_path)
            .and_then(|v| v.as_array())
            .and_then(|a| a.get(i))
        else {
            continue;
        };
        if validator
            .is_valid(&contains_node.pointer, elem_doc)
            .map_err(|e| {
                format!(
                    "failed to validate `contains` at `{}`: {e}",
                    contains_node.pointer
                )
            })?
        {
            matching_indices.push(i);
        } else {
            non_matching_indices.push(i);
        }
    }

    let mut forbid_ptrs: Vec<String> = Vec::new();
    collect_forbid_guard_pointers(
        root,
        &SchemaNode::root(root),
        cur_path,
        0,
        cond_guards,
        &mut HashSet::new(),
        &mut forbid_ptrs,
    );
    let mut eligible: Vec<EligibleContainsElem> = Vec::new();
    let compute_new_elem_key = |doc: &mut serde_json::Value,
                                elem_path: &[ConcreteSegment],
                                assign: &PlainLeafAssignment|
     -> String {
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
            Vec::with_capacity(assign.len());
        for (path, lit) in assign {
            if let Some(slot) = doc_at_path_mut(doc, path) {
                let old = std::mem::replace(slot, lit.clone());
                saved.push((path.clone(), old));
            }
        }
        let key = doc_at_path(doc, elem_path)
            .map(canonical)
            .unwrap_or_default();
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(doc, &path) {
                *slot = old;
            }
        }
        key
    };

    let (min_k, max_k) = if matching_indices.len() < min_contains {
        let needed = min_contains - matching_indices.len();
        if max_contains.is_some_and(|m| m < min_contains) || non_matching_indices.len() < needed {
            return Ok(None);
        }
        let mut elem_path = cur_path.to_vec();
        for i in non_matching_indices {
            elem_path.push(ConcreteSegment::Index(i));
            let has_conv = first_converted_under(converted_leaves, &elem_path).is_some();
            if has_conv
                && let Some((guard_constrained, exact, assign)) =
                    find_element_assignment_for_contains(
                        root,
                        &contains_node,
                        value,
                        root_doc,
                        &elem_path,
                        converted_leaves,
                        converted_order,
                        synthetic_null_paths,
                        cond_guards,
                        true,
                        validator,
                    )?
            {
                let new_key = compute_new_elem_key(root_doc, &elem_path, &assign);
                let triggers_forbid = assignment_triggers_forbid(
                    root_doc,
                    cur_path,
                    &assign,
                    &forbid_ptrs,
                    validator,
                )?;
                eligible.push(EligibleContainsElem {
                    triggers_forbid,
                    guard_constrained,
                    exact,
                    array_idx: i,
                    old_key: old_elem_keys[i].clone(),
                    new_key,
                    assign,
                });
            }
            elem_path.pop();
        }
        if eligible.len() < needed {
            return Ok(None);
        }
        eligible
            .sort_by_key(|e| std::cmp::Reverse((!e.triggers_forbid, e.guard_constrained, e.exact)));
        let max_extra = max_contains
            .map_or(eligible.len(), |m| m.saturating_sub(matching_indices.len()))
            .min(eligible.len());
        (needed, max_extra)
    } else if let Some(max_c) = max_contains
        && matching_indices.len() > max_c
    {
        let excess = matching_indices.len() - max_c;
        let mut elem_path = cur_path.to_vec();
        for &i in &matching_indices {
            elem_path.push(ConcreteSegment::Index(i));
            let has_conv = first_converted_under(converted_leaves, &elem_path).is_some();
            if has_conv
                && let Some((guard_constrained, exact, assign)) =
                    find_element_assignment_for_contains(
                        root,
                        &contains_node,
                        value,
                        root_doc,
                        &elem_path,
                        converted_leaves,
                        converted_order,
                        synthetic_null_paths,
                        cond_guards,
                        false,
                        validator,
                    )?
            {
                let new_key = compute_new_elem_key(root_doc, &elem_path, &assign);
                let triggers_forbid = assignment_triggers_forbid(
                    root_doc,
                    cur_path,
                    &assign,
                    &forbid_ptrs,
                    validator,
                )?;
                eligible.push(EligibleContainsElem {
                    triggers_forbid,
                    guard_constrained,
                    exact,
                    array_idx: i,
                    old_key: old_elem_keys[i].clone(),
                    new_key,
                    assign,
                });
            }
            elem_path.pop();
        }
        if eligible.len() < excess {
            return Ok(None);
        }
        eligible
            .sort_by_key(|e| std::cmp::Reverse((!e.triggers_forbid, e.guard_constrained, e.exact)));
        let max_removable = matching_indices
            .len()
            .saturating_sub(min_contains)
            .min(eligible.len());
        (excess, max_removable.max(excess))
    } else {
        return Ok(None);
    };

    let mut plans: Vec<Vec<usize>> = Vec::new();
    let mut push_plan = |mut plan: Vec<usize>| {
        plan.sort_unstable();
        if !plan.is_empty() && plans.len() < MAX_CONTAINS_PLANS && !plans.contains(&plan) {
            plans.push(plan);
        }
    };

    // Priority 1: O(N) distinct-value-class & duplicate-breaking selection (forward & reverse).
    let dup_target = old_counts
        .values()
        .map(|&c| c.saturating_sub(1))
        .sum::<usize>()
        .clamp(min_k, max_k);
    for k in [min_k, dup_target, max_k] {
        push_plan(select_distinct_class_plan(&eligible, &old_counts, k, false));
        push_plan(select_distinct_class_plan(&eligible, &old_counts, k, true));
    }

    // Priority 2: Fast O(1) prefix, suffix, single-element, and incremental count plans.
    push_plan((0..min_k).collect());
    if eligible.len() > min_k {
        push_plan(((eligible.len() - min_k)..eligible.len()).collect());
    }
    if min_k == 1 {
        for j in 1..eligible.len().min(MAX_BRANCH_LEAF_COMBOS) {
            push_plan(vec![j]);
        }
    }
    if max_k > min_k {
        push_plan((0..max_k).collect());
        for k in (min_k + 1)..max_k.min(min_k + 16) {
            push_plan((0..k).collect());
        }
    }

    // Priority 3: Bounded noncontiguous `k`-subset enumeration, pruning dead-end states under
    // `uniqueItems` and strictly capping total visited states.
    let mut current = Vec::new();
    let mut chosen_new = HashSet::new();
    let mut visited_states = 0usize;
    for k in min_k..=max_k {
        if plans.len() >= MAX_CONTAINS_PLANS || visited_states >= MAX_CONTAINS_VISITED_STATES {
            break;
        }
        let mut counts = old_counts.clone();
        chosen_new.clear();
        current.clear();
        enumerate_contains_k_subsets(
            &eligible,
            k,
            0,
            unique_items,
            true,
            &mut counts,
            &mut chosen_new,
            &mut current,
            &mut visited_states,
            &mut plans,
        );
        if unique_items
            && plans.len() < MAX_CONTAINS_PLANS
            && visited_states < MAX_CONTAINS_VISITED_STATES
        {
            let mut counts_relaxed = old_counts.clone();
            chosen_new.clear();
            current.clear();
            enumerate_contains_k_subsets(
                &eligible,
                k,
                0,
                true,
                false,
                &mut counts_relaxed,
                &mut chosen_new,
                &mut current,
                &mut visited_states,
                &mut plans,
            );
        }
    }

    let mut best: Option<ScoredContainsAssignment> = None;
    for plan in plans {
        let mut combined: PlainLeafAssignment = Vec::new();
        let mut all_exact = true;
        let mut locked: HashSet<usize> = HashSet::with_capacity(plan.len());
        for &idx in &plan {
            let elem = &eligible[idx];
            all_exact &= elem.exact;
            locked.insert(elem.array_idx);
            combined.extend(elem.assign.iter().cloned());
        }
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> =
            Vec::with_capacity(combined.len());
        for (path, lit) in &combined {
            if let Some(slot) = doc_at_path_mut(root_doc, path) {
                let old = std::mem::replace(slot, lit.clone());
                saved.push((path.clone(), old));
            }
        }
        let dedup_res = if unique_items {
            deduplicate_array_elements_in_place(
                root,
                value,
                root_doc,
                cur_path,
                &locked,
                false,
                Some(&contains_node.pointer),
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                cond_guards,
                &mut combined,
                &mut saved,
                &mut all_exact,
                validator,
            )
        } else {
            Ok(false)
        };
        let eval_res = match dedup_res {
            Err(e) => Err(e),
            Ok(_) => (|| -> Result<(bool, bool, bool), String> {
                for g in cond_guards {
                    let Some(g_doc) = doc_at_path(root_doc, &g.path) else {
                        return Ok((false, false, false));
                    };
                    let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                        format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                    })?;
                    if cond != g.expected {
                        return Ok((false, false, false));
                    }
                }
                let full_valid = validator
                    .is_valid("", root_doc)
                    .map_err(|e| format!("failed to validate candidate document: {e}"))?;
                let node_valid = if full_valid {
                    true
                } else if let Some(cur_doc) = doc_at_path(root_doc, cur_path) {
                    validator.is_valid(&node.pointer, cur_doc).map_err(|e| {
                        format!("failed to validate subschema `{}`: {e}", node.pointer)
                    })?
                } else {
                    false
                };
                Ok((true, full_valid, node_valid))
            })(),
        };
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                *slot = old;
            }
        }
        let (guards_ok, full_valid, node_valid) = eval_res?;
        if !guards_ok || !(full_valid || node_valid) {
            continue;
        }
        let score = (full_valid, node_valid, all_exact);
        if score == (true, true, true) {
            return Ok(Some((score, combined)));
        }
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, combined));
        }
    }
    Ok(best)
}

/// Deduplicate duplicate wire elements of an array under `uniqueItems: true` using decoder-supported alternate wire spellings and schema candidates.
#[allow(clippy::too_many_arguments)]
fn try_restore_unique_items_for_node<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &mut serde_json::Value,
    cur_path: &[ConcreteSegment],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &[JointCondGuard],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Option<ScoredContainsAssignment>, String> {
    let empty_locked = HashSet::new();
    let mut best: Option<ScoredContainsAssignment> = None;
    for keep_last in [false, true] {
        let mut combined: PlainLeafAssignment = Vec::new();
        let mut saved: Vec<(Vec<ConcreteSegment>, serde_json::Value)> = Vec::new();
        let mut all_exact = true;
        let dedup_res = deduplicate_array_elements_in_place(
            root,
            value,
            root_doc,
            cur_path,
            &empty_locked,
            keep_last,
            None,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            cond_guards,
            &mut combined,
            &mut saved,
            &mut all_exact,
            validator,
        );
        let eval_res = match dedup_res {
            Err(e) => Err(e),
            Ok(false) => Ok((false, false, false)),
            Ok(true) => (|| -> Result<(bool, bool, bool), String> {
                for g in cond_guards {
                    let Some(g_doc) = doc_at_path(root_doc, &g.path) else {
                        return Ok((false, false, false));
                    };
                    let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                        format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                    })?;
                    if cond != g.expected {
                        return Ok((false, false, false));
                    }
                }
                let full_valid = validator
                    .is_valid("", root_doc)
                    .map_err(|e| format!("failed to validate candidate document: {e}"))?;
                let node_valid = if full_valid {
                    true
                } else if let Some(cur_doc) = doc_at_path(root_doc, cur_path) {
                    validator.is_valid(&node.pointer, cur_doc).map_err(|e| {
                        format!("failed to validate subschema `{}`: {e}", node.pointer)
                    })?
                } else {
                    false
                };
                Ok((true, full_valid, node_valid))
            })(),
        };
        for (path, old) in saved.into_iter().rev() {
            if let Some(slot) = doc_at_path_mut(root_doc, &path) {
                *slot = old;
            }
        }
        let (guards_ok, full_valid, node_valid) = eval_res?;
        if !guards_ok || !(full_valid || node_valid) {
            continue;
        }
        let score = (full_valid, node_valid, all_exact);
        if score == (true, true, true) {
            return Ok(Some((score, combined)));
        }
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, combined));
        }
    }
    Ok(best)
}

#[allow(clippy::too_many_arguments)]
fn restore_correlated_literals_walk<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &mut serde_json::Value,
    cur_path: &mut Vec<ConcreteSegment>,
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    cond_guards: &mut Vec<JointCondGuard>,
    visited: &mut HashSet<(Vec<ConcreteSegment>, String)>,
    changed: &mut bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if first_converted_under(converted_leaves, cur_path).is_none() {
        return Ok(false);
    }
    let Some(obj) = node.value.as_object() else {
        return Ok(false);
    };
    if !visited.insert((cur_path.clone(), node.pointer.clone())) {
        return Ok(false);
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };

    if let Some(contains_val) = obj.get("contains")
        && contains_val.is_object()
        && doc_at_path(root_doc, cur_path).is_some_and(|v| v.is_array())
        && let Some(((full_valid, _, _), best_assign)) = try_restore_contains_for_node(
            root,
            node,
            contains_val,
            active_res,
            value,
            root_doc,
            cur_path,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            cond_guards,
            validator,
        )?
    {
        for (path, lit) in best_assign {
            if let Some(slot) = doc_at_path_mut(root_doc, &path)
                && *slot != lit
            {
                *slot = lit;
                *changed = true;
            }
        }
        if full_valid
            || validator
                .is_valid("", root_doc)
                .map_err(|e| format!("failed to validate document: {e}"))?
        {
            return Ok(true);
        }
    }

    if obj.get("uniqueItems") == Some(&serde_json::Value::Bool(true))
        && doc_at_path(root_doc, cur_path).is_some_and(|v| v.is_array())
        && let Some(((full_valid, _, _), best_assign)) = try_restore_unique_items_for_node(
            root,
            node,
            value,
            root_doc,
            cur_path,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            cond_guards,
            validator,
        )?
    {
        for (path, lit) in best_assign {
            if let Some(slot) = doc_at_path_mut(root_doc, &path)
                && *slot != lit
            {
                *slot = lit;
                *changed = true;
            }
        }
        if full_valid
            || validator
                .is_valid("", root_doc)
                .map_err(|e| format!("failed to validate document: {e}"))?
        {
            return Ok(true);
        }
    }

    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer)
            && restore_correlated_literals_walk(
                root,
                &target_node,
                value,
                root_doc,
                cur_path,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                cond_guards,
                visited,
                changed,
                validator,
            )?
        {
            return Ok(true);
        }
    }

    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, branch) in branches.iter().enumerate() {
            let branch_node =
                SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
            if restore_correlated_literals_walk(
                root,
                &branch_node,
                value,
                root_doc,
                cur_path,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                cond_guards,
                visited,
                changed,
                validator,
            )? {
                return Ok(true);
            }
        }
    }

    if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object()) {
        let present_keys: Vec<String> = doc_at_path(root_doc, cur_path)
            .and_then(|v| v.as_object())
            .map(|m| {
                deps.keys()
                    .filter(|k| m.contains_key(*k))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for k in present_keys {
            if let Some(dep_schema) = deps.get(&k) {
                let dep_node = SchemaNode::child(
                    dep_schema,
                    format!(
                        "{}/dependentSchemas/{}",
                        node.pointer,
                        escape_json_pointer(&k)
                    ),
                    active_res,
                );
                if let Some(((full_valid, _, _, _), best_assign)) =
                    try_restore_joint_literals_for_scope(
                        root,
                        node,
                        std::slice::from_ref(&dep_node),
                        value,
                        root_doc,
                        cur_path,
                        converted_leaves,
                        converted_order,
                        synthetic_null_paths,
                        cond_guards,
                        true,
                        validator,
                    )?
                {
                    for (path, lit) in best_assign {
                        if let Some(slot) = doc_at_path_mut(root_doc, &path)
                            && *slot != lit
                        {
                            *slot = lit;
                            *changed = true;
                        }
                    }
                    if full_valid
                        || validator
                            .is_valid("", root_doc)
                            .map_err(|e| format!("failed to validate document: {e}"))?
                    {
                        return Ok(true);
                    }
                }
                if restore_correlated_literals_walk(
                    root,
                    &dep_node,
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    visited,
                    changed,
                    validator,
                )? {
                    return Ok(true);
                }
            }
        }
    }

    let saved_guards_len = cond_guards.len();
    let tail_res = (|| -> Result<bool, String> {
        if let Some(if_val) = obj.get("if") {
            match if_val {
                serde_json::Value::Bool(b) => {
                    let kw = if *b { "then" } else { "else" };
                    if let Some(target) = obj.get(kw) {
                        let target_node =
                            SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
                        if let Some(((full_valid, _, _, _), best_assign)) =
                            try_restore_joint_literals_for_scope(
                                root,
                                node,
                                std::slice::from_ref(&target_node),
                                value,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                converted_order,
                                synthetic_null_paths,
                                cond_guards,
                                true,
                                validator,
                            )?
                        {
                            for (path, lit) in best_assign {
                                if let Some(slot) = doc_at_path_mut(root_doc, &path)
                                    && *slot != lit
                                {
                                    *slot = lit;
                                    *changed = true;
                                }
                            }
                            if full_valid
                                || validator
                                    .is_valid("", root_doc)
                                    .map_err(|e| format!("failed to validate document: {e}"))?
                            {
                                return Ok(true);
                            }
                        }
                        if restore_correlated_literals_walk(
                            root,
                            &target_node,
                            value,
                            root_doc,
                            cur_path,
                            converted_leaves,
                            converted_order,
                            synthetic_null_paths,
                            cond_guards,
                            visited,
                            changed,
                            validator,
                        )? {
                            return Ok(true);
                        }
                    }
                }
                _ => {
                    let cond_ptr = format!("{}/if", node.pointer);
                    let if_node = SchemaNode::child(if_val, cond_ptr.clone(), active_res);
                    let then_val = obj.get("then");
                    let else_val = obj.get("else");
                    let then_is_false = matches!(then_val, Some(serde_json::Value::Bool(false)));
                    let else_is_false = matches!(else_val, Some(serde_json::Value::Bool(false)));
                    let then_impossible = then_is_false
                        || match then_val {
                            Some(tv) if !matches!(tv, serde_json::Value::Bool(true)) => {
                                let then_node = SchemaNode::child(
                                    tv,
                                    format!("{}/then", node.pointer),
                                    active_res,
                                );
                                !branch_compatible_with_plain_doc(
                                    root,
                                    &then_node,
                                    value,
                                    root_doc,
                                    cur_path,
                                    converted_leaves,
                                    synthetic_null_paths,
                                    validator,
                                )?
                            }
                            _ => false,
                        };
                    let else_impossible = else_is_false
                        || match else_val {
                            Some(ev) if !matches!(ev, serde_json::Value::Bool(true)) => {
                                let else_node = SchemaNode::child(
                                    ev,
                                    format!("{}/else", node.pointer),
                                    active_res,
                                );
                                !branch_compatible_with_plain_doc(
                                    root,
                                    &else_node,
                                    value,
                                    root_doc,
                                    cur_path,
                                    converted_leaves,
                                    synthetic_null_paths,
                                    validator,
                                )?
                            }
                            _ => false,
                        };
                    let initial_cond = if let Some(cur_doc) = doc_at_path(root_doc, cur_path) {
                        validator.is_valid(&cond_ptr, cur_doc).map_err(|e| {
                            format!("failed to validate condition `{cond_ptr}`: {e}")
                        })?
                    } else {
                        false
                    };
                    let ordered = if initial_cond {
                        [true, false]
                    } else {
                        [false, true]
                    };
                    let mut best_if: Option<ScoredBranchAssignment> = None;
                    for expected in ordered {
                        let (scope_nodes, allow_branch_only) = if expected {
                            if then_impossible {
                                continue;
                            }
                            let mut nodes = vec![if_node.clone()];
                            if let Some(tv) = then_val
                                && !matches!(tv, serde_json::Value::Bool(true))
                            {
                                nodes.push(SchemaNode::child(
                                    tv,
                                    format!("{}/then", node.pointer),
                                    active_res,
                                ));
                            }
                            (nodes, true)
                        } else {
                            if else_impossible {
                                continue;
                            }
                            match else_val {
                                Some(ev) if !matches!(ev, serde_json::Value::Bool(true)) => (
                                    vec![SchemaNode::child(
                                        ev,
                                        format!("{}/else", node.pointer),
                                        active_res,
                                    )],
                                    true,
                                ),
                                _ => (Vec::new(), false),
                            }
                        };
                        cond_guards.push(JointCondGuard {
                            path: cur_path.clone(),
                            pointer: cond_ptr.clone(),
                            resource_ptr: active_res.to_string(),
                            expected,
                        });
                        let cand_res = try_restore_joint_literals_for_scope(
                            root,
                            node,
                            &scope_nodes,
                            value,
                            root_doc,
                            cur_path,
                            converted_leaves,
                            converted_order,
                            synthetic_null_paths,
                            cond_guards,
                            allow_branch_only,
                            validator,
                        );
                        cond_guards.pop();
                        if let Some((score, assign)) = cand_res? {
                            if score == (true, true, true, true) {
                                for (path, lit) in assign {
                                    if let Some(slot) = doc_at_path_mut(root_doc, &path)
                                        && *slot != lit
                                    {
                                        *slot = lit;
                                        *changed = true;
                                    }
                                }
                                return Ok(true);
                            }
                            if best_if.as_ref().is_none_or(|(prev, _)| score > *prev) {
                                best_if = Some((score, assign));
                            }
                        }
                    }
                    if let Some(((full_valid, _, _, _), best_assign)) = best_if {
                        for (path, lit) in best_assign {
                            if let Some(slot) = doc_at_path_mut(root_doc, &path)
                                && *slot != lit
                            {
                                *slot = lit;
                                *changed = true;
                            }
                        }
                        if full_valid
                            || validator
                                .is_valid("", root_doc)
                                .map_err(|e| format!("failed to validate document: {e}"))?
                        {
                            return Ok(true);
                        }
                    }
                    for expected in ordered {
                        if expected {
                            if then_impossible {
                                continue;
                            }
                            cond_guards.push(JointCondGuard {
                                path: cur_path.clone(),
                                pointer: cond_ptr.clone(),
                                resource_ptr: active_res.to_string(),
                                expected: true,
                            });
                            let walked_if = restore_correlated_literals_walk(
                                root,
                                &if_node,
                                value,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                converted_order,
                                synthetic_null_paths,
                                cond_guards,
                                visited,
                                changed,
                                validator,
                            );
                            let walked_then = match walked_if {
                                Ok(true) => Ok(true),
                                Ok(false) => {
                                    if let Some(tv) = then_val
                                        && tv.is_object()
                                    {
                                        let then_node = SchemaNode::child(
                                            tv,
                                            format!("{}/then", node.pointer),
                                            active_res,
                                        );
                                        restore_correlated_literals_walk(
                                            root,
                                            &then_node,
                                            value,
                                            root_doc,
                                            cur_path,
                                            converted_leaves,
                                            converted_order,
                                            synthetic_null_paths,
                                            cond_guards,
                                            visited,
                                            changed,
                                            validator,
                                        )
                                    } else {
                                        Ok(false)
                                    }
                                }
                                Err(e) => Err(e),
                            };
                            cond_guards.pop();
                            if walked_then? {
                                return Ok(true);
                            }
                        } else if !else_impossible
                            && let Some(ev) = else_val
                            && ev.is_object()
                        {
                            let else_node =
                                SchemaNode::child(ev, format!("{}/else", node.pointer), active_res);
                            cond_guards.push(JointCondGuard {
                                path: cur_path.clone(),
                                pointer: cond_ptr.clone(),
                                resource_ptr: active_res.to_string(),
                                expected: false,
                            });
                            let walked = restore_correlated_literals_walk(
                                root,
                                &else_node,
                                value,
                                root_doc,
                                cur_path,
                                converted_leaves,
                                converted_order,
                                synthetic_null_paths,
                                cond_guards,
                                visited,
                                changed,
                                validator,
                            );
                            cond_guards.pop();
                            if walked? {
                                return Ok(true);
                            }
                        }
                    }
                    // When `else` is provably ruled out by the plain document, propagate `if`
                    // (and `then`) constraints to sibling `oneOf`/`anyOf` branches on this node;
                    // symmetrically propagate `not if` (and `else`) when `then` is ruled out.
                    if else_impossible && !then_impossible {
                        cond_guards.push(JointCondGuard {
                            path: cur_path.clone(),
                            pointer: cond_ptr,
                            resource_ptr: active_res.to_string(),
                            expected: true,
                        });
                        if let Some(tv) = then_val
                            && tv.is_object()
                        {
                            cond_guards.push(JointCondGuard {
                                path: cur_path.clone(),
                                pointer: format!("{}/then", node.pointer),
                                resource_ptr: active_res.to_string(),
                                expected: true,
                            });
                        }
                    } else if then_impossible && !else_impossible {
                        cond_guards.push(JointCondGuard {
                            path: cur_path.clone(),
                            pointer: cond_ptr,
                            resource_ptr: active_res.to_string(),
                            expected: false,
                        });
                        if let Some(ev) = else_val
                            && ev.is_object()
                        {
                            cond_guards.push(JointCondGuard {
                                path: cur_path.clone(),
                                pointer: format!("{}/else", node.pointer),
                                resource_ptr: active_res.to_string(),
                                expected: true,
                            });
                        }
                    }
                }
            }
        }

        for kw in ["oneOf", "anyOf"] {
            let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) else {
                continue;
            };
            if let Some(inner_node) =
                single_non_null_branch_indexed(root, active_res, &node.pointer, kw, branches)
            {
                if restore_correlated_literals_walk(
                    root,
                    &inner_node,
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    visited,
                    changed,
                    validator,
                )? {
                    return Ok(true);
                }
                continue;
            }

            let mut compat_branches = Vec::new();
            for (idx, branch) in branches.iter().enumerate() {
                let branch_node =
                    SchemaNode::child(branch, format!("{}/{kw}/{idx}", node.pointer), active_res);
                if branch_compatible_with_plain_doc(
                    root,
                    &branch_node,
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    synthetic_null_paths,
                    validator,
                )? {
                    compat_branches.push(branch_node);
                }
            }

            let mut best: Option<ScoredBranchAssignment> = None;
            for branch_node in &compat_branches {
                if let Some((score, plain_assign)) = try_restore_joint_literals_for_scope(
                    root,
                    node,
                    std::slice::from_ref(branch_node),
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    true,
                    validator,
                )? {
                    if score == (true, true, true, true) {
                        for (path, lit) in plain_assign {
                            if let Some(slot) = doc_at_path_mut(root_doc, &path)
                                && *slot != lit
                            {
                                *slot = lit;
                                *changed = true;
                            }
                        }
                        return Ok(true);
                    }
                    if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
                        best = Some((score, plain_assign));
                    }
                }
            }

            if let Some(((full_valid, _, _, _), best_assign)) = best {
                for (path, lit) in best_assign {
                    if let Some(slot) = doc_at_path_mut(root_doc, &path)
                        && *slot != lit
                    {
                        *slot = lit;
                        *changed = true;
                    }
                }
                if full_valid
                    || validator
                        .is_valid("", root_doc)
                        .map_err(|e| format!("failed to validate document: {e}"))?
                {
                    return Ok(true);
                }
            }

            for branch_node in &compat_branches {
                if restore_correlated_literals_walk(
                    root,
                    branch_node,
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    visited,
                    changed,
                    validator,
                )? {
                    return Ok(true);
                }
            }
        }

        let eff = EffectiveObj {
            map: obj,
            pointer: node.pointer.clone(),
            resource_ptr: active_res.to_string(),
        };
        let child_segments: Vec<ConcreteSegment> = match doc_at_path(root_doc, cur_path) {
            Some(serde_json::Value::Object(map)) => map
                .keys()
                .filter_map(|k| {
                    cur_path.push(ConcreteSegment::Field(k.clone()));
                    let has = first_converted_under(converted_leaves, cur_path).is_some();
                    cur_path.pop();
                    has.then(|| ConcreteSegment::Field(k.clone()))
                })
                .collect(),
            Some(serde_json::Value::Array(arr)) => (0..arr.len())
                .filter_map(|i| {
                    cur_path.push(ConcreteSegment::Index(i));
                    let has = first_converted_under(converted_leaves, cur_path).is_some();
                    cur_path.pop();
                    has.then_some(ConcreteSegment::Index(i))
                })
                .collect(),
            _ => Vec::new(),
        };
        for seg in child_segments {
            let child_nodes = {
                let cur_doc = doc_at_path(root_doc, cur_path);
                match (&seg, cur_doc) {
                    (ConcreteSegment::Field(k), Some(doc)) => collect_property_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        k,
                        doc,
                        validator,
                    )?,
                    (ConcreteSegment::Field(k), None) => {
                        collect_property_nodes(root, std::slice::from_ref(&eff), k)?
                    }
                    (ConcreteSegment::Index(i), Some(doc)) => collect_item_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        *i,
                        doc,
                        validator,
                    )?,
                    (ConcreteSegment::Index(i), None) => {
                        collect_item_nodes(root, std::slice::from_ref(&eff), *i)
                    }
                }
            };
            cur_path.push(seg);
            let mut solved = false;
            for child in child_nodes {
                if restore_correlated_literals_walk(
                    root,
                    &child,
                    value,
                    root_doc,
                    cur_path,
                    converted_leaves,
                    converted_order,
                    synthetic_null_paths,
                    cond_guards,
                    visited,
                    changed,
                    validator,
                )? {
                    solved = true;
                    break;
                }
            }
            cur_path.pop();
            if solved {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    cond_guards.truncate(saved_guards_len);
    tail_res
}

/// Select a schema `const`/`enum` literal for the converted leaf at `full_path`, avoiding exponential branch explosion across independent `allOf` conditionals.
#[allow(clippy::too_many_arguments)]
fn select_allowed_literal(
    root: &serde_json::Value,
    value: &Value,
    root_doc: &mut serde_json::Value,
    full_path: &[ConcreteSegment],
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Option<serde_json::Value>, String> {
    let root_node = SchemaNode::root(root);

    // Fast pure-JSON pass without compiling or running any `if` or union branch validators.
    // Schemas with no matching `const`/`enum` literals return immediately.
    let mut collected = collect_literal_candidates_from(
        root,
        &root_node,
        value,
        root_doc,
        full_path,
        0,
        leaf_nu,
        ty,
        unit,
        converted_leaves,
        synthetic_null_paths,
        None,
    )?;
    let alts = alternate_wire_spellings(leaf_nu, ty, unit);
    if collected.candidates.is_empty() && !collected.saw_guarded_revisit && alts.is_empty() {
        return Ok(None);
    }
    if collected.saw_guarded_revisit || collected.saw_union || collected.saw_conditional {
        // Re-collect with `validator` so diamond `$ref` `if` branches track active guards cleanly
        // and incompatible `oneOf`/`anyOf`/`then`/`else` branches are filtered out by plain
        // constraints.
        collected = collect_literal_candidates_from(
            root,
            &root_node,
            value,
            root_doc,
            full_path,
            0,
            leaf_nu,
            ty,
            unit,
            converted_leaves,
            synthetic_null_paths,
            Some(validator),
        )?;
        if collected.candidates.is_empty() && alts.is_empty() {
            return Ok(None);
        }
    }

    let doc_valid_before = validator
        .is_valid("", root_doc)
        .map_err(|e| format!("failed to validate document: {e}"))?;
    if collected.candidates.is_empty() && doc_valid_before {
        return Ok(None);
    }
    let (_, forbidden_leaf_ptrs) = collect_unconditional_leaf_constraints(
        root,
        &root_node,
        root_doc,
        full_path,
        0,
        synthetic_null_paths,
    )?;

    let cur_leaf_ok = if doc_valid_before {
        true
    } else if let Some(cur_val) = doc_at_path(root_doc, full_path) {
        let mut ok = true;
        for ptr in &collected.unconditional_leaf_ptrs {
            if !validator
                .is_valid(ptr, cur_val)
                .map_err(|e| format!("failed to validate leaf against `{ptr}`: {e}"))?
            {
                ok = false;
                break;
            }
        }
        if ok {
            for f_ptr in &forbidden_leaf_ptrs {
                if validator
                    .is_valid(f_ptr, cur_val)
                    .map_err(|e| format!("failed to validate negated contains `{f_ptr}`: {e}"))?
                {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            for (leaf_guards, ptr) in &collected.guarded_leaf_ptrs {
                let mut guards_hold = true;
                for g in leaf_guards {
                    let Some(g_doc) = doc_at_path(root_doc, &full_path[..g.prefix_len]) else {
                        guards_hold = false;
                        break;
                    };
                    let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                        format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                    })?;
                    if cond != g.expected {
                        guards_hold = false;
                        break;
                    }
                }
                if guards_hold
                    && !validator
                        .is_valid(ptr, cur_val)
                        .map_err(|e| format!("failed to validate leaf against `{ptr}`: {e}"))?
                {
                    ok = false;
                    break;
                }
            }
        }
        ok
    } else {
        true
    };

    let mut all_cands: Vec<(bool, LiteralCandidate)> = collected
        .candidates
        .into_iter()
        .map(|c| (false, c))
        .collect();
    if !doc_valid_before {
        if let Ok(canonical_lit) = encode_leaf(leaf_nu, ty, unit, false)
            && doc_at_path(root_doc, full_path)
                .is_none_or(|cur| !json_values_equal(cur, &canonical_lit))
            && !all_cands
                .iter()
                .any(|(_, prev)| json_values_equal(&prev.lit, &canonical_lit))
        {
            all_cands.push((
                true,
                LiteralCandidate {
                    lit: canonical_lit,
                    exact: true,
                    source_leaf_ptr: None,
                    guards: Vec::new(),
                },
            ));
        }
        for (alt_lit, alt_exact) in alts {
            if !all_cands
                .iter()
                .any(|(_, prev)| json_values_equal(&prev.lit, &alt_lit))
            {
                all_cands.push((
                    true,
                    LiteralCandidate {
                        lit: alt_lit,
                        exact: alt_exact,
                        source_leaf_ptr: None,
                        guards: Vec::new(),
                    },
                ));
            }
        }
    }

    let mut best: Option<((bool, bool, bool), serde_json::Value)> = None;
    for (is_synthetic, cand) in all_cands {
        let mut satisfies_leaf = true;
        for ptr in &collected.unconditional_leaf_ptrs {
            if !validator
                .is_valid(ptr, &cand.lit)
                .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
            {
                satisfies_leaf = false;
                break;
            }
        }
        if !satisfies_leaf {
            continue;
        }
        for f_ptr in &forbidden_leaf_ptrs {
            if validator
                .is_valid(f_ptr, &cand.lit)
                .map_err(|e| format!("failed to validate negated contains `{f_ptr}`: {e}"))?
            {
                satisfies_leaf = false;
                break;
            }
        }
        if !satisfies_leaf {
            continue;
        }
        if let Some(ptr) = &cand.source_leaf_ptr
            && !validator
                .is_valid(ptr, &cand.lit)
                .map_err(|e| format!("failed to validate literal against `{ptr}`: {e}"))?
        {
            continue;
        }

        // Substitute `cand.lit` temporarily into `root_doc` at `full_path` to check conditional
        // guards and full-document validity without cloning the entire document.
        let mut saved = cand.lit.clone();
        let swapped = if let Some(slot) = doc_at_path_mut(root_doc, full_path) {
            std::mem::swap(slot, &mut saved);
            true
        } else {
            false
        };
        let eval_res = (|| -> Result<(bool, bool, bool), String> {
            for guard in &cand.guards {
                let Some(guard_doc) = doc_at_path(root_doc, &full_path[..guard.prefix_len]) else {
                    return Ok((false, false, false));
                };
                let ok = validator.is_valid(&guard.pointer, guard_doc).map_err(|e| {
                    format!(
                        "failed to validate conditional guard `{}`: {e}",
                        guard.pointer
                    )
                })?;
                if ok != guard.expected {
                    return Ok((false, false, false));
                }
            }
            let full_valid = validator
                .is_valid("", root_doc)
                .map_err(|e| format!("failed to validate candidate document: {e}"))?;
            let active_guarded_ok = if full_valid {
                true
            } else {
                let mut ok_all = true;
                for (leaf_guards, ptr) in &collected.guarded_leaf_ptrs {
                    let mut guards_hold = true;
                    for g in leaf_guards {
                        let Some(g_doc) = doc_at_path(root_doc, &full_path[..g.prefix_len]) else {
                            guards_hold = false;
                            break;
                        };
                        let cond = validator.is_valid(&g.pointer, g_doc).map_err(|e| {
                            format!("failed to validate conditional guard `{}`: {e}", g.pointer)
                        })?;
                        if cond != g.expected {
                            guards_hold = false;
                            break;
                        }
                    }
                    if guards_hold
                        && !validator.is_valid(ptr, &cand.lit).map_err(|e| {
                            format!("failed to validate literal against `{ptr}`: {e}")
                        })?
                    {
                        ok_all = false;
                        break;
                    }
                }
                ok_all
            };
            Ok((true, full_valid, active_guarded_ok))
        })();
        if swapped && let Some(slot) = doc_at_path_mut(root_doc, full_path) {
            std::mem::swap(slot, &mut saved);
        }
        let (guards_ok, full_valid, active_guarded_ok) = eval_res?;
        if !guards_ok || (!full_valid && doc_valid_before) {
            continue;
        }
        if is_synthetic && !full_valid && (cur_leaf_ok || !active_guarded_ok) {
            continue;
        }
        let score = (full_valid, active_guarded_ok, cand.exact);
        if score == (true, true, true) {
            return Ok(Some(cand.lit));
        }
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, cand.lit));
        }
    }
    Ok(best.map(|(_, lit)| lit))
}

#[allow(clippy::too_many_arguments)]
fn collect_literal_candidates_from<'a>(
    root: &'a serde_json::Value,
    start_node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &serde_json::Value,
    full_path: &[ConcreteSegment],
    start_depth: usize,
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    mut validator: Option<&mut nushell_schema::validate::SubschemaValidator>,
) -> Result<LiteralCollection, String> {
    let mut out = LiteralCollection {
        unconditional_leaf_ptrs: Vec::new(),
        guarded_leaf_ptrs: Vec::new(),
        candidates: Vec::new(),
        saw_guarded_revisit: false,
        saw_union: false,
        saw_conditional: false,
    };
    let mut guards = Vec::new();
    let mut active_stack = HashSet::new();
    let mut visited = HashSet::new();
    let mut cond_cache = HashMap::new();
    collect_literal_candidates_inner(
        root,
        start_node,
        value,
        root_doc,
        full_path,
        start_depth,
        leaf_nu,
        ty,
        unit,
        converted_leaves,
        synthetic_null_paths,
        LiteralReach::Unconditional,
        &mut guards,
        &mut active_stack,
        &mut visited,
        &mut cond_cache,
        &mut validator,
        &mut out,
    )?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_literal_candidates_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    root_doc: &serde_json::Value,
    full_path: &[ConcreteSegment],
    depth: usize,
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    reach: LiteralReach,
    guards: &mut Vec<CondGuard>,
    active_stack: &mut HashSet<(usize, String)>,
    visited: &mut HashSet<(usize, String, LiteralReach)>,
    cond_cache: &mut HashMap<String, bool>,
    validator: &mut Option<&mut nushell_schema::validate::SubschemaValidator>,
    out: &mut LiteralCollection,
) -> Result<(), String> {
    if matches!(node.value, serde_json::Value::Bool(false))
        && depth == full_path.len()
        && reach == LiteralReach::Unconditional
        && !out.unconditional_leaf_ptrs.contains(&node.pointer)
    {
        out.unconditional_leaf_ptrs.push(node.pointer.clone());
        return Ok(());
    }
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    let stack_key = (depth, node.pointer.clone());
    if !visited.insert((depth, node.pointer.clone(), reach)) {
        if !guards.is_empty() && !active_stack.contains(&stack_key) {
            out.saw_guarded_revisit = true;
        }
        return Ok(());
    }
    active_stack.insert(stack_key.clone());

    let res = (|| -> Result<(), String> {
        let active_res = if embedded_resource_id(obj).is_some() {
            node.pointer.as_str()
        } else {
            node.resource_ptr.as_str()
        };

        let mut push_candidate =
            |lit: &serde_json::Value, source_leaf_ptr: Option<String>, guards: &[CondGuard]| {
                let Some(exact) = literal_matches_native(lit, leaf_nu, ty, unit) else {
                    return;
                };
                if out.candidates.iter().any(|prev| {
                    json_values_equal(&prev.lit, lit)
                        && prev.source_leaf_ptr == source_leaf_ptr
                        && prev.guards == guards
                }) {
                    return;
                }
                out.candidates.push(LiteralCandidate {
                    lit: lit.clone(),
                    exact,
                    source_leaf_ptr,
                    guards: guards.to_vec(),
                });
            };

        if depth == full_path.len() {
            if reach == LiteralReach::Unconditional
                && !obj.is_empty()
                && !out.unconditional_leaf_ptrs.contains(&node.pointer)
            {
                out.unconditional_leaf_ptrs.push(node.pointer.clone());
            } else if matches!(
                reach,
                LiteralReach::ActiveConditional | LiteralReach::FallbackConditional
            ) && !obj.is_empty()
            {
                out.guarded_leaf_ptrs
                    .push((guards.clone(), node.pointer.clone()));
            }
            if let Some(c) = obj.get("const") {
                push_candidate(c, Some(node.pointer.clone()), guards);
            }
            if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
                for item in arr {
                    push_candidate(item, Some(node.pointer.clone()), guards);
                }
            }
        } else {
            let remaining_path = &full_path[depth..];
            if let Some(c) = obj.get("const")
                && let Some(proj) = doc_at_path(c, remaining_path)
            {
                push_candidate(proj, None, guards);
            }
            if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(proj) = doc_at_path(item, remaining_path) {
                        push_candidate(proj, None, guards);
                    }
                }
            }
        }

        // Follow local `$ref`.
        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
        {
            let local_pointer = decode_uri_fragment(raw_frag);
            if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer) {
                collect_literal_candidates_inner(
                    root,
                    &target_node,
                    value,
                    root_doc,
                    full_path,
                    depth,
                    leaf_nu,
                    ty,
                    unit,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
        }

        // Follow each `allOf` branch independently (linear sum, never Cartesian product).
        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, branch) in branches.iter().enumerate() {
                let branch_node =
                    SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
                collect_literal_candidates_inner(
                    root,
                    &branch_node,
                    value,
                    root_doc,
                    full_path,
                    depth,
                    leaf_nu,
                    ty,
                    unit,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
        }

        // Follow deterministic `dependentSchemas` whose trigger key is present in `root_doc`.
        if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object())
            && let Some(doc_obj) =
                doc_at_path(root_doc, &full_path[..depth]).and_then(|v| v.as_object())
        {
            for (k, dep_schema) in deps {
                if doc_obj.contains_key(k) {
                    let dep_node = SchemaNode::child(
                        dep_schema,
                        format!(
                            "{}/dependentSchemas/{}",
                            node.pointer,
                            escape_json_pointer(k)
                        ),
                        active_res,
                    );
                    collect_literal_candidates_inner(
                        root,
                        &dep_node,
                        value,
                        root_doc,
                        full_path,
                        depth,
                        leaf_nu,
                        ty,
                        unit,
                        converted_leaves,
                        synthetic_null_paths,
                        reach,
                        guards,
                        active_stack,
                        visited,
                        cond_cache,
                        validator,
                        out,
                    )?;
                }
            }
        }

        // Follow `if`/`then`/`else` independently along this node only (never multiplying siblings).
        if let Some(if_val) = obj.get("if") {
            match if_val {
                serde_json::Value::Bool(b) => {
                    let kw = if *b { "then" } else { "else" };
                    if let Some(target) = obj.get(kw) {
                        let target_node =
                            SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
                        collect_literal_candidates_inner(
                            root,
                            &target_node,
                            value,
                            root_doc,
                            full_path,
                            depth,
                            leaf_nu,
                            ty,
                            unit,
                            converted_leaves,
                            synthetic_null_paths,
                            reach,
                            guards,
                            active_stack,
                            visited,
                            cond_cache,
                            validator,
                            out,
                        )?;
                    }
                }
                _ => {
                    if obj.contains_key("then") || obj.contains_key("else") {
                        out.saw_conditional = true;
                    }
                    let cond_ptr = format!("{}/if", node.pointer);
                    let (then_compat, else_compat) = if let Some(val) = validator.as_deref_mut() {
                        let tc = match obj.get("then") {
                            Some(serde_json::Value::Bool(false)) => false,
                            Some(tv) if !matches!(tv, serde_json::Value::Bool(true)) => {
                                let then_node = SchemaNode::child(
                                    tv,
                                    format!("{}/then", node.pointer),
                                    active_res,
                                );
                                branch_compatible_with_plain_doc(
                                    root,
                                    &then_node,
                                    value,
                                    root_doc,
                                    &full_path[..depth],
                                    converted_leaves,
                                    synthetic_null_paths,
                                    val,
                                )?
                            }
                            _ => true,
                        };
                        let ec = match obj.get("else") {
                            Some(serde_json::Value::Bool(false)) => false,
                            Some(ev) if !matches!(ev, serde_json::Value::Bool(true)) => {
                                let else_node = SchemaNode::child(
                                    ev,
                                    format!("{}/else", node.pointer),
                                    active_res,
                                );
                                branch_compatible_with_plain_doc(
                                    root,
                                    &else_node,
                                    value,
                                    root_doc,
                                    &full_path[..depth],
                                    converted_leaves,
                                    synthetic_null_paths,
                                    val,
                                )?
                            }
                            _ => true,
                        };
                        (tc, ec)
                    } else {
                        (
                            obj.get("then") != Some(&serde_json::Value::Bool(false)),
                            obj.get("else") != Some(&serde_json::Value::Bool(false)),
                        )
                    };
                    let branches_to_visit: [(&str, bool, LiteralReach); 2] = if let Some(val) =
                        validator.as_deref_mut()
                        && let Some(cur_doc) = doc_at_path(root_doc, &full_path[..depth])
                    {
                        let cond = if let Some(&cached) = cond_cache.get(&cond_ptr) {
                            cached
                        } else {
                            let evaluated = val.is_valid(&cond_ptr, cur_doc).map_err(|e| {
                                format!("failed to validate condition `{cond_ptr}`: {e}")
                            })?;
                            cond_cache.insert(cond_ptr.clone(), evaluated);
                            evaluated
                        };
                        let active_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            LiteralReach::FallbackConditional => LiteralReach::FallbackConditional,
                            _ => LiteralReach::ActiveConditional,
                        };
                        let fallback_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            _ => LiteralReach::FallbackConditional,
                        };
                        if cond {
                            [
                                ("then", true, active_reach),
                                ("else", false, fallback_reach),
                            ]
                        } else {
                            [
                                ("else", false, active_reach),
                                ("then", true, fallback_reach),
                            ]
                        }
                    } else {
                        let cond_reach = match reach {
                            LiteralReach::Union => LiteralReach::Union,
                            LiteralReach::FallbackConditional => LiteralReach::FallbackConditional,
                            _ => LiteralReach::ActiveConditional,
                        };
                        [("then", true, cond_reach), ("else", false, cond_reach)]
                    };
                    let if_reach = branches_to_visit
                        .iter()
                        .find(|(kw, _, _)| *kw == "then")
                        .map_or(reach, |(_, _, r)| *r);
                    if then_compat && (obj.contains_key("then") || obj.contains_key("else")) {
                        let if_node = SchemaNode::child(if_val, cond_ptr.clone(), active_res);
                        guards.push(CondGuard {
                            prefix_len: depth,
                            pointer: cond_ptr.clone(),
                            expected: true,
                        });
                        let if_res = collect_literal_candidates_inner(
                            root,
                            &if_node,
                            value,
                            root_doc,
                            full_path,
                            depth,
                            leaf_nu,
                            ty,
                            unit,
                            converted_leaves,
                            synthetic_null_paths,
                            if_reach,
                            guards,
                            active_stack,
                            visited,
                            cond_cache,
                            validator,
                            out,
                        );
                        guards.pop();
                        if_res?;
                    }
                    for (kw, expected, branch_reach) in branches_to_visit {
                        if (expected && !then_compat) || (!expected && !else_compat) {
                            continue;
                        }
                        if let Some(target) = obj.get(kw) {
                            let target_node = SchemaNode::child(
                                target,
                                format!("{}/{kw}", node.pointer),
                                active_res,
                            );
                            guards.push(CondGuard {
                                prefix_len: depth,
                                pointer: cond_ptr.clone(),
                                expected,
                            });
                            let branch_res = collect_literal_candidates_inner(
                                root,
                                &target_node,
                                value,
                                root_doc,
                                full_path,
                                depth,
                                leaf_nu,
                                ty,
                                unit,
                                converted_leaves,
                                synthetic_null_paths,
                                branch_reach,
                                guards,
                                active_stack,
                                visited,
                                cond_cache,
                                validator,
                                out,
                            );
                            guards.pop();
                            branch_res?;
                        }
                    }
                }
            }
        }

        // Follow `oneOf`/`anyOf` branches independently, filtering out branches incompatible with
        // the immutable plain properties of `root_doc` when a validator is available.
        for kw in ["oneOf", "anyOf"] {
            let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) else {
                continue;
            };
            if let Some(inner_node) =
                single_non_null_branch_indexed(root, active_res, &node.pointer, kw, branches)
            {
                collect_literal_candidates_inner(
                    root,
                    &inner_node,
                    value,
                    root_doc,
                    full_path,
                    depth,
                    leaf_nu,
                    ty,
                    unit,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            } else {
                out.saw_union = true;
                for (idx, branch) in branches.iter().enumerate() {
                    let branch_node = SchemaNode::child(
                        branch,
                        format!("{}/{kw}/{idx}", node.pointer),
                        active_res,
                    );
                    if let Some(val) = validator.as_deref_mut()
                        && !branch_compatible_with_plain_doc(
                            root,
                            &branch_node,
                            value,
                            root_doc,
                            &full_path[..depth],
                            converted_leaves,
                            synthetic_null_paths,
                            val,
                        )?
                    {
                        continue;
                    }
                    collect_literal_candidates_inner(
                        root,
                        &branch_node,
                        value,
                        root_doc,
                        full_path,
                        depth,
                        leaf_nu,
                        ty,
                        unit,
                        converted_leaves,
                        synthetic_null_paths,
                        LiteralReach::Union,
                        guards,
                        active_stack,
                        visited,
                        cond_cache,
                        validator,
                        out,
                    )?;
                }
            }
        }

        // Descend along the next concrete path segment.
        if let Some(seg) = full_path.get(depth) {
            let eff = EffectiveObj {
                map: obj,
                pointer: node.pointer.clone(),
                resource_ptr: active_res.to_string(),
            };
            let cur_doc = doc_at_path(root_doc, &full_path[..depth]);
            let child_nodes = match (seg, validator.as_deref_mut(), cur_doc) {
                (ConcreteSegment::Field(k), Some(val), Some(doc)) => {
                    collect_property_nodes_for_doc(root, &[eff], k, doc, val)?
                }
                (ConcreteSegment::Field(k), _, _) => collect_property_nodes(root, &[eff], k)?,
                (ConcreteSegment::Index(i), Some(val), Some(doc)) => {
                    collect_item_nodes_for_doc(root, &[eff], *i, doc, val)?
                }
                (ConcreteSegment::Index(i), _, _) => collect_item_nodes(root, &[eff], *i),
            };
            for child in child_nodes {
                collect_literal_candidates_inner(
                    root,
                    &child,
                    value,
                    root_doc,
                    full_path,
                    depth + 1,
                    leaf_nu,
                    ty,
                    unit,
                    converted_leaves,
                    synthetic_null_paths,
                    reach,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
            if matches!(seg, ConcreteSegment::Index(_))
                && let Some(contains_val) = obj.get("contains")
                && contains_val.is_object()
            {
                let contains_node = SchemaNode::child(
                    contains_val,
                    format!("{}/contains", node.pointer),
                    active_res,
                );
                collect_literal_candidates_inner(
                    root,
                    &contains_node,
                    value,
                    root_doc,
                    full_path,
                    depth + 1,
                    leaf_nu,
                    ty,
                    unit,
                    converted_leaves,
                    synthetic_null_paths,
                    LiteralReach::Union,
                    guards,
                    active_stack,
                    visited,
                    cond_cache,
                    validator,
                    out,
                )?;
            }
        }
        Ok(())
    })();

    active_stack.remove(&stack_key);
    res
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
            if unit.is_some() && b.timestamp_subsec_nanos() >= 1_000_000_000 {
                None
            } else if a == b {
                Some(a.offset() == b.offset())
            } else {
                None
            }
        }
        (a, b) if a == b => Some(true),
        _ => None,
    }
}

/// Extract exact signed nanoseconds since the Unix epoch from a `Value::Date`, rejecting leap seconds (`timestamp_subsec_nanos() >= 1_000_000_000`) because Unix epoch numbers cannot losslessly represent `23:59:60` without aliasing it onto `00:00:00`.
fn date_epoch_nanos(value: &Value, unit_label: &str) -> Result<i128, String> {
    match value {
        Value::Date { val, .. } => {
            if val.timestamp_subsec_nanos() >= 1_000_000_000 {
                return Err(format!(
                    "leap second datetime `{}` cannot be losslessly encoded as numeric {unit_label} epoch",
                    val.to_rfc3339()
                ));
            }
            Ok((val.timestamp() as i128) * 1_000_000_000 + (val.timestamp_subsec_nanos() as i128))
        }
        other => Err(format!("expected datetime, got {}", other.get_type())),
    }
}

/// Check whether a JSON numeric value round-trips through [`convert_leaf`] back to the exact expected `i128` native count (bytes for `filesize`, nanoseconds for `duration`, nanoseconds since Unix epoch for `datetime`).
fn x_nu_number_round_trips(
    encoded: &serde_json::Value,
    expected_raw: i128,
    ty: &str,
    unit_label: &str,
) -> bool {
    let mut decoded = from_json(encoded.clone(), Span::unknown());
    if convert_leaf(&mut decoded, ty, Some(unit_label)).is_err() {
        return false;
    }
    match (ty, &decoded) {
        ("filesize", Value::Filesize { val, .. }) => i128::from(val.get()) == expected_raw,
        ("duration", Value::Duration { val, .. }) => i128::from(*val) == expected_raw,
        ("datetime", Value::Date { .. }) => {
            date_epoch_nanos(&decoded, unit_label).is_ok_and(|nanos| nanos == expected_raw)
        }
        _ => false,
    }
}

fn encode_leaf(
    value: &Value,
    ty: &str,
    unit: Option<&str>,
    require_integer: bool,
) -> Result<serde_json::Value, String> {
    use serde_json::{Number, Value as Json};
    if value.is_nothing() {
        return Ok(Json::Null);
    }
    let number_from_scaled = |raw: i128, scale: i128, unit_label: &str| -> Result<Json, String> {
        if raw % scale == 0 {
            let quotient = raw / scale;
            if let Ok(n) = i64::try_from(quotient) {
                let encoded = Json::Number(n.into());
                if !x_nu_number_round_trips(&encoded, raw, ty, unit_label) {
                    return Err(format!("{ty} count overflows i64 for {unit_label}"));
                }
                return Ok(encoded);
            }
            if require_integer {
                return Err(format!("{ty} count overflows i64 for {unit_label}"));
            }
        } else if require_integer {
            return Err(format!(
                "{ty} count is not an exact integer multiple of {unit_label}"
            ));
        }
        const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_992.0;
        let q = (raw as f64) / (scale as f64);
        if !q.is_finite() {
            return Err(format!("non-finite numeric value for {ty}"));
        }
        for candidate in [q, q.next_up(), q.next_down()] {
            if !candidate.is_finite()
                || candidate <= -MAX_SAFE_INT_F64
                || candidate >= MAX_SAFE_INT_F64
            {
                continue;
            }
            let Some(encoded) = Number::from_f64(candidate).map(Json::Number) else {
                continue;
            };
            if x_nu_number_round_trips(&encoded, raw, ty, unit_label) {
                return Ok(encoded);
            }
        }
        Err(format!(
            "{ty} count loses precision when encoded as float {unit_label}"
        ))
    };
    match (ty, unit) {
        ("datetime", None) => match value {
            Value::Date { val, .. } => Ok(Json::String(val.to_rfc3339())),
            other => Err(format!("expected datetime, got {}", other.get_type())),
        },
        ("datetime", Some(unit)) => {
            let scale = datetime_unit_nanos(unit)?;
            let nanos = date_epoch_nanos(value, unit)?;
            number_from_scaled(nanos, scale, unit)
        }
        ("iso-duration", None) => match value {
            Value::Duration { val, .. } => Ok(Json::String(format_iso_duration(*val))),
            other => Err(format!("expected duration, got {}", other.get_type())),
        },
        ("duration", unit) => match value {
            Value::Duration { val, .. } => {
                let unit_label = unit.unwrap_or("ns");
                let scale = duration_unit_nanos(unit_label)?;
                number_from_scaled(*val as i128, scale, unit_label)
            }
            other => Err(format!("expected duration, got {}", other.get_type())),
        },
        ("filesize", unit) => match value {
            Value::Filesize { val, .. } => {
                let unit_label = unit.unwrap_or("b");
                let scale = filesize_unit_bytes(unit_label)?;
                number_from_scaled(val.get() as i128, scale, unit_label)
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

/// Supply valid non-canonical wire JSON spellings supported by [`convert_leaf`] for `leaf_nu` under `(ty, unit)` — notably padded `base64url`, exact-offset RFC 3339 `datetime` spellings (`Z` vs `+00:00` and fractional-zero forms), and equivalent RFC 3339 Appendix A `iso-duration` spellings — always excluding the canonical spelling emitted by [`encode_leaf`].
fn alternate_wire_spellings(
    leaf_nu: &Value,
    ty: &str,
    unit: Option<&str>,
) -> Vec<(serde_json::Value, bool)> {
    const MAX_ALTERNATES: usize = 4;
    if leaf_nu.is_nothing() {
        return Vec::new();
    }
    let Ok(canonical_lit) = encode_leaf(leaf_nu, ty, unit, false) else {
        return Vec::new();
    };
    let mut out: Vec<(serde_json::Value, bool)> = Vec::new();
    let mut push_alt = |s: String| {
        if out.len() >= MAX_ALTERNATES {
            return;
        }
        let cand = serde_json::Value::String(s);
        if json_values_equal(&cand, &canonical_lit)
            || out.iter().any(|(prev, _)| json_values_equal(prev, &cand))
        {
            return;
        }
        if let Some(exact) = literal_matches_native(&cand, leaf_nu, ty, unit)
            && exact
        {
            out.push((cand, true));
        }
    };

    match (ty, unit) {
        ("base64url", None) => {
            if let Value::Binary { val, .. } = leaf_nu
                && !val.len().is_multiple_of(3)
            {
                push_alt(data_encoding::BASE64URL.encode(val));
            }
        }
        ("datetime", None) => {
            if let Value::Date { val, .. } = leaf_nu {
                let rfc = val.to_rfc3339();
                if let Some(prefix) = rfc.strip_suffix("+00:00") {
                    push_alt(format!("{prefix}Z"));
                    if !prefix.contains('.') {
                        push_alt(format!("{prefix}.000Z"));
                        push_alt(format!("{prefix}.000+00:00"));
                    } else if let Some((_, frac)) = prefix.split_once('.')
                        && frac.len() < 9
                    {
                        push_alt(format!("{prefix}0Z"));
                        push_alt(format!("{prefix}0+00:00"));
                    }
                } else if let Some(prefix) = rfc.strip_suffix('Z') {
                    push_alt(format!("{prefix}+00:00"));
                    if !prefix.contains('.') {
                        push_alt(format!("{prefix}.000Z"));
                        push_alt(format!("{prefix}.000+00:00"));
                    } else if let Some((_, frac)) = prefix.split_once('.')
                        && frac.len() < 9
                    {
                        push_alt(format!("{prefix}0Z"));
                        push_alt(format!("{prefix}0+00:00"));
                    }
                } else if rfc.len() > 6 {
                    let (body, offset) = rfc.split_at(rfc.len() - 6);
                    if !body.contains('.') {
                        push_alt(format!("{body}.000{offset}"));
                        push_alt(format!("{body}.000000{offset}"));
                    } else if let Some((_, frac)) = body.split_once('.')
                        && frac.len() < 9
                    {
                        push_alt(format!("{body}0{offset}"));
                    }
                }
            }
        }
        ("iso-duration", None) => {
            if let Value::Duration { val, .. } = leaf_nu
                && *val >= 0
            {
                const NS_PER_SEC: u128 = 1_000_000_000;
                let abs = *val as u128;
                if abs.is_multiple_of(NS_PER_SEC) {
                    let secs = abs / NS_PER_SEC;
                    if secs == 0 {
                        push_alt("P0D".to_string());
                        push_alt("PT0M".to_string());
                        push_alt("PT0H".to_string());
                        push_alt("P0W".to_string());
                    } else {
                        push_alt(format!("PT{secs}S"));
                        if secs.is_multiple_of(86_400) {
                            let days = secs / 86_400;
                            push_alt(format!("P{days}D"));
                            push_alt(format!("P{days}DT0S"));
                        }
                        if secs.is_multiple_of(3_600) {
                            let hours = secs / 3_600;
                            push_alt(format!("PT{hours}H"));
                            push_alt(format!("PT{hours}H0M"));
                        }
                        if secs.is_multiple_of(60) {
                            let mins = secs / 60;
                            push_alt(format!("PT{mins}M"));
                            push_alt(format!("PT{mins}M0S"));
                        }
                        push_alt(format!("PT0M{secs}S"));
                        push_alt(format!("P0DT{secs}S"));
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Fast non-allocating check for whether any converted leaf admits at least one alternate wire spelling.
fn converted_leaves_have_alternate_spellings(
    value: &Value,
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
) -> bool {
    for path in converted_order {
        let Some((ty, unit)) = converted_leaves.get(path) else {
            continue;
        };
        let Some(leaf_nu) = nu_at_path(value, path) else {
            continue;
        };
        if leaf_nu.is_nothing() || unit.is_some() {
            continue;
        }
        match (ty.as_str(), leaf_nu) {
            ("base64url", Value::Binary { val, .. }) if !val.len().is_multiple_of(3) => {
                return true;
            }
            ("datetime", Value::Date { .. }) => return true,
            ("iso-duration", Value::Duration { val, .. })
                if *val >= 0 && (*val as u128).is_multiple_of(1_000_000_000) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Format a Nushell duration (nanoseconds) as an ISO 8601 duration string.
///
/// Emits RFC 3339 Appendix A (`format: "duration"`) compliant strings for all non-negative whole-second durations (including `0M` between `H` and `S` when needed).
/// Fractional seconds (`PT0.5S`) and negative durations (`-PT1S`) are preserved in standard ISO 8601 form for lossless round-tripping and rejected by `nushell_schema::validate::Schema::is_valid`, which enforces the stricter unsigned whole-second RFC 3339 grammar.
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
        if minutes > 0 || (hours > 0 && (seconds > 0 || subsec > 0)) {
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

fn decode_uri_fragment(fragment: &str) -> String {
    let bytes = fragment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| fragment.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn pattern_matches(pattern: &str, key: &str) -> Result<bool, String> {
    nushell_schema::ecma_regex_is_match(pattern, key)
}

fn embedded_resource_id(object: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let id = object.get("$id")?.as_str()?;
    let base = id.split('#').next().unwrap_or("");
    if base.is_empty() { None } else { Some(base) }
}

fn escape_json_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn unescape_json_pointer(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

#[derive(Clone)]
struct SchemaNode<'a> {
    value: &'a serde_json::Value,
    pointer: String,
    resource_ptr: String,
}

impl<'a> SchemaNode<'a> {
    fn root(value: &'a serde_json::Value) -> Self {
        Self {
            value,
            pointer: String::new(),
            resource_ptr: String::new(),
        }
    }

    fn child(value: &'a serde_json::Value, pointer: String, parent_resource_ptr: &str) -> Self {
        let resource_ptr = if value.as_object().and_then(embedded_resource_id).is_some() {
            pointer.clone()
        } else {
            parent_resource_ptr.to_string()
        };
        Self {
            value,
            pointer,
            resource_ptr,
        }
    }
}

#[derive(Clone)]
struct EffectiveObj<'a> {
    map: &'a serde_json::Map<String, serde_json::Value>,
    pointer: String,
    resource_ptr: String,
}

fn resolve_local_anchor<'a>(
    resource_root: &'a serde_json::Value,
    resource_ptr: &str,
    anchor: &str,
) -> Option<SchemaNode<'a>> {
    fn visit<'a>(
        node: &'a serde_json::Value,
        pointer: &str,
        is_resource_root: bool,
        anchor: &str,
        found: &mut Option<(&'a serde_json::Value, String)>,
        ambiguous: &mut bool,
    ) {
        if *ambiguous {
            return;
        }
        let Some(obj) = node.as_object() else {
            return;
        };
        if !is_resource_root && embedded_resource_id(obj).is_some() {
            return;
        }
        let matches_anchor = obj
            .get("$anchor")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a == anchor)
            || obj
                .get("$dynamicAnchor")
                .and_then(|v| v.as_str())
                .is_some_and(|a| a == anchor);
        if matches_anchor {
            if found.is_some() {
                *ambiguous = true;
                return;
            }
            *found = Some((node, pointer.to_string()));
        }
        for (kw, val) in obj {
            match kw.as_str() {
                "additionalProperties"
                | "unevaluatedProperties"
                | "items"
                | "unevaluatedItems"
                | "contains"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else"
                | "contentSchema" => {
                    let child_ptr = format!("{pointer}/{}", escape_json_pointer(kw));
                    visit(val, &child_ptr, false, anchor, found, ambiguous);
                }
                "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                    if let Some(arr) = val.as_array() {
                        for (i, item) in arr.iter().enumerate() {
                            let child_ptr = format!("{pointer}/{kw}/{i}");
                            visit(item, &child_ptr, false, anchor, found, ambiguous);
                        }
                    }
                }
                "$defs" | "definitions" | "properties" | "patternProperties"
                | "dependentSchemas" => {
                    if let Some(map) = val.as_object() {
                        for (k, sub) in map {
                            let child_ptr = format!("{pointer}/{kw}/{}", escape_json_pointer(k));
                            visit(sub, &child_ptr, false, anchor, found, ambiguous);
                        }
                    }
                }
                _ => {}
            }
            if *ambiguous {
                return;
            }
        }
    }

    let mut found = None;
    let mut ambiguous = false;
    visit(
        resource_root,
        resource_ptr,
        true,
        anchor,
        &mut found,
        &mut ambiguous,
    );
    if ambiguous {
        return None;
    }
    found.map(|(value, pointer)| SchemaNode {
        value,
        pointer,
        resource_ptr: resource_ptr.to_string(),
    })
}

fn resolve_local_ref<'a>(
    root: &'a serde_json::Value,
    resource_ptr: &str,
    local_pointer: &str,
) -> Option<SchemaNode<'a>> {
    let mut cur_val = root.pointer(resource_ptr)?;
    let mut cur_ptr = resource_ptr.to_string();
    let mut cur_res = resource_ptr.to_string();
    if local_pointer.is_empty() {
        return Some(SchemaNode {
            value: cur_val,
            pointer: cur_ptr,
            resource_ptr: cur_res,
        });
    }
    if let Some(rest) = local_pointer.strip_prefix('/') {
        for raw_seg in rest.split('/') {
            let seg = unescape_json_pointer(raw_seg);
            cur_val = match cur_val {
                serde_json::Value::Object(map) => map.get(&seg)?,
                serde_json::Value::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
                _ => return None,
            };
            cur_ptr.push('/');
            cur_ptr.push_str(&escape_json_pointer(&seg));
            if cur_val.as_object().and_then(embedded_resource_id).is_some() {
                cur_res = cur_ptr.clone();
            }
        }
        return Some(SchemaNode {
            value: cur_val,
            pointer: cur_ptr,
            resource_ptr: cur_res,
        });
    }
    resolve_local_anchor(cur_val, resource_ptr, local_pointer)
}

/// If `branches` is a nullable union of one or more pure-null arms and exactly one non-null arm, return that non-null arm as a [`SchemaNode`].
fn single_viable_union_branch_indexed<'a>(
    root: &'a serde_json::Value,
    parent_resource_ptr: &str,
    parent_pointer: &str,
    kw: &str,
    branches: &'a [serde_json::Value],
    cur_non_null: bool,
) -> Option<SchemaNode<'a>> {
    let mut viable: Option<SchemaNode<'a>> = None;
    for (idx, branch) in branches.iter().enumerate() {
        if matches!(branch, serde_json::Value::Bool(false)) {
            continue;
        }
        let node = SchemaNode::child(
            branch,
            format!("{parent_pointer}/{kw}/{idx}"),
            parent_resource_ptr,
        );
        if schema_node_unsatisfiable(root, &node, 0) {
            continue;
        }
        if cur_non_null && is_pure_null_schema(root, &node) {
            continue;
        }
        if viable.is_none() {
            viable = Some(node);
        } else {
            return None;
        }
    }
    viable
}

fn single_non_null_branch_indexed<'a>(
    root: &'a serde_json::Value,
    parent_resource_ptr: &str,
    parent_pointer: &str,
    kw: &str,
    branches: &'a [serde_json::Value],
) -> Option<SchemaNode<'a>> {
    let mut saw_null = false;
    let mut non_null: Option<SchemaNode<'a>> = None;
    for (idx, branch) in branches.iter().enumerate() {
        let node = SchemaNode::child(
            branch,
            format!("{parent_pointer}/{kw}/{idx}"),
            parent_resource_ptr,
        );
        if schema_node_unsatisfiable(root, &node, 0) {
            continue;
        }
        if is_pure_null_schema(root, &node) {
            saw_null = true;
        } else if non_null.is_none() {
            non_null = Some(node);
        } else {
            return None;
        }
    }
    if saw_null { non_null } else { None }
}

fn non_negative_int_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 9_007_199_254_740_992.0 {
            Some(f as u64)
        } else {
            None
        }
    })
}

fn objs_object_unsatisfiable(root: &serde_json::Value, objs: &[EffectiveObj<'_>]) -> bool {
    let mut required: Vec<&str> = Vec::new();
    let mut min_props: Option<u64> = None;
    let mut max_props: Option<u64> = None;
    for eff in objs {
        if let Some(reqs) = eff.map.get("required").and_then(|v| v.as_array()) {
            for r in reqs.iter().filter_map(|v| v.as_str()) {
                if !required.contains(&r) {
                    required.push(r);
                }
            }
        }
        if let Some(n) = eff.map.get("minProperties").and_then(non_negative_int_u64) {
            min_props = Some(min_props.map_or(n, |p| p.max(n)));
        }
        if let Some(n) = eff.map.get("maxProperties").and_then(non_negative_int_u64) {
            max_props = Some(max_props.map_or(n, |p| p.min(n)));
        }
    }
    if let (Some(min), Some(max)) = (min_props, max_props)
        && min > max
    {
        return true;
    }
    if let Some(max) = max_props
        && (required.len() as u64) > max
    {
        return true;
    }
    if min_props.is_some_and(|min| min > 0)
        && objs
            .iter()
            .any(|eff| eff.map.get("propertyNames") == Some(&serde_json::Value::Bool(false)))
    {
        return true;
    }
    for req in &required {
        for eff in objs {
            if eff
                .map
                .get("properties")
                .and_then(|v| v.as_object())
                .and_then(|p| p.get(*req))
                == Some(&serde_json::Value::Bool(false))
            {
                return true;
            }
            if eff.map.get("propertyNames") == Some(&serde_json::Value::Bool(false)) {
                return true;
            }
            let in_props = eff
                .map
                .get("properties")
                .and_then(|v| v.as_object())
                .is_some_and(|p| p.contains_key(*req));
            let mut in_pat = false;
            if let Some(pats) = eff.map.get("patternProperties").and_then(|v| v.as_object()) {
                for (pat, pat_schema) in pats {
                    if pattern_matches(pat, req).unwrap_or(false) {
                        in_pat = true;
                        if pat_schema == &serde_json::Value::Bool(false) {
                            return true;
                        }
                    }
                }
            }
            if !in_props
                && !in_pat
                && eff.map.get("additionalProperties") == Some(&serde_json::Value::Bool(false))
            {
                return true;
            }
            if eff.map.get("unevaluatedProperties") == Some(&serde_json::Value::Bool(false)) {
                let mut visited = HashSet::new();
                if !property_evaluated_statically(
                    root,
                    eff.map,
                    &eff.pointer,
                    &eff.resource_ptr,
                    req,
                    false,
                    &mut visited,
                )
                .unwrap_or(true)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn objs_array_unsatisfiable(
    root: &serde_json::Value,
    objs: &[EffectiveObj<'_>],
    depth: usize,
) -> bool {
    let mut min_items: Option<u64> = None;
    let mut max_items: Option<u64> = None;
    let mut items_false = false;
    let mut has_prefix_items = false;
    let mut max_prefix_len: u64 = 0;
    for eff in objs {
        if let Some(n) = eff.map.get("minItems").and_then(non_negative_int_u64) {
            min_items = Some(min_items.map_or(n, |p| p.max(n)));
        }
        if let Some(n) = eff.map.get("maxItems").and_then(non_negative_int_u64) {
            max_items = Some(max_items.map_or(n, |p| p.min(n)));
        }
        if eff.map.get("items") == Some(&serde_json::Value::Bool(false)) {
            items_false = true;
        }
        if let Some(prefix) = eff.map.get("prefixItems").and_then(|v| v.as_array()) {
            has_prefix_items = true;
            max_prefix_len = max_prefix_len.max(prefix.len() as u64);
        }
    }
    if let (Some(min), Some(max)) = (min_items, max_items)
        && min > max
    {
        return true;
    }
    if items_false && min_items.is_some_and(|min| min > max_prefix_len) {
        return true;
    }
    for eff in objs {
        let Some(contains) = eff.map.get("contains") else {
            continue;
        };
        let eff_min = eff
            .map
            .get("minContains")
            .and_then(non_negative_int_u64)
            .unwrap_or(1);
        let max_contains = eff.map.get("maxContains").and_then(non_negative_int_u64);
        if max_contains.is_some_and(|max_c| eff_min > max_c) {
            return true;
        }
        if eff_min == 0 {
            continue;
        }
        if max_items.is_some_and(|max_i| eff_min > max_i) {
            return true;
        }
        if items_false && eff_min > max_prefix_len {
            return true;
        }
        if contains == &serde_json::Value::Bool(false) {
            return true;
        }
        if contains.is_object() && depth < 4 {
            let mut sub_nodes = vec![SchemaNode::child(
                contains,
                format!("{}/contains", eff.pointer),
                &eff.resource_ptr,
            )];
            if !has_prefix_items {
                for other in objs {
                    if let Some(it) = other.map.get("items")
                        && it.is_object()
                    {
                        sub_nodes.push(SchemaNode::child(
                            it,
                            format!("{}/items", other.pointer),
                            &other.resource_ptr,
                        ));
                    }
                }
            }
            if schema_nodes_unsatisfiable(root, &sub_nodes, depth + 1) {
                return true;
            }
        }
    }
    false
}

fn objs_allowed_types<'a>(objs: &[EffectiveObj<'a>]) -> Option<Vec<&'a str>> {
    let mut allowed: Option<Vec<&'a str>> = None;
    for eff in objs {
        let incoming: Vec<&'a str> = match eff.map.get("type") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(arr)) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => continue,
        };
        allowed = match allowed {
            None => Some(incoming),
            Some(prev) => {
                let mut next = Vec::new();
                for &t in &prev {
                    let keep =
                        incoming.contains(&t) || (t == "integer" && incoming.contains(&"number"));
                    if keep && !next.contains(&t) {
                        next.push(t);
                    }
                }
                for t in incoming {
                    if t == "integer" && prev.contains(&"number") && !next.contains(&"integer") {
                        next.push("integer");
                    }
                }
                Some(next)
            }
        };
    }
    allowed
}

fn value_matches_json_type_local(val: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "string" => val.is_string(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        "number" => val.is_number(),
        "integer" => {
            val.is_i64()
                || val.is_u64()
                || val
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        _ => true,
    }
}

fn schema_node_unsatisfiable<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    depth: usize,
) -> bool {
    schema_nodes_unsatisfiable(root, std::slice::from_ref(node), depth)
}

fn schema_nodes_unsatisfiable<'a>(
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
    depth: usize,
) -> bool {
    let Some(objs) = effective_nodes(root, nodes) else {
        return true;
    };
    if objs.is_empty() {
        return false;
    }
    if objs.iter().any(|eff| {
        eff.map.get("not") == Some(&serde_json::Value::Bool(true))
            || eff
                .map
                .get("not")
                .and_then(|v| v.as_object())
                .is_some_and(serde_json::Map::is_empty)
    }) {
        return true;
    }
    let obj_dead = objs_object_unsatisfiable(root, &objs);
    let arr_dead = objs_array_unsatisfiable(root, &objs, depth);
    if let Some(mut allowed) = objs_allowed_types(&objs) {
        if obj_dead {
            allowed.retain(|t| *t != "object");
        }
        if arr_dead {
            allowed.retain(|t| *t != "array");
        }
        if allowed.is_empty() {
            return true;
        }
        for eff in &objs {
            if let Some(c) = eff.map.get("const")
                && !allowed.iter().any(|t| value_matches_json_type_local(c, t))
            {
                return true;
            }
            if let Some(en) = eff.map.get("enum").and_then(|v| v.as_array())
                && (en.is_empty()
                    || !en
                        .iter()
                        .any(|v| allowed.iter().any(|t| value_matches_json_type_local(v, t))))
            {
                return true;
            }
        }
    } else {
        for eff in &objs {
            if let Some(en) = eff.map.get("enum").and_then(|v| v.as_array())
                && en.is_empty()
            {
                return true;
            }
        }
    }
    if depth < 4 {
        for eff in &objs {
            for kw in ["oneOf", "anyOf"] {
                if let Some(branches) = eff.map.get(kw).and_then(|v| v.as_array())
                    && !branches.is_empty()
                    && branches.iter().enumerate().all(|(i, b)| {
                        let b_node = SchemaNode::child(
                            b,
                            format!("{}/{kw}/{i}", eff.pointer),
                            &eff.resource_ptr,
                        );
                        schema_node_unsatisfiable(root, &b_node, depth + 1)
                    })
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_pure_null_schema<'a>(root: &'a serde_json::Value, node: &SchemaNode<'a>) -> bool {
    let Some(objs) = effective_nodes(root, std::slice::from_ref(node)) else {
        return false;
    };
    if objs.is_empty() {
        return false;
    }
    if objs.iter().any(|eff| {
        eff.map.get("type").and_then(|v| v.as_str()) == Some("null")
            || eff.map.get("const").is_some_and(serde_json::Value::is_null)
            || eff
                .map
                .get("enum")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| !arr.is_empty() && arr.iter().all(serde_json::Value::is_null))
    }) {
        return true;
    }
    if let Some(mut allowed) = objs_allowed_types(&objs) {
        if objs_object_unsatisfiable(root, &objs) {
            allowed.retain(|t| *t != "object");
        }
        if objs_array_unsatisfiable(root, &objs, 0) {
            allowed.retain(|t| *t != "array");
        }
        if !allowed.is_empty() && allowed.iter().all(|t| *t == "null") {
            return true;
        }
    }
    false
}

fn effective_nodes<'a>(
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
) -> Option<Vec<EffectiveObj<'a>>> {
    effective_nodes_with_nullable(root, nodes, false)
}

fn effective_nodes_with_nullable<'a>(
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
    unwrap_nullable: bool,
) -> Option<Vec<EffectiveObj<'a>>> {
    let mut out = Vec::new();
    let mut seen_ptrs = HashSet::new();
    for node in nodes {
        collect_effective_nodes_local(root, node, unwrap_nullable, &mut seen_ptrs, &mut out)?;
    }
    Some(out)
}

fn collect_effective_nodes_local<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    unwrap_nullable: bool,
    seen_ptrs: &mut HashSet<String>,
    out: &mut Vec<EffectiveObj<'a>>,
) -> Option<()> {
    if !seen_ptrs.insert(node.pointer.clone()) {
        return Some(());
    }
    match node.value {
        serde_json::Value::Bool(false) => None,
        serde_json::Value::Bool(true) => Some(()),
        serde_json::Value::Object(obj) => {
            let active_res = if embedded_resource_id(obj).is_some() {
                node.pointer.as_str()
            } else {
                node.resource_ptr.as_str()
            };
            out.push(EffectiveObj {
                map: obj,
                pointer: node.pointer.clone(),
                resource_ptr: active_res.to_string(),
            });
            if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
                && let Some(raw_frag) = reference.strip_prefix('#')
            {
                let local_pointer = decode_uri_fragment(raw_frag);
                if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer) {
                    collect_effective_nodes_local(
                        root,
                        &target_node,
                        unwrap_nullable,
                        seen_ptrs,
                        out,
                    )?;
                }
            }
            if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
                for (i, branch) in branches.iter().enumerate() {
                    let branch_node = SchemaNode::child(
                        branch,
                        format!("{}/allOf/{i}", node.pointer),
                        active_res,
                    );
                    collect_effective_nodes_local(
                        root,
                        &branch_node,
                        unwrap_nullable,
                        seen_ptrs,
                        out,
                    )?;
                }
            }
            if unwrap_nullable {
                for kw in ["oneOf", "anyOf"] {
                    if let Some(branches) = obj.get(kw).and_then(|v| v.as_array())
                        && let Some(inner_node) = single_non_null_branch_indexed(
                            root,
                            active_res,
                            &node.pointer,
                            kw,
                            branches,
                        )
                    {
                        collect_effective_nodes_local(root, &inner_node, true, seen_ptrs, out)?;
                    }
                }
            }
            Some(())
        }
        _ => Some(()),
    }
}

fn property_evaluated_statically<'a>(
    root: &'a serde_json::Value,
    obj: &'a serde_json::Map<String, serde_json::Value>,
    pointer: &str,
    resource_ptr: &str,
    key: &str,
    include_own_unevaluated: bool,
    visited: &mut HashSet<(String, bool)>,
) -> Result<bool, String> {
    if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
        return Ok(false);
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        pointer
    } else {
        resource_ptr
    };
    let res = (|| -> Result<bool, String> {
        if obj.contains_key("additionalProperties") {
            return Ok(true);
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedProperties") {
            return Ok(true);
        }
        if obj
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some_and(|p| p.contains_key(key))
        {
            return Ok(true);
        }
        if let Some(patterns) = obj.get("patternProperties").and_then(|p| p.as_object()) {
            for pat in patterns.keys() {
                if pattern_matches(pat, key)? {
                    return Ok(true);
                }
            }
        }
        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
            && let Some(target) =
                resolve_local_ref(root, active_res, &decode_uri_fragment(raw_frag))
            && let Some(t_obj) = target.value.as_object()
            && property_evaluated_statically(
                root,
                t_obj,
                &target.pointer,
                &target.resource_ptr,
                key,
                true,
                visited,
            )?
        {
            return Ok(true);
        }
        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, b) in branches.iter().enumerate() {
                if let Some(b_obj) = b.as_object()
                    && property_evaluated_statically(
                        root,
                        b_obj,
                        &format!("{pointer}/allOf/{i}"),
                        active_res,
                        key,
                        true,
                        visited,
                    )?
                {
                    return Ok(true);
                }
            }
        }
        if let Some(serde_json::Value::Bool(cond)) = obj.get("if") {
            let kw = if *cond { "then" } else { "else" };
            if let Some(target) = obj.get(kw).and_then(|v| v.as_object())
                && property_evaluated_statically(
                    root,
                    target,
                    &format!("{pointer}/{kw}"),
                    active_res,
                    key,
                    true,
                    visited,
                )?
            {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    visited.remove(&(pointer.to_string(), include_own_unevaluated));
    res
}

fn item_evaluated_statically<'a>(
    root: &'a serde_json::Value,
    obj: &'a serde_json::Map<String, serde_json::Value>,
    pointer: &str,
    resource_ptr: &str,
    index: usize,
    include_own_unevaluated: bool,
    visited: &mut HashSet<(String, bool)>,
) -> bool {
    if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
        return false;
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        pointer
    } else {
        resource_ptr
    };
    let res = (|| -> bool {
        if obj.contains_key("items") {
            return true;
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedItems") {
            return true;
        }
        if let Some(prefix) = obj.get("prefixItems").and_then(|v| v.as_array())
            && index < prefix.len()
        {
            return true;
        }
        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
            && let Some(target) =
                resolve_local_ref(root, active_res, &decode_uri_fragment(raw_frag))
            && let Some(t_obj) = target.value.as_object()
            && item_evaluated_statically(
                root,
                t_obj,
                &target.pointer,
                &target.resource_ptr,
                index,
                true,
                visited,
            )
        {
            return true;
        }
        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, b) in branches.iter().enumerate() {
                if let Some(b_obj) = b.as_object()
                    && item_evaluated_statically(
                        root,
                        b_obj,
                        &format!("{pointer}/allOf/{i}"),
                        active_res,
                        index,
                        true,
                        visited,
                    )
                {
                    return true;
                }
            }
        }
        if let Some(serde_json::Value::Bool(cond)) = obj.get("if") {
            let kw = if *cond { "then" } else { "else" };
            if let Some(target) = obj.get(kw).and_then(|v| v.as_object())
                && item_evaluated_statically(
                    root,
                    target,
                    &format!("{pointer}/{kw}"),
                    active_res,
                    index,
                    true,
                    visited,
                )
            {
                return true;
            }
        }
        false
    })();
    visited.remove(&(pointer.to_string(), include_own_unevaluated));
    res
}

/// Exact JSON Schema 2020-12 section 11.3 check for whether property `key` of `doc_val` was evaluated within schema object `obj` (including validating `$ref`, `allOf`, `anyOf`, `oneOf`, `if`/`then`/`else`, and `dependentSchemas`).
#[allow(clippy::too_many_arguments)]
fn property_evaluated_in_schema<'a>(
    root: &'a serde_json::Value,
    obj: &'a serde_json::Map<String, serde_json::Value>,
    pointer: &str,
    resource_ptr: &str,
    key: &str,
    doc_val: &serde_json::Value,
    include_own_unevaluated: bool,
    visited: &mut HashSet<(String, bool)>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
        return Ok(false);
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        pointer
    } else {
        resource_ptr
    };
    let res = (|| -> Result<bool, String> {
        if obj.contains_key("additionalProperties") {
            return Ok(true);
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedProperties") {
            return Ok(true);
        }
        if obj
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some_and(|p| p.contains_key(key))
        {
            return Ok(true);
        }
        if let Some(patterns) = obj.get("patternProperties").and_then(|p| p.as_object()) {
            for pat in patterns.keys() {
                if pattern_matches(pat, key)? {
                    return Ok(true);
                }
            }
        }
        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
            && let Some(target) =
                resolve_local_ref(root, active_res, &decode_uri_fragment(raw_frag))
            && let Some(t_obj) = target.value.as_object()
            && property_evaluated_in_schema(
                root,
                t_obj,
                &target.pointer,
                &target.resource_ptr,
                key,
                doc_val,
                true,
                visited,
                validator,
            )?
        {
            return Ok(true);
        }
        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, b) in branches.iter().enumerate() {
                if let Some(b_obj) = b.as_object()
                    && property_evaluated_in_schema(
                        root,
                        b_obj,
                        &format!("{pointer}/allOf/{i}"),
                        active_res,
                        key,
                        doc_val,
                        true,
                        visited,
                        validator,
                    )?
                {
                    return Ok(true);
                }
            }
        }
        if let Some(if_val) = obj.get("if") {
            let if_ptr = format!("{pointer}/if");
            let cond = validator
                .is_valid(&if_ptr, doc_val)
                .map_err(|e| format!("failed to validate subschema `{if_ptr}`: {e}"))?;
            if cond {
                if let Some(if_obj) = if_val.as_object()
                    && property_evaluated_in_schema(
                        root, if_obj, &if_ptr, active_res, key, doc_val, true, visited, validator,
                    )?
                {
                    return Ok(true);
                }
                if let Some(then_obj) = obj.get("then").and_then(|v| v.as_object())
                    && property_evaluated_in_schema(
                        root,
                        then_obj,
                        &format!("{pointer}/then"),
                        active_res,
                        key,
                        doc_val,
                        true,
                        visited,
                        validator,
                    )?
                {
                    return Ok(true);
                }
            } else if let Some(else_obj) = obj.get("else").and_then(|v| v.as_object())
                && property_evaluated_in_schema(
                    root,
                    else_obj,
                    &format!("{pointer}/else"),
                    active_res,
                    key,
                    doc_val,
                    true,
                    visited,
                    validator,
                )?
            {
                return Ok(true);
            }
        }
        if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object())
            && let Some(doc_obj) = doc_val.as_object()
        {
            for (trigger, dep) in deps {
                if doc_obj.contains_key(trigger)
                    && let Some(dep_obj) = dep.as_object()
                    && property_evaluated_in_schema(
                        root,
                        dep_obj,
                        &format!(
                            "{pointer}/dependentSchemas/{}",
                            escape_json_pointer(trigger)
                        ),
                        active_res,
                        key,
                        doc_val,
                        true,
                        visited,
                        validator,
                    )?
                {
                    return Ok(true);
                }
            }
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) {
                for (i, b) in branches.iter().enumerate() {
                    let b_ptr = format!("{pointer}/{kw}/{i}");
                    if let Some(b_obj) = b.as_object()
                        && validator
                            .is_valid(&b_ptr, doc_val)
                            .map_err(|e| format!("failed to validate subschema `{b_ptr}`: {e}"))?
                        && property_evaluated_in_schema(
                            root, b_obj, &b_ptr, active_res, key, doc_val, true, visited, validator,
                        )?
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    })();
    visited.remove(&(pointer.to_string(), include_own_unevaluated));
    res
}

/// Exact JSON Schema 2020-12 section 11.2 check for whether array index `index` of `doc_val` was evaluated within schema object `obj` (including `prefixItems`, `items`, `contains`, and validating `$ref`, `allOf`, `anyOf`, `oneOf`, `if`/`then`/`else`).
#[allow(clippy::too_many_arguments)]
fn item_evaluated_in_schema<'a>(
    root: &'a serde_json::Value,
    obj: &'a serde_json::Map<String, serde_json::Value>,
    pointer: &str,
    resource_ptr: &str,
    index: usize,
    doc_val: &serde_json::Value,
    include_own_unevaluated: bool,
    visited: &mut HashSet<(String, bool)>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
        return Ok(false);
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        pointer
    } else {
        resource_ptr
    };
    let res = (|| -> Result<bool, String> {
        if obj.contains_key("items") {
            return Ok(true);
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedItems") {
            return Ok(true);
        }
        if let Some(prefix) = obj.get("prefixItems").and_then(|v| v.as_array())
            && index < prefix.len()
        {
            return Ok(true);
        }
        if obj.contains_key("contains")
            && let Some(item_doc) = doc_val.as_array().and_then(|arr| arr.get(index))
        {
            let contains_ptr = format!("{pointer}/contains");
            if validator
                .is_valid(&contains_ptr, item_doc)
                .map_err(|e| format!("failed to validate subschema `{contains_ptr}`: {e}"))?
            {
                return Ok(true);
            }
        }
        if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
            && let Some(raw_frag) = reference.strip_prefix('#')
            && let Some(target) =
                resolve_local_ref(root, active_res, &decode_uri_fragment(raw_frag))
            && let Some(t_obj) = target.value.as_object()
            && item_evaluated_in_schema(
                root,
                t_obj,
                &target.pointer,
                &target.resource_ptr,
                index,
                doc_val,
                true,
                visited,
                validator,
            )?
        {
            return Ok(true);
        }
        if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
            for (i, b) in branches.iter().enumerate() {
                if let Some(b_obj) = b.as_object()
                    && item_evaluated_in_schema(
                        root,
                        b_obj,
                        &format!("{pointer}/allOf/{i}"),
                        active_res,
                        index,
                        doc_val,
                        true,
                        visited,
                        validator,
                    )?
                {
                    return Ok(true);
                }
            }
        }
        if let Some(if_val) = obj.get("if") {
            let if_ptr = format!("{pointer}/if");
            let cond = validator
                .is_valid(&if_ptr, doc_val)
                .map_err(|e| format!("failed to validate subschema `{if_ptr}`: {e}"))?;
            if cond {
                if let Some(if_obj) = if_val.as_object()
                    && item_evaluated_in_schema(
                        root, if_obj, &if_ptr, active_res, index, doc_val, true, visited, validator,
                    )?
                {
                    return Ok(true);
                }
                if let Some(then_obj) = obj.get("then").and_then(|v| v.as_object())
                    && item_evaluated_in_schema(
                        root,
                        then_obj,
                        &format!("{pointer}/then"),
                        active_res,
                        index,
                        doc_val,
                        true,
                        visited,
                        validator,
                    )?
                {
                    return Ok(true);
                }
            } else if let Some(else_obj) = obj.get("else").and_then(|v| v.as_object())
                && item_evaluated_in_schema(
                    root,
                    else_obj,
                    &format!("{pointer}/else"),
                    active_res,
                    index,
                    doc_val,
                    true,
                    visited,
                    validator,
                )?
            {
                return Ok(true);
            }
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) {
                for (i, b) in branches.iter().enumerate() {
                    let b_ptr = format!("{pointer}/{kw}/{i}");
                    if let Some(b_obj) = b.as_object()
                        && validator
                            .is_valid(&b_ptr, doc_val)
                            .map_err(|e| format!("failed to validate subschema `{b_ptr}`: {e}"))?
                        && item_evaluated_in_schema(
                            root, b_obj, &b_ptr, active_res, index, doc_val, true, visited,
                            validator,
                        )?
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    })();
    visited.remove(&(pointer.to_string(), include_own_unevaluated));
    res
}

fn collect_property_nodes<'a>(
    root: &'a serde_json::Value,
    objs: &[EffectiveObj<'a>],
    key: &str,
) -> Result<Vec<SchemaNode<'a>>, String> {
    let mut out = Vec::new();
    let escaped = escape_json_pointer(key);
    for eff in objs {
        let mut matched = false;
        if let Some(prop) = eff
            .map
            .get("properties")
            .and_then(|p| p.as_object())
            .and_then(|p| p.get(key))
        {
            matched = true;
            out.push(SchemaNode::child(
                prop,
                format!("{}/properties/{escaped}", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(patterns) = eff.map.get("patternProperties").and_then(|p| p.as_object()) {
            for (pat, pat_schema) in patterns {
                if pattern_matches(pat, key)? {
                    matched = true;
                    out.push(SchemaNode::child(
                        pat_schema,
                        format!(
                            "{}/patternProperties/{}",
                            eff.pointer,
                            escape_json_pointer(pat)
                        ),
                        &eff.resource_ptr,
                    ));
                }
            }
        }
        if !matched
            && let Some(addl) = eff.map.get("additionalProperties")
            && addl.is_object()
        {
            out.push(SchemaNode::child(
                addl,
                format!("{}/additionalProperties", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(uneval) = eff.map.get("unevaluatedProperties")
            && (uneval.is_object() || uneval == &serde_json::Value::Bool(false))
        {
            let mut visited = HashSet::new();
            if !property_evaluated_statically(
                root,
                eff.map,
                &eff.pointer,
                &eff.resource_ptr,
                key,
                false,
                &mut visited,
            )? {
                out.push(SchemaNode::child(
                    uneval,
                    format!("{}/unevaluatedProperties", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        }
    }
    Ok(out)
}

fn collect_property_nodes_for_doc<'a>(
    root: &'a serde_json::Value,
    objs: &[EffectiveObj<'a>],
    key: &str,
    doc_val: &serde_json::Value,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Vec<SchemaNode<'a>>, String> {
    let mut out = Vec::new();
    let escaped = escape_json_pointer(key);
    for eff in objs {
        let mut matched = false;
        if let Some(prop) = eff
            .map
            .get("properties")
            .and_then(|p| p.as_object())
            .and_then(|p| p.get(key))
        {
            matched = true;
            out.push(SchemaNode::child(
                prop,
                format!("{}/properties/{escaped}", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(patterns) = eff.map.get("patternProperties").and_then(|p| p.as_object()) {
            for (pat, pat_schema) in patterns {
                if pattern_matches(pat, key)? {
                    matched = true;
                    out.push(SchemaNode::child(
                        pat_schema,
                        format!(
                            "{}/patternProperties/{}",
                            eff.pointer,
                            escape_json_pointer(pat)
                        ),
                        &eff.resource_ptr,
                    ));
                }
            }
        }
        if !matched
            && let Some(addl) = eff.map.get("additionalProperties")
            && addl.is_object()
        {
            out.push(SchemaNode::child(
                addl,
                format!("{}/additionalProperties", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(uneval) = eff.map.get("unevaluatedProperties")
            && (uneval.is_object() || uneval == &serde_json::Value::Bool(false))
        {
            let mut visited = HashSet::new();
            if !property_evaluated_in_schema(
                root,
                eff.map,
                &eff.pointer,
                &eff.resource_ptr,
                key,
                doc_val,
                false,
                &mut visited,
                validator,
            )? {
                out.push(SchemaNode::child(
                    uneval,
                    format!("{}/unevaluatedProperties", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        }
    }
    Ok(out)
}

fn collect_item_nodes<'a>(
    root: &'a serde_json::Value,
    objs: &[EffectiveObj<'a>],
    index: usize,
) -> Vec<SchemaNode<'a>> {
    let mut out = Vec::new();
    for eff in objs {
        if let Some(prefix) = eff.map.get("prefixItems").and_then(|v| v.as_array()) {
            if let Some(item) = prefix.get(index) {
                out.push(SchemaNode::child(
                    item,
                    format!("{}/prefixItems/{index}", eff.pointer),
                    &eff.resource_ptr,
                ));
            } else if let Some(items) = eff.map.get("items")
                && items.is_object()
            {
                out.push(SchemaNode::child(
                    items,
                    format!("{}/items", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        } else if let Some(items) = eff.map.get("items")
            && items.is_object()
        {
            out.push(SchemaNode::child(
                items,
                format!("{}/items", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(uneval) = eff.map.get("unevaluatedItems")
            && (uneval.is_object() || uneval == &serde_json::Value::Bool(false))
        {
            let mut visited = HashSet::new();
            if !item_evaluated_statically(
                root,
                eff.map,
                &eff.pointer,
                &eff.resource_ptr,
                index,
                false,
                &mut visited,
            ) {
                out.push(SchemaNode::child(
                    uneval,
                    format!("{}/unevaluatedItems", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        }
    }
    out
}

fn collect_item_nodes_for_doc<'a>(
    root: &'a serde_json::Value,
    objs: &[EffectiveObj<'a>],
    index: usize,
    doc_val: &serde_json::Value,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<Vec<SchemaNode<'a>>, String> {
    let mut out = Vec::new();
    for eff in objs {
        if let Some(prefix) = eff.map.get("prefixItems").and_then(|v| v.as_array()) {
            if let Some(item) = prefix.get(index) {
                out.push(SchemaNode::child(
                    item,
                    format!("{}/prefixItems/{index}", eff.pointer),
                    &eff.resource_ptr,
                ));
            } else if let Some(items) = eff.map.get("items")
                && items.is_object()
            {
                out.push(SchemaNode::child(
                    items,
                    format!("{}/items", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        } else if let Some(items) = eff.map.get("items")
            && items.is_object()
        {
            out.push(SchemaNode::child(
                items,
                format!("{}/items", eff.pointer),
                &eff.resource_ptr,
            ));
        }
        if let Some(uneval) = eff.map.get("unevaluatedItems")
            && (uneval.is_object() || uneval == &serde_json::Value::Bool(false))
        {
            let mut visited = HashSet::new();
            if !item_evaluated_in_schema(
                root,
                eff.map,
                &eff.pointer,
                &eff.resource_ptr,
                index,
                doc_val,
                false,
                &mut visited,
                validator,
            )? {
                out.push(SchemaNode::child(
                    uneval,
                    format!("{}/unevaluatedItems", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        }
    }
    Ok(out)
}

fn first_unconverted_nu_leaf(
    value: &Value,
    converted: &ConvertedLeaves,
    path: &mut Vec<ConcreteSegment>,
) -> Option<(Vec<ConcreteSegment>, Type)> {
    if is_nu_only_leaf(value) {
        if !converted.contains_key(path.as_slice()) {
            return Some((path.clone(), value.get_type()));
        }
        return None;
    }
    match value {
        Value::Record { val, .. } => {
            for (k, v) in val.iter() {
                path.push(ConcreteSegment::Field(k.clone()));
                if let Some(found) = first_unconverted_nu_leaf(v, converted, path) {
                    path.pop();
                    return Some(found);
                }
                path.pop();
            }
        }
        Value::List { vals, .. } => {
            for (i, v) in vals.iter().enumerate() {
                path.push(ConcreteSegment::Index(i));
                if let Some(found) = first_unconverted_nu_leaf(v, converted, path) {
                    path.pop();
                    return Some(found);
                }
                path.pop();
            }
        }
        _ => {}
    }
    None
}

#[derive(Default, Clone)]
struct PathAuditState<'a> {
    effs: Vec<EffectiveObj<'a>>,
    eff_ancestors: Vec<Vec<String>>,
    seen_ptrs: HashSet<String>,
    resolved_conds: HashSet<String>,
    resolved_unions: HashSet<String>,
    constrained_nu_leaf: bool,
}

enum AuditOutcome {
    Ok { hit_self_cycle: bool },
    Fail { err: String, hit_self_cycle: bool },
}

fn first_converted_under<'a>(
    converted: &'a ConvertedLeaves,
    prefix: &[ConcreteSegment],
) -> Option<&'a [ConcreteSegment]> {
    if converted.is_empty() {
        return None;
    }
    converted
        .range(prefix.to_vec()..)
        .next()
        .filter(|(k, _)| k.starts_with(prefix))
        .map(|(k, _)| k.as_slice())
}

fn expand_audit_node<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    ancestors: &[String],
    state: &mut PathAuditState<'a>,
    hit_self_cycle: &mut bool,
) -> bool {
    if ancestors.iter().any(|a| a == &node.pointer) {
        *hit_self_cycle = true;
        return true;
    }
    if !state.seen_ptrs.insert(node.pointer.clone()) {
        return true;
    }
    match node.value {
        serde_json::Value::Bool(false) => false,
        serde_json::Value::Bool(true) => true,
        serde_json::Value::Object(obj) => {
            let active_res = if embedded_resource_id(obj).is_some() {
                node.pointer.as_str()
            } else {
                node.resource_ptr.as_str()
            };
            let mut next_ancestors = ancestors.to_vec();
            next_ancestors.push(node.pointer.clone());
            state.effs.push(EffectiveObj {
                map: obj,
                pointer: node.pointer.clone(),
                resource_ptr: active_res.to_string(),
            });
            state.eff_ancestors.push(next_ancestors.clone());
            if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
                && let Some(raw_frag) = reference.strip_prefix('#')
            {
                let local_pointer = decode_uri_fragment(raw_frag);
                if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer)
                    && !expand_audit_node(
                        root,
                        &target_node,
                        &next_ancestors,
                        state,
                        hit_self_cycle,
                    )
                {
                    return false;
                }
            }
            if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
                for (i, branch) in branches.iter().enumerate() {
                    let branch_node = SchemaNode::child(
                        branch,
                        format!("{}/allOf/{i}", node.pointer),
                        active_res,
                    );
                    if !expand_audit_node(
                        root,
                        &branch_node,
                        &next_ancestors,
                        state,
                        hit_self_cycle,
                    ) {
                        return false;
                    }
                }
            }
            true
        }
        _ => true,
    }
}

fn leaf_conversion_from_objs(
    objs: &[EffectiveObj<'_>],
    doc_val: &serde_json::Value,
) -> Option<(String, Option<String>)> {
    if doc_val.is_number() {
        for eff in objs {
            if let Some(nu) = eff.map.get("x-nu")
                && let Some(kind) = nu.get("type").and_then(|v| v.as_str())
                && let Some(unit) = nu.get("unit").and_then(|v| v.as_str())
            {
                return Some((kind.to_string(), Some(unit.to_string())));
            }
        }
    }
    if doc_val.is_string() {
        for eff in objs {
            if let Some(format) = eff.map.get("format").and_then(|v| v.as_str()) {
                match format {
                    "date-time" => return Some(("datetime".to_string(), None)),
                    "duration" => return Some(("iso-duration".to_string(), None)),
                    _ => {}
                }
            }
            if let Some(encoding) = eff.map.get("contentEncoding").and_then(|v| v.as_str()) {
                match encoding {
                    "base64" => return Some(("base64".to_string(), None)),
                    "base64url" => return Some(("base64url".to_string(), None)),
                    _ => {}
                }
            }
        }
    }
    None
}

/// Top-down leaf authorization audit: resolves all conjunctive (`$ref`, `allOf`), conditional (`if`/`then`/`else`, `dependentSchemas`), and validating union (`oneOf`/`anyOf`) schemas at the current instance location BEFORE descending into disjoint child properties or array items.
/// Because all enclosing authorizations and constraints are pushed downward into each child's node list, independent children (such as array rows) never combine in a Cartesian product, running in linear time across rows while preserving exact cycle grounding and sibling branch isolation.
#[allow(clippy::too_many_arguments)]
fn audit_at_path<'a>(
    value: &Value,
    doc_val: &serde_json::Value,
    root: &'a serde_json::Value,
    mut state: PathAuditState<'a>,
    pending: &[(SchemaNode<'a>, Vec<String>)],
    converted: &ConvertedLeaves,
    path: &mut Vec<ConcreteSegment>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<AuditOutcome, String> {
    let mut hit_self_cycle = false;
    let mut satisfiable = true;
    for (node, ancestors) in pending {
        if !expand_audit_node(root, node, ancestors, &mut state, &mut hit_self_cycle) {
            satisfiable = false;
            break;
        }
    }

    // 1. Expand deterministic conditionals (`if`/`then`/`else`, `dependentSchemas`) at `path`.
    let mut cond_scan = 0;
    while satisfiable && cond_scan < state.effs.len() {
        let eff_ptr = state.effs[cond_scan].pointer.clone();
        let eff_res = state.effs[cond_scan].resource_ptr.clone();
        let eff_map = state.effs[cond_scan].map;
        let eff_anc = state.eff_ancestors[cond_scan].clone();
        cond_scan += 1;

        if eff_map.contains_key("if") {
            let cond_ptr = format!("{eff_ptr}/if");
            if state.resolved_conds.insert(cond_ptr.clone()) {
                let cond = validator.is_valid(&cond_ptr, doc_val).map_err(|e| {
                    format!(
                        "{}: failed to validate subschema `{cond_ptr}`: {e}",
                        format_concrete_path(path)
                    )
                })?;
                let target_kw = if cond { "then" } else { "else" };
                if let Some(target) = eff_map.get(target_kw) {
                    let target_node =
                        SchemaNode::child(target, format!("{eff_ptr}/{target_kw}"), &eff_res);
                    if !expand_audit_node(
                        root,
                        &target_node,
                        &eff_anc,
                        &mut state,
                        &mut hit_self_cycle,
                    ) {
                        satisfiable = false;
                        break;
                    }
                }
            }
        }
        if let Some(deps) = eff_map.get("dependentSchemas").and_then(|v| v.as_object())
            && let Some(doc_obj) = doc_val.as_object()
        {
            for (k, dep_schema) in deps {
                if doc_obj.contains_key(k) {
                    let dep_ptr = format!("{eff_ptr}/dependentSchemas/{}", escape_json_pointer(k));
                    if state.resolved_conds.insert(dep_ptr.clone()) {
                        let dep_node = SchemaNode::child(dep_schema, dep_ptr, &eff_res);
                        if !expand_audit_node(
                            root,
                            &dep_node,
                            &eff_anc,
                            &mut state,
                            &mut hit_self_cycle,
                        ) {
                            satisfiable = false;
                            break;
                        }
                    }
                }
            }
        }
    }

    if !satisfiable {
        if let Some(conv_path) = first_converted_under(converted, path) {
            return Ok(AuditOutcome::Fail {
                err: format!(
                    "{}: conversion does not match any validating schema branch",
                    format_concrete_path(conv_path)
                ),
                hit_self_cycle,
            });
        }
        if is_nu_only_leaf(value) {
            return Ok(AuditOutcome::Fail {
                err: format!(
                    "{}: expected plain JSON value, got {}",
                    format_concrete_path(path),
                    value.get_type()
                ),
                hit_self_cycle,
            });
        }
        return Ok(AuditOutcome::Ok { hit_self_cycle });
    }

    // 2. Resolve any unresolved `oneOf`/`anyOf` at `path` BEFORE descending into children.
    let mut union_scan = 0;
    while union_scan < state.effs.len() {
        let eff_ptr = state.effs[union_scan].pointer.clone();
        let eff_res = state.effs[union_scan].resource_ptr.clone();
        let eff_map = state.effs[union_scan].map;
        let eff_anc = state.eff_ancestors[union_scan].clone();
        union_scan += 1;

        for kw in ["oneOf", "anyOf"] {
            let Some(branches) = eff_map.get(kw).and_then(|v| v.as_array()) else {
                continue;
            };
            let union_key = format!("{eff_ptr}/{kw}");
            if !state.resolved_unions.insert(union_key) {
                continue;
            }
            let branch_nodes: Vec<SchemaNode<'a>> = branches
                .iter()
                .enumerate()
                .map(|(i, b)| SchemaNode::child(b, format!("{eff_ptr}/{kw}/{i}"), &eff_res))
                .collect();
            let mut valid_branches: Vec<SchemaNode<'a>> = Vec::new();
            for b in &branch_nodes {
                let ok = validator.is_valid(&b.pointer, doc_val).map_err(|e| {
                    format!(
                        "{}: failed to validate subschema `{}`: {e}",
                        format_concrete_path(path),
                        b.pointer
                    )
                })?;
                if ok {
                    valid_branches.push(b.clone());
                }
            }
            if valid_branches.is_empty() {
                if is_nu_only_leaf(value)
                    && branch_nodes
                        .iter()
                        .any(|b| schema_constrains_json_type(root, b))
                {
                    state.constrained_nu_leaf = true;
                }
                continue;
            }

            let mut cyclic_ok = false;
            let mut first_grounded_err: Option<String> = None;
            let mut first_cyclic_err: Option<String> = None;
            let multi = valid_branches.len() > 1;
            for branch in valid_branches {
                let branch_state = if multi {
                    state.clone()
                } else {
                    std::mem::take(&mut state)
                };
                let branch_pending = [(branch, eff_anc.clone())];
                let saved_len = path.len();
                let outcome = audit_at_path(
                    value,
                    doc_val,
                    root,
                    branch_state,
                    &branch_pending,
                    converted,
                    path,
                    validator,
                );
                path.truncate(saved_len);
                match outcome? {
                    AuditOutcome::Ok {
                        hit_self_cycle: false,
                    } => {
                        return Ok(AuditOutcome::Ok { hit_self_cycle });
                    }
                    AuditOutcome::Ok {
                        hit_self_cycle: true,
                    } => {
                        cyclic_ok = true;
                    }
                    AuditOutcome::Fail {
                        err,
                        hit_self_cycle: false,
                    } => {
                        if first_grounded_err.is_none() {
                            first_grounded_err = Some(err);
                        }
                    }
                    AuditOutcome::Fail {
                        err,
                        hit_self_cycle: true,
                    } => {
                        if first_cyclic_err.is_none() {
                            first_cyclic_err = Some(err);
                        }
                    }
                }
            }
            if let Some(err) = first_grounded_err {
                return Ok(AuditOutcome::Fail {
                    err,
                    hit_self_cycle,
                });
            }
            if cyclic_ok {
                return Ok(AuditOutcome::Ok {
                    hit_self_cycle: true,
                });
            }
            return Ok(AuditOutcome::Fail {
                err: first_cyclic_err.unwrap_or_else(|| {
                    format!(
                        "{}: conversion does not match any validating schema branch",
                        format_concrete_path(path)
                    )
                }),
                hit_self_cycle: true,
            });
        }
    }

    // 3. Base case: all schemas at `path` are resolved; verify leaf authorization or recurse
    // independently into each disjoint child.
    if let Some(actual_conv) = converted.get(path.as_slice()) {
        if leaf_conversion_from_objs(&state.effs, doc_val).as_ref() == Some(actual_conv) {
            if let Err(err) =
                verify_encoded_x_nu_leaf(value, doc_val, actual_conv, &state.effs, path)
            {
                return Ok(AuditOutcome::Fail {
                    err,
                    hit_self_cycle,
                });
            }
            return Ok(AuditOutcome::Ok { hit_self_cycle });
        }
        return Ok(AuditOutcome::Fail {
            err: format!(
                "{}: conversion does not match any validating schema branch",
                format_concrete_path(path)
            ),
            hit_self_cycle,
        });
    }

    match value {
        Value::Record { val, .. } => {
            let doc_obj = doc_val.as_object();
            for (k, v) in val.iter() {
                if v.is_nothing() && doc_obj.is_some_and(|obj| !obj.contains_key(k)) {
                    continue;
                }
                let child_nodes =
                    collect_property_nodes_for_doc(root, &state.effs, k, doc_val, validator)?;
                path.push(ConcreteSegment::Field(k.clone()));
                if child_nodes.is_empty() {
                    if let Some(conv_path) = first_converted_under(converted, path) {
                        path.pop();
                        return Ok(AuditOutcome::Fail {
                            err: format!(
                                "{}: conversion does not match any validating schema branch",
                                format_concrete_path(conv_path)
                            ),
                            hit_self_cycle,
                        });
                    }
                    if let Some((leaf_path, leaf_ty)) =
                        first_unconverted_nu_leaf(v, converted, path)
                    {
                        path.pop();
                        return Ok(AuditOutcome::Fail {
                            err: format!(
                                "{}: expected plain JSON value, got {leaf_ty}",
                                format_concrete_path(&leaf_path)
                            ),
                            hit_self_cycle,
                        });
                    }
                    path.pop();
                    continue;
                }
                let child_doc = doc_obj
                    .and_then(|obj| obj.get(k))
                    .unwrap_or(&serde_json::Value::Null);
                let child_pending: Vec<(SchemaNode<'a>, Vec<String>)> =
                    child_nodes.into_iter().map(|n| (n, Vec::new())).collect();
                let res = audit_at_path(
                    v,
                    child_doc,
                    root,
                    PathAuditState::default(),
                    &child_pending,
                    converted,
                    path,
                    validator,
                );
                path.pop();
                if let AuditOutcome::Fail { err, .. } = res? {
                    return Ok(AuditOutcome::Fail {
                        err,
                        hit_self_cycle,
                    });
                }
            }
            Ok(AuditOutcome::Ok { hit_self_cycle })
        }
        Value::List { vals, .. } => {
            let doc_arr = doc_val.as_array();
            for (i, v) in vals.iter().enumerate() {
                let item_nodes =
                    collect_item_nodes_for_doc(root, &state.effs, i, doc_val, validator)?;
                path.push(ConcreteSegment::Index(i));
                if item_nodes.is_empty() {
                    if let Some(conv_path) = first_converted_under(converted, path) {
                        path.pop();
                        return Ok(AuditOutcome::Fail {
                            err: format!(
                                "{}: conversion does not match any validating schema branch",
                                format_concrete_path(conv_path)
                            ),
                            hit_self_cycle,
                        });
                    }
                    if let Some((leaf_path, leaf_ty)) =
                        first_unconverted_nu_leaf(v, converted, path)
                    {
                        path.pop();
                        return Ok(AuditOutcome::Fail {
                            err: format!(
                                "{}: expected plain JSON value, got {leaf_ty}",
                                format_concrete_path(&leaf_path)
                            ),
                            hit_self_cycle,
                        });
                    }
                    path.pop();
                    continue;
                }
                let item_doc = doc_arr
                    .and_then(|arr| arr.get(i))
                    .unwrap_or(&serde_json::Value::Null);
                let item_pending: Vec<(SchemaNode<'a>, Vec<String>)> =
                    item_nodes.into_iter().map(|n| (n, Vec::new())).collect();
                let res = audit_at_path(
                    v,
                    item_doc,
                    root,
                    PathAuditState::default(),
                    &item_pending,
                    converted,
                    path,
                    validator,
                );
                path.pop();
                if let AuditOutcome::Fail { err, .. } = res? {
                    return Ok(AuditOutcome::Fail {
                        err,
                        hit_self_cycle,
                    });
                }
            }
            Ok(AuditOutcome::Ok { hit_self_cycle })
        }
        _ => {
            if is_nu_only_leaf(value) {
                return Ok(AuditOutcome::Fail {
                    err: format!(
                        "{}: expected plain JSON value, got {}",
                        format_concrete_path(path),
                        value.get_type()
                    ),
                    hit_self_cycle,
                });
            }
            Ok(AuditOutcome::Ok { hit_self_cycle })
        }
    }
}

/// Whether any effective schema object restricts numeric values strictly to JSON `integer` (e.g. `"type": "integer"` or `"type": ["integer", "null"]`, excluding `"number"`).
fn objs_require_integer(objs: &[EffectiveObj<'_>]) -> bool {
    objs.iter().any(|eff| match eff.map.get("type") {
        Some(serde_json::Value::String(s)) => s == "integer",
        Some(serde_json::Value::Array(arr)) => {
            arr.iter().any(|t| t.as_str() == Some("integer"))
                && !arr.iter().any(|t| t.as_str() == Some("number"))
        }
        _ => false,
    })
}

/// Whether `objs` could permit JSON `"number"` (i.e. no object explicitly restricts `"type"` to a set excluding `"number"`).
fn objs_may_allow_number(objs: &[EffectiveObj<'_>]) -> bool {
    objs.iter().all(|eff| match eff.map.get("type") {
        None => true,
        Some(serde_json::Value::String(s)) => s == "number",
        Some(serde_json::Value::Array(arr)) => arr.iter().any(|t| t.as_str() == Some("number")),
        _ => true,
    })
}

/// Whether the unconditional schema path to `path` restricts numeric values strictly to JSON `integer` (never permitting fractional `"number"`).
fn schema_path_requires_integer(
    root: &serde_json::Value,
    path: &[ConcreteSegment],
) -> Result<bool, String> {
    let mut nodes = vec![SchemaNode::root(root)];
    for seg in path {
        let Some(objs) = effective_nodes_with_nullable(root, &nodes, true) else {
            return Ok(false);
        };
        nodes = match seg {
            ConcreteSegment::Field(key) => collect_property_nodes(root, &objs, key)?,
            ConcreteSegment::Index(idx) => collect_item_nodes(root, &objs, *idx),
        };
        if nodes.is_empty() {
            return Ok(false);
        }
    }
    let Some(objs) = effective_nodes_with_nullable(root, &nodes, true) else {
        return Ok(false);
    };
    if objs_require_integer(&objs) {
        return Ok(true);
    }
    for eff in &objs {
        for kw in ["oneOf", "anyOf"] {
            if let Some(branches) = eff.map.get(kw).and_then(|v| v.as_array())
                && !branches.is_empty()
            {
                let mut saw_integer_branch = false;
                let mut all_non_number = true;
                for (i, b) in branches.iter().enumerate() {
                    let b_node = SchemaNode::child(
                        b,
                        format!("{}/{kw}/{i}", eff.pointer),
                        &eff.resource_ptr,
                    );
                    let Some(b_objs) =
                        effective_nodes_with_nullable(root, std::slice::from_ref(&b_node), true)
                    else {
                        continue;
                    };
                    if objs_require_integer(&b_objs) {
                        saw_integer_branch = true;
                    } else if objs_may_allow_number(&b_objs) {
                        all_non_number = false;
                        break;
                    }
                }
                if saw_integer_branch && all_non_number {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Verify that an encoded `x-nu` leaf did not silently bypass an integer-only target schema (or integer `const`/`enum` literal) via lossy `f64` division rounding.
fn verify_encoded_x_nu_leaf(
    value: &Value,
    doc_val: &serde_json::Value,
    actual_conv: &(String, Option<String>),
    objs: &[EffectiveObj<'_>],
    path: &[ConcreteSegment],
) -> Result<(), String> {
    let (ty, Some(unit)) = (actual_conv.0.as_str(), actual_conv.1.as_deref()) else {
        return Ok(());
    };
    if !matches!(ty, "filesize" | "duration" | "datetime") {
        return Ok(());
    }
    let (raw, scale) = match (ty, value) {
        ("filesize", Value::Filesize { val, .. }) => {
            (val.get() as i128, filesize_unit_bytes(unit)?)
        }
        ("duration", Value::Duration { val, .. }) => (*val as i128, duration_unit_nanos(unit)?),
        ("datetime", Value::Date { .. }) => {
            let nanos = date_epoch_nanos(value, unit)
                .map_err(|e| format!("{}: {e}", format_concrete_path(path)))?;
            (nanos, datetime_unit_nanos(unit)?)
        }
        _ => return Ok(()),
    };
    if objs_require_integer(objs) {
        if raw % scale != 0 {
            return Err(format!(
                "{}: {ty} count is not an exact integer multiple of {unit}",
                format_concrete_path(path)
            ));
        }
        let Ok(exact_quotient) = i64::try_from(raw / scale) else {
            return Err(format!(
                "{}: {ty} count overflows i64 for {unit}",
                format_concrete_path(path)
            ));
        };
        let exact_match = doc_val
            .as_number()
            .and_then(json_number_as_i128)
            .is_some_and(|n| n == i128::from(exact_quotient))
            || doc_val
                .as_f64()
                .is_some_and(|f| exact_i128_eq_f64(i128::from(exact_quotient), f));
        if !exact_match {
            return Err(format!(
                "{}: encoded {ty} value does not match exact integer count",
                format_concrete_path(path)
            ));
        }
    }
    if !x_nu_number_round_trips(doc_val, raw, ty, unit) {
        return Err(format!(
            "{}: encoded {ty} value lost precision or overflows {unit}",
            format_concrete_path(path)
        ));
    }
    Ok(())
}

fn is_nu_only_leaf(value: &Value) -> bool {
    matches!(
        value,
        Value::Date { .. } | Value::Duration { .. } | Value::Filesize { .. } | Value::Binary { .. }
    )
}

fn schema_constrains_json_type<'a>(root: &'a serde_json::Value, node: &SchemaNode<'a>) -> bool {
    let mut visited = HashSet::new();
    schema_constrains_json_type_inner(root, node, &mut visited)
}

fn schema_constrains_json_type_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(node.pointer.clone()) {
        return false;
    }
    let Some(objs) = effective_nodes(root, std::slice::from_ref(node)) else {
        return true;
    };
    for eff in objs {
        if eff.map.contains_key("type")
            || eff.map.contains_key("enum")
            || eff.map.contains_key("const")
        {
            return true;
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(branches) = eff.map.get(kw).and_then(|v| v.as_array())
                && branches.iter().enumerate().any(|(i, b)| {
                    let b_node = SchemaNode::child(
                        b,
                        format!("{}/{kw}/{i}", eff.pointer),
                        &eff.resource_ptr,
                    );
                    schema_constrains_json_type_inner(root, &b_node, visited)
                })
            {
                return true;
            }
        }
    }
    false
}

fn subschema_allows_null<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    path: &[String],
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    subschemas_allow_null(root, std::slice::from_ref(node), path, None, validator)
}

fn subschemas_allow_null<'a>(
    root: &'a serde_json::Value,
    nodes: &[SchemaNode<'a>],
    path: &[String],
    container_literals: Option<&[&'a serde_json::Value]>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    let Some((key, rest)) = path.split_first() else {
        if let Some(lits) = container_literals
            && !lits.iter().any(|v| v.is_null())
        {
            return Ok(false);
        }
        for n in nodes {
            let valid = validator
                .is_valid(&n.pointer, &serde_json::Value::Null)
                .map_err(|e| format!("failed to validate null against `{}`: {e}", n.pointer))?;
            if !valid {
                return Ok(false);
            }
        }
        return Ok(true);
    };
    let Some(objs) = effective_nodes_with_nullable(root, nodes, true) else {
        return Ok(false);
    };
    let mut active_lits: Option<Vec<&'a serde_json::Value>> =
        container_literals.map(|lits| lits.to_vec());
    let intersect = |target: &mut Option<Vec<&'a serde_json::Value>>,
                     incoming: Vec<&'a serde_json::Value>| {
        match target {
            None => *target = Some(incoming),
            Some(prev) => {
                prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b)));
            }
        }
    };
    for eff in &objs {
        if let Some(c) = eff.map.get("const") {
            intersect(&mut active_lits, vec![c]);
        }
        if let Some(arr) = eff.map.get("enum").and_then(|v| v.as_array()) {
            intersect(&mut active_lits, arr.iter().collect());
        }
    }
    let is_array = objs.iter().any(|eff| {
        eff.map.get("type").and_then(|v| v.as_str()) == Some("array")
            || eff
                .map
                .get("type")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|t| t.as_str() == Some("array")))
            || (eff.map.get("type").is_none()
                && eff.map.get("properties").is_none()
                && (eff.map.contains_key("items") || eff.map.contains_key("unevaluatedItems")))
    });
    if is_array {
        let mut item_nodes: Vec<SchemaNode<'a>> = objs
            .iter()
            .filter_map(|eff| {
                eff.map
                    .get("items")
                    .filter(|items| items.is_object())
                    .map(|items| {
                        SchemaNode::child(
                            items,
                            format!("{}/items", eff.pointer),
                            &eff.resource_ptr,
                        )
                    })
            })
            .collect();
        for eff in &objs {
            if let Some(uneval) = eff.map.get("unevaluatedItems")
                && uneval.is_object()
                && !eff.map.contains_key("items")
            {
                item_nodes.push(SchemaNode::child(
                    uneval,
                    format!("{}/unevaluatedItems", eff.pointer),
                    &eff.resource_ptr,
                ));
            }
        }
        if !item_nodes.is_empty() {
            let elem_lits: Option<Vec<&'a serde_json::Value>> = active_lits.as_ref().map(|lits| {
                lits.iter()
                    .filter_map(|v| v.as_array())
                    .flat_map(|arr| arr.iter())
                    .collect()
            });
            return subschemas_allow_null(root, &item_nodes, path, elem_lits.as_deref(), validator);
        }
    }
    let child_lits: Option<Vec<&'a serde_json::Value>> = if let Some(lits) = &active_lits {
        if rest.is_empty()
            && !lits.iter().any(|v| {
                v.as_object()
                    .and_then(|o| o.get(key))
                    .is_some_and(serde_json::Value::is_null)
            })
        {
            return Ok(false);
        }
        let projected: Vec<&'a serde_json::Value> = lits
            .iter()
            .filter_map(|v| v.as_object().and_then(|o| o.get(key)))
            .collect();
        if projected.is_empty() {
            return Ok(false);
        }
        Some(projected)
    } else {
        None
    };
    let child_nodes = collect_property_nodes(root, &objs, key)?;
    if child_nodes.is_empty() {
        return Ok(true);
    }
    subschemas_allow_null(root, &child_nodes, rest, child_lits.as_deref(), validator)
}

fn collect_null_fill_paths(
    doc: &serde_json::Value,
    fill_path: &[String],
    prefix: &mut Vec<ConcreteSegment>,
    out: &mut Vec<Vec<ConcreteSegment>>,
) {
    match doc {
        serde_json::Value::Array(rows) => {
            for (i, row) in rows.iter().enumerate() {
                prefix.push(ConcreteSegment::Index(i));
                collect_null_fill_paths(row, fill_path, prefix, out);
                prefix.pop();
            }
        }
        serde_json::Value::Object(fields) => {
            let Some((key, rest)) = fill_path.split_first() else {
                return;
            };
            if rest.is_empty() {
                if fields.get(key).is_some_and(serde_json::Value::is_null) {
                    let mut concrete = prefix.clone();
                    concrete.push(ConcreteSegment::Field(key.clone()));
                    if !out.contains(&concrete) {
                        out.push(concrete);
                    }
                }
            } else if let Some(child) = fields.get(key) {
                prefix.push(ConcreteSegment::Field(key.clone()));
                collect_null_fill_paths(child, rest, prefix, out);
                prefix.pop();
            }
        }
        _ => {}
    }
}

fn remove_object_key(
    doc: &mut serde_json::Value,
    path: &[ConcreteSegment],
) -> Option<serde_json::Value> {
    let (last, parent) = path.split_last()?;
    let ConcreteSegment::Field(key) = last else {
        return None;
    };
    let serde_json::Value::Object(map) = doc_at_path_mut(doc, parent)? else {
        return None;
    };
    map.remove(key)
}

fn try_combinations<F>(
    n: usize,
    k: usize,
    start: usize,
    chosen: &mut Vec<usize>,
    try_one: &mut F,
) -> Result<bool, String>
where
    F: FnMut(&[usize]) -> Result<bool, String>,
{
    if chosen.len() == k {
        return try_one(chosen);
    }
    let remaining_needed = k - chosen.len();
    if n - start < remaining_needed {
        return Ok(false);
    }
    for i in start..=(n - remaining_needed) {
        chosen.push(i);
        let matched = try_combinations(n, k, i + 1, chosen, try_one)?;
        chosen.pop();
        if matched {
            return Ok(true);
        }
    }
    Ok(false)
}

const MAX_BRANCH_REQUIRED_HINTS: usize = 64;

struct NullStripHints {
    active_required: HashSet<Vec<ConcreteSegment>>,
    active_forbidden: HashSet<Vec<ConcreteSegment>>,
    branch_required_sets: Vec<HashSet<Vec<ConcreteSegment>>>,
    branch_forbidden_sets: Vec<HashSet<Vec<ConcreteSegment>>>,
}

type DependentRequiredRule = (Vec<ConcreteSegment>, String, Vec<String>);

fn collect_object_forbidden_nulls(
    obj: &serde_json::Map<String, serde_json::Value>,
    node_pointer: &str,
    cur_path: &[ConcreteSegment],
    null_keys_by_parent: &HashMap<Vec<ConcreteSegment>, Vec<String>>,
    out_forbidden: &mut HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<(), String> {
    let Some(keys) = null_keys_by_parent.get(cur_path) else {
        return Ok(());
    };
    if obj.contains_key("propertyNames") {
        let pn_ptr = format!("{node_pointer}/propertyNames");
        for k in keys {
            if !validator
                .is_valid(&pn_ptr, &serde_json::Value::String(k.clone()))
                .map_err(|e| format!("failed to validate `propertyNames` at `{pn_ptr}`: {e}"))?
            {
                let mut p = cur_path.to_vec();
                p.push(ConcreteSegment::Field(k.clone()));
                out_forbidden.insert(p);
            }
        }
    }
    let props_obj = obj.get("properties").and_then(|v| v.as_object());
    let pat_props_obj = obj.get("patternProperties").and_then(|v| v.as_object());
    let addl_false = obj.get("additionalProperties") == Some(&serde_json::Value::Bool(false));
    for k in keys {
        let mut forbidden = false;
        let mut matched_local = false;
        if let Some(prop_val) = props_obj.and_then(|p| p.get(k)) {
            matched_local = true;
            if prop_val == &serde_json::Value::Bool(false) {
                forbidden = true;
            }
        }
        if let Some(patterns) = pat_props_obj {
            for (pat, pat_schema) in patterns {
                if pattern_matches(pat, k)? {
                    matched_local = true;
                    if pat_schema == &serde_json::Value::Bool(false) {
                        forbidden = true;
                    }
                }
            }
        }
        if !matched_local && addl_false {
            forbidden = true;
        }
        if forbidden {
            let mut p = cur_path.to_vec();
            p.push(ConcreteSegment::Field(k.clone()));
            out_forbidden.insert(p);
        }
    }
    if let Some(not_obj) = obj.get("not").and_then(|v| v.as_object())
        && not_obj.len() == 1
        && let Some(reqs) = not_obj.get("required").and_then(|v| v.as_array())
        && reqs.len() == 1
        && let Some(k) = reqs[0].as_str()
        && keys.iter().any(|candidate| candidate == k)
    {
        let mut p = cur_path.to_vec();
        p.push(ConcreteSegment::Field(k.to_string()));
        out_forbidden.insert(p);
    }
    if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object()) {
        for k in keys {
            if deps.get(k) == Some(&serde_json::Value::Bool(false)) {
                let mut p = cur_path.to_vec();
                p.push(ConcreteSegment::Field(k.clone()));
                out_forbidden.insert(p);
            }
        }
    }
    Ok(())
}

fn apply_dependent_required_fixpoint(
    doc: &serde_json::Value,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    dep_reqs: &[DependentRequiredRule],
    required: &mut HashSet<Vec<ConcreteSegment>>,
) {
    loop {
        let mut added = false;
        for (parent_path, trigger, targets) in dep_reqs {
            let Some(obj) = doc_at_path(doc, parent_path).and_then(|v| v.as_object()) else {
                continue;
            };
            if !obj.contains_key(trigger) {
                continue;
            }
            let mut trigger_path = parent_path.clone();
            trigger_path.push(ConcreteSegment::Field(trigger.clone()));
            if synthetic_null_paths.contains(&trigger_path) && !required.contains(&trigger_path) {
                continue;
            }
            for target in targets {
                let mut target_path = parent_path.clone();
                target_path.push(ConcreteSegment::Field(target.clone()));
                if required.insert(target_path) {
                    added = true;
                }
            }
        }
        if !added {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_branch_null_hints<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    doc: &serde_json::Value,
    cur_path: &mut Vec<ConcreteSegment>,
    null_keys_by_parent: &HashMap<Vec<ConcreteSegment>, Vec<String>>,
    active_prefixes: &HashSet<Vec<ConcreteSegment>>,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    visited: &mut HashSet<(Vec<ConcreteSegment>, String)>,
    out_req: &mut HashSet<Vec<ConcreteSegment>>,
    out_forb: &mut HashSet<Vec<ConcreteSegment>>,
    out_dep_reqs: &mut Vec<DependentRequiredRule>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<(), String> {
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    let Some(cur_doc) = doc_at_path(doc, cur_path) else {
        return Ok(());
    };
    if !visited.insert((cur_path.clone(), node.pointer.clone())) {
        return Ok(());
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };

    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target) = resolve_local_ref(root, active_res, &local_pointer) {
            collect_branch_null_hints(
                root,
                &target,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                synthetic_null_paths,
                visited,
                out_req,
                out_forb,
                out_dep_reqs,
                validator,
            )?;
        }
    }
    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, b) in branches.iter().enumerate() {
            let b_node = SchemaNode::child(b, format!("{}/allOf/{i}", node.pointer), active_res);
            collect_branch_null_hints(
                root,
                &b_node,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                synthetic_null_paths,
                visited,
                out_req,
                out_forb,
                out_dep_reqs,
                validator,
            )?;
        }
    }
    if let Some(if_val) = obj.get("if") {
        let kw = match if_val {
            serde_json::Value::Bool(b) => Some(if *b { "then" } else { "else" }),
            _ => {
                let cond_ptr = format!("{}/if", node.pointer);
                let cond = validator
                    .is_valid(&cond_ptr, cur_doc)
                    .map_err(|e| format!("failed to validate condition `{cond_ptr}`: {e}"))?;
                Some(if cond { "then" } else { "else" })
            }
        };
        if let Some(kw) = kw
            && let Some(target) = obj.get(kw)
        {
            let target_node =
                SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
            collect_branch_null_hints(
                root,
                &target_node,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                synthetic_null_paths,
                visited,
                out_req,
                out_forb,
                out_dep_reqs,
                validator,
            )?;
        }
    }

    let eff = EffectiveObj {
        map: obj,
        pointer: node.pointer.clone(),
        resource_ptr: active_res.to_string(),
    };
    match cur_doc {
        serde_json::Value::Object(doc_map) => {
            if let Some(reqs) = obj.get("required").and_then(|v| v.as_array()) {
                for k in reqs.iter().filter_map(|v| v.as_str()) {
                    let mut p = cur_path.clone();
                    p.push(ConcreteSegment::Field(k.to_string()));
                    out_req.insert(p);
                }
            }
            if let Some(deps) = obj.get("dependentRequired").and_then(|v| v.as_object()) {
                for (trigger, targets) in deps {
                    if let Some(arr) = targets.as_array() {
                        let keys: Vec<String> = arr
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                        if !keys.is_empty() {
                            out_dep_reqs.push((cur_path.clone(), trigger.clone(), keys));
                        }
                    }
                }
            }
            collect_object_forbidden_nulls(
                obj,
                &node.pointer,
                cur_path,
                null_keys_by_parent,
                out_forb,
                validator,
            )?;
            if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object()) {
                for (k, dep_val) in deps {
                    if !doc_map.contains_key(k) {
                        continue;
                    }
                    let mut trigger_path = cur_path.clone();
                    trigger_path.push(ConcreteSegment::Field(k.clone()));
                    if !synthetic_null_paths.contains(&trigger_path) {
                        let dep_node = SchemaNode::child(
                            dep_val,
                            format!(
                                "{}/dependentSchemas/{}",
                                node.pointer,
                                escape_json_pointer(k)
                            ),
                            active_res,
                        );
                        collect_branch_null_hints(
                            root,
                            &dep_node,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            synthetic_null_paths,
                            visited,
                            out_req,
                            out_forb,
                            out_dep_reqs,
                            validator,
                        )?;
                    }
                }
            }
            for k in doc_map.keys() {
                cur_path.push(ConcreteSegment::Field(k.clone()));
                if active_prefixes.contains(cur_path.as_slice()) {
                    for child in collect_property_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        k,
                        cur_doc,
                        validator,
                    )? {
                        collect_branch_null_hints(
                            root,
                            &child,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            synthetic_null_paths,
                            visited,
                            out_req,
                            out_forb,
                            out_dep_reqs,
                            validator,
                        )?;
                    }
                }
                cur_path.pop();
            }
        }
        serde_json::Value::Array(doc_arr) => {
            for i in 0..doc_arr.len() {
                cur_path.push(ConcreteSegment::Index(i));
                if active_prefixes.contains(cur_path.as_slice()) {
                    for child in collect_item_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        i,
                        cur_doc,
                        validator,
                    )? {
                        collect_branch_null_hints(
                            root,
                            &child,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            synthetic_null_paths,
                            visited,
                            out_req,
                            out_forb,
                            out_dep_reqs,
                            validator,
                        )?;
                    }
                }
                cur_path.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

/// Derive order-independent required and forbidden synthetic-null paths from active schema constraints (`required`, `dependentRequired`, `propertyNames`, `allOf`, active and alternate `if`/`then`/`else`, `dependentSchemas`, and compatible `oneOf`/`anyOf` branches).
#[allow(clippy::too_many_arguments)]
fn collect_null_strip_hints(
    root: &serde_json::Value,
    value: &Value,
    doc: &serde_json::Value,
    null_paths: &[Vec<ConcreteSegment>],
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<NullStripHints, String> {
    let mut null_keys_by_parent: HashMap<Vec<ConcreteSegment>, Vec<String>> = HashMap::new();
    let mut active_prefixes: HashSet<Vec<ConcreteSegment>> = HashSet::new();
    for p in null_paths {
        if let Some((ConcreteSegment::Field(key), parent)) = p.split_last() {
            let entry = null_keys_by_parent.entry(parent.to_vec()).or_default();
            if !entry.contains(key) {
                entry.push(key.clone());
            }
        }
        for len in 0..p.len() {
            active_prefixes.insert(p[..len].to_vec());
        }
    }
    let mut hints = NullStripHints {
        active_required: HashSet::new(),
        active_forbidden: HashSet::new(),
        branch_required_sets: Vec::new(),
        branch_forbidden_sets: Vec::new(),
    };
    let mut dep_reqs: Vec<DependentRequiredRule> = Vec::new();
    let mut cur_path = Vec::new();
    let mut visited = HashSet::new();
    let root_node = SchemaNode::root(root);
    collect_null_strip_hints_inner(
        root,
        &root_node,
        value,
        doc,
        &mut cur_path,
        &null_keys_by_parent,
        &active_prefixes,
        converted_leaves,
        synthetic_null_paths,
        &mut visited,
        &mut dep_reqs,
        &mut hints,
        validator,
    )?;
    apply_dependent_required_fixpoint(
        doc,
        synthetic_null_paths,
        &dep_reqs,
        &mut hints.active_required,
    );
    for b_req in &mut hints.branch_required_sets {
        apply_dependent_required_fixpoint(doc, synthetic_null_paths, &dep_reqs, b_req);
    }
    Ok(hints)
}

#[allow(clippy::too_many_arguments)]
fn collect_null_strip_hints_inner<'a>(
    root: &'a serde_json::Value,
    node: &SchemaNode<'a>,
    value: &Value,
    doc: &serde_json::Value,
    cur_path: &mut Vec<ConcreteSegment>,
    null_keys_by_parent: &HashMap<Vec<ConcreteSegment>, Vec<String>>,
    active_prefixes: &HashSet<Vec<ConcreteSegment>>,
    converted_leaves: &ConvertedLeaves,
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    visited: &mut HashSet<(Vec<ConcreteSegment>, String)>,
    dep_reqs: &mut Vec<DependentRequiredRule>,
    hints: &mut NullStripHints,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<(), String> {
    let Some(obj) = node.value.as_object() else {
        return Ok(());
    };
    let Some(cur_doc) = doc_at_path(doc, cur_path) else {
        return Ok(());
    };
    if !visited.insert((cur_path.clone(), node.pointer.clone())) {
        return Ok(());
    }
    let active_res = if embedded_resource_id(obj).is_some() {
        node.pointer.as_str()
    } else {
        node.resource_ptr.as_str()
    };

    if let Some(reference) = obj.get("$ref").and_then(|v| v.as_str())
        && let Some(raw_frag) = reference.strip_prefix('#')
    {
        let local_pointer = decode_uri_fragment(raw_frag);
        if let Some(target_node) = resolve_local_ref(root, active_res, &local_pointer) {
            collect_null_strip_hints_inner(
                root,
                &target_node,
                value,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                converted_leaves,
                synthetic_null_paths,
                visited,
                dep_reqs,
                hints,
                validator,
            )?;
        }
    }

    if let Some(branches) = obj.get("allOf").and_then(|v| v.as_array()) {
        for (i, branch) in branches.iter().enumerate() {
            let branch_node =
                SchemaNode::child(branch, format!("{}/allOf/{i}", node.pointer), active_res);
            collect_null_strip_hints_inner(
                root,
                &branch_node,
                value,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                converted_leaves,
                synthetic_null_paths,
                visited,
                dep_reqs,
                hints,
                validator,
            )?;
        }
    }

    if let Some(if_val) = obj.get("if") {
        match if_val {
            serde_json::Value::Bool(b) => {
                let kw = if *b { "then" } else { "else" };
                if let Some(target) = obj.get(kw) {
                    let target_node =
                        SchemaNode::child(target, format!("{}/{kw}", node.pointer), active_res);
                    collect_null_strip_hints_inner(
                        root,
                        &target_node,
                        value,
                        doc,
                        cur_path,
                        null_keys_by_parent,
                        active_prefixes,
                        converted_leaves,
                        synthetic_null_paths,
                        visited,
                        dep_reqs,
                        hints,
                        validator,
                    )?;
                }
            }
            _ => {
                let cond_ptr = format!("{}/if", node.pointer);
                let cond = validator
                    .is_valid(&cond_ptr, cur_doc)
                    .map_err(|e| format!("failed to validate condition `{cond_ptr}`: {e}"))?;
                let (active_kw, alt_kw) = if cond {
                    ("then", "else")
                } else {
                    ("else", "then")
                };
                if let Some(target) = obj.get(active_kw) {
                    let target_node = SchemaNode::child(
                        target,
                        format!("{}/{active_kw}", node.pointer),
                        active_res,
                    );
                    collect_null_strip_hints_inner(
                        root,
                        &target_node,
                        value,
                        doc,
                        cur_path,
                        null_keys_by_parent,
                        active_prefixes,
                        converted_leaves,
                        synthetic_null_paths,
                        visited,
                        dep_reqs,
                        hints,
                        validator,
                    )?;
                }
                if (hints.branch_required_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                    || hints.branch_forbidden_sets.len() < MAX_BRANCH_REQUIRED_HINTS)
                    && let Some(alt_target) = obj.get(alt_kw)
                {
                    let alt_node = SchemaNode::child(
                        alt_target,
                        format!("{}/{alt_kw}", node.pointer),
                        active_res,
                    );
                    let mut b_req = HashSet::new();
                    let mut b_forb = HashSet::new();
                    let mut b_dep_reqs = Vec::new();
                    let mut b_visited = HashSet::new();
                    collect_branch_null_hints(
                        root,
                        &alt_node,
                        doc,
                        cur_path,
                        null_keys_by_parent,
                        active_prefixes,
                        synthetic_null_paths,
                        &mut b_visited,
                        &mut b_req,
                        &mut b_forb,
                        &mut b_dep_reqs,
                        validator,
                    )?;
                    apply_dependent_required_fixpoint(
                        doc,
                        synthetic_null_paths,
                        &b_dep_reqs,
                        &mut b_req,
                    );
                    if !b_req.is_empty()
                        && hints.branch_required_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                    {
                        hints.branch_required_sets.push(b_req);
                    }
                    if !b_forb.is_empty()
                        && hints.branch_forbidden_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                    {
                        hints.branch_forbidden_sets.push(b_forb);
                    }
                }
            }
        }
    }

    for kw in ["oneOf", "anyOf"] {
        let Some(branches) = obj.get(kw).and_then(|v| v.as_array()) else {
            continue;
        };
        if let Some(inner_node) =
            single_non_null_branch_indexed(root, active_res, &node.pointer, kw, branches)
        {
            collect_null_strip_hints_inner(
                root,
                &inner_node,
                value,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                converted_leaves,
                synthetic_null_paths,
                visited,
                dep_reqs,
                hints,
                validator,
            )?;
            continue;
        }
        let mut compat = Vec::new();
        for (idx, branch) in branches.iter().enumerate() {
            let b_node =
                SchemaNode::child(branch, format!("{}/{kw}/{idx}", node.pointer), active_res);
            if branch_compatible_with_plain_doc(
                root,
                &b_node,
                value,
                doc,
                cur_path,
                converted_leaves,
                synthetic_null_paths,
                validator,
            )? {
                compat.push(b_node);
            }
        }
        if compat.len() == 1 {
            collect_null_strip_hints_inner(
                root,
                &compat[0],
                value,
                doc,
                cur_path,
                null_keys_by_parent,
                active_prefixes,
                converted_leaves,
                synthetic_null_paths,
                visited,
                dep_reqs,
                hints,
                validator,
            )?;
        } else {
            for b_node in compat {
                if hints.branch_required_sets.len() >= MAX_BRANCH_REQUIRED_HINTS
                    && hints.branch_forbidden_sets.len() >= MAX_BRANCH_REQUIRED_HINTS
                {
                    break;
                }
                let mut b_req = HashSet::new();
                let mut b_forb = HashSet::new();
                let mut b_dep_reqs = Vec::new();
                let mut b_visited = HashSet::new();
                collect_branch_null_hints(
                    root,
                    &b_node,
                    doc,
                    cur_path,
                    null_keys_by_parent,
                    active_prefixes,
                    synthetic_null_paths,
                    &mut b_visited,
                    &mut b_req,
                    &mut b_forb,
                    &mut b_dep_reqs,
                    validator,
                )?;
                apply_dependent_required_fixpoint(
                    doc,
                    synthetic_null_paths,
                    &b_dep_reqs,
                    &mut b_req,
                );
                if !b_req.is_empty() && hints.branch_required_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                {
                    hints.branch_required_sets.push(b_req);
                }
                if !b_forb.is_empty()
                    && hints.branch_forbidden_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                {
                    hints.branch_forbidden_sets.push(b_forb);
                }
            }
        }
    }

    let eff = EffectiveObj {
        map: obj,
        pointer: node.pointer.clone(),
        resource_ptr: active_res.to_string(),
    };
    match cur_doc {
        serde_json::Value::Object(doc_map) => {
            if let Some(reqs) = obj.get("required").and_then(|v| v.as_array()) {
                for k in reqs.iter().filter_map(|v| v.as_str()) {
                    let mut p = cur_path.clone();
                    p.push(ConcreteSegment::Field(k.to_string()));
                    hints.active_required.insert(p);
                }
            }
            if let Some(deps) = obj.get("dependentRequired").and_then(|v| v.as_object()) {
                for (trigger, targets) in deps {
                    if let Some(arr) = targets.as_array() {
                        let keys: Vec<String> = arr
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect();
                        if !keys.is_empty() {
                            dep_reqs.push((cur_path.clone(), trigger.clone(), keys));
                        }
                    }
                }
            }
            collect_object_forbidden_nulls(
                obj,
                &node.pointer,
                cur_path,
                null_keys_by_parent,
                &mut hints.active_forbidden,
                validator,
            )?;
            if let Some(deps) = obj.get("dependentSchemas").and_then(|v| v.as_object()) {
                for (k, dep_val) in deps {
                    if !doc_map.contains_key(k) {
                        continue;
                    }
                    let mut trigger_path = cur_path.clone();
                    trigger_path.push(ConcreteSegment::Field(k.clone()));
                    if dep_val == &serde_json::Value::Bool(false) {
                        continue;
                    }
                    let dep_node = SchemaNode::child(
                        dep_val,
                        format!(
                            "{}/dependentSchemas/{}",
                            node.pointer,
                            escape_json_pointer(k)
                        ),
                        active_res,
                    );
                    if !synthetic_null_paths.contains(&trigger_path) {
                        collect_null_strip_hints_inner(
                            root,
                            &dep_node,
                            value,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            converted_leaves,
                            synthetic_null_paths,
                            visited,
                            dep_reqs,
                            hints,
                            validator,
                        )?;
                    } else if hints.branch_required_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                        || hints.branch_forbidden_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                    {
                        let mut b_req = HashSet::new();
                        let mut b_forb = HashSet::new();
                        let mut b_dep_reqs = Vec::new();
                        let mut b_visited = HashSet::new();
                        collect_branch_null_hints(
                            root,
                            &dep_node,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            synthetic_null_paths,
                            &mut b_visited,
                            &mut b_req,
                            &mut b_forb,
                            &mut b_dep_reqs,
                            validator,
                        )?;
                        apply_dependent_required_fixpoint(
                            doc,
                            synthetic_null_paths,
                            &b_dep_reqs,
                            &mut b_req,
                        );
                        if !b_req.is_empty()
                            && hints.branch_required_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                        {
                            hints.branch_required_sets.push(b_req);
                        }
                        if !b_forb.is_empty()
                            && hints.branch_forbidden_sets.len() < MAX_BRANCH_REQUIRED_HINTS
                        {
                            hints.branch_forbidden_sets.push(b_forb);
                        }
                    }
                }
            }
            for k in doc_map.keys() {
                cur_path.push(ConcreteSegment::Field(k.clone()));
                if active_prefixes.contains(cur_path.as_slice()) {
                    for child in collect_property_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        k,
                        cur_doc,
                        validator,
                    )? {
                        collect_null_strip_hints_inner(
                            root,
                            &child,
                            value,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            converted_leaves,
                            synthetic_null_paths,
                            visited,
                            dep_reqs,
                            hints,
                            validator,
                        )?;
                    }
                }
                cur_path.pop();
            }
        }
        serde_json::Value::Array(doc_arr) => {
            for i in 0..doc_arr.len() {
                cur_path.push(ConcreteSegment::Index(i));
                if active_prefixes.contains(cur_path.as_slice()) {
                    for child in collect_item_nodes_for_doc(
                        root,
                        std::slice::from_ref(&eff),
                        i,
                        cur_doc,
                        validator,
                    )? {
                        collect_null_strip_hints_inner(
                            root,
                            &child,
                            value,
                            doc,
                            cur_path,
                            null_keys_by_parent,
                            active_prefixes,
                            converted_leaves,
                            synthetic_null_paths,
                            visited,
                            dep_reqs,
                            hints,
                            validator,
                        )?;
                    }
                }
                cur_path.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn try_strip_subset(
    schema: &serde_json::Value,
    value: &Value,
    base_doc: &serde_json::Value,
    doc: &mut serde_json::Value,
    null_paths: &[Vec<ConcreteSegment>],
    indices: &[usize],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    has_container_literals: bool,
    has_any_literals: bool,
    need_restore: bool,
    tried: &mut HashSet<Vec<usize>>,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if indices.is_empty() {
        return Ok(false);
    }
    let mut canonical_indices = indices.to_vec();
    canonical_indices.sort_unstable();
    canonical_indices.dedup();
    if !tried.insert(canonical_indices) {
        return Ok(false);
    }
    let mut candidate = base_doc.clone();
    for &idx in indices {
        let _ = remove_object_key(&mut candidate, &null_paths[idx]);
    }
    let valid = if need_restore {
        restore_literals(
            schema,
            value,
            &mut candidate,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            validator,
        )?
    } else {
        validator
            .is_valid("", &candidate)
            .map_err(|e| format!("failed to validate document: {e}"))?
    };
    if valid {
        *doc = candidate;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[allow(clippy::too_many_arguments)]
fn strip_invalid_optional_nulls_with_restore(
    schema: &serde_json::Value,
    value: &Value,
    base_doc: &serde_json::Value,
    doc: &mut serde_json::Value,
    null_paths: &[Vec<ConcreteSegment>],
    converted_leaves: &ConvertedLeaves,
    converted_order: &[Vec<ConcreteSegment>],
    synthetic_null_paths: &HashSet<Vec<ConcreteSegment>>,
    has_container_literals: bool,
    has_any_literals: bool,
    validator: &mut nushell_schema::validate::SubschemaValidator,
) -> Result<bool, String> {
    if null_paths.is_empty() {
        return Ok(false);
    }
    let has_alt_spellings = !converted_order.is_empty()
        && converted_leaves_have_alternate_spellings(value, converted_leaves, converted_order);
    let need_restore = (has_any_literals || has_alt_spellings)
        && (!converted_order.is_empty() || has_container_literals);
    let mut tried: HashSet<Vec<usize>> = HashSet::new();
    let n = null_paths.len();
    let mut chosen = Vec::with_capacity(n);

    if n <= 6 {
        let mut try_subset = |indices: &[usize]| -> Result<bool, String> {
            try_strip_subset(
                schema,
                value,
                base_doc,
                doc,
                null_paths,
                indices,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                has_container_literals,
                has_any_literals,
                need_restore,
                &mut tried,
                validator,
            )
        };
        for k in 1..=n {
            if try_combinations(n, k, 0, &mut chosen, &mut try_subset)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    // 1. Try single-key removals first to preserve explicit `null` values when only one synthetic
    // null key triggered an error or conditional branch.
    for i in 0..n {
        if try_strip_subset(
            schema,
            value,
            base_doc,
            doc,
            null_paths,
            &[i],
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            need_restore,
            &mut tried,
            validator,
        )? {
            return Ok(true);
        }
    }

    // 2. Derive order-independent removal candidates directly from active schema requirements,
    // forbidden properties (including `propertyNames`), and compatible union / conditional
    // branches.
    let removal_for_keep = |keep: &HashSet<Vec<ConcreteSegment>>| -> Vec<usize> {
        (0..n).filter(|&i| !keep.contains(&null_paths[i])).collect()
    };
    let forbidden_indices = |forb: &HashSet<Vec<ConcreteSegment>>| -> Vec<usize> {
        (0..n).filter(|&i| forb.contains(&null_paths[i])).collect()
    };

    let hints_base = collect_null_strip_hints(
        schema,
        value,
        base_doc,
        null_paths,
        converted_leaves,
        synthetic_null_paths,
        validator,
    )?;

    // Try explicitly forbidden synthetic nulls first before stripping unrequired keys.
    let forb_base = forbidden_indices(&hints_base.active_forbidden);
    if !forb_base.is_empty()
        && try_strip_subset(
            schema,
            value,
            base_doc,
            doc,
            null_paths,
            &forb_base,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            need_restore,
            &mut tried,
            validator,
        )?
    {
        return Ok(true);
    }

    let mut all_stripped_doc = base_doc.clone();
    for p in null_paths {
        let _ = remove_object_key(&mut all_stripped_doc, p);
    }
    let hints_stripped = collect_null_strip_hints(
        schema,
        value,
        &all_stripped_doc,
        null_paths,
        converted_leaves,
        synthetic_null_paths,
        validator,
    )?;

    let hints_cur = if *doc != *base_doc {
        Some(collect_null_strip_hints(
            schema,
            value,
            doc,
            null_paths,
            converted_leaves,
            synthetic_null_paths,
            validator,
        )?)
    } else {
        None
    };

    let mut guided_subsets: Vec<Vec<usize>> = Vec::new();
    let mut push_hints = |h: &NullStripHints| {
        let forb = forbidden_indices(&h.active_forbidden);
        if !forb.is_empty() {
            guided_subsets.push(forb.clone());
        }
        for b_forb in &h.branch_forbidden_sets {
            let bf = forbidden_indices(b_forb);
            if !bf.is_empty() {
                guided_subsets.push(bf.clone());
                if !forb.is_empty() {
                    let mut combined_forb = forb.clone();
                    combined_forb.extend(bf);
                    combined_forb.sort_unstable();
                    combined_forb.dedup();
                    guided_subsets.push(combined_forb);
                }
            }
        }
        let non_req = removal_for_keep(&h.active_required);
        if !non_req.is_empty() {
            guided_subsets.push(non_req);
        }
        for b_req in &h.branch_required_sets {
            let mut combined = h.active_required.clone();
            combined.extend(b_req.iter().cloned());
            let rem_combined = removal_for_keep(&combined);
            if !rem_combined.is_empty() {
                guided_subsets.push(rem_combined);
            }
            let rem_branch = removal_for_keep(b_req);
            if !rem_branch.is_empty() {
                guided_subsets.push(rem_branch);
            }
        }
        if h.branch_required_sets.len() >= 2 {
            let mut all_branches = h.active_required.clone();
            for b_req in &h.branch_required_sets {
                all_branches.extend(b_req.iter().cloned());
            }
            let rem_all_branches = removal_for_keep(&all_branches);
            if !rem_all_branches.is_empty() {
                guided_subsets.push(rem_all_branches);
            }
        }
    };
    push_hints(&hints_base);
    push_hints(&hints_stripped);
    if let Some(h) = &hints_cur {
        push_hints(h);
    }

    // If stripping explicitly forbidden keys changes an `if` condition, collect the newly active
    // hints too.
    if !forb_base.is_empty() && forb_base.len() < n {
        let mut forb_stripped_doc = base_doc.clone();
        for &idx in &forb_base {
            let _ = remove_object_key(&mut forb_stripped_doc, &null_paths[idx]);
        }
        let forb_step_hints = collect_null_strip_hints(
            schema,
            value,
            &forb_stripped_doc,
            null_paths,
            converted_leaves,
            synthetic_null_paths,
            validator,
        )?;
        push_hints(&forb_step_hints);
    }

    // Iterative fixpoint: if removing non-required keys flips a conditional `if`, collect the
    // newly active required keys as well.
    let mut prev_req = hints_base.active_required.clone();
    for _ in 0..3 {
        let rem = removal_for_keep(&prev_req);
        if rem.is_empty() || rem.len() == n {
            break;
        }
        let mut step_doc = base_doc.clone();
        for &idx in &rem {
            let _ = remove_object_key(&mut step_doc, &null_paths[idx]);
        }
        let step_hints = collect_null_strip_hints(
            schema,
            value,
            &step_doc,
            null_paths,
            converted_leaves,
            synthetic_null_paths,
            validator,
        )?;
        if step_hints.active_required == prev_req {
            break;
        }
        push_hints(&step_hints);
        prev_req = step_hints.active_required;
    }

    // Sort schema-guided subsets by fewest keys removed first, with canonical path tie-breaking
    // so selection is completely independent of property order.
    guided_subsets.sort_by(|a, b| {
        a.len().cmp(&b.len()).then_with(|| {
            let mut pa: Vec<&[ConcreteSegment]> =
                a.iter().map(|&i| null_paths[i].as_slice()).collect();
            let mut pb: Vec<&[ConcreteSegment]> =
                b.iter().map(|&i| null_paths[i].as_slice()).collect();
            pa.sort_unstable();
            pb.sort_unstable();
            pa.cmp(&pb)
        })
    });
    for subset in &guided_subsets {
        if try_strip_subset(
            schema,
            value,
            base_doc,
            doc,
            null_paths,
            subset,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            need_restore,
            &mut tried,
            validator,
        )? {
            return Ok(true);
        }
    }

    // 3. When active schema requirements pinned a subset of keys, search over the remaining
    // removable keys while preserving all active required keys (and when forbidden keys were
    // identified, also search stripping all forbidden keys plus subsets of the remaining keys).
    if !forb_base.is_empty() && forb_base.len() < n {
        let mut rest: Vec<usize> = (0..n).filter(|i| !forb_base.contains(i)).collect();
        rest.sort_by(|&a, &b| null_paths[a].cmp(&null_paths[b]));
        let m = rest.len();
        let mut sub_chosen = Vec::with_capacity(m);
        let mut mapped = Vec::with_capacity(forb_base.len() + m);
        let mut try_with_forb = |rel: &[usize]| -> Result<bool, String> {
            mapped.clear();
            mapped.extend_from_slice(&forb_base);
            mapped.extend(rel.iter().map(|&r| rest[r]));
            try_strip_subset(
                schema,
                value,
                base_doc,
                doc,
                null_paths,
                &mapped,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                has_container_literals,
                has_any_literals,
                need_restore,
                &mut tried,
                validator,
            )
        };
        if m <= 6 {
            for k in 1..=m {
                if try_combinations(m, k, 0, &mut sub_chosen, &mut try_with_forb)? {
                    return Ok(true);
                }
            }
        } else {
            for len in 1..m {
                let prefix: Vec<usize> = (0..len).collect();
                if try_with_forb(&prefix)? {
                    return Ok(true);
                }
            }
            for start in (1..m).rev() {
                let suffix: Vec<usize> = (start..m).collect();
                if try_with_forb(&suffix)? {
                    return Ok(true);
                }
            }
        }
    }
    for req_set in [&hints_base.active_required, &hints_stripped.active_required] {
        let mut removable = removal_for_keep(req_set);
        if removable.is_empty() || removable.len() == n {
            continue;
        }
        removable.sort_by(|&a, &b| null_paths[a].cmp(&null_paths[b]));
        let m = removable.len();
        let mut sub_chosen = Vec::with_capacity(m);
        let mut mapped = Vec::with_capacity(m);
        let mut try_removable = |rel: &[usize]| -> Result<bool, String> {
            mapped.clear();
            mapped.extend(rel.iter().map(|&r| removable[r]));
            try_strip_subset(
                schema,
                value,
                base_doc,
                doc,
                null_paths,
                &mapped,
                converted_leaves,
                converted_order,
                synthetic_null_paths,
                has_container_literals,
                has_any_literals,
                need_restore,
                &mut tried,
                validator,
            )
        };
        if m <= 6 {
            for k in 1..=m {
                if try_combinations(m, k, 0, &mut sub_chosen, &mut try_removable)? {
                    return Ok(true);
                }
            }
        } else {
            for len in 2..m {
                let prefix: Vec<usize> = (0..len).collect();
                if try_removable(&prefix)? {
                    return Ok(true);
                }
            }
            for start in (1..m).rev() {
                let suffix: Vec<usize> = (start..m).collect();
                if try_removable(&suffix)? {
                    return Ok(true);
                }
            }
        }
    }

    // 4. Bounded fallback over all synthetic null paths.
    let mut try_subset = |indices: &[usize]| -> Result<bool, String> {
        try_strip_subset(
            schema,
            value,
            base_doc,
            doc,
            null_paths,
            indices,
            converted_leaves,
            converted_order,
            synthetic_null_paths,
            has_container_literals,
            has_any_literals,
            need_restore,
            &mut tried,
            validator,
        )
    };
    let all: Vec<usize> = (0..n).collect();
    if try_subset(&all)? {
        return Ok(true);
    }
    if try_combinations(n, n - 1, 0, &mut chosen, &mut try_subset)? {
        return Ok(true);
    }
    for len in 2..(n - 1) {
        let prefix: Vec<usize> = (0..len).collect();
        if try_subset(&prefix)? {
            return Ok(true);
        }
    }
    for start in (2..(n - 1)).rev() {
        let suffix: Vec<usize> = (start..n).collect();
        if try_subset(&suffix)? {
            return Ok(true);
        }
    }
    Ok(false)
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
        Step::Values {
            exclude,
            exclude_patterns,
        } => {
            if let Value::Record { val, .. } = value {
                let mut keys: Vec<String> = Vec::new();
                for k in val.columns() {
                    if exclude.iter().any(|fixed| fixed == k) {
                        continue;
                    }
                    let mut excluded_by_pat = false;
                    for pat in exclude_patterns {
                        if pattern_matches(pat, k)? {
                            excluded_by_pat = true;
                            break;
                        }
                    }
                    if !excluded_by_pat {
                        keys.push(k.clone());
                    }
                }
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

/// Convert a finite integral `f64` strictly inside `(-2^53, 2^53)` into its exact `i64` value so unit scaling multiplies with exact 64-bit integer arithmetic rather than lossy `f64` scaling.
fn exact_f64_as_i64(f: f64) -> Option<i64> {
    const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_992.0;
    if f.is_finite() && f.fract() == 0.0 && f > -MAX_SAFE_INT_F64 && f < MAX_SAFE_INT_F64 {
        Some(f as i64)
    } else {
        None
    }
}

fn convert_leaf(value: &mut Value, ty: &str, unit: Option<&str>) -> Result<(), String> {
    let span = value.span();
    let err = |e: nu_protocol::ShellError| e.to_string();
    *value = match (ty, unit) {
        ("int", None) => match value {
            Value::Int { .. } => value.clone(),
            Value::Float { val, .. } => {
                const MIN_I64_F64: f64 = i64::MIN as f64;
                const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
                let f = *val;
                if !f.is_finite() || f.fract() != 0.0 {
                    return Err(format!("expected integer, got float {f}"));
                }
                if !(MIN_I64_F64..TWO_POW_63).contains(&f) {
                    return Err(format!(
                        "JSON integer `{f}` is outside Nushell's exact 64-bit signed integer range"
                    ));
                }
                Value::int(f as i64, span)
            }
            other => return Err(format!("expected int, got {}", other.get_type())),
        },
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
            let unit_scale: i128 = match ty {
                "datetime" => datetime_unit_nanos(unit.unwrap_or("ns"))?,
                "duration" => duration_unit_nanos(unit.unwrap_or("ns"))?,
                "filesize" => filesize_unit_bytes(unit.unwrap_or("b"))?,
                _ => unreachable!(),
            };
            let count = match value {
                Value::Int { val, .. } => {
                    i64::try_from(i128::from(*val) * unit_scale)
                        .map_err(|_| format!("{ty} count overflows i64: {val}"))?;
                    scaled.build_value(*val, span)
                }
                Value::Float { val, .. } if unit.is_some() => {
                    const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_992.0;
                    const MIN_I64_F64: f64 = i64::MIN as f64;
                    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
                    let f = *val;
                    if !f.is_finite() || f <= -MAX_SAFE_INT_F64 || f >= MAX_SAFE_INT_F64 {
                        return Err(format!(
                            "{ty} count overflows or loses precision as float: {f}"
                        ));
                    }
                    if let Some(int_val) = exact_f64_as_i64(f) {
                        i64::try_from(i128::from(int_val) * unit_scale)
                            .map_err(|_| format!("{ty} count overflows i64: {f}"))?;
                        scaled.build_value(int_val, span)
                    } else {
                        let product = f * (unit_scale as f64);
                        if !product.is_finite() || product <= MIN_I64_F64 || product >= TWO_POW_63 {
                            return Err(format!("{ty} count overflows i64: {f}"));
                        }
                        scaled
                            .build_value(1, span)
                            .map_err(err)?
                            .mul(span, value, span)
                    }
                }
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

        // Fractional kB on an integer-only `x-nu` field is rejected directly instead of falling
        // back to lossy `f64` division (which could round large non-multiples into in-bounds
        // integers), while `type: "number"` fields like `took` still preserve fractional floats.
        let frac = Value::test_record(nu_protocol::record! {
            "size" => Value::test_filesize(1500),
            "took" => Value::test_duration(2_000_000),
            "at" => Value::date("2026-03-22T01:02:03Z".parse().unwrap(), Span::test_data()),
            "epoch" => Value::date("1970-01-01T00:00:05Z".parse().unwrap(), Span::test_data()),
            "blob" => Value::test_binary(vec![1, 2, 3]),
        });
        assert!(encode_document(&frac, &shape, &schema_json).is_err());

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
            (err.starts_with("x:") || err.starts_with("y:")) && !err.contains("x.y"),
            "expected clean top-level path without leaked segment, got: {err}"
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
        // Neither branch authorizes a duration on `x` (`{}` does NOT authorize native Nu leaves),
        // so `{x: 1ms, y: 2}` fails closed rather than silently emitting raw nanoseconds!
        let branch1_forged = Value::test_record(nu_protocol::record! {
            "x" => Value::test_duration(1_000_000),
            "y" => Value::test_int(2),
        });
        let rev_shape = nushell_schema::shape_of(&path_schema_rev).unwrap();
        let err = encode_document(&branch1_forged, &rev_shape, &path_schema_rev).unwrap_err();
        assert!(
            err.starts_with("x:") && err.contains("duration"),
            "expected fail-closed error on `x`, got: {err}"
        );

        // Nested object: branch 0 fails on `a.x` (pushing `a.x`), branch 1 authorizes `a.x` via
        // `x-nu`, and a later sibling `b` outside the `anyOf` must still report `b:`, not `a.x.b:`.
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
                            "properties": {
                                "x": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                            }
                        }
                    ]
                },
                "b": {"type": "integer"}
            }
        });
        let sibling_shape = nusage_model::Shape {
            ty: nusage_model::NuType("any".into()),
            fills: vec![],
            conversions: vec![Conversion {
                path: vec!["a".into(), "x".into()],
                ty: "duration".into(),
                unit: Some("ms".into()),
                nullable: vec![],
                tables: vec![],
                steps: vec![],
            }],
        };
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

    #[test]
    fn repeated_ref_in_all_of_round_trips_both_root_and_nested() {
        // Re-review blocker 1: both root `at` and `nested.at` decode and reverse-encode.
        let schema = json!({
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
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let wire = json!({
            "at": "2026-03-22T01:02:03Z",
            "nested": {"at": "2026-03-23T04:05:06Z"}
        });
        let decoded = decode_document(wire, &shape).unwrap();
        let rec = decoded.as_record().unwrap();
        assert!(rec["at"].as_date().is_ok());
        assert!(rec["nested"].as_record().unwrap()["at"].as_date().is_ok());
        let encoded = encode_document(&decoded, &shape, &schema).unwrap();
        assert!(validator.is_valid(&encoded), "{encoded}");
        assert_eq!(
            encoded,
            json!({
                "at": "2026-03-22T01:02:03+00:00",
                "nested": {"at": "2026-03-23T04:05:06+00:00"}
            })
        );
    }

    #[test]
    fn uri_unsafe_property_names_do_not_bypass_union_validation() {
        // Re-review blocker 2: union under URI-unsafe property names must still reject native leaves.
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
        for key in ["a b", "a#b", "a%b", "a/b~c"] {
            let schema = json!({
                "type": "object",
                "required": [key],
                "properties": {key: union}
            });
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();

            let mut bad_rec = nu_protocol::Record::new();
            bad_rec.push(
                key,
                Value::test_record(nu_protocol::record! {
                    "n" => Value::test_duration(1_000_000),
                }),
            );
            let err = encode_document(&Value::test_record(bad_rec), &shape, &schema).unwrap_err();
            assert!(
                err.contains("duration"),
                "key {key:?} bypassed union validation: {err}"
            );

            let mut ok_rec = nu_protocol::Record::new();
            ok_rec.push(
                key,
                Value::test_record(nu_protocol::record! {
                    "n" => Value::test_int(1),
                }),
            );
            let encoded = encode_document(&Value::test_record(ok_rec), &shape, &schema).unwrap();
            assert!(validator.is_valid(&encoded), "key {key:?}: {encoded}");

            let mut empty_rec = nu_protocol::Record::new();
            empty_rec.push(key, Value::test_record(nu_protocol::record! {}));
            let encoded_empty =
                encode_document(&Value::test_record(empty_rec), &shape, &schema).unwrap();
            assert!(
                validator.is_valid(&encoded_empty),
                "key {key:?}: {encoded_empty}"
            );
        }
    }

    #[test]
    fn conversion_from_invalid_discriminator_branch_does_not_authorize_native_leaf() {
        // Re-review blocker 3 & Re-review #3 blocker 3:
        // 1. Ambiguous open-string discriminator (`kind: {"type": "string"}`) is rejected at shape
        //    derivation (`ConvertedInUnion`) so `{"kind": "a", "n": 1}` cannot be mis-decoded.
        let ambiguous_schema = json!({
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
            "oneOf": [
                {"$ref": "#/$defs/A"},
                {"$ref": "#/$defs/B"}
            ]
        });
        assert!(matches!(
            nushell_schema::shape_of(&ambiguous_schema),
            Err(nushell_schema::Error::ConvertedInUnion { .. })
        ));

        // Defense-in-depth: even with a manually constructed `Step::When` shape against the
        // ambiguous schema, `encode_document` still blocks invalid branch A from authorizing `n`.
        let manual_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record".into()),
            fills: vec![],
            conversions: vec![Conversion {
                path: vec!["n".into()],
                ty: "duration".into(),
                unit: Some("ms".into()),
                nullable: vec![],
                tables: vec![],
                steps: vec![
                    Step::When {
                        field: "kind".into(),
                        values: vec![json!("a")],
                    },
                    Step::Field {
                        name: "n".into(),
                        optional: false,
                    },
                ],
            }],
        };
        let forged_a = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("a"),
            "n" => Value::test_duration(1_000_000),
        });
        assert!(
            encode_document(&forged_a, &manual_shape, &ambiguous_schema).is_err(),
            "invalid branch A conversion must not authorize native leaf under branch B"
        );

        let open_b_schema = json!({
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
                    "required": ["kind"],
                    "properties": {"kind": {"type": "string"}}
                }
            },
            "discriminator": {
                "propertyName": "kind",
                "mapping": {"a": "#/$defs/A", "b": "#/$defs/B"}
            },
            "oneOf": [
                {"$ref": "#/$defs/A"},
                {"$ref": "#/$defs/B"}
            ]
        });
        assert!(matches!(
            nushell_schema::shape_of(&open_b_schema),
            Err(nushell_schema::Error::ConvertedInUnion { .. })
        ));
        assert!(encode_document(&forged_a, &manual_shape, &open_b_schema).is_err());

        // 2. Valid unambiguous discriminated union (disjoint `const` tags) decodes and
        //    reverse-encodes cleanly while rejecting invalid branch combinations.
        let schema = json!({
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
            "oneOf": [
                {"$ref": "#/$defs/A"},
                {"$ref": "#/$defs/B"}
            ]
        });
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();

        assert!(encode_document(&forged_a, &shape, &schema).is_err());

        let forged_b = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("b"),
            "n" => Value::test_duration(1_000_000),
        });
        assert!(encode_document(&forged_b, &shape, &schema).is_err());

        let dec_a = decode_document(json!({"kind": "a", "n": 1, "extra": 1}), &shape).unwrap();
        assert_eq!(
            dec_a.as_record().unwrap()["n"].as_duration().unwrap(),
            1_000_000
        );
        let enc_a = encode_document(&dec_a, &shape, &schema).unwrap();
        assert_eq!(enc_a, json!({"kind": "a", "n": 1, "extra": 1}));
        assert!(validator.is_valid(&enc_a));

        let dec_b = decode_document(json!({"kind": "b", "n": 1}), &shape).unwrap();
        assert_eq!(dec_b.as_record().unwrap()["n"].as_int().unwrap(), 1);
        let enc_b = encode_document(&dec_b, &shape, &schema).unwrap();
        assert_eq!(enc_b, json!({"kind": "b", "n": 1}));
        assert!(validator.is_valid(&enc_b));
    }

    #[test]
    fn literal_restoration_checks_sibling_constraints() {
        // Wire-spelling-constrained many-to-one string leaves (`minLength`, `pattern`, colliding
        // `enum`) decline conversion to plain lossless `string` so exact wire spellings round-trip
        // byte-for-byte in O(1).
        let b64_schema = json!({
            "type": "string",
            "contentEncoding": "base64url",
            "enum": ["AQ", "AQ=="],
            "minLength": 4
        });
        let b64_validator = nushell_schema::validate::Schema::new(&b64_schema).unwrap();
        let b64_shape = nushell_schema::shape_of(&b64_schema).unwrap();
        assert_eq!(b64_shape.ty.0, "string");
        assert!(b64_shape.conversions.is_empty());
        let dec = decode_document(json!("AQ=="), &b64_shape).unwrap();
        assert_eq!(dec.as_str().unwrap(), "AQ==");
        let enc = encode_document(&dec, &b64_shape, &b64_schema).unwrap();
        assert_eq!(enc, json!("AQ=="));
        assert!(b64_validator.is_valid(&enc));

        // Defense-in-depth: even with a manually forced `base64url` conversion shape, `encode_document`
        // validates sibling `minLength: 4` and selects `"AQ=="`.
        let forced_b64_shape = nusage_model::Shape {
            ty: nusage_model::NuType("binary".into()),
            fills: Vec::new(),
            conversions: vec![nusage_model::Conversion {
                path: Vec::new(),
                ty: "base64url".into(),
                unit: None,
                nullable: Vec::new(),
                tables: Vec::new(),
                steps: Vec::new(),
            }],
        };
        let dec_forced = decode_document(json!("AQ=="), &forced_b64_shape).unwrap();
        assert_eq!(dec_forced.as_binary().unwrap(), &[1]);
        let enc_forced = encode_document(&dec_forced, &forced_b64_shape, &b64_schema).unwrap();
        assert_eq!(enc_forced, json!("AQ=="));
        assert!(b64_validator.is_valid(&enc_forced));

        // `pattern: "Z$"` on `date-time` declines conversion and preserves `"2026-01-01T00:00:00Z"`.
        let dt_schema = json!({
            "type": "string",
            "format": "date-time",
            "enum": ["2026-01-01T00:00:00+00:00", "2026-01-01T00:00:00Z"],
            "pattern": "Z$"
        });
        let dt_validator = nushell_schema::validate::Schema::new(&dt_schema).unwrap();
        let dt_shape = nushell_schema::shape_of(&dt_schema).unwrap();
        assert_eq!(dt_shape.ty.0, "string");
        assert!(dt_shape.conversions.is_empty());
        let dec_dt = decode_document(json!("2026-01-01T00:00:00Z"), &dt_shape).unwrap();
        assert_eq!(dec_dt.as_str().unwrap(), "2026-01-01T00:00:00Z");
        let enc_dt = encode_document(&dec_dt, &dt_shape, &dt_schema).unwrap();
        assert_eq!(enc_dt, json!("2026-01-01T00:00:00Z"));
        assert!(dt_validator.is_valid(&enc_dt));

        // Sibling constraint placed in a separate `allOf` branch is checked too.
        let allof_schema = json!({
            "type": "object",
            "required": ["tok"],
            "properties": {
                "tok": {
                    "type": "string",
                    "contentEncoding": "base64url",
                    "enum": ["AQ", "AQ=="]
                }
            },
            "allOf": [
                {"properties": {"tok": {"minLength": 4}}}
            ]
        });
        let allof_validator = nushell_schema::validate::Schema::new(&allof_schema).unwrap();
        let allof_shape = nushell_schema::shape_of(&allof_schema).unwrap();
        assert!(allof_shape.conversions.is_empty());
        let dec_allof = decode_document(json!({"tok": "AQ=="}), &allof_shape).unwrap();
        let enc_allof = encode_document(&dec_allof, &allof_shape, &allof_schema).unwrap();
        assert_eq!(enc_allof, json!({"tok": "AQ=="}));
        assert!(allof_validator.is_valid(&enc_allof));
    }

    #[test]
    fn iso_duration_encoding_emits_rfc3339_valid_durations() {
        // Re-review blocker 7: RFC 3339 `dur-hour` requires `M` between `H` and `S`.
        let schema = json!({"type": "string", "format": "duration"});
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();
        const SEC: i64 = 1_000_000_000;

        for (nanos, expected) in [
            (0, "PT0S"),
            (SEC, "PT1S"),
            (60 * SEC, "PT1M"),
            (3_600 * SEC, "PT1H"),
            (3_601 * SEC, "PT1H0M1S"),
            (3_661 * SEC, "PT1H1M1S"),
            (86_400 * SEC, "P1D"),
            (86_401 * SEC, "P1DT1S"),
            (86_461 * SEC, "P1DT1M1S"),
            (90_000 * SEC, "P1DT1H"),
            (90_001 * SEC, "P1DT1H0M1S"),
            (90_061 * SEC, "P1DT1H1M1S"),
            (7 * 86_400 * SEC, "P1W"),
            ((7 * 86_400 + 3_601) * SEC, "P7DT1H0M1S"),
        ] {
            let val = Value::test_duration(nanos);
            let encoded = encode_document(&val, &shape, &schema).unwrap();
            assert_eq!(encoded, json!(expected), "nanos={nanos}");
            assert!(
                validator.is_valid(&encoded),
                "encoded duration {encoded} failed Schema::is_valid"
            );
            let decoded = decode_document(encoded, &shape).unwrap();
            assert_eq!(decoded.as_duration().unwrap(), nanos);
        }

        // RFC 3339 Appendix A (`format: "duration"`) forbids fractional seconds
        // and leading signs. `format_iso_duration` / `parse_iso_duration` still
        // preserve ISO 8601 fractional seconds and negative signs for lossless
        // round-tripping, while `Schema::is_valid` explicitly rejects them.
        for (nanos, expected) in [
            (500_000_000, "PT0.5S"),
            (3_600 * SEC + 500_000_000, "PT1H0M0.5S"),
            (90_000 * SEC + 250_000_000, "P1DT1H0M0.25S"),
            (-SEC, "-PT1S"),
            (-500_000_000, "-PT0.5S"),
        ] {
            let val = Value::test_duration(nanos);
            let encoded = encode_document(&val, &shape, &schema).unwrap();
            assert_eq!(encoded, json!(expected), "nanos={nanos}");
            assert!(
                !validator.is_valid(&encoded),
                "RFC 3339 duration validator should reject non-RFC-3339 duration {encoded}"
            );
            let decoded = decode_document(encoded, &shape).unwrap();
            assert_eq!(decoded.as_duration().unwrap(), nanos);
        }
    }

    #[test]
    fn pattern_properties_are_excluded_from_additional_properties_encode_and_decode() {
        // Re-review blocker 8: `patternProperties` keys stay plain integers while other keys
        // convert via `additionalProperties`.
        let schema = json!({
            "type": "object",
            "patternProperties": {"^x": {"type": "integer"}},
            "additionalProperties": {"type": "string", "format": "date-time"}
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();

        let dec_only_x = decode_document(json!({"x": 42}), &shape).unwrap();
        assert_eq!(dec_only_x.as_record().unwrap()["x"].as_int().unwrap(), 42);
        let enc_only_x = encode_document(&dec_only_x, &shape, &schema).unwrap();
        assert_eq!(enc_only_x, json!({"x": 42}));
        assert!(validator.is_valid(&enc_only_x));

        let dec_both =
            decode_document(json!({"x": 42, "at": "2026-03-22T01:02:03Z"}), &shape).unwrap();
        let rec = dec_both.as_record().unwrap();
        assert_eq!(rec["x"].as_int().unwrap(), 42);
        assert!(rec["at"].as_date().is_ok());
        let enc_both = encode_document(&dec_both, &shape, &schema).unwrap();
        assert_eq!(
            enc_both,
            json!({"x": 42, "at": "2026-03-22T01:02:03+00:00"})
        );
        assert!(validator.is_valid(&enc_both));

        // Passing a native duration to pattern-matched plain integer `x` is rejected.
        let bad_x = Value::test_record(nu_protocol::record! {
            "x" => Value::test_duration(1_000_000),
        });
        assert!(encode_document(&bad_x, &shape, &schema).is_err());

        // Passing a plain string to dynamic `additionalProperties` date-time key is rejected.
        let bad_at = Value::test_record(nu_protocol::record! {
            "at" => Value::test_string("2026-03-22T01:02:03Z"),
        });
        assert!(encode_document(&bad_at, &shape, &schema).is_err());
    }

    #[test]
    fn recursive_unions_and_conditionals_terminate_without_stack_overflow() {
        // Re-review #2 blocker 1a: recursive `anyOf` accepts `1` and rejects `1ms`.
        let rec_union = json!({"anyOf": [{"$ref": "#"}, {"type": "integer"}]});
        let shape = nushell_schema::shape_of(&rec_union).unwrap();
        let ok = encode_document(&Value::test_int(1), &shape, &rec_union).unwrap();
        assert_eq!(ok, json!(1));
        assert!(encode_document(&Value::test_duration(1_000_000), &shape, &rec_union).is_err());

        // Re-review #2 blocker 1b: recursive `if`/`then` terminates cleanly on `{}`.
        let rec_cond = json!({"type": "object", "if": true, "then": {"$ref": "#"}});
        let cond_shape = nushell_schema::shape_of(&rec_cond).unwrap();
        let empty = Value::test_record(nu_protocol::record! {});
        assert_eq!(
            encode_document(&empty, &cond_shape, &rec_cond).unwrap(),
            json!({})
        );

        // Recursive object schema still rejects native leaves at nested instance paths.
        let rec_node = json!({
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "n": {"type": "integer"},
                        "next": {"$ref": "#/$defs/Node"}
                    }
                }
            },
            "$ref": "#/$defs/Node"
        });
        let node_shape = nushell_schema::shape_of(&rec_node).unwrap();
        let bad_nested = Value::test_record(nu_protocol::record! {
            "n" => Value::test_int(1),
            "next" => Value::test_record(nu_protocol::record! {
                "n" => Value::test_duration(1_000_000),
            }),
        });
        assert!(encode_document(&bad_nested, &node_shape, &rec_node).is_err());
    }

    #[test]
    fn deep_all_of_still_rejects_unconverted_native_leaves() {
        // Re-review #2 blocker 2: 40 nested `allOf` wrappers around `{"type": "integer"}`
        // must still reject `1ms` instead of silently hitting a depth=32 cutoff.
        let mut schema = json!({"type": "integer"});
        for _ in 0..40 {
            schema = json!({"allOf": [schema]});
        }
        let shape = nushell_schema::shape_of(&schema).unwrap();
        assert_eq!(
            encode_document(&Value::test_int(7), &shape, &schema).unwrap(),
            json!(7)
        );
        assert!(encode_document(&Value::test_duration(1_000_000), &shape, &schema).is_err());
    }

    #[test]
    fn pattern_properties_use_ecma262_ascii_digit_semantics() {
        // Re-review #2 blocker 3: `\d` in ECMA-262 matches `[0-9]` only, so `"٢"` (U+0662)
        // falls through to `additionalProperties`.
        let int_schema = json!({
            "type": "object",
            "patternProperties": {"^\\d+$": true},
            "additionalProperties": {"type": "integer"}
        });
        let int_shape = nushell_schema::shape_of(&int_schema).unwrap();
        let bad_arabic = Value::test_record(nu_protocol::record! {
            "٢" => Value::test_duration(1_000_000),
        });
        assert!(encode_document(&bad_arabic, &int_shape, &int_schema).is_err());
        let ok_arabic = Value::test_record(nu_protocol::record! {
            "٢" => Value::test_int(42),
        });
        assert_eq!(
            encode_document(&ok_arabic, &int_shape, &int_schema).unwrap(),
            json!({"٢": 42})
        );

        let dt_schema = json!({
            "type": "object",
            "patternProperties": {"^\\d+$": true},
            "additionalProperties": {"type": "string", "format": "date-time"}
        });
        let dt_validator = nushell_schema::validate::Schema::new(&dt_schema).unwrap();
        let dt_shape = nushell_schema::shape_of(&dt_schema).unwrap();
        let dec = decode_document(json!({"٢": "2026-03-22T01:02:03Z", "7": 9}), &dt_shape).unwrap();
        let rec = dec.as_record().unwrap();
        assert!(rec["٢"].as_date().is_ok());
        assert_eq!(rec["7"].as_int().unwrap(), 9);
        let enc = encode_document(&dec, &dt_shape, &dt_schema).unwrap();
        assert_eq!(enc, json!({"٢": "2026-03-22T01:02:03+00:00", "7": 9}));
        assert!(dt_validator.is_valid(&enc));
    }

    #[test]
    fn nested_id_resource_enforces_local_ref_constraints() {
        // Re-review #2 blocker 4: `#/$defs/N` resolves against inner `$id`, rejecting `{sub: 1ms}`.
        let schema = json!({
            "$id": "https://example.test/outer",
            "$defs": {"N": true},
            "type": "object",
            "properties": {
                "sub": {
                    "$id": "https://example.test/inner",
                    "$defs": {"N": {"type": "integer"}},
                    "$ref": "#/$defs/N"
                }
            }
        });
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let bad = Value::test_record(nu_protocol::record! {
            "sub" => Value::test_duration(1_000_000),
        });
        assert!(encode_document(&bad, &shape, &schema).is_err());
        let ok = Value::test_record(nu_protocol::record! {
            "sub" => Value::test_int(42),
        });
        assert_eq!(
            encode_document(&ok, &shape, &schema).unwrap(),
            json!({"sub": 42})
        );
    }

    #[test]
    fn nested_union_literal_restoration_preserves_padded_base64url() {
        // Re-review #2 blocker 6: double-nested `oneOf` preserves padded base64url `const: "AQ=="`.
        let schema = json!({
            "oneOf": [{
                "oneOf": [{
                    "type": "object",
                    "required": ["data"],
                    "properties": {
                        "data": {
                            "type": "string",
                            "contentEncoding": "base64url",
                            "const": "AQ=="
                        }
                    }
                }]
            }]
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let dec = decode_document(json!({"data": "AQ=="}), &shape).unwrap();
        assert_eq!(dec.as_record().unwrap()["data"].as_binary().unwrap(), &[1]);
        let enc = encode_document(&dec, &shape, &schema).unwrap();
        assert_eq!(enc, json!({"data": "AQ=="}));
        assert!(validator.is_valid(&enc));
    }

    #[test]
    fn leaf_authorization_waits_for_enclosing_branches() {
        // Re-review #2 blocker 7: child `anyOf` must not reject `n: 1ms` before the
        // enclosing `oneOf` contributes its valid `x-nu` conversion.
        let schema = json!({
            "type": "object",
            "properties": {
                "n": {"anyOf": [{"type": "integer"}, {"type": "null"}]}
            },
            "oneOf": [{
                "properties": {
                    "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                }
            }]
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let dec = decode_document(json!({"n": 1}), &shape).unwrap();
        assert_eq!(
            dec.as_record().unwrap()["n"].as_duration().unwrap(),
            1_000_000
        );
        let enc = encode_document(&dec, &shape, &schema).unwrap();
        assert_eq!(enc, json!({"n": 1}));
        assert!(validator.is_valid(&enc));

        // Nullable `x-nu` narrowed by `oneOf` also round-trips both `1ms` and `null`.
        let nullable_oneof = json!({
            "type": ["integer", "null"],
            "x-nu": {"type": "duration", "unit": "ms"},
            "oneOf": [{"type": "integer"}, {"type": "null"}]
        });
        let nullable_shape = nushell_schema::shape_of(&nullable_oneof).unwrap();
        let dec_dur = decode_document(json!(5), &nullable_shape).unwrap();
        assert_eq!(dec_dur.as_duration().unwrap(), 5_000_000);
        assert_eq!(
            encode_document(&dec_dur, &nullable_shape, &nullable_oneof).unwrap(),
            json!(5)
        );
        let dec_null = decode_document(json!(null), &nullable_shape).unwrap();
        assert!(dec_null.is_nothing());
        assert_eq!(
            encode_document(&dec_null, &nullable_shape, &nullable_oneof).unwrap(),
            json!(null)
        );
    }

    #[test]
    fn identical_unions_in_different_id_resources_round_trip_both_orders() {
        // Re-review #3 blocker 1: identical raw `oneOf` in two `$id` resources preserves `x-nu`
        // conversion in both `[a, b]` and `[b, a]` branch orders on decode and reverse encode.
        let ab = json!({
            "allOf": [
                {"$id": "https://test.example/a", "$defs": {"N": {"type": "integer"}}, "oneOf": [{"$ref": "#/$defs/N"}]},
                {"$id": "https://test.example/b", "$defs": {"N": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}, "oneOf": [{"$ref": "#/$defs/N"}]}
            ]
        });
        let ba = json!({
            "allOf": [
                {"$id": "https://test.example/b", "$defs": {"N": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}, "oneOf": [{"$ref": "#/$defs/N"}]},
                {"$id": "https://test.example/a", "$defs": {"N": {"type": "integer"}}, "oneOf": [{"$ref": "#/$defs/N"}]}
            ]
        });
        for schema in [ab, ba] {
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let dec = decode_document(json!(1), &shape).unwrap();
            assert_eq!(dec.as_duration().unwrap(), 1_000_000, "{schema}");
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(enc, json!(1), "{schema}");
            assert!(validator.is_valid(&enc), "{schema}");
            assert!(encode_document(&Value::test_int(1), &shape, &schema).is_err());
        }
    }

    #[test]
    fn conditional_literal_restoration_evaluates_provisional_wire_json() {
        // Conditional `if`/`then: {"const": "AQ=="}` on many-to-one `base64url` declines
        // conversion to plain lossless `string`, while an injective sibling `x-nu` integer still
        // converts to `duration`.
        let b64_if = json!({
            "type": "string",
            "contentEncoding": "base64url",
            "if": {"type": "string"},
            "then": {"const": "AQ=="}
        });
        let b64_validator = nushell_schema::validate::Schema::new(&b64_if).unwrap();
        let b64_shape = nushell_schema::shape_of(&b64_if).unwrap();
        assert_eq!(b64_shape.ty.0, "string");
        assert!(b64_shape.conversions.is_empty());
        let dec = decode_document(json!("AQ=="), &b64_shape).unwrap();
        assert_eq!(dec.as_str().unwrap(), "AQ==");
        let enc = encode_document(&dec, &b64_shape, &b64_if).unwrap();
        assert_eq!(enc, json!("AQ=="));
        assert!(b64_validator.is_valid(&enc));

        let sibling_dur_if = json!({
            "type": "object",
            "required": ["ms", "tok"],
            "properties": {
                "ms": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "tok": {"type": "string", "contentEncoding": "base64url"}
            },
            "if": {"properties": {"ms": {"const": 5}}},
            "then": {"properties": {"tok": {"const": "AQ=="}}}
        });
        let sib_validator = nushell_schema::validate::Schema::new(&sibling_dur_if).unwrap();
        let sib_shape = nushell_schema::shape_of(&sibling_dur_if).unwrap();
        assert_eq!(sib_shape.ty.0, "record<ms: duration, tok: string>");
        let dec_sib = decode_document(json!({"ms": 5, "tok": "AQ=="}), &sib_shape).unwrap();
        let rec = dec_sib.as_record().unwrap();
        assert_eq!(rec["ms"].as_duration().unwrap(), 5_000_000);
        assert_eq!(rec["tok"].as_str().unwrap(), "AQ==");
        let enc_sib = encode_document(&dec_sib, &sib_shape, &sibling_dur_if).unwrap();
        assert_eq!(enc_sib, json!({"ms": 5, "tok": "AQ=="}));
        assert!(sib_validator.is_valid(&enc_sib));

        // Defense-in-depth: even with a manually forced `base64url` conversion on `tok`,
        // conditional literal restoration evaluates `if` against provisional wire integer `5`.
        let forced_sib_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<ms: duration, tok: binary>".into()),
            fills: Vec::new(),
            conversions: vec![
                nusage_model::Conversion {
                    path: vec!["ms".into()],
                    ty: "duration".into(),
                    unit: Some("ms".into()),
                    nullable: Vec::new(),
                    tables: Vec::new(),
                    steps: Vec::new(),
                },
                nusage_model::Conversion {
                    path: vec!["tok".into()],
                    ty: "base64url".into(),
                    unit: None,
                    nullable: Vec::new(),
                    tables: Vec::new(),
                    steps: Vec::new(),
                },
            ],
        };
        let dec_forced =
            decode_document(json!({"ms": 5, "tok": "AQ=="}), &forced_sib_shape).unwrap();
        assert_eq!(
            dec_forced.as_record().unwrap()["tok"].as_binary().unwrap(),
            &[1]
        );
        let enc_forced = encode_document(&dec_forced, &forced_sib_shape, &sibling_dur_if).unwrap();
        assert_eq!(enc_forced, json!({"ms": 5, "tok": "AQ=="}));
        assert!(sib_validator.is_valid(&enc_forced));

        // When `ms` is 6ms, `if` is false and `tok` stays exact `"AQ"`.
        let other_sib = decode_document(json!({"ms": 6, "tok": "AQ"}), &sib_shape).unwrap();
        let enc_other = encode_document(&other_sib, &sib_shape, &sibling_dur_if).unwrap();
        assert_eq!(enc_other, json!({"ms": 6, "tok": "AQ"}));
        assert!(sib_validator.is_valid(&enc_other));
    }

    #[test]
    fn container_level_const_and_enum_round_trip_nested_conversions() {
        // Re-review #3 blocker 4: object `const`, object `enum`, and array `const` decode and
        // reverse-encode nested `x-nu` conversions cleanly.
        let obj_const = json!({
            "type": "object",
            "properties": {"n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
            "const": {"n": 1}
        });
        let obj_enum = json!({
            "type": "object",
            "properties": {"n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
            "enum": [{"n": 1}]
        });
        for schema in [obj_const, obj_enum] {
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let dec = decode_document(json!({"n": 1}), &shape).unwrap();
            assert_eq!(
                dec.as_record().unwrap()["n"].as_duration().unwrap(),
                1_000_000
            );
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(enc, json!({"n": 1}));
            assert!(validator.is_valid(&enc));
            let wrong = Value::test_record(nu_protocol::record! { "n" => Value::test_int(1) });
            assert!(encode_document(&wrong, &shape, &schema).is_err());
        }

        let arr_const = json!({
            "type": "array",
            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
            "const": [1]
        });
        let arr_validator = nushell_schema::validate::Schema::new(&arr_const).unwrap();
        let arr_shape = nushell_schema::shape_of(&arr_const).unwrap();
        let dec_arr = decode_document(json!([1]), &arr_shape).unwrap();
        assert_eq!(
            dec_arr.as_list().unwrap()[0].as_duration().unwrap(),
            1_000_000
        );
        let enc_arr = encode_document(&dec_arr, &arr_shape, &arr_const).unwrap();
        assert_eq!(enc_arr, json!([1]));
        assert!(arr_validator.is_valid(&enc_arr));
        assert!(
            encode_document(
                &Value::test_list(vec![Value::test_int(1)]),
                &arr_shape,
                &arr_const
            )
            .is_err()
        );

        // Container `const` with nested padded `base64url` also restores the exact literal.
        let obj_b64 = json!({
            "type": "object",
            "properties": {"sig": {"type": "string", "contentEncoding": "base64url"}},
            "const": {"sig": "AQ=="}
        });
        let b64_validator = nushell_schema::validate::Schema::new(&obj_b64).unwrap();
        let b64_shape = nushell_schema::shape_of(&obj_b64).unwrap();
        let dec_b64 = decode_document(json!({"sig": "AQ=="}), &b64_shape).unwrap();
        assert_eq!(
            dec_b64.as_record().unwrap()["sig"].as_binary().unwrap(),
            &[1]
        );
        let enc_b64 = encode_document(&dec_b64, &b64_shape, &obj_b64).unwrap();
        assert_eq!(enc_b64, json!({"sig": "AQ=="}));
        assert!(b64_validator.is_valid(&enc_b64));
    }

    #[test]
    fn optional_field_with_overlapping_oneof_arms_round_trips_cleanly() {
        // Re-review #3 blocker 5: `null` matches BOTH `oneOf` arms (invalid under `oneOf`), so
        // synthetic filled `x: null` must be stripped on reverse encode.
        let schema = json!({
            "type": "object",
            "properties": {
                "x": {"oneOf": [{"type": ["string", "null"]}, {"type": "null"}]}
            }
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();
        assert!(validator.is_valid(&json!({})));
        assert!(!validator.is_valid(&json!({"x": null})));

        let dec_empty = decode_document(json!({}), &shape).unwrap();
        assert!(dec_empty.as_record().unwrap()["x"].is_nothing());
        let enc_empty = encode_document(&dec_empty, &shape, &schema).unwrap();
        assert_eq!(enc_empty, json!({}));
        assert!(validator.is_valid(&enc_empty));

        let dec_str = decode_document(json!({"x": "hello"}), &shape).unwrap();
        let enc_str = encode_document(&dec_str, &shape, &schema).unwrap();
        assert_eq!(enc_str, json!({"x": "hello"}));
        assert!(validator.is_valid(&enc_str));

        // `not: {"type": "null"}` also strips synthetic null.
        let not_null = json!({
            "type": "object",
            "properties": {
                "x": {"type": ["string", "null"], "not": {"type": "null"}}
            }
        });
        let nn_validator = nushell_schema::validate::Schema::new(&not_null).unwrap();
        let nn_shape = nushell_schema::shape_of(&not_null).unwrap();
        let dec_nn = decode_document(json!({}), &nn_shape).unwrap();
        let enc_nn = encode_document(&dec_nn, &nn_shape, &not_null).unwrap();
        assert_eq!(enc_nn, json!({}));
        assert!(nn_validator.is_valid(&enc_nn));
    }

    #[test]
    fn array_rows_with_anyof_audit_in_linear_time_without_exponential_blowup() {
        // Re-review #3 blocker 6: 100 rows of `{x: 1ms, y: 1ms}` against `items.anyOf` must
        // complete in milliseconds (linear in row count, never 2^N).
        let schema = json!({
            "type": "array",
            "items": {
                "anyOf": [
                    {"properties": {"x": {"type": "integer"}}},
                    {"properties": {"y": {"type": "integer"}}}
                ]
            }
        });
        let shape = nushell_schema::shape_of(&schema).unwrap();
        let bad_row = Value::test_record(nu_protocol::record! {
            "x" => Value::test_duration(1_000_000),
            "y" => Value::test_duration(1_000_000),
        });
        let ok_row = Value::test_record(nu_protocol::record! {
            "x" => Value::test_int(1),
            "y" => Value::test_int(1),
        });

        let start = std::time::Instant::now();
        let all_bad = Value::test_list(vec![bad_row.clone(); 100]);
        let err = encode_document(&all_bad, &shape, &schema).unwrap_err();
        assert!(err.starts_with("[0]."), "{err}");

        // Worst-case traversal: 99 passing rows followed by 1 failing row at index 99.
        let mut mixed = vec![ok_row.clone(); 99];
        mixed.push(bad_row);
        let err_last = encode_document(&Value::test_list(mixed), &shape, &schema).unwrap_err();
        assert!(err_last.starts_with("[99]."), "{err_last}");

        // 100 passing rows all succeed cleanly.
        let all_ok = Value::test_list(vec![ok_row; 100]);
        let encoded = encode_document(&all_ok, &shape, &schema).unwrap();
        assert_eq!(encoded.as_array().unwrap().len(), 100);

        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "100-row array audit took {elapsed:?}, expected well under 100ms"
        );
    }

    #[test]
    fn literal_restoration_iterates_to_fixed_point_independently_of_property_order() {
        // Re-review #4 blocker 3: 3-field chain (`c` -> `b` -> `a`) and 4-field chain
        // (`d` -> `c` -> `b` -> `a`) must restore every padded `base64url` literal in BOTH
        // forward and reverse property orders.
        let chain3_fwd = json!({
            "type": "object",
            "required": ["a", "b", "c"],
            "properties": {
                "a": {"type": "string", "contentEncoding": "base64url"},
                "b": {"type": "string", "contentEncoding": "base64url"},
                "c": {"type": "string", "contentEncoding": "base64url", "const": "AQ=="}
            },
            "allOf": [
                {
                    "if": {"properties": {"c": {"const": "AQ=="}}},
                    "then": {"properties": {"b": {"const": "AQ=="}}}
                },
                {
                    "if": {"properties": {"b": {"const": "AQ=="}}},
                    "then": {"properties": {"a": {"const": "AQ=="}}}
                }
            ]
        });
        let chain3_rev = json!({
            "type": "object",
            "required": ["c", "b", "a"],
            "properties": {
                "c": {"type": "string", "contentEncoding": "base64url", "const": "AQ=="},
                "b": {"type": "string", "contentEncoding": "base64url"},
                "a": {"type": "string", "contentEncoding": "base64url"}
            },
            "allOf": [
                {
                    "if": {"properties": {"c": {"const": "AQ=="}}},
                    "then": {"properties": {"b": {"const": "AQ=="}}}
                },
                {
                    "if": {"properties": {"b": {"const": "AQ=="}}},
                    "then": {"properties": {"a": {"const": "AQ=="}}}
                }
            ]
        });
        for schema in [chain3_fwd, chain3_rev] {
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let dec =
                decode_document(json!({"a": "AQ==", "b": "AQ==", "c": "AQ=="}), &shape).unwrap();
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(enc, json!({"a": "AQ==", "b": "AQ==", "c": "AQ=="}));
            assert!(validator.is_valid(&enc));
        }

        // 4-field chain (`d` -> `c` -> `b` -> `a`) in both forward and reverse orders.
        let make_chain4 = |keys: [&str; 4]| {
            let mut props = serde_json::Map::new();
            for k in keys {
                if k == "d" {
                    props.insert(
                        k.into(),
                        json!({"type": "string", "contentEncoding": "base64url", "const": "AQ=="}),
                    );
                } else {
                    props.insert(
                        k.into(),
                        json!({"type": "string", "contentEncoding": "base64url"}),
                    );
                }
            }
            json!({
                "type": "object",
                "required": keys,
                "properties": props,
                "allOf": [
                    {"if": {"properties": {"d": {"const": "AQ=="}}}, "then": {"properties": {"c": {"const": "AQ=="}}}},
                    {"if": {"properties": {"c": {"const": "AQ=="}}}, "then": {"properties": {"b": {"const": "AQ=="}}}},
                    {"if": {"properties": {"b": {"const": "AQ=="}}}, "then": {"properties": {"a": {"const": "AQ=="}}}}
                ]
            })
        };
        for keys in [["a", "b", "c", "d"], ["d", "c", "b", "a"]] {
            let schema = make_chain4(keys);
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let dec = decode_document(
                json!({"a": "AQ==", "b": "AQ==", "c": "AQ==", "d": "AQ=="}),
                &shape,
            )
            .unwrap();
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(
                enc,
                json!({"a": "AQ==", "b": "AQ==", "c": "AQ==", "d": "AQ=="})
            );
            assert!(validator.is_valid(&enc));
        }

        // Oscillating conditional constraints terminate cleanly via cycle detection.
        let oscillating = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": {"type": "string", "contentEncoding": "base64url"},
                "b": {"type": "string", "contentEncoding": "base64url"}
            },
            "allOf": [
                {
                    "if": {"properties": {"b": {"const": "AQ"}}},
                    "then": {"properties": {"a": {"const": "AQ=="}}},
                    "else": {"properties": {"a": {"const": "AQ"}}}
                },
                {
                    "if": {"properties": {"a": {"const": "AQ=="}}},
                    "then": {"properties": {"b": {"const": "AQ=="}}},
                    "else": {"properties": {"b": {"const": "AQ"}}}
                }
            ]
        });
        // Oscillating conditional constraints: `shape_of` declines the wire-constrained
        // `base64url` conversions to plain `string`, AND defense-in-depth cycle detection
        // terminates cleanly even when given a forced converted shape.
        let osc_shape = nushell_schema::shape_of(&oscillating).unwrap();
        assert!(osc_shape.conversions.is_empty());
        let forced_osc_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<a: binary, b: binary>".into()),
            fills: Vec::new(),
            conversions: vec![
                nusage_model::Conversion {
                    path: vec!["a".into()],
                    ty: "base64url".into(),
                    unit: None,
                    nullable: Vec::new(),
                    tables: Vec::new(),
                    steps: Vec::new(),
                },
                nusage_model::Conversion {
                    path: vec!["b".into()],
                    ty: "base64url".into(),
                    unit: None,
                    nullable: Vec::new(),
                    tables: Vec::new(),
                    steps: Vec::new(),
                },
            ],
        };
        let osc_val = Value::test_record(nu_protocol::record! {
            "a" => Value::test_binary(vec![1]),
            "b" => Value::test_binary(vec![1]),
        });
        let osc_enc = encode_document(&osc_val, &forced_osc_shape, &oscillating).unwrap();
        assert!(
            !nushell_schema::validate::Schema::new(&oscillating)
                .unwrap()
                .is_valid(&osc_enc)
        );
    }

    #[test]
    fn container_literals_strip_forbidden_optional_nulls_and_preserve_required_nulls() {
        // Re-review #4 blocker 4a: `const: {}` + optional nullable `x` round-trips `{}`.
        let const_empty = json!({
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "const": {}
        });
        let empty_validator = nushell_schema::validate::Schema::new(&const_empty).unwrap();
        let empty_shape = nushell_schema::shape_of(&const_empty).unwrap();
        let dec = decode_document(json!({}), &empty_shape).unwrap();
        assert!(dec.as_record().unwrap().is_empty());
        let enc = encode_document(&dec, &empty_shape, &const_empty).unwrap();
        assert_eq!(enc, json!({}));
        assert!(empty_validator.is_valid(&enc));

        // Defense-in-depth: even if a shape carries a fill for `x`, `encode_document` strips
        // forbidden synthetic `x: null` under `const: {}`.
        let filled_shape = nusage_model::Shape {
            ty: nusage_model::NuType("record<x: oneof<string, nothing>>".into()),
            fills: vec![nusage_model::Fill {
                path: vec!["x".into()],
                nullable: Vec::new(),
                tables: Vec::new(),
            }],
            conversions: Vec::new(),
        };
        let dec_filled = decode_document(json!({}), &filled_shape).unwrap();
        let enc_filled = encode_document(&dec_filled, &filled_shape, &const_empty).unwrap();
        assert_eq!(enc_filled, json!({}));
        assert!(empty_validator.is_valid(&enc_filled));

        // Re-review #4 blocker 4b: `enum: [{"n": 1}]` + `n: duration(ms)` + optional nullable `x`.
        let enum_n = json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]}
            },
            "enum": [{"n": 1}]
        });
        let enum_validator = nushell_schema::validate::Schema::new(&enum_n).unwrap();
        let enum_shape = nushell_schema::shape_of(&enum_n).unwrap();
        let dec_n = decode_document(json!({"n": 1}), &enum_shape).unwrap();
        assert_eq!(
            dec_n.as_record().unwrap()["n"].as_duration().unwrap(),
            1_000_000
        );
        assert!(dec_n.as_record().unwrap().get("x").is_none());
        let enc_n = encode_document(&dec_n, &enum_shape, &enum_n).unwrap();
        assert_eq!(enc_n, json!({"n": 1}));
        assert!(enum_validator.is_valid(&enc_n));

        // When `x` appears in another enum member (`enum: [{"n": 1}, {"n": 2, "x": "hi"}]`),
        // `decode_document({"n": 1})` fills `x: null` and `encode_document` strips `x: null` back
        // to `{"n": 1}`.
        let enum_mixed = json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]}
            },
            "enum": [{"n": 1}, {"n": 2, "x": "hi"}]
        });
        let mixed_validator = nushell_schema::validate::Schema::new(&enum_mixed).unwrap();
        let mixed_shape = nushell_schema::shape_of(&enum_mixed).unwrap();
        let dec_1 = decode_document(json!({"n": 1}), &mixed_shape).unwrap();
        assert!(dec_1.as_record().unwrap()["x"].is_nothing());
        let enc_1 = encode_document(&dec_1, &mixed_shape, &enum_mixed).unwrap();
        assert_eq!(enc_1, json!({"n": 1}));
        assert!(mixed_validator.is_valid(&enc_1));
        let dec_2 = decode_document(json!({"n": 2, "x": "hi"}), &mixed_shape).unwrap();
        let enc_2 = encode_document(&dec_2, &mixed_shape, &enum_mixed).unwrap();
        assert_eq!(enc_2, json!({"n": 2, "x": "hi"}));
        assert!(mixed_validator.is_valid(&enc_2));

        // Re-review #4 blocker 4c: `const: {"x": null}` preserves explicit required `null`.
        let const_null_x = json!({
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "const": {"x": null}
        });
        let null_validator = nushell_schema::validate::Schema::new(&const_null_x).unwrap();
        let null_shape = nushell_schema::shape_of(&const_null_x).unwrap();
        let dec_null = decode_document(json!({"x": null}), &null_shape).unwrap();
        assert!(dec_null.as_record().unwrap()["x"].is_nothing());
        let enc_null = encode_document(&dec_null, &null_shape, &const_null_x).unwrap();
        assert_eq!(enc_null, json!({"x": null}));
        assert!(null_validator.is_valid(&enc_null));

        // Enclosing non-literal constraint (`maxProperties: 0`) also strips forbidden optional nulls.
        let max_props = json!({
            "type": "object",
            "properties": {
                "x": {"type": ["string", "null"]},
                "y": {"type": ["string", "null"]}
            },
            "maxProperties": 0
        });
        let mp_validator = nushell_schema::validate::Schema::new(&max_props).unwrap();
        let mp_shape = nushell_schema::shape_of(&max_props).unwrap();
        let dec_mp = decode_document(json!({}), &mp_shape).unwrap();
        let enc_mp = encode_document(&dec_mp, &mp_shape, &max_props).unwrap();
        assert_eq!(enc_mp, json!({}));
        assert!(mp_validator.is_valid(&enc_mp));
    }

    #[test]
    fn fifty_allof_conditionals_encode_in_linear_time_without_exponential_blowup() {
        // Re-review #4 blocker 5: 50 `allOf` entries of `{"if":{"minimum":1},"then":{},"else":{}}`
        // (and 50 entries with non-matching `const` literals) must complete in milliseconds.
        let empty_conds: Vec<serde_json::Value> = (0..50)
            .map(|_| json!({"if": {"minimum": 1}, "then": {}, "else": {}}))
            .collect();
        let schema_empty = json!({
            "type": "integer",
            "x-nu": {"type": "duration", "unit": "ms"},
            "allOf": empty_conds
        });
        let shape_empty = nushell_schema::shape_of(&schema_empty).unwrap();
        let dur = Value::test_duration(5_000_000);

        let start = std::time::Instant::now();
        let encoded = encode_document(&dur, &shape_empty, &schema_empty).unwrap();
        let elapsed_empty = start.elapsed();
        assert_eq!(encoded, json!(5));
        assert!(
            elapsed_empty < std::time::Duration::from_millis(200),
            "50 empty allOf conditionals took {elapsed_empty:?}"
        );

        let const_conds: Vec<serde_json::Value> = (0..50)
            .map(|_| json!({"if": {"minimum": 1}, "then": {"const": 999}, "else": {"const": 888}}))
            .collect();
        let schema_const = json!({
            "type": "integer",
            "x-nu": {"type": "duration", "unit": "ms"},
            "allOf": const_conds
        });
        let shape_const = nushell_schema::shape_of(&schema_const).unwrap();
        let start = std::time::Instant::now();
        let encoded_const = encode_document(&dur, &shape_const, &schema_const).unwrap();
        let elapsed_const = start.elapsed();
        assert_eq!(encoded_const, json!(5));
        assert!(
            elapsed_const < std::time::Duration::from_millis(200),
            "50 non-matching const allOf conditionals took {elapsed_const:?}"
        );

        // Shared `$ref` reached by both an inactive `if` and an active `if` still restores `"AQ=="`.
        let diamond_ref = json!({
            "$defs": {
                "T": {"type": "string", "contentEncoding": "base64url", "const": "AQ=="}
            },
            "type": "string",
            "contentEncoding": "base64url",
            "allOf": [
                {"if": {"const": "nope"}, "then": {"$ref": "#/$defs/T"}},
                {"if": {"type": "string"}, "then": {"$ref": "#/$defs/T"}}
            ]
        });
        let d_validator = nushell_schema::validate::Schema::new(&diamond_ref).unwrap();
        let d_shape = nushell_schema::shape_of(&diamond_ref).unwrap();
        let dec = decode_document(json!("AQ=="), &d_shape).unwrap();
        let enc = encode_document(&dec, &d_shape, &diamond_ref).unwrap();
        assert_eq!(enc, json!("AQ=="));
        assert!(d_validator.is_valid(&enc));
    }

    #[test]
    fn container_enum_preserves_absent_vs_null_and_restores_atomic_subsets() {
        // Re-review #5 blocker 1a: `enum: [{"n":1,"z":null},{"n":2,"x":null,"y":null}]` in
        // `n, x, y, z` property order round-trips BOTH members via `shape_of` AND even when a
        // shape carries synthetic fills for `x`, `y`, `z` (e.g. under conditional `enum`).
        let enum_n_xyz = json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]},
                "y": {"type": ["string", "null"]},
                "z": {"type": ["string", "null"]}
            },
            "enum": [
                {"n": 1, "z": null},
                {"n": 2, "x": null, "y": null}
            ]
        });
        let xyz_validator = nushell_schema::validate::Schema::new(&enum_n_xyz).unwrap();
        let xyz_shape = nushell_schema::shape_of(&enum_n_xyz).unwrap();
        for doc in [
            json!({"n": 1, "z": null}),
            json!({"n": 2, "x": null, "y": null}),
        ] {
            let dec = decode_document(doc.clone(), &xyz_shape).unwrap();
            let enc = encode_document(&dec, &xyz_shape, &enum_n_xyz).unwrap();
            assert_eq!(enc, doc);
            assert!(xyz_validator.is_valid(&enc));
        }

        // Conditional `enum` inside `if`/`then` suppresses synthetic `null` fills for `x`, `y`,
        // `z` in `shape_of` AND defense-in-depth atomic container literal restoration also handles
        // a shape that manually carries synthetic fills for `x`, `y`, `z`.
        let cond_enum_n_xyz = json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]},
                "y": {"type": ["string", "null"]},
                "z": {"type": ["string", "null"]}
            },
            "if": {"properties": {"n": {"minimum": 0}}},
            "then": {
                "enum": [
                    {"n": 1, "z": null},
                    {"n": 2, "x": null, "y": null}
                ]
            }
        });
        let cond_validator = nushell_schema::validate::Schema::new(&cond_enum_n_xyz).unwrap();
        let cond_shape = nushell_schema::shape_of(&cond_enum_n_xyz).unwrap();
        assert!(cond_shape.fills.iter().any(|f| f.path == vec!["n"]));
        assert!(!cond_shape.fills.iter().any(|f| f.path == vec!["x"]));
        assert!(!cond_shape.fills.iter().any(|f| f.path == vec!["y"]));
        assert!(!cond_shape.fills.iter().any(|f| f.path == vec!["z"]));
        for doc in [
            json!({"n": 1, "z": null}),
            json!({"n": 2, "x": null, "y": null}),
        ] {
            let dec = decode_document(doc.clone(), &cond_shape).unwrap();
            let enc = encode_document(&dec, &cond_shape, &cond_enum_n_xyz).unwrap();
            assert_eq!(enc, doc);
            assert!(cond_validator.is_valid(&enc));
        }

        // Defense-in-depth: even if a shape carries synthetic fills for `x`, `y`, `z`, atomic
        // container literal restoration still drops the exact subset `{x, y}` or `{z}`.
        let mut manual_filled_shape = cond_shape.clone();
        for key in ["x", "y", "z"] {
            manual_filled_shape.fills.push(nusage_model::Fill {
                path: vec![key.into()],
                nullable: Vec::new(),
                tables: Vec::new(),
            });
        }
        for doc in [
            json!({"n": 1, "z": null}),
            json!({"n": 2, "x": null, "y": null}),
        ] {
            let dec = decode_document(doc.clone(), &manual_filled_shape).unwrap();
            let enc = encode_document(&dec, &manual_filled_shape, &cond_enum_n_xyz).unwrap();
            assert_eq!(enc, doc);
            assert!(cond_validator.is_valid(&enc));
        }

        // Re-review #5 blocker 1b: `enum: [{}, {"x": null}]` keeps `{}` distinct from `{"x": null}`.
        let enum_empty_or_null = json!({
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "enum": [{}, {"x": null}]
        });
        let eon_validator = nushell_schema::validate::Schema::new(&enum_empty_or_null).unwrap();
        let eon_shape = nushell_schema::shape_of(&enum_empty_or_null).unwrap();
        assert!(eon_shape.fills.is_empty());

        let dec_empty = decode_document(json!({}), &eon_shape).unwrap();
        assert!(dec_empty.as_record().unwrap().is_empty());
        let enc_empty = encode_document(&dec_empty, &eon_shape, &enum_empty_or_null).unwrap();
        assert_eq!(enc_empty, json!({}));
        assert!(eon_validator.is_valid(&enc_empty));

        let dec_null = decode_document(json!({"x": null}), &eon_shape).unwrap();
        assert!(dec_null.as_record().unwrap()["x"].is_nothing());
        let enc_null = encode_document(&dec_null, &eon_shape, &enum_empty_or_null).unwrap();
        assert_eq!(enc_null, json!({"x": null}));
        assert!(eon_validator.is_valid(&enc_null));
    }

    #[test]
    fn container_enum_restores_sibling_converted_literals_atomically_in_both_orders() {
        // Re-review #5 blocker 2: restoring `a` or `b` individually never validates, so container
        // `enum` matching must adopt `{"id": 1, "a": "AQ==", "b": "AQ=="}` atomically regardless
        // of enum member ordering.
        let members_2_1 = json!([
            {"id": 2, "a": "AQ", "b": "AQ"},
            {"id": 1, "a": "AQ==", "b": "AQ=="}
        ]);
        let members_1_2 = json!([
            {"id": 1, "a": "AQ==", "b": "AQ=="},
            {"id": 2, "a": "AQ", "b": "AQ"}
        ]);
        for enum_members in [members_2_1, members_1_2] {
            let schema = json!({
                "type": "object",
                "required": ["id", "a", "b"],
                "properties": {
                    "id": {"type": "integer"},
                    "a": {"type": "string", "contentEncoding": "base64url"},
                    "b": {"type": "string", "contentEncoding": "base64url"}
                },
                "enum": enum_members
            });
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            for doc in [
                json!({"id": 1, "a": "AQ==", "b": "AQ=="}),
                json!({"id": 2, "a": "AQ", "b": "AQ"}),
            ] {
                let dec = decode_document(doc.clone(), &shape).unwrap();
                let enc = encode_document(&dec, &shape, &schema).unwrap();
                assert_eq!(enc, doc, "schema={schema}");
                assert!(validator.is_valid(&enc), "schema={schema}");
            }
        }

        // Also works for array container `enum` with multiple sibling converted elements.
        let arr_schema = json!({
            "type": "array",
            "prefixItems": [
                {"type": "integer"},
                {"type": "string", "contentEncoding": "base64url"},
                {"type": "string", "contentEncoding": "base64url"}
            ],
            "items": false,
            "enum": [
                [2, "AQ", "AQ"],
                [1, "AQ==", "AQ=="]
            ]
        });
        let arr_validator = nushell_schema::validate::Schema::new(&arr_schema).unwrap();
        let arr_shape = nushell_schema::shape_of(&arr_schema).unwrap();
        let dec_arr = decode_document(json!([1, "AQ==", "AQ=="]), &arr_shape).unwrap();
        let enc_arr = encode_document(&dec_arr, &arr_shape, &arr_schema).unwrap();
        assert_eq!(enc_arr, json!([1, "AQ==", "AQ=="]));
        assert!(arr_validator.is_valid(&enc_arr));
    }

    #[test]
    fn synthetic_null_stripping_and_literal_restoration_run_jointly_under_conditionals() {
        // Re-review #5 blocker 3: synthetic `x: null` activates `if: {"required": ["x"]}` and
        // violates `maxProperties: 1`, suppressing `else`'s `a: "AQ=="`; stripping `x` alone stays
        // invalid until `a` is restored to `"AQ=="`.
        let schema = json!({
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": {"type": "string", "contentEncoding": "base64url"},
                "x": {"type": ["string", "null"]}
            },
            "maxProperties": 1,
            "if": {"required": ["x"]},
            "else": {"properties": {"a": {"const": "AQ=="}}}
        });
        let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
        let shape = nushell_schema::shape_of(&schema).unwrap();

        let dec = decode_document(json!({"a": "AQ=="}), &shape).unwrap();
        assert!(shape.fills.is_empty(), "{:?}", shape.fills);
        assert!(dec.as_record().unwrap().get("x").is_none());
        let enc = encode_document(&dec, &shape, &schema).unwrap();
        assert_eq!(enc, json!({"a": "AQ=="}));
        assert!(validator.is_valid(&enc));

        // Defense-in-depth: even when a manually filled shape carries synthetic `x: null`,
        // `encode_document` still strips `x` jointly with restoring `a`.
        let mut manual_filled = shape.clone();
        manual_filled.fills.push(nusage_model::Fill {
            path: vec!["x".into()],
            nullable: Vec::new(),
            tables: Vec::new(),
        });
        let dec_manual = decode_document(json!({"a": "AQ=="}), &manual_filled).unwrap();
        assert!(dec_manual.as_record().unwrap()["x"].is_nothing());
        let enc_manual = encode_document(&dec_manual, &manual_filled, &schema).unwrap();
        assert_eq!(enc_manual, json!({"a": "AQ=="}));
        assert!(validator.is_valid(&enc_manual));

        // Joint multi-null case: `then` rejects `a` when `x` is present, so stripping `x` while
        // preserving explicit `y: null` activates `else` and restores `a: "AQ=="` minimally.
        let multi_schema = json!({
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": {"type": "string", "contentEncoding": "base64url"},
                "x": {"type": ["string", "null"]},
                "y": {"type": ["string", "null"]}
            },
            "maxProperties": 2,
            "if": {"required": ["x"]},
            "then": {"properties": {"a": {"const": "NOPE"}}},
            "else": {"properties": {"a": {"const": "AQ=="}}}
        });
        let m_validator = nushell_schema::validate::Schema::new(&multi_schema).unwrap();
        let m_shape = nushell_schema::shape_of(&multi_schema).unwrap();
        let dec_m = decode_document(json!({"a": "AQ==", "y": null}), &m_shape).unwrap();
        let enc_m = encode_document(&dec_m, &m_shape, &multi_schema).unwrap();
        assert_eq!(enc_m, json!({"a": "AQ==", "y": null}));
        assert!(m_validator.is_valid(&enc_m));
    }

    #[test]
    fn null_stripping_above_six_optional_fields_is_order_independent() {
        // Re-review #6 blocker 1: required base64url `a`, seven optional nullable strings `b..h`,
        // `maxProperties: 5`, `if: {required: ["a"]}, then: {required: ["b", "d", "f", "h"],
        // properties: {a: {const: "AQ=="}}}` in both alphabetical and scrambled property orders.
        let orders: [&[&str]; 2] = [
            &["a", "b", "c", "d", "e", "f", "g", "h"],
            &["h", "c", "f", "a", "g", "b", "e", "d"],
        ];
        for order in orders {
            let mut props = serde_json::Map::new();
            for &name in order {
                if name == "a" {
                    props.insert(
                        name.into(),
                        json!({"type": "string", "contentEncoding": "base64url"}),
                    );
                } else {
                    props.insert(name.into(), json!({"type": ["string", "null"]}));
                }
            }
            let schema = json!({
                "type": "object",
                "required": ["a"],
                "properties": props,
                "maxProperties": 5,
                "if": {"required": ["a"]},
                "then": {
                    "required": ["b", "d", "f", "h"],
                    "properties": {"a": {"const": "AQ=="}}
                }
            });
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let input = json!({"a": "AQ==", "b": null, "d": null, "f": null, "h": null});
            let dec = decode_document(input.clone(), &shape).unwrap();
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(enc, input, "order={order:?}");
            assert!(validator.is_valid(&enc), "order={order:?}");
        }

        // Also test when a synthetic optional null triggers `if` so the active required set comes
        // from `else` after stripping non-required nulls (7 optional fields, scrambled order).
        let flip_schema = json!({
            "type": "object",
            "required": ["a"],
            "properties": {
                "h": {"type": ["string", "null"]},
                "c": {"type": ["string", "null"]},
                "f": {"type": ["string", "null"]},
                "a": {"type": "string", "contentEncoding": "base64url"},
                "g": {"type": ["string", "null"]},
                "b": {"type": ["string", "null"]},
                "e": {"type": ["string", "null"]},
                "d": {"type": ["string", "null"]}
            },
            "maxProperties": 5,
            "if": {"required": ["c"]},
            "then": {"properties": {"a": {"const": "NOPE"}}},
            "else": {
                "required": ["b", "d", "f", "h"],
                "properties": {"a": {"const": "AQ=="}}
            }
        });
        let flip_validator = nushell_schema::validate::Schema::new(&flip_schema).unwrap();
        let flip_shape = nushell_schema::shape_of(&flip_schema).unwrap();
        let input = json!({"a": "AQ==", "b": null, "d": null, "f": null, "h": null});
        let dec = decode_document(input.clone(), &flip_shape).unwrap();
        let enc = encode_document(&dec, &flip_shape, &flip_schema).unwrap();
        assert_eq!(enc, input);
        assert!(flip_validator.is_valid(&enc));
    }

    #[test]
    fn conditional_container_enums_preserve_absent_vs_explicit_null_roundtrip() {
        // Re-review #6 blocker 2: `if: true` -> `then: {enum: [{}, {"x": null}]}` keeps `{}` and
        // `{"x": null}` distinct on decode and round-trip.
        let if_true_schema = json!({
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": true,
            "then": {"enum": [{}, {"x": null}]}
        });
        let v1 = nushell_schema::validate::Schema::new(&if_true_schema).unwrap();
        let s1 = nushell_schema::shape_of(&if_true_schema).unwrap();
        assert!(s1.fills.is_empty());

        let dec_empty = decode_document(json!({}), &s1).unwrap();
        assert!(dec_empty.as_record().unwrap().is_empty());
        let enc_empty = encode_document(&dec_empty, &s1, &if_true_schema).unwrap();
        assert_eq!(enc_empty, json!({}));
        assert!(v1.is_valid(&enc_empty));

        let dec_null = decode_document(json!({"x": null}), &s1).unwrap();
        assert!(dec_null.as_record().unwrap()["x"].is_nothing());
        let enc_null = encode_document(&dec_null, &s1, &if_true_schema).unwrap();
        assert_eq!(enc_null, json!({"x": null}));
        assert!(v1.is_valid(&enc_null));

        // Non-boolean conditional `if` -> `then` variant likewise keeps `{}` and `{"x": null}`
        // distinct on decode and round-trip.
        let cond_schema = json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string"},
                "x": {"type": ["string", "null"]}
            },
            "if": {"properties": {"kind": {"const": "a"}}},
            "then": {"enum": [{"kind": "a"}, {"kind": "a", "x": null}]}
        });
        let v2 = nushell_schema::validate::Schema::new(&cond_schema).unwrap();
        let s2 = nushell_schema::shape_of(&cond_schema).unwrap();
        assert!(!s2.fills.iter().any(|f| f.path == vec!["x"]));
        for doc in [json!({"kind": "a"}), json!({"kind": "a", "x": null})] {
            let dec = decode_document(doc.clone(), &s2).unwrap();
            let enc = encode_document(&dec, &s2, &cond_schema).unwrap();
            assert_eq!(enc, doc);
            assert!(v2.is_valid(&enc));
        }
    }

    #[test]
    fn discriminated_oneof_restores_correlated_sibling_literals_in_both_branch_orders() {
        // Re-review #6 blocker 3: `id` discriminates between `oneOf` branches carrying correlated
        // `base64url` sibling literals `a` and `b`; must round-trip in both branch orders.
        let branch_2 =
            json!({"properties": {"id": {"const": 2}, "a": {"const": "AQ"}, "b": {"const": "AQ"}}});
        let branch_1 = json!({"properties": {"id": {"const": 1}, "a": {"const": "AQ=="}, "b": {"const": "AQ=="}}});

        for branches in [
            json!([branch_2.clone(), branch_1.clone()]),
            json!([branch_1, branch_2]),
        ] {
            let schema = json!({
                "type": "object",
                "required": ["id", "a", "b"],
                "properties": {
                    "id": {"type": "integer"},
                    "a": {"type": "string", "contentEncoding": "base64url"},
                    "b": {"type": "string", "contentEncoding": "base64url"}
                },
                "oneOf": branches
            });
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            for doc in [
                json!({"id": 1, "a": "AQ==", "b": "AQ=="}),
                json!({"id": 2, "a": "AQ", "b": "AQ"}),
            ] {
                let dec = decode_document(doc.clone(), &shape).unwrap();
                let enc = encode_document(&dec, &shape, &schema).unwrap();
                assert_eq!(enc, doc, "schema={schema}");
                assert!(validator.is_valid(&enc), "schema={schema}");
            }
        }
    }

    #[test]
    fn property_names_strips_rejected_optional_nulls_regardless_of_count_or_order() {
        // Re-review #7 blocker 1: 7 optional nullable properties `b..h`, `minProperties: 4`,
        // `propertyNames: {"pattern": "^[bdfh]$"}` in both alphabetical and scrambled property
        // orders.
        let orders: [&[&str]; 2] = [
            &["b", "c", "d", "e", "f", "g", "h"],
            &["h", "c", "f", "g", "b", "e", "d"],
        ];
        let input = json!({"b": null, "d": null, "f": null, "h": null});
        for order in orders {
            let mut props = serde_json::Map::new();
            for &name in order {
                props.insert(name.into(), json!({"type": ["string", "null"]}));
            }
            let schema = json!({
                "type": "object",
                "properties": props,
                "minProperties": 4,
                "propertyNames": {"pattern": "^[bdfh]$"}
            });
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            let dec = decode_document(input.clone(), &shape).unwrap();
            let enc = encode_document(&dec, &shape, &schema).unwrap();
            assert_eq!(enc, input, "order={order:?}");
            assert!(validator.is_valid(&enc), "order={order:?}");

            // Defense-in-depth: even when all 7 optional fields carry synthetic null fills (e.g.
            // via conditional `propertyNames` or an explicitly filled shape), `collect_null_strip_hints`
            // marks `c`, `e`, `g` forbidden and strips them immediately regardless of property order.
            let mut filled_shape = shape.clone();
            filled_shape.fills = order
                .iter()
                .map(|&name| nusage_model::Fill {
                    path: vec![name.into()],
                    nullable: Vec::new(),
                    tables: Vec::new(),
                })
                .collect();
            let dec_filled = decode_document(input.clone(), &filled_shape).unwrap();
            let enc_filled = encode_document(&dec_filled, &filled_shape, &schema).unwrap();
            assert_eq!(enc_filled, input, "filled order={order:?}");
            assert!(validator.is_valid(&enc_filled), "filled order={order:?}");

            // Conditional `propertyNames` (under `if`/`then`) with `minProperties: 4`: `shape_of`
            // suppresses synthetic `null` fills for all presence-sensitive nullable fields, while
            // defense-in-depth manually filled shapes still strip rejected fields order-independently.
            let cond_schema = json!({
                "type": "object",
                "properties": props,
                "minProperties": 4,
                "if": {"minProperties": 4},
                "then": {"propertyNames": {"pattern": "^[bdfh]$"}}
            });
            let cond_validator = nushell_schema::validate::Schema::new(&cond_schema).unwrap();
            let cond_shape = nushell_schema::shape_of(&cond_schema).unwrap();
            assert!(
                cond_shape.fills.is_empty(),
                "order={order:?}: {:?}",
                cond_shape.fills
            );
            let dec_cond = decode_document(input.clone(), &cond_shape).unwrap();
            let enc_cond = encode_document(&dec_cond, &cond_shape, &cond_schema).unwrap();
            assert_eq!(enc_cond, input, "cond order={order:?}");
            assert!(cond_validator.is_valid(&enc_cond), "cond order={order:?}");

            let mut cond_filled_shape = cond_shape.clone();
            cond_filled_shape.fills = order
                .iter()
                .map(|&name| nusage_model::Fill {
                    path: vec![name.into()],
                    nullable: Vec::new(),
                    tables: Vec::new(),
                })
                .collect();
            let dec_cond_filled = decode_document(input.clone(), &cond_filled_shape).unwrap();
            let enc_cond_filled =
                encode_document(&dec_cond_filled, &cond_filled_shape, &cond_schema).unwrap();
            assert_eq!(enc_cond_filled, input, "cond filled order={order:?}");
            assert!(
                cond_validator.is_valid(&enc_cond_filled),
                "cond filled order={order:?}"
            );
        }

        // Nested `propertyNames` under `properties.nested` (both direct and conditional).
        let nested_schema = json!({
            "type": "object",
            "required": ["nested"],
            "properties": {
                "nested": {
                    "type": "object",
                    "properties": {
                        "h": {"type": ["string", "null"]},
                        "c": {"type": ["string", "null"]},
                        "f": {"type": ["string", "null"]},
                        "g": {"type": ["string", "null"]},
                        "b": {"type": ["string", "null"]},
                        "e": {"type": ["string", "null"]},
                        "d": {"type": ["string", "null"]}
                    },
                    "minProperties": 4,
                    "if": {"minProperties": 4},
                    "then": {"propertyNames": {"pattern": "^[bdfh]$"}}
                }
            }
        });
        let nested_validator = nushell_schema::validate::Schema::new(&nested_schema).unwrap();
        let nested_shape = nushell_schema::shape_of(&nested_schema).unwrap();
        let nested_input = json!({"nested": {"b": null, "d": null, "f": null, "h": null}});
        let dec_nested = decode_document(nested_input.clone(), &nested_shape).unwrap();
        let enc_nested = encode_document(&dec_nested, &nested_shape, &nested_schema).unwrap();
        assert_eq!(enc_nested, nested_input);
        assert!(nested_validator.is_valid(&enc_nested));
    }

    #[test]
    fn conditional_enums_beneath_properties_and_items_preserve_absent_vs_explicit_null() {
        // Re-review #7 blocker 2: `if: true, then: {properties: {o: {enum: [{}, {"x": null}]}}}`
        // preserves `{"o": {}}` vs `{"o": {"x": null}}` on decode and round-trip.
        let prop_schema = json!({
            "type": "object",
            "properties": {
                "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
            },
            "if": true,
            "then": {"properties": {"o": {"enum": [{}, {"x": null}]}}}
        });
        let prop_validator = nushell_schema::validate::Schema::new(&prop_schema).unwrap();
        let prop_shape = nushell_schema::shape_of(&prop_schema).unwrap();
        assert_eq!(prop_shape.fills.len(), 1);
        assert_eq!(prop_shape.fills[0].path, vec!["o"]);

        for doc in [json!({"o": {}}), json!({"o": {"x": null}}), json!({})] {
            let dec = decode_document(doc.clone(), &prop_shape).unwrap();
            let enc = encode_document(&dec, &prop_shape, &prop_schema).unwrap();
            assert_eq!(enc, doc);
            assert!(prop_validator.is_valid(&enc));
        }

        // Nested `items` conditional `enum: [{}, {"x": null}]` preserves absent vs explicit `null`
        // per array element.
        let items_schema = json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}}
            },
            "if": true,
            "then": {"items": {"enum": [{}, {"x": null}]}}
        });
        let items_validator = nushell_schema::validate::Schema::new(&items_schema).unwrap();
        let items_shape = nushell_schema::shape_of(&items_schema).unwrap();
        assert!(items_shape.fills.is_empty());

        for doc in [json!([{}]), json!([{"x": null}]), json!([{}, {"x": null}])] {
            let dec = decode_document(doc.clone(), &items_shape).unwrap();
            let enc = encode_document(&dec, &items_shape, &items_schema).unwrap();
            assert_eq!(enc, doc);
            assert!(items_validator.is_valid(&enc));
        }
    }

    #[test]
    fn union_array_restoration_handles_large_arrays_without_32_combo_truncation() {
        // Re-review #7 blocker 3: 6-element and 20-element `["AQ==", ...]` arrays under
        // `oneOf: [{"items": {"enum": [...]}}, false]` + `not: {"contains": {"const": "AQ"}}`
        // in both enum orders (`["AQ", "AQ=="]` and `["AQ==", "AQ"]`).
        for enum_vals in [json!(["AQ", "AQ=="]), json!(["AQ==", "AQ"])] {
            let schema = json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "oneOf": [{"items": {"enum": enum_vals}}, false],
                "not": {"contains": {"const": "AQ"}}
            });
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            for len in [6usize, 20usize] {
                let doc = serde_json::Value::Array(vec![json!("AQ=="); len]);
                let dec = decode_document(doc.clone(), &shape).unwrap();
                let enc = encode_document(&dec, &shape, &schema).unwrap();
                assert_eq!(enc, doc, "len={len}, enum={enum_vals}");
                assert!(validator.is_valid(&enc), "len={len}, enum={enum_vals}");
            }

            // Also verify uniform restoration when individual leaf pruning cannot rule out `"AQ"`
            // (`if: {"items": {"minLength": 4}}, then: true, else: false` requires EVERY element to
            // be `"AQ=="`, with no `not: {contains}` to prune `"AQ"` per leaf).
            let uniform_only_schema = json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "oneOf": [{"items": {"enum": enum_vals}}, false],
                "if": {"items": {"minLength": 4}},
                "then": true,
                "else": false
            });
            let u_validator = nushell_schema::validate::Schema::new(&uniform_only_schema).unwrap();
            let u_shape = nushell_schema::shape_of(&uniform_only_schema).unwrap();
            for len in [6usize, 20usize] {
                let doc = serde_json::Value::Array(vec![json!("AQ=="); len]);
                let dec = decode_document(doc.clone(), &u_shape).unwrap();
                let enc = encode_document(&dec, &u_shape, &uniform_only_schema).unwrap();
                assert_eq!(enc, doc, "uniform len={len}, enum={enum_vals}");
                assert!(
                    u_validator.is_valid(&enc),
                    "uniform len={len}, enum={enum_vals}"
                );
            }
        }
    }

    #[test]
    fn conditional_if_then_else_restores_correlated_array_and_object_literals_atomically() {
        // Re-review #7 blocker 4: 2-element and 10-element `["AQ==", ...]` arrays with
        // `if: {items: {minLength: 4}}, then: {items: {const: "AQ=="}}, else: false`.
        let arr_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": {"items": {"minLength": 4}},
            "then": {"items": {"const": "AQ=="}},
            "else": false
        });
        let arr_validator = nushell_schema::validate::Schema::new(&arr_schema).unwrap();
        let arr_shape = nushell_schema::shape_of(&arr_schema).unwrap();
        for len in [2usize, 10usize] {
            let doc = serde_json::Value::Array(vec![json!("AQ=="); len]);
            let dec = decode_document(doc.clone(), &arr_shape).unwrap();
            let enc = encode_document(&dec, &arr_shape, &arr_schema).unwrap();
            assert_eq!(enc, doc, "len={len}");
            assert!(arr_validator.is_valid(&enc), "len={len}");
        }

        // Object sibling `if`/`then` variant where updating either `a` or `b` individually fails
        // `if` so both must be restored atomically.
        let obj_schema = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": {"type": "string", "contentEncoding": "base64url"},
                "b": {"type": "string", "contentEncoding": "base64url"}
            },
            "if": {
                "properties": {
                    "a": {"minLength": 4},
                    "b": {"minLength": 4}
                }
            },
            "then": {
                "properties": {
                    "a": {"const": "AQ=="},
                    "b": {"const": "AQ=="}
                }
            },
            "else": false
        });
        let obj_validator = nushell_schema::validate::Schema::new(&obj_schema).unwrap();
        let obj_shape = nushell_schema::shape_of(&obj_schema).unwrap();
        let obj_doc = json!({"a": "AQ==", "b": "AQ=="});
        let dec_obj = decode_document(obj_doc.clone(), &obj_shape).unwrap();
        let enc_obj = encode_document(&dec_obj, &obj_shape, &obj_schema).unwrap();
        assert_eq!(enc_obj, obj_doc);
        assert!(obj_validator.is_valid(&enc_obj));

        // `else` flip variant + `dependentSchemas` variant.
        let dep_else_schema = json!({
            "type": "object",
            "required": ["flag", "a", "b"],
            "properties": {
                "flag": {"type": "boolean"},
                "a": {"type": "string", "contentEncoding": "base64url"},
                "b": {"type": "string", "contentEncoding": "base64url"}
            },
            "dependentSchemas": {
                "flag": {
                    "if": {
                        "anyOf": [
                            {"properties": {"a": {"maxLength": 2}}},
                            {"properties": {"b": {"maxLength": 2}}}
                        ]
                    },
                    "then": false,
                    "else": {
                        "properties": {
                            "a": {"const": "AQ=="},
                            "b": {"const": "AQ=="}
                        }
                    }
                }
            }
        });
        let dep_validator = nushell_schema::validate::Schema::new(&dep_else_schema).unwrap();
        let dep_shape = nushell_schema::shape_of(&dep_else_schema).unwrap();
        let dep_doc = json!({"flag": true, "a": "AQ==", "b": "AQ=="});
        let dec_dep = decode_document(dep_doc.clone(), &dep_shape).unwrap();
        let enc_dep = encode_document(&dec_dep, &dep_shape, &dep_else_schema).unwrap();
        assert_eq!(enc_dep, dep_doc);
        assert!(dep_validator.is_valid(&enc_dep));
    }

    #[test]
    fn mixed_per_position_constraints_filter_candidates_beyond_32_combo_cutoff() {
        // Re-review #8 blocker 1: mixed `prefixItems` + `items` constraints filter each leaf's
        // candidate set before enumeration, solving 6-element and 20-element arrays in both enum
        // orders without hitting the 32-combination Cartesian cutoff.
        for enum_vals in [json!(["AQ", "AQ=="]), json!(["AQ==", "AQ"])] {
            for else_branch in [json!(false), json!({"maxItems": 2})] {
                let schema = json!({
                    "type": "array",
                    "items": {"type": "string", "contentEncoding": "base64url"},
                    "oneOf": [{"items": {"enum": enum_vals}}, false],
                    "if": {
                        "prefixItems": [{"minLength": 4}, {"minLength": 4}],
                        "items": {"maxLength": 2}
                    },
                    "else": else_branch
                });
                let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
                let shape = nushell_schema::shape_of(&schema).unwrap();
                for len in [6usize, 20usize] {
                    let mut elems = vec![json!("AQ=="); 2];
                    elems.extend(vec![json!("AQ"); len - 2]);
                    let doc = serde_json::Value::Array(elems);
                    let dec = decode_document(doc.clone(), &shape).unwrap();
                    let enc = encode_document(&dec, &shape, &schema).unwrap();
                    assert_eq!(enc, doc, "len={len}, enum={enum_vals}, else={else_branch}");
                    assert!(
                        validator.is_valid(&enc),
                        "len={len}, enum={enum_vals}, else={else_branch}"
                    );
                }
            }

            // Object variant using `properties` + `additionalProperties` scoping across 8 keys.
            let obj_schema = json!({
                "type": "object",
                "additionalProperties": {"type": "string", "contentEncoding": "base64url"},
                "oneOf": [{"additionalProperties": {"enum": enum_vals}}, false],
                "if": {
                    "properties": {"a": {"minLength": 4}, "b": {"minLength": 4}},
                    "additionalProperties": {"maxLength": 2}
                },
                "else": false
            });
            let obj_validator = nushell_schema::validate::Schema::new(&obj_schema).unwrap();
            let obj_shape = nushell_schema::shape_of(&obj_schema).unwrap();
            let obj_doc = json!({
                "a": "AQ==",
                "b": "AQ==",
                "c": "AQ",
                "d": "AQ",
                "e": "AQ",
                "f": "AQ",
                "g": "AQ",
                "h": "AQ"
            });
            let dec_obj = decode_document(obj_doc.clone(), &obj_shape).unwrap();
            let enc_obj = encode_document(&dec_obj, &obj_shape, &obj_schema).unwrap();
            assert_eq!(enc_obj, obj_doc, "obj enum={enum_vals}");
            assert!(obj_validator.is_valid(&enc_obj), "obj enum={enum_vals}");
        }
    }

    #[test]
    fn literals_split_between_if_and_then_restore_jointly() {
        // Re-review #8 blocker 2: exact array reproducer with `if.prefixItems[0]` +
        // `then.prefixItems[1]` literals that must be restored atomically together.
        let arr_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": {"prefixItems": [{"const": "AQ=="}]},
            "then": {"prefixItems": [true, {"const": "AQ=="}]},
            "else": false
        });
        let arr_validator = nushell_schema::validate::Schema::new(&arr_schema).unwrap();
        let arr_shape = nushell_schema::shape_of(&arr_schema).unwrap();
        let arr_doc = json!(["AQ==", "AQ=="]);
        let dec_arr = decode_document(arr_doc.clone(), &arr_shape).unwrap();
        let enc_arr = encode_document(&dec_arr, &arr_shape, &arr_schema).unwrap();
        assert_eq!(enc_arr, arr_doc);
        assert!(arr_validator.is_valid(&enc_arr));

        // Object `if.properties.a` + `then.properties.b` variant (both with `else: false` and with
        // a non-boolean `else` incompatible with the plain field `tag`).
        for else_branch in [
            json!(false),
            json!({"properties": {"tag": {"const": "other"}}}),
        ] {
            let obj_schema = json!({
                "type": "object",
                "required": ["tag", "a", "b"],
                "properties": {
                    "tag": {"type": "string"},
                    "a": {"type": "string", "contentEncoding": "base64url"},
                    "b": {"type": "string", "contentEncoding": "base64url"}
                },
                "if": {"properties": {"a": {"const": "AQ=="}}},
                "then": {"properties": {"b": {"const": "AQ=="}}},
                "else": else_branch
            });
            let obj_validator = nushell_schema::validate::Schema::new(&obj_schema).unwrap();
            let obj_shape = nushell_schema::shape_of(&obj_schema).unwrap();
            let obj_doc = json!({"tag": "ok", "a": "AQ==", "b": "AQ=="});
            let dec_obj = decode_document(obj_doc.clone(), &obj_shape).unwrap();
            let enc_obj = encode_document(&dec_obj, &obj_shape, &obj_schema).unwrap();
            assert_eq!(enc_obj, obj_doc, "else={else_branch}");
            assert!(obj_validator.is_valid(&enc_obj), "else={else_branch}");
        }
    }

    #[test]
    fn container_enums_inside_if_preserve_absent_vs_explicit_null_roundtrip() {
        // Re-review #8 blocker 3: root `if: {"enum": [{}, {"x": null}]}` keeps `{}` and
        // `{"x": null}` distinct across decode and encode.
        let root_schema = json!({
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": {"enum": [{}, {"x": null}]},
            "else": false
        });
        let root_validator = nushell_schema::validate::Schema::new(&root_schema).unwrap();
        let root_shape = nushell_schema::shape_of(&root_schema).unwrap();
        assert!(root_shape.fills.is_empty(), "{:?}", root_shape.fills);

        let dec_empty = decode_document(json!({}), &root_shape).unwrap();
        assert!(dec_empty.as_record().unwrap().is_empty());
        let enc_empty = encode_document(&dec_empty, &root_shape, &root_schema).unwrap();
        assert_eq!(enc_empty, json!({}));
        assert!(root_validator.is_valid(&enc_empty));

        let dec_null = decode_document(json!({"x": null}), &root_shape).unwrap();
        assert!(dec_null.as_record().unwrap()["x"].is_nothing());
        let enc_null = encode_document(&dec_null, &root_shape, &root_schema).unwrap();
        assert_eq!(enc_null, json!({"x": null}));
        assert!(root_validator.is_valid(&enc_null));

        // Nested `if.properties.o: {"enum": [{}, {"x": null}]}` keeps `{"o": {}}` and
        // `{"o": {"x": null}}` distinct across decode and encode.
        let nested_schema = json!({
            "type": "object",
            "properties": {
                "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
            },
            "if": {"properties": {"o": {"enum": [{}, {"x": null}]}}},
            "else": false
        });
        let nested_validator = nushell_schema::validate::Schema::new(&nested_schema).unwrap();
        let nested_shape = nushell_schema::shape_of(&nested_schema).unwrap();
        assert!(!nested_shape.fills.iter().any(|f| f.path == vec!["o", "x"]));

        for doc in [json!({}), json!({"o": {}}), json!({"o": {"x": null}})] {
            let dec = decode_document(doc.clone(), &nested_shape).unwrap();
            let enc = encode_document(&dec, &nested_shape, &nested_schema).unwrap();
            assert_eq!(enc, doc);
            assert!(nested_validator.is_valid(&enc));
        }
    }

    #[test]
    fn conditional_tail_property_names_do_not_suppress_conversions_outside_scope() {
        // Re-review #8 blocker 4 reproducer 1: `then.prefixItems: [true]` leaves index 0 outside
        // `then.items: {"propertyNames": false}`, so `[{"x": "AQ"}]` decodes `x` to `0x[01]` and
        // invalid `[{"x": "!"}]` fails decoding.
        let arr_schema = json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "if": true,
            "then": {
                "prefixItems": [true],
                "items": {"propertyNames": false}
            }
        });
        let arr_validator = nushell_schema::validate::Schema::new(&arr_schema).unwrap();
        let arr_shape = nushell_schema::shape_of(&arr_schema).unwrap();
        let dec = decode_document(json!([{"x": "AQ"}]), &arr_shape).unwrap();
        let rows = dec.as_list().unwrap();
        assert_eq!(
            rows[0].as_record().unwrap()["x"].as_binary().unwrap(),
            &[1u8]
        );
        let enc = encode_document(&dec, &arr_shape, &arr_schema).unwrap();
        assert_eq!(enc, json!([{"x": "AQ"}]));
        assert!(arr_validator.is_valid(&enc));
        assert!(decode_document(json!([{"x": "!"}]), &arr_shape).is_err());

        // Re-review #8 blocker 4 reproducer 2: map equivalent with `then.properties.a: true` +
        // `then.additionalProperties: {"propertyNames": false}` preserves `a.x` conversion.
        let map_schema = json!({
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "if": true,
            "then": {
                "properties": {"a": true},
                "additionalProperties": {"propertyNames": false}
            }
        });
        let map_validator = nushell_schema::validate::Schema::new(&map_schema).unwrap();
        let map_shape = nushell_schema::shape_of(&map_schema).unwrap();
        let dec_map = decode_document(json!({"a": {"x": "AQ"}}), &map_shape).unwrap();
        assert_eq!(
            dec_map.as_record().unwrap()["a"].as_record().unwrap()["x"]
                .as_binary()
                .unwrap(),
            &[1u8]
        );
        let enc_map = encode_document(&dec_map, &map_shape, &map_schema).unwrap();
        assert_eq!(enc_map, json!({"a": {"x": "AQ"}}));
        assert!(map_validator.is_valid(&enc_map));
        assert!(decode_document(json!({"a": {"x": "!"}}), &map_shape).is_err());
    }

    #[test]
    fn positive_contains_literals_restore_for_root_conditional_and_bounded_counts() {
        // Re-review #8 blocker 5: root `contains: {"const": "AQ=="}`.
        let root_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "contains": {"const": "AQ=="}
        });
        let root_validator = nushell_schema::validate::Schema::new(&root_schema).unwrap();
        let root_shape = nushell_schema::shape_of(&root_schema).unwrap();
        let dec_root = decode_document(json!(["AQ=="]), &root_shape).unwrap();
        let enc_root = encode_document(&dec_root, &root_shape, &root_schema).unwrap();
        assert_eq!(enc_root, json!(["AQ=="]));
        assert!(root_validator.is_valid(&enc_root));

        // `if: true, then: {"contains": {"const": "AQ=="}}`.
        let then_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": true,
            "then": {"contains": {"const": "AQ=="}}
        });
        let then_validator = nushell_schema::validate::Schema::new(&then_schema).unwrap();
        let then_shape = nushell_schema::shape_of(&then_schema).unwrap();
        let dec_then = decode_document(json!(["AQ=="]), &then_shape).unwrap();
        let enc_then = encode_document(&dec_then, &then_shape, &then_schema).unwrap();
        assert_eq!(enc_then, json!(["AQ=="]));
        assert!(then_validator.is_valid(&enc_then));

        // `contains` with `minContains: 2` (and `maxContains: 2`) on 3-element and 10-element
        // arrays.
        for max_clause in [None, Some(2u64)] {
            let mut schema = json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "contains": {"const": "AQ=="},
                "minContains": 2
            });
            if let Some(max) = max_clause {
                schema["maxContains"] = json!(max);
            }
            let validator = nushell_schema::validate::Schema::new(&schema).unwrap();
            let shape = nushell_schema::shape_of(&schema).unwrap();
            for len in [3usize, 10usize] {
                let mut elems = vec![json!("AQ=="); 2];
                elems.extend(vec![json!("AQ"); len - 2]);
                let doc = serde_json::Value::Array(elems);
                let dec = decode_document(doc, &shape).unwrap();
                let enc = encode_document(&dec, &shape, &schema).unwrap();
                assert!(
                    validator.is_valid(&enc),
                    "len={len}, max={max_clause:?}, enc={enc}"
                );
                assert_eq!(decode_document(enc, &shape).unwrap(), dec);
            }
        }

        // `contains` with `maxContains: 1` (single-element replacement required; uniform fails).
        let max1_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "contains": {"const": "AQ=="},
            "maxContains": 1
        });
        let max1_validator = nushell_schema::validate::Schema::new(&max1_schema).unwrap();
        let max1_shape = nushell_schema::shape_of(&max1_schema).unwrap();
        for doc in [json!(["AQ==", "AQ"]), json!(["AQ", "AQ==", "AQ", "AQ"])] {
            let dec = decode_document(doc, &max1_shape).unwrap();
            let enc = encode_document(&dec, &max1_shape, &max1_schema).unwrap();
            assert!(max1_validator.is_valid(&enc), "enc={enc}");
            let padded_count = enc
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| *v == &json!("AQ=="))
                .count();
            assert_eq!(padded_count, 1, "enc={enc}");
            assert_eq!(decode_document(enc, &max1_shape).unwrap(), dec);
        }

        // `contains` under `allOf`, `oneOf`, non-boolean `if`, and `dependentSchemas`, plus
        // `contains` matching object elements.
        let allof_contains = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "allOf": [
                {"contains": {"const": "AQ=="}, "minContains": 1, "maxContains": 1}
            ]
        });
        let allof_v = nushell_schema::validate::Schema::new(&allof_contains).unwrap();
        let allof_s = nushell_schema::shape_of(&allof_contains).unwrap();
        let dec_allof = decode_document(json!(["AQ==", "AQ"]), &allof_s).unwrap();
        let enc_allof = encode_document(&dec_allof, &allof_s, &allof_contains).unwrap();
        assert!(allof_v.is_valid(&enc_allof), "enc={enc_allof}");
        assert_eq!(decode_document(enc_allof, &allof_s).unwrap(), dec_allof);

        let oneof_contains = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "arr"],
                    "properties": {
                        "kind": {"const": "padded"},
                        "arr": {
                            "type": "array",
                            "items": {"type": "string", "contentEncoding": "base64url"},
                            "contains": {"const": "AQ=="},
                            "minContains": 1,
                            "maxContains": 1
                        }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "arr"],
                    "properties": {
                        "kind": {"const": "plain"},
                        "arr": {"type": "array", "items": {"type": "string"}}
                    }
                }
            ]
        });
        let oneof_v = nushell_schema::validate::Schema::new(&oneof_contains).unwrap();
        let oneof_s = nushell_schema::shape_of(&oneof_contains).unwrap();
        let dec_oneof =
            decode_document(json!({"kind": "padded", "arr": ["AQ==", "AQ"]}), &oneof_s).unwrap();
        let enc_oneof = encode_document(&dec_oneof, &oneof_s, &oneof_contains).unwrap();
        assert!(oneof_v.is_valid(&enc_oneof), "enc={enc_oneof}");
        assert_eq!(decode_document(enc_oneof, &oneof_s).unwrap(), dec_oneof);

        let oneof_nullable_contains = json!({
            "type": ["array", "null"],
            "items": {"type": "string", "contentEncoding": "base64url"},
            "oneOf": [
                {"type": "null"},
                {"type": "array", "contains": {"const": "AQ=="}, "minContains": 1, "maxContains": 1}
            ]
        });
        let oneof_null_v = nushell_schema::validate::Schema::new(&oneof_nullable_contains).unwrap();
        let oneof_null_s = nushell_schema::shape_of(&oneof_nullable_contains).unwrap();
        let dec_oneof_null = decode_document(json!(["AQ==", "AQ"]), &oneof_null_s).unwrap();
        let enc_oneof_null =
            encode_document(&dec_oneof_null, &oneof_null_s, &oneof_nullable_contains).unwrap();
        assert!(
            oneof_null_v.is_valid(&enc_oneof_null),
            "enc={enc_oneof_null}"
        );
        assert_eq!(
            decode_document(enc_oneof_null, &oneof_null_s).unwrap(),
            dec_oneof_null
        );

        let nonbool_if_contains = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": {"minItems": 2},
            "then": {"contains": {"const": "AQ=="}, "minContains": 1, "maxContains": 1},
            "else": {"maxItems": 0}
        });
        let if_v = nushell_schema::validate::Schema::new(&nonbool_if_contains).unwrap();
        let if_s = nushell_schema::shape_of(&nonbool_if_contains).unwrap();
        let dec_if = decode_document(json!(["AQ==", "AQ"]), &if_s).unwrap();
        let enc_if = encode_document(&dec_if, &if_s, &nonbool_if_contains).unwrap();
        assert!(if_v.is_valid(&enc_if), "enc={enc_if}");
        assert_eq!(decode_document(enc_if, &if_s).unwrap(), dec_if);

        let nested_obj_contains = json!({
            "type": "object",
            "required": ["flag", "arr"],
            "properties": {
                "flag": {"type": "boolean"},
                "arr": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["x"],
                        "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
                    }
                }
            },
            "dependentSchemas": {
                "flag": {
                    "properties": {
                        "arr": {
                            "contains": {"properties": {"x": {"const": "AQ=="}}},
                            "minContains": 1,
                            "maxContains": 1
                        }
                    }
                }
            }
        });
        let dep_v = nushell_schema::validate::Schema::new(&nested_obj_contains).unwrap();
        let dep_s = nushell_schema::shape_of(&nested_obj_contains).unwrap();
        let dep_doc = json!({"flag": true, "arr": [{"x": "AQ=="}, {"x": "AQ"}]});
        let dec_dep = decode_document(dep_doc.clone(), &dep_s).unwrap();
        let enc_dep = encode_document(&dec_dep, &dep_s, &nested_obj_contains).unwrap();
        assert!(dep_v.is_valid(&enc_dep), "enc={enc_dep}");
        assert_eq!(decode_document(enc_dep, &dep_s).unwrap(), dec_dep);
    }

    #[test]
    fn inactive_if_literal_does_not_override_valid_else_assignment() {
        // Re-review #9 blocker 1: array reproducer with non-boolean incompatible `then`.
        let arr_schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": {"prefixItems": [{"const": "AQ=="}]},
            "then": {"maxItems": 1},
            "else": {"prefixItems": [true, {"const": "AQ=="}]}
        });
        let arr_v = nushell_schema::validate::Schema::new(&arr_schema).unwrap();
        let arr_s = nushell_schema::shape_of(&arr_schema).unwrap();
        let dec_arr = decode_document(json!(["AQ", "AQ=="]), &arr_s).unwrap();
        let enc_arr = encode_document(&dec_arr, &arr_s, &arr_schema).unwrap();
        assert_eq!(enc_arr, json!(["AQ", "AQ=="]));
        assert!(arr_v.is_valid(&enc_arr));

        // Inverted `if` matching canonical `"AQ"` (forcing alternate `"AQ=="` to take `else`).
        for else_branch in [json!({"prefixItems": [true, {"const": "AQ=="}]}), json!({})] {
            let inv_schema = json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "if": {"prefixItems": [{"const": "AQ"}]},
                "then": {"maxItems": 1},
                "else": else_branch
            });
            let inv_v = nushell_schema::validate::Schema::new(&inv_schema).unwrap();
            let inv_s = nushell_schema::shape_of(&inv_schema).unwrap();
            let dec_inv = decode_document(json!(["AQ==", "AQ=="]), &inv_s).unwrap();
            let enc_inv = encode_document(&dec_inv, &inv_s, &inv_schema).unwrap();
            assert!(
                inv_v.is_valid(&enc_inv),
                "schema={inv_schema}, enc={enc_inv}"
            );
            assert_eq!(decode_document(enc_inv, &inv_s).unwrap(), dec_inv);
        }

        // Plain-doc-compatible incompatible `then` (fails only via `not` or converted leaf).
        for incompat_then in [
            json!({"not": {"minItems": 2}}),
            json!({"prefixItems": [true, {"const": "Ag=="}]}),
        ] {
            let schema = json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "if": {"prefixItems": [{"const": "AQ=="}]},
                "then": incompat_then,
                "else": {"prefixItems": [true, {"const": "AQ=="}]}
            });
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            let dec = decode_document(json!(["AQ", "AQ=="]), &s).unwrap();
            let enc = encode_document(&dec, &s, &schema).unwrap();
            assert_eq!(enc, json!(["AQ", "AQ=="]), "schema={schema}");
            assert!(v.is_valid(&enc));
        }

        // Object variants in BOTH property orders (`a` before `b` and `b` before `a`), and BOTH
        // non-boolean incompatible `then` (`maxProperties: 1`) AND non-boolean incompatible `else`!
        let prop_orders: [(&str, &str); 2] = [("a", "b"), ("b", "a")];
        for (first, second) in prop_orders {
            let mut props = serde_json::Map::new();
            props.insert(
                first.into(),
                json!({"type": "string", "contentEncoding": "base64url"}),
            );
            props.insert(
                second.into(),
                json!({"type": "string", "contentEncoding": "base64url"}),
            );

            // Incompatible `then`, valid `else`.
            let obj_incompat_then = json!({
                "type": "object",
                "required": [first, second],
                "properties": props,
                "if": {"properties": {first: {"const": "AQ=="}}},
                "then": {"maxProperties": 1},
                "else": {"properties": {second: {"const": "AQ=="}}}
            });
            let v1 = nushell_schema::validate::Schema::new(&obj_incompat_then).unwrap();
            let s1 = nushell_schema::shape_of(&obj_incompat_then).unwrap();
            let mut doc1 = serde_json::Map::new();
            doc1.insert(first.into(), json!("AQ"));
            doc1.insert(second.into(), json!("AQ=="));
            let dec1 = decode_document(serde_json::Value::Object(doc1.clone()), &s1).unwrap();
            let enc1 = encode_document(&dec1, &s1, &obj_incompat_then).unwrap();
            assert_eq!(enc1, serde_json::Value::Object(doc1));
            assert!(v1.is_valid(&enc1));

            // Incompatible `else`, valid `then` (with conflicting `else` literal on `first`).
            let obj_incompat_else = json!({
                "type": "object",
                "required": [first, second],
                "properties": props,
                "if": {"properties": {first: {"const": "AQ"}}},
                "then": {"properties": {second: {"const": "AQ=="}}},
                "else": {"maxProperties": 1, "properties": {first: {"const": "AQ=="}}}
            });
            let v2 = nushell_schema::validate::Schema::new(&obj_incompat_else).unwrap();
            let s2 = nushell_schema::shape_of(&obj_incompat_else).unwrap();
            let mut doc2 = serde_json::Map::new();
            doc2.insert(first.into(), json!("AQ"));
            doc2.insert(second.into(), json!("AQ=="));
            let dec2 = decode_document(serde_json::Value::Object(doc2.clone()), &s2).unwrap();
            let enc2 = encode_document(&dec2, &s2, &obj_incompat_else).unwrap();
            assert_eq!(enc2, serde_json::Value::Object(doc2));
            assert!(v2.is_valid(&enc2));
        }

        // Container literal inside incompatible `if`/`then` does not override valid `else`.
        let container_if = json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": {"type": "object", "required": ["x"], "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}},
                "b": {"type": "object", "required": ["x"], "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}}
            },
            "if": {"properties": {"a": {"const": {"x": "AQ=="}}}},
            "then": {"maxProperties": 1},
            "else": {"properties": {"b": {"const": {"x": "AQ=="}}}}
        });
        let cv = nushell_schema::validate::Schema::new(&container_if).unwrap();
        let cs = nushell_schema::shape_of(&container_if).unwrap();
        let cdoc = json!({"a": {"x": "AQ"}, "b": {"x": "AQ=="}});
        let cdec = decode_document(cdoc.clone(), &cs).unwrap();
        let cenc = encode_document(&cdec, &cs, &container_if).unwrap();
        assert_eq!(cenc, cdoc);
        assert!(cv.is_valid(&cenc));
    }

    #[test]
    fn contains_container_enums_preserve_absent_vs_explicit_null_round_trip() {
        // Re-review #9 blocker 2: `if.contains` + `else: false` and root/`allOf`/`oneOf`/`anyOf`
        // `contains` keep `{}` distinct from `{"x": null}` across decode and encode.
        for schema in [
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "if": {"contains": {"enum": [{}, {"x": null}]}},
                "else": false
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"enum": [{}, {"x": null}]}
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "allOf": [{"contains": {"enum": [{}, {"x": null}]}}]
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "oneOf": [{"contains": {"enum": [{}, {"x": null}]}}]
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"const": {"x": null}},
                "maxContains": 1
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.fills.is_empty(), "schema={schema}, fills={:?}", s.fills);
            let doc = json!([{}, {"x": null}]);
            let dec = decode_document(doc.clone(), &s).unwrap();
            let enc = encode_document(&dec, &s, &schema).unwrap();
            assert_eq!(enc, doc, "schema={schema}");
            assert!(v.is_valid(&enc), "schema={schema}");
        }

        // `contains: {"propertyNames": false}` must not suppress conversions on other items.
        let non_uncond = json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "contains": {"propertyNames": false}
        });
        let nv = nushell_schema::validate::Schema::new(&non_uncond).unwrap();
        let ns = nushell_schema::shape_of(&non_uncond).unwrap();
        let dec = decode_document(json!([{}, {"x": "AQ"}]), &ns).unwrap();
        let rows = dec.as_list().unwrap();
        assert_eq!(
            rows[1].as_record().unwrap()["x"].as_binary().unwrap(),
            &[1u8]
        );
        let enc = encode_document(&dec, &ns, &non_uncond).unwrap();
        assert_eq!(enc, json!([{}, {"x": "AQ"}]));
        assert!(nv.is_valid(&enc));
        assert!(decode_document(json!([{}, {"x": "!"}]), &ns).is_err());
    }

    #[test]
    fn alternate_wire_spellings_restore_nonmatching_negated_and_unique_constraints() {
        // Re-review #9 blocker 3: `contains: {"const": "AQ"}, maxContains: 1` restores padded
        // `"AQ=="` for excess matches.
        let max_contains_unpadded = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "contains": {"const": "AQ"},
            "maxContains": 1
        });
        let v1 = nushell_schema::validate::Schema::new(&max_contains_unpadded).unwrap();
        let s1 = nushell_schema::shape_of(&max_contains_unpadded).unwrap();
        for doc in [json!(["AQ", "AQ=="]), json!(["AQ", "AQ==", "AQ==", "AQ=="])] {
            let dec = decode_document(doc, &s1).unwrap();
            let enc = encode_document(&dec, &s1, &max_contains_unpadded).unwrap();
            assert!(v1.is_valid(&enc), "enc={enc}");
            assert_eq!(decode_document(enc, &s1).unwrap(), dec);
        }

        // `not: {"const": "AQ"}` on scalar and `not: {"contains": {"const": "AQ"}}` on array.
        let not_const = json!({
            "type": "string",
            "contentEncoding": "base64url",
            "not": {"const": "AQ"}
        });
        let v_not = nushell_schema::validate::Schema::new(&not_const).unwrap();
        let s_not = nushell_schema::shape_of(&not_const).unwrap();
        let dec_not = decode_document(json!("AQ=="), &s_not).unwrap();
        let enc_not = encode_document(&dec_not, &s_not, &not_const).unwrap();
        assert_eq!(enc_not, json!("AQ=="));
        assert!(v_not.is_valid(&enc_not));

        let not_contains = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "not": {"contains": {"const": "AQ"}}
        });
        let v_nc = nushell_schema::validate::Schema::new(&not_contains).unwrap();
        let s_nc = nushell_schema::shape_of(&not_contains).unwrap();
        let dec_nc = decode_document(json!(["AQ==", "AQ=="]), &s_nc).unwrap();
        let enc_nc = encode_document(&dec_nc, &s_nc, &not_contains).unwrap();
        assert_eq!(enc_nc, json!(["AQ==", "AQ=="]));
        assert!(v_nc.is_valid(&enc_nc));

        // `uniqueItems: true` with duplicate binary bytes (no `const`/`enum` literals at all).
        let unique_only = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "uniqueItems": true
        });
        let v_u = nushell_schema::validate::Schema::new(&unique_only).unwrap();
        let s_u = nushell_schema::shape_of(&unique_only).unwrap();
        for doc in [json!(["AQ", "AQ=="]), json!(["AQ", "AQ==", "Ag", "Ag=="])] {
            let dec = decode_document(doc, &s_u).unwrap();
            let enc = encode_document(&dec, &s_u, &unique_only).unwrap();
            assert!(v_u.is_valid(&enc), "enc={enc}");
            assert_eq!(decode_document(enc, &s_u).unwrap(), dec);
        }

        // `datetime` (`+00:00` vs `Z`) and `iso-duration` (`PT1M` vs `PT60S`) alternate spellings.
        let dt_max1 = json!({
            "type": "array",
            "items": {"type": "string", "format": "date-time"},
            "contains": {"const": "2024-01-01T00:00:00+00:00"},
            "maxContains": 1
        });
        let v_dt = nushell_schema::validate::Schema::new(&dt_max1).unwrap();
        let s_dt = nushell_schema::shape_of(&dt_max1).unwrap();
        let dec_dt = decode_document(
            json!(["2024-01-01T00:00:00+00:00", "2024-01-01T00:00:00Z"]),
            &s_dt,
        )
        .unwrap();
        let enc_dt = encode_document(&dec_dt, &s_dt, &dt_max1).unwrap();
        assert!(v_dt.is_valid(&enc_dt), "enc={enc_dt}");
        assert_eq!(decode_document(enc_dt, &s_dt).unwrap(), dec_dt);

        let dur_max1 = json!({
            "type": "array",
            "items": {"type": "string", "format": "duration"},
            "contains": {"const": "PT1M"},
            "maxContains": 1
        });
        let v_dur = nushell_schema::validate::Schema::new(&dur_max1).unwrap();
        let s_dur = nushell_schema::shape_of(&dur_max1).unwrap();
        let dec_dur = decode_document(json!(["PT1M", "PT60S"]), &s_dur).unwrap();
        let enc_dur = encode_document(&dec_dur, &s_dur, &dur_max1).unwrap();
        assert!(v_dur.is_valid(&enc_dur), "enc={enc_dur}");
        assert_eq!(decode_document(enc_dur, &s_dur).unwrap(), dec_dur);
    }

    #[test]
    fn contains_subset_selection_handles_unique_items_and_noncontiguous_subsets() {
        // Re-review #9 blocker 4: `uniqueItems: true` + `contains: {"enum": ["AQ==", "Ag=="]}` +
        // `minContains: 2, maxContains: 2` across grouped, reversed, and interleaved orders.
        let schema = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "uniqueItems": true,
            "contains": {"enum": ["AQ==", "Ag=="]},
            "minContains": 2,
            "maxContains": 2
        });
        let v = nushell_schema::validate::Schema::new(&schema).unwrap();
        let s = nushell_schema::shape_of(&schema).unwrap();
        for doc in [
            json!(["AQ==", "AQ", "Ag==", "Ag"]),
            json!(["Ag==", "Ag", "AQ==", "AQ"]),
            json!(["AQ==", "Ag==", "AQ", "Ag"]),
            json!(["Ag", "AQ", "Ag==", "AQ=="]),
        ] {
            let dec = decode_document(doc, &s).unwrap();
            let enc = encode_document(&dec, &s, &schema).unwrap();
            assert!(v.is_valid(&enc), "enc={enc}");
            assert_eq!(decode_document(enc, &s).unwrap(), dec);
        }

        // `uniqueItems: true` + `maxContains: 1` (both padded-match and unpadded-match variants,
        // including untouched duplicate pairs).
        for max1_schema in [
            json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "uniqueItems": true,
                "contains": {"const": "AQ"},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "uniqueItems": true,
                "contains": {"const": "AQ=="},
                "maxContains": 1
            }),
        ] {
            let v1 = nushell_schema::validate::Schema::new(&max1_schema).unwrap();
            let s1 = nushell_schema::shape_of(&max1_schema).unwrap();
            for doc in [
                json!(["AQ", "AQ=="]),
                json!(["AQ", "AQ==", "Ag", "Ag=="]),
                json!(["Ag==", "AQ", "Ag", "AQ=="]),
            ] {
                let dec = decode_document(doc, &s1).unwrap();
                let enc = encode_document(&dec, &s1, &max1_schema).unwrap();
                assert!(v1.is_valid(&enc), "schema={max1_schema}, enc={enc}");
                assert_eq!(decode_document(enc, &s1).unwrap(), dec);
            }
        }

        // `uniqueItems: true` + excess matches (`contains: {"enum": ["AQ", "Ag"]}`, `maxContains: 2`).
        let excess_unique = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "uniqueItems": true,
            "contains": {"enum": ["AQ", "Ag"]},
            "minContains": 2,
            "maxContains": 2
        });
        let ve = nushell_schema::validate::Schema::new(&excess_unique).unwrap();
        let se = nushell_schema::shape_of(&excess_unique).unwrap();
        let dec_e = decode_document(json!(["AQ", "AQ==", "Ag", "Ag=="]), &se).unwrap();
        let enc_e = encode_document(&dec_e, &se, &excess_unique).unwrap();
        assert!(ve.is_valid(&enc_e), "enc={enc_e}");
        assert_eq!(decode_document(enc_e, &se).unwrap(), dec_e);

        // Noncontiguous subset required without `uniqueItems` (conditional forbids index 1).
        let noncontig = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "if": {"prefixItems": [true, {"const": "AQ=="}]},
            "then": false,
            "contains": {"const": "AQ=="},
            "minContains": 2,
            "maxContains": 2
        });
        let vn = nushell_schema::validate::Schema::new(&noncontig).unwrap();
        let sn = nushell_schema::shape_of(&noncontig).unwrap();
        let dec_n = decode_document(json!(["AQ==", "AQ", "AQ==", "AQ"]), &sn).unwrap();
        let enc_n = encode_document(&dec_n, &sn, &noncontig).unwrap();
        assert!(vn.is_valid(&enc_n), "enc={enc_n}");
        assert_eq!(decode_document(enc_n, &sn).unwrap(), dec_n);

        // Object elements with `uniqueItems: true` + `contains` + `minContains: 2, maxContains: 2`.
        let obj_unique = json!({
            "type": "array",
            "items": {
                "type": "object",
                "required": ["x"],
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "uniqueItems": true,
            "contains": {"properties": {"x": {"enum": ["AQ==", "Ag=="]}}},
            "minContains": 2,
            "maxContains": 2
        });
        let vo = nushell_schema::validate::Schema::new(&obj_unique).unwrap();
        let so = nushell_schema::shape_of(&obj_unique).unwrap();
        let dec_o = decode_document(
            json!([{"x": "AQ=="}, {"x": "AQ"}, {"x": "Ag=="}, {"x": "Ag"}]),
            &so,
        )
        .unwrap();
        let enc_o = encode_document(&dec_o, &so, &obj_unique).unwrap();
        assert!(vo.is_valid(&enc_o), "enc={enc_o}");
        assert_eq!(decode_document(enc_o, &so).unwrap(), dec_o);
    }

    #[test]
    fn re_review_10_not_contains_preserves_absent_vs_null_in_both_orders() {
        // Re-review #10 blocker 1: `contains.not.enum` preserves BOTH `[{"x": null}, {}]` and
        // `[{}, {"x": null}]` identically without filling absent `x` with `null`.
        for schema in [
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"not": {"enum": [{"x": null}]}},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"required": ["x"]},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "uniqueItems": true
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.fills.is_empty(), "schema={schema}, fills={:?}", s.fills);
            for doc in [json!([{"x": null}, {}]), json!([{}, {"x": null}])] {
                let dec = decode_document(doc.clone(), &s).unwrap();
                let enc = encode_document(&dec, &s, &schema).unwrap();
                assert_eq!(enc, doc, "schema={schema}");
                assert!(v.is_valid(&enc), "schema={schema}");
            }
        }
    }

    #[test]
    fn re_review_10_wire_sensitive_many_to_one_strings_round_trip_losslessly_and_fast() {
        // Blocker 2a: `uniqueItems: true` + `contains: {"pattern": "Z$"}` on `date-time`.
        let dt_unique_contains = json!({
            "type": "array",
            "items": {"type": "string", "format": "date-time"},
            "uniqueItems": true,
            "contains": {"pattern": "Z$"}
        });
        let s = nushell_schema::shape_of(&dt_unique_contains).unwrap();
        assert_eq!(s.ty.0, "list<string>");
        assert!(s.conversions.is_empty());
        let doc = json!(["2024-01-01T00:00:00Z", "2024-01-01T00:00:00.000Z"]);
        let dec = decode_document(doc.clone(), &s).unwrap();
        let enc = encode_document(&dec, &s, &dt_unique_contains).unwrap();
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&dt_unique_contains)
                .unwrap()
                .is_valid(&enc)
        );

        // Blocker 2b: `uniqueItems: true` + `contains: {"pattern": "S$"}` on `duration`.
        let dur_unique_contains = json!({
            "type": "array",
            "items": {"type": "string", "format": "duration"},
            "uniqueItems": true,
            "contains": {"pattern": "S$"}
        });
        let s = nushell_schema::shape_of(&dur_unique_contains).unwrap();
        assert_eq!(s.ty.0, "list<string>");
        assert!(s.conversions.is_empty());
        let doc = json!(["PT60S", "PT1M0S"]);
        let dec = decode_document(doc.clone(), &s).unwrap();
        let enc = encode_document(&dec, &s, &dur_unique_contains).unwrap();
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&dur_unique_contains)
                .unwrap()
                .is_valid(&enc)
        );

        // Blocker 3a: `{"type":"string","format":"date-time","pattern":"\\.0Z$"}`.
        let dt_dot0z = json!({
            "type": "string",
            "format": "date-time",
            "pattern": "\\.0Z$"
        });
        let s = nushell_schema::shape_of(&dt_dot0z).unwrap();
        assert_eq!(s.ty.0, "string");
        assert!(s.conversions.is_empty());
        let doc = json!("2024-01-01T00:00:00.0Z");
        let dec = decode_document(doc.clone(), &s).unwrap();
        let enc = encode_document(&dec, &s, &dt_dot0z).unwrap();
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&dt_dot0z)
                .unwrap()
                .is_valid(&enc)
        );

        // Blocker 3b: 4-spelling `uniqueItems: true` duration array.
        let dur_unique = json!({
            "type": "array",
            "items": {"type": "string", "format": "duration"},
            "uniqueItems": true
        });
        let s = nushell_schema::shape_of(&dur_unique).unwrap();
        assert_eq!(s.ty.0, "list<string>");
        assert!(s.conversions.is_empty());
        let doc = json!(["PT1S", "PT0M1S", "P0DT1S", "PT0H0M1S"]);
        let dec = decode_document(doc.clone(), &s).unwrap();
        let enc = encode_document(&dec, &s, &dur_unique).unwrap();
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&dur_unique)
                .unwrap()
                .is_valid(&enc)
        );

        // Blocker 4: 12-element `base64url` + `contains: {"const": "AQ=="}, minContains: 6,
        // maxContains: 6, if: {anyOf: guards}, then: false`.
        let guards: Vec<serde_json::Value> = (0..6)
            .map(|idx| {
                let mut prefix = vec![json!(true); idx];
                prefix.push(json!({"const": "AQ=="}));
                json!({"prefixItems": prefix})
            })
            .collect();
        let b64_12 = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "contains": {"const": "AQ=="},
            "minContains": 6,
            "maxContains": 6,
            "if": {"anyOf": guards},
            "then": false
        });
        let s = nushell_schema::shape_of(&b64_12).unwrap();
        assert_eq!(s.ty.0, "list<string>");
        assert!(s.conversions.is_empty());
        let mut elems = vec![json!("AQ"); 6];
        elems.extend(vec![json!("AQ=="); 6]);
        let doc = serde_json::Value::Array(elems);
        let start = std::time::Instant::now();
        let dec = decode_document(doc.clone(), &s).unwrap();
        let enc = encode_document(&dec, &s, &b64_12).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&b64_12)
                .unwrap()
                .is_valid(&enc)
        );

        // Blocker 5: 32-element and 36-element `uniqueItems: true` + `contains: {"pattern": "Z$"}`
        // on `date-time` round-trip byte-for-byte in < 100ms!
        let s_dt = nushell_schema::shape_of(&dt_unique_contains).unwrap();
        let v_dt = nushell_schema::validate::Schema::new(&dt_unique_contains).unwrap();
        for count in [32usize, 36usize] {
            let mut items = Vec::with_capacity(count);
            for i in 0..count {
                let sec = i / 2;
                let stamp = if i % 2 == 0 {
                    format!("2024-01-01T00:00:{sec:02}Z")
                } else {
                    format!("2024-01-01T00:00:{sec:02}.000Z")
                };
                items.push(json!(stamp));
            }
            let doc = serde_json::Value::Array(items);
            let start = std::time::Instant::now();
            let dec = decode_document(doc.clone(), &s_dt).unwrap();
            let enc = encode_document(&dec, &s_dt, &dt_unique_contains).unwrap();
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_millis(100),
                "count={count} took {elapsed:?}"
            );
            assert_eq!(enc, doc);
            assert!(v_dt.is_valid(&enc));
        }
    }

    #[test]
    fn contains_subset_search_defense_in_depth_bounds_visited_states_and_forbid_guards() {
        // Direct Fix C defense-in-depth verification using manually constructed converted shapes:
        // 1. 12-element `if.anyOf` forbid-guard array solves immediately via forbid prioritization.
        let guards: Vec<serde_json::Value> = (0..6)
            .map(|idx| {
                let mut prefix = vec![json!(true); idx];
                prefix.push(json!({"const": "AQ=="}));
                json!({"prefixItems": prefix})
            })
            .collect();
        let b64_12 = json!({
            "type": "array",
            "items": {"type": "string", "contentEncoding": "base64url"},
            "contains": {"const": "AQ=="},
            "minContains": 6,
            "maxContains": 6,
            "if": {"anyOf": guards},
            "then": false
        });
        let forced_b64_list = nusage_model::Shape {
            ty: nusage_model::NuType("list<binary>".into()),
            fills: Vec::new(),
            conversions: vec![nusage_model::Conversion {
                path: Vec::new(),
                ty: "base64url".into(),
                unit: None,
                nullable: Vec::new(),
                tables: Vec::new(),
                steps: vec![nusage_model::Step::Each { from: 0 }],
            }],
        };
        let mut elems = vec![json!("AQ"); 6];
        elems.extend(vec![json!("AQ=="); 6]);
        let doc = serde_json::Value::Array(elems);
        let start = std::time::Instant::now();
        let dec = decode_document(doc.clone(), &forced_b64_list).unwrap();
        let enc = encode_document(&dec, &forced_b64_list, &b64_12).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_millis(250),
            "forced 12-element forbid-guard took {:?}",
            start.elapsed()
        );
        assert_eq!(enc, doc);
        assert!(
            nushell_schema::validate::Schema::new(&b64_12)
                .unwrap()
                .is_valid(&enc)
        );

        // 2. 36-element `uniqueItems: true` + `contains: {"pattern": "Z$"}` with forced `datetime`
        // conversion terminates strictly within visited-state bounds (no hang / >4s timeout).
        let dt_unique_contains = json!({
            "type": "array",
            "items": {"type": "string", "format": "date-time"},
            "uniqueItems": true,
            "contains": {"pattern": "Z$"},
            "minContains": 18,
            "maxContains": 18
        });
        let forced_dt_list = nusage_model::Shape {
            ty: nusage_model::NuType("list<datetime>".into()),
            fills: Vec::new(),
            conversions: vec![nusage_model::Conversion {
                path: Vec::new(),
                ty: "datetime".into(),
                unit: None,
                nullable: Vec::new(),
                tables: Vec::new(),
                steps: vec![nusage_model::Step::Each { from: 0 }],
            }],
        };
        let mut items = Vec::with_capacity(36);
        for i in 0..36 {
            let sec = i / 2;
            let stamp = if i % 2 == 0 {
                format!("2024-01-01T00:00:{sec:02}Z")
            } else {
                format!("2024-01-01T00:00:{sec:02}.000Z")
            };
            items.push(json!(stamp));
        }
        let doc36 = serde_json::Value::Array(items);
        let start = std::time::Instant::now();
        let dec36 = decode_document(doc36, &forced_dt_list).unwrap();
        let _enc36 = encode_document(&dec36, &forced_dt_list, &dt_unique_contains).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "forced 36-element contains search took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn re_review_11_blockers_round_trip_soundly() {
        // Blocker 1: `contains.not.properties.x: {type: string}`,
        // `contains.properties.x: {type: string}`, `contains.properties.x: false`, and
        // `contains.additionalProperties: false` preserve BOTH element orders.
        for schema in [
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"not": {"properties": {"x": {"type": "string"}}}},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"type": "string"}}},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": false}},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"additionalProperties": false},
                "maxContains": 1
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.fills.is_empty(), "schema={schema}, fills={:?}", s.fills);
            for doc in [json!([{"x": null}, {}]), json!([{}, {"x": null}])] {
                let dec = decode_document(doc.clone(), &s).unwrap();
                let enc = encode_document(&dec, &s, &schema).unwrap();
                assert_eq!(enc, doc, "schema={schema}");
                assert!(v.is_valid(&enc), "schema={schema}");
            }
        }

        // Blocker 2: `$anchor`, `$dynamicRef` (at root and under `contains`), and cross-resource
        // unresolved `$ref` preserve `.0Z` verbatim.
        for (schema, doc) in [
            (
                json!({
                    "$defs": {"p": {"$anchor": "ends", "pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "#ends"}
                }),
                json!(["2024-01-01T00:00:00.0Z"]),
            ),
            (
                json!({
                    "$defs": {"p": {"pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$dynamicRef": "#/$defs/p"}
                }),
                json!(["2024-01-01T00:00:00.0Z"]),
            ),
            (
                json!({
                    "$defs": {"p": {"$dynamicAnchor": "ends", "pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$dynamicRef": "#ends"}
                }),
                json!(["2024-01-01T00:00:00.0Z"]),
            ),
            (
                json!({
                    "$defs": {"p": {"pattern": "\\.0Z$"}},
                    "type": "string",
                    "format": "date-time",
                    "$dynamicRef": "#/$defs/p"
                }),
                json!("2024-01-01T00:00:00.0Z"),
            ),
            (
                json!({
                    "$id": "https://example.test/root",
                    "$defs": {"ext": {"$id": "https://example.test/ext", "pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "https://example.test/ext"}
                }),
                json!(["2024-01-01T00:00:00.0Z"]),
            ),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.conversions.is_empty(), "schema={schema}");
            let dec = decode_document(doc.clone(), &s).unwrap();
            let enc = encode_document(&dec, &s, &schema).unwrap();
            assert_eq!(enc, doc, "schema={schema}");
            assert!(v.is_valid(&enc), "schema={schema}");
        }

        // Blocker 3: fractional `type: "number"` `x-nu` under `uniqueItems: true` or fractional
        // `minimum`/`multipleOf` stays lossless `number`, while integer `x-nu` under
        // `uniqueItems: true` converts cleanly.
        for schema in [
            json!({
                "type": "array",
                "uniqueItems": true,
                "items": {"type": ["number", "null"], "x-nu": {"type": "filesize", "unit": "b"}}
            }),
            json!({
                "type": "array",
                "uniqueItems": true,
                "items": {"type": ["number", "null"], "x-nu": {"type": "duration", "unit": "ns"}}
            }),
            json!({
                "type": "array",
                "uniqueItems": true,
                "items": {"type": ["number", "null"], "x-nu": {"type": "datetime", "unit": "ns"}}
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.conversions.is_empty(), "schema={schema}");
            let doc = json!([1.1, 1.2, null]);
            let dec = decode_document(doc.clone(), &s).unwrap();
            let enc = encode_document(&dec, &s, &schema).unwrap();
            assert_eq!(enc, doc, "schema={schema}");
            assert!(v.is_valid(&enc), "schema={schema}");
        }

        let frac_min = json!({
            "type": "number",
            "minimum": 1.5,
            "x-nu": {"type": "filesize", "unit": "b"}
        });
        let s_fmin = nushell_schema::shape_of(&frac_min).unwrap();
        let dec_fmin = decode_document(json!(1.5), &s_fmin).unwrap();
        let enc_fmin = encode_document(&dec_fmin, &s_fmin, &frac_min).unwrap();
        assert_eq!(enc_fmin, json!(1.5));

        let mul_of = json!({
            "type": "number",
            "multipleOf": 0.1,
            "x-nu": {"type": "filesize", "unit": "b"}
        });
        let s_mul = nushell_schema::shape_of(&mul_of).unwrap();
        let dec_mul = decode_document(json!(1.1), &s_mul).unwrap();
        let enc_mul = encode_document(&dec_mul, &s_mul, &mul_of).unwrap();
        assert_eq!(enc_mul, json!(1.1));

        let unique_int = json!({
            "type": "array",
            "uniqueItems": true,
            "items": {"type": ["integer", "null"], "x-nu": {"type": "filesize", "unit": "b"}}
        });
        let v_int = nushell_schema::validate::Schema::new(&unique_int).unwrap();
        let s_int = nushell_schema::shape_of(&unique_int).unwrap();
        assert_eq!(s_int.conversions.len(), 1);
        let dec_int = decode_document(json!([1, 2, null]), &s_int).unwrap();
        let items = dec_int.as_list().unwrap();
        assert_eq!(items[0].as_filesize().unwrap().get(), 1);
        assert_eq!(items[1].as_filesize().unwrap().get(), 2);
        assert!(items[2].is_nothing());
        let enc_int = encode_document(&dec_int, &s_int, &unique_int).unwrap();
        assert_eq!(enc_int, json!([1, 2, null]));
        assert!(v_int.is_valid(&enc_int));
    }

    #[test]
    fn re_review_12_blockers_round_trip_soundly() {
        // Blocker 1: `if.required` + `then.maxProperties` + `else.required` (both alone and in
        // arrays), `dependentSchemas`, and unconditional `minProperties: 1, maxProperties: 1`
        // preserve `{"x": null}` and `{"y": null}` without collision.
        for schema in [
            json!({
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "if": {"required": ["x"]},
                "then": {"maxProperties": 1},
                "else": {"required": ["y"]}
            }),
            json!({
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "dependentSchemas": {
                    "x": {"maxProperties": 1},
                    "y": {"maxProperties": 1}
                }
            }),
            json!({
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "minProperties": 1,
                "maxProperties": 1
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.fills.is_empty(), "schema={schema}, fills={:?}", s.fills);
            let dec_x = decode_document(json!({"x": null}), &s).unwrap();
            let dec_y = decode_document(json!({"y": null}), &s).unwrap();
            assert_ne!(dec_x, dec_y, "schema={schema}");
            let enc_x = encode_document(&dec_x, &s, &schema).unwrap();
            let enc_y = encode_document(&dec_y, &s, &schema).unwrap();
            assert_eq!(enc_x, json!({"x": null}), "schema={schema}");
            assert_eq!(enc_y, json!({"y": null}), "schema={schema}");
            assert!(v.is_valid(&enc_x), "schema={schema}");
            assert!(v.is_valid(&enc_y), "schema={schema}");
        }

        let if_arr_schema = json!({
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
        });
        let v_if_arr = nushell_schema::validate::Schema::new(&if_arr_schema).unwrap();
        let s_if_arr = nushell_schema::shape_of(&if_arr_schema).unwrap();
        assert!(s_if_arr.fills.is_empty());
        for doc in [
            json!([{"x": null}, {"y": null}]),
            json!([{"y": null}, {"x": null}]),
        ] {
            let dec = decode_document(doc.clone(), &s_if_arr).unwrap();
            let enc = encode_document(&dec, &s_if_arr, &if_arr_schema).unwrap();
            assert_eq!(enc, doc);
            assert!(v_if_arr.is_valid(&enc));
        }

        // Blocker 2: exact integral JSON floats `[9007199254740971.0, 9007199254740970.0]` scale
        // via exact `i64` arithmetic for `filesize/kB`, `duration/us`, and `datetime/us` without
        // colliding at `9007199254740970496`.
        let big_fs_schema = json!({
            "type": "array",
            "uniqueItems": true,
            "items": {
                "type": ["integer", "null"],
                "x-nu": {"type": "filesize", "unit": "kB"}
            }
        });
        let v_big_fs = nushell_schema::validate::Schema::new(&big_fs_schema).unwrap();
        let s_big_fs = nushell_schema::shape_of(&big_fs_schema).unwrap();
        let dec_fs = decode_document(
            json!([
                9_007_199_254_740_971.0_f64,
                9_007_199_254_740_970.0_f64,
                null
            ]),
            &s_big_fs,
        )
        .unwrap();
        let fs_items = dec_fs.as_list().unwrap();
        assert_eq!(
            fs_items[0].as_filesize().unwrap().get(),
            9_007_199_254_740_971_000
        );
        assert_eq!(
            fs_items[1].as_filesize().unwrap().get(),
            9_007_199_254_740_970_000
        );
        assert!(fs_items[2].is_nothing());
        let enc_fs = encode_document(&dec_fs, &s_big_fs, &big_fs_schema).unwrap();
        assert_eq!(
            enc_fs,
            json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
        );
        assert!(v_big_fs.is_valid(&enc_fs));

        let big_dur_schema = json!({
            "type": "array",
            "uniqueItems": true,
            "items": {
                "type": ["integer", "null"],
                "x-nu": {"type": "duration", "unit": "us"}
            }
        });
        let v_big_dur = nushell_schema::validate::Schema::new(&big_dur_schema).unwrap();
        let s_big_dur = nushell_schema::shape_of(&big_dur_schema).unwrap();
        let dec_dur = decode_document(
            json!([
                9_007_199_254_740_971.0_f64,
                9_007_199_254_740_970.0_f64,
                null
            ]),
            &s_big_dur,
        )
        .unwrap();
        let dur_items = dec_dur.as_list().unwrap();
        assert_eq!(
            dur_items[0].as_duration().unwrap(),
            9_007_199_254_740_971_000
        );
        assert_eq!(
            dur_items[1].as_duration().unwrap(),
            9_007_199_254_740_970_000
        );
        assert!(dur_items[2].is_nothing());
        let enc_dur = encode_document(&dec_dur, &s_big_dur, &big_dur_schema).unwrap();
        assert_eq!(
            enc_dur,
            json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
        );
        assert!(v_big_dur.is_valid(&enc_dur));

        let big_dt_schema = json!({
            "type": "array",
            "uniqueItems": true,
            "items": {
                "type": ["integer", "null"],
                "x-nu": {"type": "datetime", "unit": "us"}
            }
        });
        let v_big_dt = nushell_schema::validate::Schema::new(&big_dt_schema).unwrap();
        let s_big_dt = nushell_schema::shape_of(&big_dt_schema).unwrap();
        let dec_dt = decode_document(
            json!([
                9_007_199_254_740_971.0_f64,
                9_007_199_254_740_970.0_f64,
                null
            ]),
            &s_big_dt,
        )
        .unwrap();
        let dt_items = dec_dt.as_list().unwrap();
        assert_eq!(
            dt_items[0].as_date().unwrap().to_rfc3339(),
            "2255-06-05T23:47:34.740971+00:00"
        );
        assert_eq!(
            dt_items[1].as_date().unwrap().to_rfc3339(),
            "2255-06-05T23:47:34.740970+00:00"
        );
        assert!(dt_items[2].is_nothing());
        let enc_dt = encode_document(&dec_dt, &s_big_dt, &big_dt_schema).unwrap();
        assert_eq!(
            enc_dt,
            json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64, null])
        );
        assert!(v_big_dt.is_valid(&enc_dt));

        // Blocker 2b: `type: "number"` `x-nu` with `minimum: 9007199254740971` stays lossless
        // `number` without quantization.
        let num_min_big = json!({
            "type": "number",
            "minimum": 9_007_199_254_740_971_i64,
            "x-nu": {"type": "filesize", "unit": "kB"}
        });
        let v_nmb = nushell_schema::validate::Schema::new(&num_min_big).unwrap();
        let s_nmb = nushell_schema::shape_of(&num_min_big).unwrap();
        assert_eq!(s_nmb.ty.0, "number");
        assert!(s_nmb.conversions.is_empty());
        let dec_nmb = decode_document(json!(9_007_199_254_740_971.0_f64), &s_nmb).unwrap();
        let enc_nmb = encode_document(&dec_nmb, &s_nmb, &num_min_big).unwrap();
        assert!(v_nmb.is_valid(&enc_nmb));

        // Blocker 3: `contains: {"format": "hostname"}` (direct and via `$ref: "#ends"`) keeps
        // `["AQ", "AQ=="]` and `["AQ==", "AQ"]` lossless, and multi-format `allOf` keeps plain
        // `string` without falsely erroring.
        for schema in [
            json!({
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "contains": {"format": "hostname"},
                "maxContains": 1
            }),
            json!({
                "$defs": {"h": {"$anchor": "ends", "format": "hostname"}},
                "type": "array",
                "items": {"type": "string", "contentEncoding": "base64url"},
                "contains": {"$ref": "#ends"},
                "maxContains": 1
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert_eq!(s.ty.0, "list<string>");
            assert!(s.conversions.is_empty());
            for doc in [json!(["AQ", "AQ=="]), json!(["AQ==", "AQ"])] {
                let dec = decode_document(doc.clone(), &s).unwrap();
                let enc = encode_document(&dec, &s, &schema).unwrap();
                assert_eq!(enc, doc, "schema={schema}");
                assert!(v.is_valid(&enc), "schema={schema}");
            }
        }

        let dt_idn = json!({
            "type": "string",
            "format": "date-time",
            "allOf": [{"format": "idn-hostname"}]
        });
        let v_dt_idn = nushell_schema::validate::Schema::new(&dt_idn).unwrap();
        let s_dt_idn = nushell_schema::shape_of(&dt_idn).unwrap();
        assert_eq!(s_dt_idn.ty.0, "string");
        assert!(s_dt_idn.conversions.is_empty());
        let dec_dt_idn = decode_document(json!("2024-01-01T00:00:00Z"), &s_dt_idn).unwrap();
        let enc_dt_idn = encode_document(&dec_dt_idn, &s_dt_idn, &dt_idn).unwrap();
        assert_eq!(enc_dt_idn, json!("2024-01-01T00:00:00Z"));
        assert!(v_dt_idn.is_valid(&enc_dt_idn));

        let dur_host = json!({
            "type": "string",
            "format": "duration",
            "allOf": [{"format": "hostname"}]
        });
        let v_dur_host = nushell_schema::validate::Schema::new(&dur_host).unwrap();
        let s_dur_host = nushell_schema::shape_of(&dur_host).unwrap();
        assert_eq!(s_dur_host.ty.0, "string");
        assert!(s_dur_host.conversions.is_empty());
        let dec_dh = decode_document(json!("PT1S"), &s_dur_host).unwrap();
        let enc_dh = encode_document(&dec_dh, &s_dur_host, &dur_host).unwrap();
        assert_eq!(enc_dh, json!("PT1S"));
        assert!(v_dur_host.is_valid(&enc_dh));
    }

    #[test]
    fn re_review_13_blockers_round_trip_soundly() {
        // Blocker 1: `contains.enum: [{}, {"x": "s"}]` and `contains.const: {}` preserve both
        // `[{}, {"x": null}]` and `[{"x": null}, {}]` distinctly without synthetic `null` collapse.
        for schema in [
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"enum": [{}, {"x": "s"}]},
                "maxContains": 1
            }),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"const": {}},
                "maxContains": 1
            }),
        ] {
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(s.fills.is_empty(), "schema={schema}, fills={:?}", s.fills);
            let dec_a = decode_document(json!([{}, {"x": null}]), &s).unwrap();
            let dec_b = decode_document(json!([{"x": null}, {}]), &s).unwrap();
            assert_ne!(dec_a, dec_b, "schema={schema}");
            let enc_a = encode_document(&dec_a, &s, &schema).unwrap();
            let enc_b = encode_document(&dec_b, &s, &schema).unwrap();
            assert_eq!(enc_a, json!([{}, {"x": null}]), "schema={schema}");
            assert_eq!(enc_b, json!([{"x": null}, {}]), "schema={schema}");
            assert!(v.is_valid(&enc_a), "schema={schema}");
            assert!(v.is_valid(&enc_b), "schema={schema}");
        }

        // Blocker 2: out-of-range floats (unscaled `>= 2^63` or `< -2^63`, and scaled overflows)
        // are rejected with an overflow error instead of saturating to `i64::MAX`/`i64::MIN`,
        // while exact `i64::MIN` (`-9223372036854775808.0` and `-9223372036854775808`) and
        // `9223372036854774784.0` convert cleanly for `unit: "ns"` / `"b"`.
        for (ty, unit) in [("duration", "ns"), ("filesize", "b"), ("datetime", "ns")] {
            let schema = json!({
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "integer",
                    "x-nu": {"type": ty, "unit": unit}
                }
            });
            let s = nushell_schema::shape_of(&schema).unwrap();
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();

            // `9223372036854775808.0` (`2^63`) MUST be rejected, not saturated to `i64::MAX`.
            let err_hi = decode_document(json!([9_223_372_036_854_775_808.0_f64, i64::MAX]), &s)
                .unwrap_err();
            assert!(
                err_hi.contains("overflow"),
                "{ty}/{unit} expected overflow error, got: {err_hi}"
            );

            // `-9223372036854777856.0` (`-2^63 - 2048`) MUST be rejected.
            let err_lo =
                decode_document(json!([-9_223_372_036_854_777_856.0_f64]), &s).unwrap_err();
            assert!(
                err_lo.contains("overflow"),
                "{ty}/{unit} expected overflow error, got: {err_lo}"
            );

            // `-9223372036854775808.0` (float at `-2^63`, indistinguishable from `-2^63 - 1` after
            // IEEE-754 parsing) MUST be rejected, while exact integer `i64::MIN` and `i64::MAX`
            // succeed and round-trip cleanly.
            let err_min_float =
                decode_document(json!([-9_223_372_036_854_775_808.0_f64, i64::MAX]), &s)
                    .unwrap_err();
            assert!(
                err_min_float.contains("overflow"),
                "{ty}/{unit} expected overflow/precision error, got: {err_min_float}"
            );
            let dec_min = decode_document(json!([i64::MIN, i64::MAX]), &s).unwrap();
            let items = dec_min.as_list().unwrap();
            match ty {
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
            let enc_min = encode_document(&dec_min, &s, &schema).unwrap();
            assert_eq!(enc_min, json!([i64::MIN, i64::MAX]));
            assert!(v.is_valid(&enc_min));
        }

        // Scaled integral and fractional float overflows MUST also reject instead of saturating.
        let ms_dur_schema = json!({
            "type": "number",
            "x-nu": {"type": "duration", "unit": "ms"}
        });
        let s_ms = nushell_schema::shape_of(&ms_dur_schema).unwrap();
        assert!(decode_document(json!(9_223_372_036_854_775.0_f64), &s_ms).is_err());
        assert!(decode_document(json!(9_223_372_036_854.775_f64), &s_ms).is_err());
        assert!(decode_document(json!(-9_223_372_036_854.777_f64), &s_ms).is_err());
        assert_eq!(
            decode_document(json!(1.5_f64), &s_ms)
                .unwrap()
                .as_duration()
                .unwrap(),
            1_500_000
        );

        let kb_fs_schema = json!({
            "type": "number",
            "x-nu": {"type": "filesize", "unit": "kB"}
        });
        let s_kb = nushell_schema::shape_of(&kb_fs_schema).unwrap();
        assert!(decode_document(json!(9_223_372_036_854_776.0_f64), &s_kb).is_err());
        assert_eq!(
            decode_document(json!(1.5_f64), &s_kb)
                .unwrap()
                .as_filesize()
                .unwrap()
                .get(),
            1_500
        );

        // Blocker 3: integer-only `x-nu` schemas reject non-exact multiples instead of rounding via
        // `f64` into an integral in-bounds float; exact multiples encode as exact JSON integers so
        // `maximum` is enforced; `type: "number"` still preserves fractional division.
        let fs_max_schema = json!({
            "type": "array",
            "items": {
                "type": ["integer", "null"],
                "maximum": 9_007_199_254_740_970_i64,
                "x-nu": {"type": "filesize", "unit": "kB"}
            }
        });
        let v_fs_max = nushell_schema::validate::Schema::new(&fs_max_schema).unwrap();
        let s_fs_max = nushell_schema::shape_of(&fs_max_schema).unwrap();
        let non_exact_fs = Value::list(
            vec![
                Value::test_filesize(9_007_199_254_740_971_001_i64),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert!(encode_document(&non_exact_fs, &s_fs_max, &fs_max_schema).is_err());
        let over_max_fs = Value::list(
            vec![
                Value::test_filesize(9_007_199_254_740_971_000_i64),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_over_fs = encode_document(&over_max_fs, &s_fs_max, &fs_max_schema).unwrap();
        assert_eq!(enc_over_fs, json!([9_007_199_254_740_971_i64, null]));
        assert!(!v_fs_max.is_valid(&enc_over_fs));
        let in_bounds_fs = Value::list(
            vec![
                Value::test_filesize(9_007_199_254_740_970_000_i64),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_ok_fs = encode_document(&in_bounds_fs, &s_fs_max, &fs_max_schema).unwrap();
        assert_eq!(enc_ok_fs, json!([9_007_199_254_740_970_i64, null]));
        assert!(v_fs_max.is_valid(&enc_ok_fs));

        // Equivalent `duration/us` probe.
        let dur_max_schema = json!({
            "type": "array",
            "items": {
                "type": ["integer", "null"],
                "maximum": 9_007_199_254_740_970_i64,
                "x-nu": {"type": "duration", "unit": "us"}
            }
        });
        let v_dur_max = nushell_schema::validate::Schema::new(&dur_max_schema).unwrap();
        let s_dur_max = nushell_schema::shape_of(&dur_max_schema).unwrap();
        let non_exact_dur = Value::list(
            vec![
                Value::duration(9_007_199_254_740_971_001, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert!(encode_document(&non_exact_dur, &s_dur_max, &dur_max_schema).is_err());
        let over_max_dur = Value::list(
            vec![
                Value::duration(9_007_199_254_740_971_000, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_over_dur = encode_document(&over_max_dur, &s_dur_max, &dur_max_schema).unwrap();
        assert_eq!(enc_over_dur, json!([9_007_199_254_740_971_i64, null]));
        assert!(!v_dur_max.is_valid(&enc_over_dur));
        let in_bounds_dur = Value::list(
            vec![
                Value::duration(9_007_199_254_740_970_000, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_ok_dur = encode_document(&in_bounds_dur, &s_dur_max, &dur_max_schema).unwrap();
        assert_eq!(enc_ok_dur, json!([9_007_199_254_740_970_i64, null]));
        assert!(v_dur_max.is_valid(&enc_ok_dur));

        // Equivalent `datetime/us` probe.
        let dt_max_schema = json!({
            "type": "array",
            "items": {
                "type": ["integer", "null"],
                "maximum": 9_007_199_254_740_970_i64,
                "x-nu": {"type": "datetime", "unit": "us"}
            }
        });
        let v_dt_max = nushell_schema::validate::Schema::new(&dt_max_schema).unwrap();
        let s_dt_max = nushell_schema::shape_of(&dt_max_schema).unwrap();
        let non_exact_dt = Value::list(
            vec![
                Value::date(
                    "2255-06-05T23:47:34.740971001+00:00".parse().unwrap(),
                    Span::test_data(),
                ),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert!(encode_document(&non_exact_dt, &s_dt_max, &dt_max_schema).is_err());
        let over_max_dt = Value::list(
            vec![
                Value::date(
                    "2255-06-05T23:47:34.740971+00:00".parse().unwrap(),
                    Span::test_data(),
                ),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_over_dt = encode_document(&over_max_dt, &s_dt_max, &dt_max_schema).unwrap();
        assert_eq!(enc_over_dt, json!([9_007_199_254_740_971_i64, null]));
        assert!(!v_dt_max.is_valid(&enc_over_dt));
        let in_bounds_dt = Value::list(
            vec![
                Value::date(
                    "2255-06-05T23:47:34.740970+00:00".parse().unwrap(),
                    Span::test_data(),
                ),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        let enc_ok_dt = encode_document(&in_bounds_dt, &s_dt_max, &dt_max_schema).unwrap();
        assert_eq!(enc_ok_dt, json!([9_007_199_254_740_970_i64, null]));
        assert!(v_dt_max.is_valid(&enc_ok_dt));

        // `type: "number"` with integer `const` also rejects precision-losing native values.
        let num_const_schema = json!({
            "type": "number",
            "const": 9_007_199_254_740_970_i64,
            "x-nu": {"type": "filesize", "unit": "kB"}
        });
        let s_num_const = nushell_schema::shape_of(&num_const_schema).unwrap();
        assert!(
            encode_document(
                &Value::test_filesize(9_007_199_254_740_971_001_i64),
                &s_num_const,
                &num_const_schema,
            )
            .is_err()
        );
        assert_eq!(
            encode_document(
                &Value::test_filesize(9_007_199_254_740_970_000_i64),
                &s_num_const,
                &num_const_schema,
            )
            .unwrap(),
            json!(9_007_199_254_740_970_i64)
        );

        // Discriminated `oneOf` with an integer-only branch and a `type: "number"` branch enforces
        // exact integer multiples on the integer branch while preserving fractional floats on the
        // number branch.
        let disc_int_num = json!({
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "size"],
                    "properties": {
                        "kind": {"const": "int"},
                        "size": {
                            "type": "integer",
                            "maximum": 9_007_199_254_740_970_i64,
                            "x-nu": {"type": "filesize", "unit": "kB"}
                        }
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "size"],
                    "properties": {
                        "kind": {"const": "num"},
                        "size": {
                            "type": "number",
                            "x-nu": {"type": "filesize", "unit": "kB"}
                        }
                    }
                }
            ]
        });
        let s_disc = nushell_schema::shape_of(&disc_int_num).unwrap();
        let bad_disc = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("int"),
            "size" => Value::test_filesize(9_007_199_254_740_971_001_i64),
        });
        assert!(encode_document(&bad_disc, &s_disc, &disc_int_num).is_err());
        let ok_disc_num = Value::test_record(nu_protocol::record! {
            "kind" => Value::test_string("num"),
            "size" => Value::test_filesize(1_500),
        });
        assert_eq!(
            encode_document(&ok_disc_num, &s_disc, &disc_int_num).unwrap(),
            json!({"kind": "num", "size": 1.5})
        );

        // `type: "number"` fractional controls still preserve float division.
        let num_fs_schema = json!({
            "type": "array",
            "items": {"type": ["number", "null"], "x-nu": {"type": "filesize", "unit": "kB"}}
        });
        let s_num_fs = nushell_schema::shape_of(&num_fs_schema).unwrap();
        let frac_fs = Value::list(
            vec![
                Value::test_filesize(1_500),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert_eq!(
            encode_document(&frac_fs, &s_num_fs, &num_fs_schema).unwrap(),
            json!([1.5, null])
        );

        let num_dur_schema = json!({
            "type": "array",
            "items": {"type": ["number", "null"], "x-nu": {"type": "duration", "unit": "ms"}}
        });
        let s_num_dur = nushell_schema::shape_of(&num_dur_schema).unwrap();
        let frac_dur = Value::list(
            vec![
                Value::duration(1_500_000, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert_eq!(
            encode_document(&frac_dur, &s_num_dur, &num_dur_schema).unwrap(),
            json!([1.5, null])
        );
    }

    #[test]
    fn re_review_14_blockers_round_trip_soundly() {
        // Blocker 1: floats with |f| >= 2^53 (including `-9223372036854775809`,
        // `-9223372036854775809.0`, `9007199254740993.0`, `-9007199254740993.0`,
        // `9007199254740992.0`, `-9007199254740992.0`, `9223372036854775808`) reject cleanly,
        // while exact `i64` integers (including `i64::MIN`, `i64::MAX`, `9007199254740992`) and
        // exact floats strictly inside `(-2^53, 2^53)` (`9007199254740971.0`, `9007199254740970.0`)
        // decode and round-trip identically.
        for (ty, unit) in [("duration", "ns"), ("filesize", "b"), ("datetime", "ns")] {
            let schema = json!({
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "integer",
                    "x-nu": {"type": ty, "unit": unit}
                }
            });
            let s = nushell_schema::shape_of(&schema).unwrap();
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();

            for raw_bad in [
                "[-9223372036854775809, 9223372036854775807]",
                "[-9223372036854775809.0, 9223372036854775807]",
                "[9007199254740993.0, 9007199254740992]",
                "[9007199254740993.0]",
                "[-9007199254740993.0]",
                "[9007199254740992.0]",
                "[-9007199254740992.0]",
                "[9223372036854775808]",
            ] {
                let doc: serde_json::Value = serde_json::from_str(raw_bad).unwrap();
                assert!(
                    decode_document(doc, &s).is_err(),
                    "{ty}/{unit} should reject {raw_bad}"
                );
            }

            let ok_int_doc: serde_json::Value =
                serde_json::from_str("[-9223372036854775808, 9223372036854775807]").unwrap();
            let dec_int = decode_document(ok_int_doc.clone(), &s).unwrap();
            let enc_int = encode_document(&dec_int, &s, &schema).unwrap();
            assert_eq!(enc_int, ok_int_doc);
            assert!(v.is_valid(&enc_int));

            let ok_float_doc: serde_json::Value =
                serde_json::from_str("[9007199254740971.0, 9007199254740970.0]").unwrap();
            let dec_float = decode_document(ok_float_doc, &s).unwrap();
            let items = dec_float.as_list().unwrap();
            match ty {
                "duration" => {
                    assert_eq!(items[0].as_duration().unwrap(), 9_007_199_254_740_971);
                    assert_eq!(items[1].as_duration().unwrap(), 9_007_199_254_740_970);
                }
                "filesize" => {
                    assert_eq!(items[0].as_filesize().unwrap().get(), 9_007_199_254_740_971);
                    assert_eq!(items[1].as_filesize().unwrap().get(), 9_007_199_254_740_970);
                }
                "datetime" => {
                    assert_eq!(
                        items[0].as_date().unwrap().timestamp_nanos_opt().unwrap(),
                        9_007_199_254_740_971
                    );
                    assert_eq!(
                        items[1].as_date().unwrap().timestamp_nanos_opt().unwrap(),
                        9_007_199_254_740_970
                    );
                }
                _ => unreachable!(),
            }
            let enc_float = encode_document(&dec_float, &s, &schema).unwrap();
            assert_eq!(
                enc_float,
                json!([9_007_199_254_740_971_i64, 9_007_199_254_740_970_i64])
            );
            assert!(v.is_valid(&enc_float));
        }

        // Blocker 2: enclosing array `enum`, array `const`, and object `const` cannot be bypassed
        // by lossy `f64` division on `type: ["number", "null"]` `x-nu` leaves (`filesize`,
        // `duration`, `datetime`), while exact fractional encodings (`1.5sec`, `1.25kB`, `1.001kB`)
        // still succeed.
        let fs_arr_enum = json!({
            "type": "array",
            "items": {
                "type": ["number", "null"],
                "x-nu": {"type": "filesize", "unit": "kB"}
            },
            "enum": [[9_007_199_254_740_970_i64, null]]
        });
        let s_fs_enum = nushell_schema::shape_of(&fs_arr_enum).unwrap();
        let bad_fs = Value::list(
            vec![
                Value::test_filesize(9_007_199_254_740_971_001_i64),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert!(encode_document(&bad_fs, &s_fs_enum, &fs_arr_enum).is_err());
        let ok_fs = Value::list(
            vec![
                Value::test_filesize(9_007_199_254_740_970_000_i64),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert_eq!(
            encode_document(&ok_fs, &s_fs_enum, &fs_arr_enum).unwrap(),
            json!([9_007_199_254_740_970_i64, null])
        );

        let dur_arr_const = json!({
            "type": "array",
            "items": {
                "type": ["number", "null"],
                "x-nu": {"type": "duration", "unit": "us"}
            },
            "const": [9_007_199_254_740_970_i64, null]
        });
        let s_dur_const = nushell_schema::shape_of(&dur_arr_const).unwrap();
        let bad_dur = Value::list(
            vec![
                Value::duration(9_007_199_254_740_971_001_i64, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert!(encode_document(&bad_dur, &s_dur_const, &dur_arr_const).is_err());
        let ok_dur = Value::list(
            vec![
                Value::duration(9_007_199_254_740_970_000_i64, Span::test_data()),
                Value::nothing(Span::test_data()),
            ],
            Span::test_data(),
        );
        assert_eq!(
            encode_document(&ok_dur, &s_dur_const, &dur_arr_const).unwrap(),
            json!([9_007_199_254_740_970_i64, null])
        );

        let dt_obj_const = json!({
            "type": "object",
            "required": ["at"],
            "properties": {
                "at": {
                    "type": ["number", "null"],
                    "x-nu": {"type": "datetime", "unit": "us"}
                }
            },
            "const": {"at": 9_007_199_254_740_970_i64}
        });
        let s_dt_const = nushell_schema::shape_of(&dt_obj_const).unwrap();
        let bad_dt = Value::test_record(nu_protocol::record! {
            "at" => Value::date(
                "2255-06-05T23:47:34.740971001+00:00".parse().unwrap(),
                Span::test_data(),
            ),
        });
        assert!(encode_document(&bad_dt, &s_dt_const, &dt_obj_const).is_err());
        let ok_dt = Value::test_record(nu_protocol::record! {
            "at" => Value::date(
                "2255-06-05T23:47:34.740970+00:00".parse().unwrap(),
                Span::test_data(),
            ),
        });
        assert_eq!(
            encode_document(&ok_dt, &s_dt_const, &dt_obj_const).unwrap(),
            json!({"at": 9_007_199_254_740_970_i64})
        );

        // Exact fractional controls (`1500ms/sec`, `1250b/kB`, `1001b/kB`) still succeed.
        let sec_schema = json!({"type": "number", "x-nu": {"type": "duration", "unit": "sec"}});
        let s_sec = nushell_schema::shape_of(&sec_schema).unwrap();
        assert_eq!(
            encode_document(
                &Value::duration(1_500_000_000, Span::test_data()),
                &s_sec,
                &sec_schema
            )
            .unwrap(),
            json!(1.5)
        );
        let kb_schema = json!({"type": "number", "x-nu": {"type": "filesize", "unit": "kB"}});
        let s_kb = nushell_schema::shape_of(&kb_schema).unwrap();
        assert_eq!(
            encode_document(&Value::test_filesize(1_250), &s_kb, &kb_schema).unwrap(),
            json!(1.25)
        );
        assert_eq!(
            encode_document(&Value::test_filesize(1_001), &s_kb, &kb_schema).unwrap(),
            json!(1.001)
        );

        // Blocker 3: untyped container schemas leave scalars untouched and convert matching
        // containers cleanly on both decode and encode.
        for schema in [
            json!({"items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}),
            json!({"prefixItems": [{"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}]}),
            json!({"additionalProperties": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}),
            json!({"properties": {"a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}, "opt": {"type": "string"}}}),
        ] {
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert_eq!(decode_document(json!(42), &s).unwrap(), Value::test_int(42));
            assert_eq!(
                decode_document(json!("ok"), &s).unwrap(),
                Value::test_string("ok")
            );
            assert_eq!(
                encode_document(&Value::test_int(42), &s, &schema).unwrap(),
                json!(42)
            );
            assert_eq!(
                encode_document(&Value::test_string("ok"), &s, &schema).unwrap(),
                json!("ok")
            );
        }
        let nested = json!({
            "type": "object",
            "required": ["v"],
            "properties": {
                "v": {"items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
            }
        });
        let s_nested = nushell_schema::shape_of(&nested).unwrap();
        let dec_scalar = decode_document(json!({"v": 42}), &s_nested).unwrap();
        assert_eq!(dec_scalar.as_record().unwrap()["v"], Value::test_int(42));
        let dec_list = decode_document(json!({"v": [42]}), &s_nested).unwrap();
        assert_eq!(
            dec_list.as_record().unwrap()["v"].as_list().unwrap()[0]
                .as_duration()
                .unwrap(),
            42_000_000
        );
    }

    #[test]
    fn re_review_15_blockers_adjacent_float_untyped_object_and_leap_seconds() {
        // Blocker 1: exact native durations and datetimes whose nearest float quotient truncates
        // on decode (`1001ms` / `sec`, `-1001ms` / `sec`, `1001ns` / `us`, `-1001ns` / `us`, and
        // matching `datetime/us` values) recover exact round-trip via adjacent representable
        // floats (`next_up` / `next_down`), while genuinely unrepresentable values STILL reject.
        let dur_sec = json!({"type": "number", "x-nu": {"type": "duration", "unit": "sec"}});
        let s_dur_sec = nushell_schema::shape_of(&dur_sec).unwrap();
        for ns in [1_001_000_000_i64, -1_001_000_000_i64, 1_i64, -1_i64] {
            let native = Value::duration(ns, Span::test_data());
            let encoded = encode_document(&native, &s_dur_sec, &dur_sec).unwrap();
            let decoded = decode_document(encoded, &s_dur_sec).unwrap();
            assert_eq!(decoded.as_duration().unwrap(), ns, "duration/sec {ns}");
        }

        let dur_us = json!({"type": "number", "x-nu": {"type": "duration", "unit": "us"}});
        let s_dur_us = nushell_schema::shape_of(&dur_us).unwrap();
        for ns in [1_001_i64, -1_001_i64] {
            let native = Value::duration(ns, Span::test_data());
            let encoded = encode_document(&native, &s_dur_us, &dur_us).unwrap();
            let decoded = decode_document(encoded, &s_dur_us).unwrap();
            assert_eq!(decoded.as_duration().unwrap(), ns, "duration/us {ns}");
        }

        let dt_us = json!({"type": "number", "x-nu": {"type": "datetime", "unit": "us"}});
        let s_dt_us = nushell_schema::shape_of(&dt_us).unwrap();
        for rfc in [
            "1970-01-01T00:00:00.000001001+00:00",
            "1969-12-31T23:59:59.999998999+00:00",
        ] {
            let native = Value::date(rfc.parse().unwrap(), Span::test_data());
            let encoded = encode_document(&native, &s_dt_us, &dt_us).unwrap();
            let decoded = decode_document(encoded, &s_dt_us).unwrap();
            assert_eq!(decoded.as_date().unwrap().to_rfc3339(), rfc);
        }

        // Genuinely unrepresentable values (`|q| ~ 9e15`, ULP >= 1) STILL reject precision loss.
        let fs_kb = json!({"type": "number", "x-nu": {"type": "filesize", "unit": "kB"}});
        let s_fs_kb = nushell_schema::shape_of(&fs_kb).unwrap();
        assert!(
            encode_document(
                &Value::test_filesize(9_007_199_254_740_971_001_i64),
                &s_fs_kb,
                &fs_kb
            )
            .is_err()
        );
        assert!(
            encode_document(
                &Value::duration(9_007_199_254_740_971_001_i64, Span::test_data()),
                &s_dur_us,
                &dur_us
            )
            .is_err()
        );
        assert!(
            encode_document(
                &Value::date(
                    "2255-06-05T23:47:34.740971001+00:00".parse().unwrap(),
                    Span::test_data()
                ),
                &s_dt_us,
                &dt_us
            )
            .is_err()
        );

        // Blocker 2: untyped schemas with contradictory object constraints keep `42`, `[42]`, and
        // `null` viable on both decode and encode, including inside `oneOf` / `anyOf`.
        for (schema, accepts_null) in [
            (
                json!({
                    "required": ["a"],
                    "additionalProperties": false,
                    "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                }),
                true,
            ),
            (
                json!({
                    "required": ["a"],
                    "properties": {"a": false},
                    "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                }),
                true,
            ),
            (
                json!({
                    "oneOf": [
                        {
                            "required": ["a"],
                            "additionalProperties": false,
                            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                        },
                        {"type": "null"}
                    ]
                }),
                false, // `null` matches both `oneOf` branches under JSON Schema
            ),
            (
                json!({
                    "oneOf": [
                        {
                            "required": ["a"],
                            "properties": {"a": false},
                            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                        },
                        {"type": "null"}
                    ]
                }),
                false,
            ),
            (
                json!({
                    "anyOf": [
                        {
                            "required": ["a"],
                            "additionalProperties": false,
                            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                        },
                        {"type": "null"}
                    ]
                }),
                true,
            ),
            (
                json!({
                    "oneOf": [
                        {
                            "not": {"type": "null"},
                            "required": ["a"],
                            "additionalProperties": false,
                            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                        },
                        {"type": "null"}
                    ]
                }),
                true,
            ),
        ] {
            let s = nushell_schema::shape_of(&schema).unwrap();
            let v = nushell_schema::validate::Schema::new(&schema).unwrap();

            assert_eq!(decode_document(json!(42), &s).unwrap(), Value::test_int(42));
            let enc_42 = encode_document(&Value::test_int(42), &s, &schema).unwrap();
            assert_eq!(enc_42, json!(42));
            assert!(v.is_valid(&enc_42));

            let dec_list = decode_document(json!([42]), &s).unwrap();
            assert_eq!(
                dec_list.as_list().unwrap()[0].as_duration().unwrap(),
                42_000_000
            );
            let enc_list = encode_document(&dec_list, &s, &schema).unwrap();
            assert_eq!(enc_list, json!([42]));
            assert!(v.is_valid(&enc_list));

            assert!(decode_document(json!(null), &s).unwrap().is_nothing());
            assert_eq!(v.is_valid(&json!(null)), accepts_null, "{schema}");
            assert!(!v.is_valid(&json!({})), "{schema}");
            assert!(!v.is_valid(&json!({"a": 1})), "{schema}");
        }

        // Blocker 3: numeric `x-nu` datetime encoding rejects leap seconds across every epoch
        // unit (`sec`, `ms`, `us`, `ns`) instead of aliasing `23:59:60` to `00:00:00`, while
        // `2017-01-01T00:00:00+00:00` succeeds and RFC 3339 string `format: "date-time"` still
        // preserves leap seconds losslessly.
        let leap = Value::date(
            "2016-12-31T23:59:60+00:00".parse().unwrap(),
            Span::test_data(),
        );
        let leap_frac = Value::date(
            "2016-12-31T23:59:60.5+00:00".parse().unwrap(),
            Span::test_data(),
        );
        let leap_tz = Value::date(
            "2017-01-01T00:59:60+01:00".parse().unwrap(),
            Span::test_data(),
        );
        let midnight = Value::date(
            "2017-01-01T00:00:00+00:00".parse().unwrap(),
            Span::test_data(),
        );

        let const_sec = json!({
            "type": "integer",
            "x-nu": {"type": "datetime", "unit": "sec"},
            "const": 1_483_228_800_i64
        });
        let s_const_sec = nushell_schema::shape_of(&const_sec).unwrap();
        for bad in [&leap, &leap_frac, &leap_tz] {
            let err = encode_document(bad, &s_const_sec, &const_sec).unwrap_err();
            assert!(err.contains("leap second"), "unexpected error: {err}");
        }
        assert_eq!(
            encode_document(&midnight, &s_const_sec, &const_sec).unwrap(),
            json!(1_483_228_800_i64)
        );

        let arr_const_sec = json!({
            "type": "array",
            "items": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}},
            "const": [1_483_228_800_i64]
        });
        let s_arr_const_sec = nushell_schema::shape_of(&arr_const_sec).unwrap();
        assert!(
            encode_document(
                &Value::list(vec![leap.clone()], Span::test_data()),
                &s_arr_const_sec,
                &arr_const_sec
            )
            .is_err()
        );
        assert_eq!(
            encode_document(
                &Value::list(vec![midnight.clone()], Span::test_data()),
                &s_arr_const_sec,
                &arr_const_sec
            )
            .unwrap(),
            json!([1_483_228_800_i64])
        );

        for unit in ["sec", "ms", "us", "ns"] {
            for ty in ["integer", "number"] {
                let schema = json!({"type": ty, "x-nu": {"type": "datetime", "unit": unit}});
                let s = nushell_schema::shape_of(&schema).unwrap();
                assert!(
                    encode_document(&leap, &s, &schema).is_err(),
                    "{ty}/{unit} must reject leap second"
                );
                assert!(
                    encode_document(&midnight, &s, &schema).is_ok(),
                    "{ty}/{unit} must accept midnight"
                );
            }
        }

        // RFC 3339 string `format: "date-time"` still preserves leap seconds losslessly.
        let rfc_schema = json!({"type": "string", "format": "date-time"});
        let s_rfc = nushell_schema::shape_of(&rfc_schema).unwrap();
        assert_eq!(
            encode_document(&leap, &s_rfc, &rfc_schema).unwrap(),
            json!("2016-12-31T23:59:60+00:00")
        );
    }

    #[test]
    fn re_review_16_unevaluated_fail_closed_contradictory_unions_and_u64_rejection() {
        // Blocker 1a: `unevaluatedItems` and `unevaluatedProperties` decode/encode properly and
        // enforce bounds (never falling back to raw nanoseconds).
        let uneval_items = json!({
            "type": "array",
            "unevaluatedItems": {
                "type": "integer",
                "minimum": 1000,
                "x-nu": {"type": "duration", "unit": "ms"}
            }
        });
        let s_items = nushell_schema::shape_of(&uneval_items).unwrap();
        let v_items = nushell_schema::validate::Schema::new(&uneval_items).unwrap();
        let enc_ok = encode_document(
            &Value::test_list(vec![Value::test_duration(1_000_000_000)]),
            &s_items,
            &uneval_items,
        )
        .unwrap();
        assert_eq!(enc_ok, json!([1000]));
        assert!(v_items.is_valid(&enc_ok));
        let enc_small = encode_document(
            &Value::test_list(vec![Value::test_duration(42_000_000)]),
            &s_items,
            &uneval_items,
        )
        .unwrap();
        assert_eq!(enc_small, json!([42]));
        assert!(!v_items.is_valid(&enc_small));

        let uneval_props = json!({
            "type": "object",
            "unevaluatedProperties": {
                "type": "integer",
                "minimum": 1000,
                "x-nu": {"type": "duration", "unit": "ms"}
            }
        });
        let s_props = nushell_schema::shape_of(&uneval_props).unwrap();
        let v_props = nushell_schema::validate::Schema::new(&uneval_props).unwrap();
        let enc_ok_p = encode_document(
            &Value::test_record(
                nu_protocol::record! { "a" => Value::test_duration(1_000_000_000) },
            ),
            &s_props,
            &uneval_props,
        )
        .unwrap();
        assert_eq!(enc_ok_p, json!({"a": 1000}));
        assert!(v_props.is_valid(&enc_ok_p));
        let enc_small_p = encode_document(
            &Value::test_record(nu_protocol::record! { "a" => Value::test_duration(42_000_000) }),
            &s_props,
            &uneval_props,
        )
        .unwrap();
        assert_eq!(enc_small_p, json!({"a": 42}));
        assert!(!v_props.is_valid(&enc_small_p));

        // Blocker 1b: Fail closed on unauthorized native Nu leaves even under `{}` / open object /
        // open array / declined lossy `type: "number"` conversions.
        for schema in [
            json!({}),
            json!(true),
            json!({"type": "array"}),
            json!({"type": "object"}),
            json!({"type": "array", "unevaluatedItems": {"type": "number", "minimum": 1000, "x-nu": {"type": "duration", "unit": "ms"}}}),
        ] {
            let s = nushell_schema::shape_of(&schema).unwrap();
            let sample = if schema.get("type").and_then(|v| v.as_str()) == Some("object") {
                Value::test_record(nu_protocol::record! { "a" => Value::test_duration(42_000_000) })
            } else {
                Value::test_list(vec![Value::test_duration(42_000_000)])
            };
            assert!(
                encode_document(&sample, &s, &schema).is_err(),
                "unauthorized duration must fail closed for {schema}"
            );
        }

        // Blocker 2: Contradictory nullable object branch in `oneOf`/`anyOf` round-trips cleanly.
        let contra_union = json!({
            "oneOf": [
                {"type": ["object", "null"], "required": ["a"], "additionalProperties": false},
                {"type": "array", "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
            ]
        });
        let s_cu = nushell_schema::shape_of(&contra_union).unwrap();
        assert!(decode_document(json!(null), &s_cu).unwrap().is_nothing());
        let dec_cu = decode_document(json!([42]), &s_cu).unwrap();
        assert_eq!(
            dec_cu.as_list().unwrap()[0].as_duration().unwrap(),
            42_000_000
        );
        assert_eq!(
            encode_document(&dec_cu, &s_cu, &contra_union).unwrap(),
            json!([42])
        );
        assert_eq!(
            encode_document(&Value::nothing(Span::test_data()), &s_cu, &contra_union).unwrap(),
            json!(null)
        );

        // Blocker 3: Distinct integers > `i64::MAX` are rejected rather than collapsed to `f64`.
        let unique_fs = json!({
            "type": "array",
            "uniqueItems": true,
            "items": {"type": "number", "x-nu": {"type": "filesize", "unit": "b"}}
        });
        let s_ufs = nushell_schema::shape_of(&unique_fs).unwrap();
        let raw_big = "[9223372036854775808,9223372036854775809]";
        assert!(check_raw_json_integers(raw_big).is_err());
        let doc_big: serde_json::Value = serde_json::from_str(raw_big).unwrap();
        assert!(decode_document(doc_big, &s_ufs).is_err());
        assert!(check_raw_json_integers("[-9223372036854775809]").is_err());
        assert!(check_raw_json_integers("[9223372036854775807,9223372036854775806]").is_ok());
        assert!(check_raw_json_integers("[-9223372036854775808,9223372036854775807]").is_ok());
        assert!(check_raw_json_integers("[1e20, 2e20]").is_ok());
        assert!(check_raw_json_integers(r#"{"s": "9223372036854775809"}"#).is_ok());
        let dec_ok = decode_document(json!([i64::MAX, i64::MAX - 1]), &s_ufs).unwrap();
        assert_eq!(dec_ok.as_list().unwrap()[0].as_int().unwrap(), i64::MAX);
        assert_eq!(dec_ok.as_list().unwrap()[1].as_int().unwrap(), i64::MAX - 1);
    }

    #[test]
    fn re_review_17_decimal_exponent_numbers_contains_pruning_and_int_normalization() {
        // Blocker 1: Exactness check on decimal & exponent JSON numeric spellings.
        for ok in [
            "0",
            "0.0",
            "-0.0",
            "0e0",
            "0e400",
            "1e20",
            "1.5e20",
            "-1e20",
            "1e22",
            "3e22",
            "4e22",
            "9007199254740992.0",
            "9007199254740992e0",
            "9223372036854775808.0",
            "0.1",
            "3.14",
            "1e-5",
            "-0.25",
            "1.5",
            "1.0000000000000002",
            "5e-324",
            r#"{"s": "9007199254740993.0", "esc": "a\\", "ok": 1}"#,
        ] {
            assert!(
                check_raw_json_integers(ok).is_ok(),
                "expected exact/valid JSON number to pass: {ok}"
            );
        }
        for bad in [
            "9007199254740993.0",
            "9007199254740993e0",
            "9223372036854775809.0",
            "9223372036854775809e0",
            "-9007199254740993.0",
            "9.007199254740993e15",
            "9007199254740992.5",
            "1e-400",
            "1e400",
            "1e23",
            "5e22",
            "[9223372036854775808.0,9223372036854775809.0]",
            r#"{"esc": "a\\", "bad": 9007199254740993.0}"#,
        ] {
            assert!(
                check_raw_json_integers(bad).is_err(),
                "expected lossy/overflowing JSON number to reject: {bad}"
            );
        }

        // Blocker 2: Contradictory `contains` nullable array branches in `oneOf`/`anyOf` round-trip
        // cleanly through decode + encode, honoring exact integer `x-nu` checks.
        for schema in [
            json!({
                "oneOf": [
                    {"type": ["array", "null"], "contains": false},
                    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                ]
            }),
            json!({
                "anyOf": [
                    {"type": ["array", "null"], "contains": {"type": "string"}, "minContains": 3, "maxContains": 2},
                    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                ]
            }),
            json!({
                "oneOf": [
                    {"type": ["array", "null"], "contains": {"type": "array", "contains": false}},
                    {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                ]
            }),
        ] {
            let s = nushell_schema::shape_of(&schema).unwrap();
            assert!(decode_document(json!(null), &s).unwrap().is_nothing());
            assert_eq!(
                decode_document(json!(42), &s)
                    .unwrap()
                    .as_duration()
                    .unwrap(),
                42_000_000
            );
            assert_eq!(
                encode_document(&Value::test_duration(42_000_000), &s, &schema).unwrap(),
                json!(42)
            );
            assert!(encode_document(&Value::test_duration(42_500_000), &s, &schema).is_err());
            assert_eq!(
                encode_document(&Value::nothing(Span::test_data()), &s, &schema).unwrap(),
                json!(null)
            );
        }

        // Blocker 3: Integer normalization converts exact integral floats to `int` and rejects
        // `9223372036854775808.0` (`2^63`).
        let int_schema = json!({"type": "integer"});
        let s_int = nushell_schema::shape_of(&int_schema).unwrap();
        assert_eq!(
            decode_document(json!(1.0), &s_int)
                .unwrap()
                .as_int()
                .unwrap(),
            1
        );
        assert_eq!(
            decode_document(json!(-9_223_372_036_854_775_808.0_f64), &s_int)
                .unwrap()
                .as_int()
                .unwrap(),
            i64::MIN
        );
        assert!(decode_document(json!(9_223_372_036_854_775_808.0_f64), &s_int).is_err());
        assert_eq!(
            encode_document(&Value::test_int(1), &s_int, &int_schema).unwrap(),
            json!(1)
        );
    }
}
