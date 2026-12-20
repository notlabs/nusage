//! A schema read as a Nushell type, with what JSON cannot carry: the fields to fill and the conversions to run after decoding.
//! The crate's documentation says how a schema maps to a type.

use serde::Serialize;
use serde_json::Value as Json;

/// A Nushell type as text: `record<id: int, at: datetime>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NuType(pub String);

impl NuType {
    /// The type as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A property the schema does not require, filled with `null` where its record leaves it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fill {
    /// The cell path of the field.
    pub path: Vec<String>,
    /// Where on the way to the record `null` may stand instead, as the lengths of the prefixes of `path` that may be `null`, shortest first.
    /// A `null` is left as it is, with no field under it to fill.
    pub nullable: Vec<usize>,
    /// Where on the way to the record a table stands, below the top, as the lengths of the prefixes of `path` that are tables, shortest first.
    pub tables: Vec<usize>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// One navigation step along a [`Conversion`] path when it crosses a list, tuple element, dynamic map (`additionalProperties`), or discriminated union.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    /// A named field of a record (or column of a table).
    Field {
        /// The field name.
        name: String,
        /// Whether the field may be absent from the record (not filled with `null`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        optional: bool,
    },
    /// Every element of a list (or every row of a table), starting at index `from`.
    Each {
        /// Zero-based index to begin converting from (`0` for all items; `prefixItems.len()` for tail `items`).
        #[serde(default, skip_serializing_if = "is_zero")]
        from: usize,
    },
    /// A single element of a tuple (`prefixItems`) by zero-based index.
    Index {
        /// The zero-based element index.
        index: usize,
    },
    /// Every dynamic property value of an object (`additionalProperties`), skipping fixed `properties`.
    Values {
        /// Fixed property names excluded from `additionalProperties`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude: Vec<String>,
    },
    /// Stop and leave `null` untouched when the current value is `null`.
    IfNotNull,
    /// Continue only when the current record's discriminator field equals one of `values`.
    When {
        /// The discriminator property name on the current record.
        field: String,
        /// The JSON literal value(s) that select this branch.
        values: Vec<Json>,
    },
}

/// A value JSON delivers as text or a number, converted to the declared type at a cell path (empty for the whole value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversion {
    /// The cell path of the value.
    pub path: Vec<String>,
    /// `datetime`, `duration` or `filesize`; `iso-duration` for an ISO 8601 duration string; `binary` for text taken as bytes; `base64` or `base64url` for text decoded.
    pub ty: String,
    /// For a number: what it counts, as the schema's `x-nu` says, spelled as in a Nushell literal (`ms`, `sec`, `kB`).
    /// `None` for text, such as an ISO 8601 datetime or duration, or base64.
    pub unit: Option<String>,
    /// Where on the way to the value `null` may stand instead, as the lengths of the prefixes of `path` that may be `null`, shortest first: the whole path for the value itself.
    /// A `null` is left as it is, with nothing under it to convert.
    pub nullable: Vec<usize>,
    /// Where on the way to the value a table stands, below the top, as the lengths of the prefixes of `path` that are tables, shortest first: the rest of the path is a column of each row, which a cell path from above does not reach.
    pub tables: Vec<usize>,
    /// Explicit navigation steps when the conversion crosses a list, tuple element, dynamic map, or discriminated union.
    /// Empty when `path`, `nullable`, and `tables` describe the conversion directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
}

/// What a schema says about the value: its type, the optional properties to fill, and the conversions, in the order to run them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Shape {
    /// The Nushell type.
    pub ty: NuType,
    /// The fills, a record's own field before the fields under it.
    pub fills: Vec<Fill>,
    /// The conversions, in schema order.
    pub conversions: Vec<Conversion>,
}

/// Why a schema cannot be read as a shape.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The text is not JSON.
    #[error("not JSON: {0}")]
    Json(String),
    /// A `type` the dialect does not have.
    #[error("{place}: unknown type `{ty}`")]
    UnknownType {
        /// Where in the value.
        place: String,
        /// The type as written.
        ty: String,
    },
    /// A `$ref` into another document.
    #[error("{place}: `$ref` {reference:?} is not local; only `#/...` is followed")]
    ForeignReference {
        /// Where in the value.
        place: String,
        /// The reference as written.
        reference: String,
    },
    /// A `$ref` that names nothing in the document.
    #[error("{place}: `$ref` {reference:?} points nowhere")]
    DanglingReference {
        /// Where in the value.
        place: String,
        /// The reference as written.
        reference: String,
    },
    /// A conversion inside a union of several shapes, where which shape the value has is not known after decoding.
    #[error(
        "{place}: a {what} inside a union of several shapes cannot be converted after \
         decoding; which shape the value has is not known"
    )]
    ConvertedInUnion {
        /// Where in the value.
        place: String,
        /// The conversion's type.
        what: String,
    },
    /// A conversion inside a list that is not a table, where no cell path reaches.
    #[error(
        "{place}: a {what} inside a list cannot be converted after decoding; JSON delivers \
         it as it is"
    )]
    ConvertedInList {
        /// Where in the value.
        place: String,
        /// The conversion's type.
        what: String,
    },
    /// An `allOf` whose branches cannot all hold at once.
    #[error(
        "{place}: the branches of `allOf` disagree on `{keyword}`, so no value satisfies all \
         of them"
    )]
    Unsatisfiable {
        /// Where in the value.
        place: String,
        /// The keyword the branches set differently.
        keyword: String,
    },
    /// An `enum` with no allowed values.
    #[error("{place}: `enum` has no allowed values")]
    EmptyEnum {
        /// Where in the value.
        place: String,
    },
    /// An `anyOf` or `oneOf` with no members.
    #[error("{place}: `{keyword}` has no members")]
    EmptyUnion {
        /// Where in the value.
        place: String,
        /// The union keyword.
        keyword: String,
    },
    /// An `x-nu` the vocabulary does not allow.
    #[error("{place}: {why}")]
    Counted {
        /// Where in the value.
        place: String,
        /// What is wrong with it.
        why: CountedError,
    },
}

/// What an `x-nu` got wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CountedError {
    /// No `type`.
    #[error("`x-nu` names no type")]
    NoType,
    /// No `unit`.
    #[error("`x-nu` names no unit")]
    NoUnit,
    /// On a schema that is not a number's.
    #[error("`x-nu` converts a number, and this is {0}")]
    NotANumber(String),
    /// A `type` that is not duration, filesize or datetime.
    #[error("`x-nu` type `{0}` is not duration, filesize or datetime")]
    UnknownKind(String),
    /// A `unit` the type does not count in.
    #[error("`{unit}` is not a unit of a {kind}; one of {}", units.join(", "))]
    UnknownUnit {
        /// The `x-nu` type.
        kind: String,
        /// The unit as written.
        unit: String,
        /// The units the type counts in.
        units: Vec<String>,
    },
}

/// The units a duration counts in, as Nushell spells them.
pub const UNITS_OF_DURATION: &[&str] = &["ns", "us", "ms", "sec", "min", "hr", "day", "wk"];
/// The units a datetime counts in, since the Unix epoch.
pub const UNITS_OF_DATETIME: &[&str] = &["ns", "us", "ms", "sec"];
/// The units a file size counts in, as Nushell spells them.
pub const UNITS_OF_FILESIZE: &[&str] = &[
    "b", "kB", "MB", "GB", "TB", "PB", "EB", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB",
];

/// The shape of the schema given as JSON text.
pub fn shape(schema: &str) -> Result<Shape, Error> {
    let root: Json = serde_json::from_str(schema).map_err(|err| Error::Json(err.to_string()))?;
    shape_of(&root)
}

/// The shape of the schema.
pub fn shape_of(schema: &Json) -> Result<Shape, Error> {
    let mut reader = Reader {
        root: schema,
        fills: Vec::new(),
        conversions: Vec::new(),
        refs: vec!["#".to_string()],
    };
    let ty = reader.node(schema, &Place::top())?;
    Ok(Shape {
        ty: NuType(ty),
        fills: reader.fills,
        conversions: reader.conversions,
    })
}

struct Merged {
    schema: Json,
    refs: Vec<String>,
}

struct UnionMember {
    schema: Json,
    raw_ref: Option<String>,
    expanded_refs: Vec<String>,
}

struct Reader<'a> {
    root: &'a Json,
    fills: Vec<Fill>,
    conversions: Vec<Conversion>,
    /// The `$ref`s being followed, to stop at a cycle.
    refs: Vec<String>,
}

/// Where in the value a schema node sits: its cell path, whether a list or a union of several shapes stands between it and the top (where no fill reaches), whether an undiscriminated union stands above it (where conversions cannot run), the prefixes of its path that may be null or are tables, and the full navigation steps when crossing lists, tuples, dynamic maps, or discriminated unions.
#[derive(Clone)]
struct Place {
    path: Vec<String>,
    in_list: bool,
    in_union: bool,
    in_undiscriminated_union: bool,
    nullable: Vec<usize>,
    tables: Vec<usize>,
    steps: Vec<Step>,
    needs_steps: bool,
}

impl Place {
    fn top() -> Self {
        Place {
            path: Vec::new(),
            in_list: false,
            in_union: false,
            in_undiscriminated_union: false,
            nullable: Vec::new(),
            tables: Vec::new(),
            steps: Vec::new(),
            needs_steps: false,
        }
    }

    /// Whether a cell path reaches this place in every value the schema describes (for `Fill`).
    fn reached(&self) -> bool {
        !self.in_list && !self.in_union
    }

    fn field(&self, name: &str, optional: bool, filled: bool) -> Self {
        let mut path = self.path.clone();
        path.push(name.to_string());
        let mut nullable = self.nullable.clone();
        if optional && filled {
            nullable.push(path.len());
        }
        let mut steps = self.steps.clone();
        steps.push(Step::Field {
            name: name.to_string(),
            optional: optional && !filled,
        });
        if optional && filled {
            steps.push(Step::IfNotNull);
        }
        Place {
            path,
            in_list: self.in_list,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable,
            tables: self.tables.clone(),
            steps,
            needs_steps: self.needs_steps || (optional && !filled),
        }
    }

    /// The same place, where the value itself may be null.
    fn or_null(&self, nullable: bool) -> Self {
        let mut nulls = self.nullable.clone();
        let mut steps = self.steps.clone();
        if nullable {
            if nulls.last() != Some(&self.path.len()) {
                nulls.push(self.path.len());
            }
            if steps.last() != Some(&Step::IfNotNull) {
                steps.push(Step::IfNotNull);
            }
        }
        Place {
            path: self.path.clone(),
            in_list: self.in_list,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: nulls,
            tables: self.tables.clone(),
            steps,
            needs_steps: self.needs_steps,
        }
    }

    fn list_item(&self, from: usize) -> Self {
        let mut steps = self.steps.clone();
        steps.push(Step::Each { from });
        Place {
            path: self.path.clone(),
            in_list: true,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
        }
    }

    fn tuple_item(&self, index: usize) -> Self {
        let mut steps = self.steps.clone();
        steps.push(Step::Index { index });
        Place {
            path: self.path.clone(),
            in_list: true,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
        }
    }

    fn map_values(&self, exclude: Vec<String>) -> Self {
        let mut steps = self.steps.clone();
        steps.push(Step::Values { exclude });
        Place {
            path: self.path.clone(),
            in_list: true,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
        }
    }

    /// The rows of a table: the same cell paths, nothing between them and the top but what may be null on the way to the table, and the table itself where it is below the top.
    fn field_less(&self) -> Self {
        let mut tables = self.tables.clone();
        if !self.path.is_empty() && tables.last() != Some(&self.path.len()) {
            tables.push(self.path.len());
        }
        let mut steps = self.steps.clone();
        steps.push(Step::Each { from: 0 });
        Place {
            path: self.path.clone(),
            in_list: self.in_list,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: self.nullable.clone(),
            tables,
            steps,
            needs_steps: self.needs_steps,
        }
    }

    /// One branch of a discriminated union, selected when `field` equals one of `values`.
    fn discriminated(&self, field: String, values: Vec<Json>) -> Self {
        let mut steps = self.steps.clone();
        steps.push(Step::When { field, values });
        Place {
            path: self.path.clone(),
            in_list: self.in_list,
            in_union: true,
            in_undiscriminated_union: self.in_undiscriminated_union,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
        }
    }

    /// The same place, as one member of an undiscriminated union of several shapes sees it.
    fn undiscriminated_member(&self) -> Self {
        Place {
            path: self.path.clone(),
            in_list: self.in_list,
            in_union: true,
            in_undiscriminated_union: true,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps: self.steps.clone(),
            needs_steps: self.needs_steps,
        }
    }

    fn describe(&self) -> String {
        if self.path.is_empty() {
            "the value".to_string()
        } else {
            format!("`{}`", self.path.join("."))
        }
    }
}

fn is_constraining_keyword(key: &str) -> bool {
    matches!(
        key,
        "allOf"
            | "anyOf"
            | "oneOf"
            | "type"
            | "properties"
            | "required"
            | "additionalProperties"
            | "items"
            | "prefixItems"
            | "maxItems"
            | "enum"
            | "const"
            | "x-nu"
            | "format"
            | "contentEncoding"
            | "discriminator"
    )
}

impl Reader<'_> {
    fn node(&mut self, schema: &Json, place: &Place) -> Result<String, Error> {
        let Some(object) = schema.as_object() else {
            // `true` and `false` schemas, or nonsense.
            return Ok("any".to_string());
        };
        if object.contains_key("allOf") {
            let merged = self.merged(object, place)?;
            return self.with_refs(&merged.refs, |this| this.node(&merged.schema, place));
        }
        if let Some(reference) = object.get("$ref").and_then(Json::as_str) {
            let has_siblings = object
                .keys()
                .any(|key| key != "$ref" && is_constraining_keyword(key));
            if has_siblings {
                let merged = self.merged(object, place)?;
                return self.with_refs(&merged.refs, |this| this.node(&merged.schema, place));
            }
            return self.reference(reference, place);
        }
        for union in ["anyOf", "oneOf"] {
            if let Some(members) = object.get(union).and_then(Json::as_array) {
                return self.union(union, members, object, place);
            }
        }
        let mut types: Vec<&str> = Vec::new();
        match object.get("type") {
            Some(Json::String(one)) => types.push(one.as_str()),
            Some(Json::Array(many)) => {
                for ty in many.iter().filter_map(Json::as_str) {
                    if !types.contains(&ty) {
                        types.push(ty);
                    }
                }
            }
            _ => {}
        }
        // In JSON Schema every integer is a number; drop redundant `integer` when `number` is present.
        if types.contains(&"number") && types.contains(&"integer") {
            types.retain(|ty| *ty != "integer");
        }
        if types.len() > 1 {
            return self.multi_type(object, &types, place);
        }
        let ty = types.first().copied();
        if let Some(values) = object.get("enum").and_then(Json::as_array) {
            if values.is_empty() {
                return Err(Error::EmptyEnum {
                    place: place.describe(),
                });
            }
            let matched: Vec<&Json> = match ty {
                Some(t) => values
                    .iter()
                    .filter(|val| value_matches_json_type(val, t))
                    .collect(),
                None => values.iter().collect(),
            };
            if matched.is_empty() {
                return Err(Error::EmptyEnum {
                    place: place.describe(),
                });
            }
            if let Some(nu) = object.get("x-nu") {
                return self.counted(nu, ty, place);
            }
            if let Some(converted) =
                self.string_conversion_for_literals(object, ty, &matched, place)?
            {
                return Ok(converted);
            }
            return Ok(oneof(matched.into_iter().map(literal_type).collect()));
        }
        if let Some(value) = object.get("const") {
            if let Some(t) = ty
                && !value_matches_json_type(value, t)
            {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: "const".to_string(),
                });
            }
            if let Some(nu) = object.get("x-nu") {
                return self.counted(nu, ty, place);
            }
            if let Some(converted) =
                self.string_conversion_for_literals(object, ty, &[value], place)?
            {
                return Ok(converted);
            }
            return Ok(literal_type(value));
        }
        if let Some(nu) = object.get("x-nu") {
            return self.counted(nu, ty, place);
        }
        match ty {
            Some("object") => self.object(object, place),
            Some("array") => self.array(object, place),
            Some("string") => Ok(self.string_type(object, place)),
            Some("integer") => Ok("int".to_string()),
            Some("number") => Ok("number".to_string()),
            Some("boolean") => Ok("bool".to_string()),
            Some("null") => Ok("nothing".to_string()),
            Some(other) => Err(Error::UnknownType {
                place: place.describe(),
                ty: other.to_string(),
            }),
            None if object.contains_key("properties")
                || object.contains_key("additionalProperties") =>
            {
                self.object(object, place)
            }
            None if object.contains_key("items") || object.contains_key("prefixItems") => {
                self.array(object, place)
            }
            None => Ok("any".to_string()),
        }
    }

    fn with_refs<T>(
        &mut self,
        extra: &[String],
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let prev_len = self.refs.len();
        for r in extra {
            if !self.refs.iter().any(|seen| seen == r) {
                self.refs.push(r.clone());
            }
        }
        let res = f(self);
        self.refs.truncate(prev_len);
        res
    }

    fn multi_type(
        &mut self,
        object: &serde_json::Map<String, Json>,
        types: &[&str],
        place: &Place,
    ) -> Result<String, Error> {
        if let Some(values) = object.get("enum").and_then(Json::as_array)
            && values.is_empty()
        {
            return Err(Error::EmptyEnum {
                place: place.describe(),
            });
        }
        // Validate `x-nu` before splitting branches: every non-null type must be numeric.
        if object.contains_key("x-nu") {
            let mut has_numeric = false;
            for &ty in types {
                match ty {
                    "null" => {}
                    "integer" | "number" => has_numeric = true,
                    other => {
                        return Err(Error::Counted {
                            place: place.describe(),
                            why: CountedError::NotANumber(other.to_string()),
                        });
                    }
                }
            }
            if !has_numeric {
                return Err(Error::Counted {
                    place: place.describe(),
                    why: CountedError::NotANumber("null".to_string()),
                });
            }
        }
        // Filter branches when `enum` or `const` narrows the active JSON types.
        let active_types: Vec<&str> =
            if let Some(values) = object.get("enum").and_then(Json::as_array) {
                let kept: Vec<&str> = types
                    .iter()
                    .copied()
                    .filter(|t| values.iter().any(|v| value_matches_json_type(v, t)))
                    .collect();
                if kept.is_empty() {
                    return Err(Error::EmptyEnum {
                        place: place.describe(),
                    });
                }
                kept
            } else if let Some(val) = object.get("const") {
                let kept: Vec<&str> = types
                    .iter()
                    .copied()
                    .filter(|t| value_matches_json_type(val, t))
                    .collect();
                if kept.is_empty() {
                    return Err(Error::Unsatisfiable {
                        place: place.describe(),
                        keyword: "const".to_string(),
                    });
                }
                kept
            } else {
                types.to_vec()
            };

        let nullable = active_types.contains(&"null");
        let place = place.or_null(nullable);
        let non_null_count = active_types.iter().filter(|ty| **ty != "null").count();
        let place = if non_null_count > 1 {
            place.undiscriminated_member()
        } else {
            place
        };
        let before = self.conversions.len();
        let mut members = Vec::new();
        for &ty in &active_types {
            if ty == "null" {
                members.push("nothing".to_string());
                continue;
            }
            let mut one = object.clone();
            one.insert("type".into(), Json::String(ty.to_string()));
            if let Some(Json::Array(values)) = one.get("enum").cloned() {
                let filtered: Vec<Json> = values
                    .into_iter()
                    .filter(|v| value_matches_json_type(v, ty))
                    .collect();
                one.insert("enum".into(), Json::Array(filtered));
            }
            if ty != "string" {
                one.remove("format");
                one.remove("contentEncoding");
            }
            if ty != "object" {
                one.remove("properties");
                one.remove("required");
                one.remove("additionalProperties");
            }
            if ty != "array" {
                one.remove("items");
                one.remove("prefixItems");
                one.remove("maxItems");
            }
            members.push(self.node(&Json::Object(one), &place)?);
        }
        self.converted_in_union(&place, before)?;
        Ok(oneof(members))
    }

    fn string_conversion_kind(
        object: &serde_json::Map<String, Json>,
    ) -> Option<(&'static str, &'static str)> {
        if let Some(format) = object.get("format").and_then(Json::as_str) {
            match format {
                "date-time" => return Some(("datetime", "datetime")),
                "duration" => return Some(("iso-duration", "duration")),
                _ => {}
            }
        }
        if let Some(encoding) = object.get("contentEncoding").and_then(Json::as_str) {
            match encoding {
                "base64" => return Some(("base64", "binary")),
                "base64url" => return Some(("base64url", "binary")),
                _ => {}
            }
        }
        None
    }

    fn string_type(&mut self, object: &serde_json::Map<String, Json>, place: &Place) -> String {
        if let Some((conv_ty, nu_ty)) = Self::string_conversion_kind(object) {
            self.convert(place, conv_ty, None);
            nu_ty.to_string()
        } else {
            "string".to_string()
        }
    }

    /// Apply string `format` / `contentEncoding` conversions to an `enum` or `const` schema when its allowed values include strings.
    fn string_conversion_for_literals(
        &mut self,
        object: &serde_json::Map<String, Json>,
        ty: Option<&str>,
        values: &[&Json],
        place: &Place,
    ) -> Result<Option<String>, Error> {
        let Some((conv_ty, nu_ty)) = Self::string_conversion_kind(object) else {
            return Ok(None);
        };
        if let Some(t) = ty
            && t != "string"
        {
            return Ok(None);
        }
        let has_string = values.iter().any(|v| v.is_string());
        if !has_string {
            return Ok(None);
        }
        let has_null = values.iter().any(|v| v.is_null());
        let has_other = values.iter().any(|v| !v.is_string() && !v.is_null());
        if has_other {
            // Heterogeneous untyped enum with a string format/encoding cannot be converted safely.
            return Err(Error::ConvertedInUnion {
                place: place.describe(),
                what: conv_ty.to_string(),
            });
        }
        let target_place = place.or_null(has_null);
        self.convert(&target_place, conv_ty, None);
        if has_null {
            Ok(Some(oneof(vec![nu_ty.to_string(), "nothing".to_string()])))
        } else {
            Ok(Some(nu_ty.to_string()))
        }
    }

    fn reference(&mut self, reference: &str, place: &Place) -> Result<String, Error> {
        let Some(pointer) = reference.strip_prefix('#') else {
            return Err(Error::ForeignReference {
                place: place.describe(),
                reference: reference.to_string(),
            });
        };
        if self.refs.iter().any(|seen| seen == reference) {
            // A recursive schema: the value has no finite type.
            return Ok("any".to_string());
        }
        let target = self
            .root
            .pointer(pointer)
            .ok_or_else(|| Error::DanglingReference {
                place: place.describe(),
                reference: reference.to_string(),
            })?
            .clone();
        self.refs.push(reference.to_string());
        let ty = self.node(&target, place);
        self.refs.pop();
        ty
    }

    /// The one schema an `allOf` (or `$ref` with siblings) and the keywords beside it describe together: every branch holds, so branch-local `properties`/`additionalProperties` and `prefixItems`/`items` are intersected per property and per index, required names are combined, and the type is what every branch allows.
    /// A keyword the reader reads that two branches set differently is an error: no value has two formats.
    /// What the reader does not read is left out, a branch that refers to itself adds nothing on the second visit, and every expanded `$ref` is returned so callers retain cycle tracking through merged traversal.
    fn merged<'a>(
        &'a self,
        object: &'a serde_json::Map<String, Json>,
        place: &Place,
    ) -> Result<Merged, Error> {
        let mut seen = self.refs.clone();
        let mut expanded = Vec::new();
        let mut branches = Vec::new();
        self.collect_object_branches(object, place, &mut seen, &mut expanded, &mut branches)?;
        let schema = self.merge_branches(&branches, place)?;
        Ok(Merged {
            schema,
            refs: expanded,
        })
    }

    fn collect_branches<'a>(
        &'a self,
        schema: &'a Json,
        place: &Place,
        seen: &mut Vec<String>,
        expanded: &mut Vec<String>,
        branches: &mut Vec<&'a serde_json::Map<String, Json>>,
    ) -> Result<(), Error> {
        let Some(object) = schema.as_object() else {
            // `true` constrains nothing; `false` is read as nothing too.
            return Ok(());
        };
        self.collect_object_branches(object, place, seen, expanded, branches)
    }

    fn collect_object_branches<'a>(
        &'a self,
        object: &'a serde_json::Map<String, Json>,
        place: &Place,
        seen: &mut Vec<String>,
        expanded: &mut Vec<String>,
        branches: &mut Vec<&'a serde_json::Map<String, Json>>,
    ) -> Result<(), Error> {
        if let Some(reference) = object.get("$ref").and_then(Json::as_str) {
            let Some(pointer) = reference.strip_prefix('#') else {
                return Err(Error::ForeignReference {
                    place: place.describe(),
                    reference: reference.to_string(),
                });
            };
            if !seen.iter().any(|visited| visited == reference) {
                let target =
                    self.root
                        .pointer(pointer)
                        .ok_or_else(|| Error::DanglingReference {
                            place: place.describe(),
                            reference: reference.to_string(),
                        })?;
                seen.push(reference.to_string());
                if !expanded.iter().any(|r| r == reference) {
                    expanded.push(reference.to_string());
                }
                self.collect_branches(target, place, seen, expanded, branches)?;
            }
        }
        if let Some(sub_branches) = object.get("allOf").and_then(Json::as_array) {
            for branch in sub_branches {
                self.collect_branches(branch, place, seen, expanded, branches)?;
            }
        }
        if object.keys().any(|k| k != "$ref" && k != "allOf") {
            branches.push(object);
        }
        Ok(())
    }

    fn merge_branches(
        &self,
        branches: &[&serde_json::Map<String, Json>],
        place: &Place,
    ) -> Result<Json, Error> {
        let mut into = serde_json::Map::new();
        let unsatisfiable = |keyword: &str| Error::Unsatisfiable {
            place: place.describe(),
            keyword: keyword.to_string(),
        };

        for object in branches {
            for (keyword, value) in *object {
                match keyword.as_str() {
                    "$ref"
                    | "allOf"
                    | "properties"
                    | "additionalProperties"
                    | "items"
                    | "prefixItems" => {}
                    "required" => {
                        let Some(names) = value.as_array() else {
                            continue;
                        };
                        let known = into
                            .entry("required")
                            .or_insert_with(|| Json::Array(Vec::new()));
                        if let Some(known) = known.as_array_mut() {
                            for name in names {
                                if !known.contains(name) {
                                    known.push(name.clone());
                                }
                            }
                        }
                    }
                    "type" => {
                        let allowed: Vec<&str> = match value {
                            Json::String(s) => vec![s.as_str()],
                            Json::Array(many) => many.iter().filter_map(Json::as_str).collect(),
                            _ => continue,
                        };
                        let kept: Vec<Json> = match into.get("type") {
                            None => allowed
                                .into_iter()
                                .map(|s| Json::String(s.into()))
                                .collect(),
                            Some(Json::String(one)) => intersect_types(&[one.as_str()], &allowed),
                            Some(Json::Array(before)) => {
                                let prev: Vec<&str> =
                                    before.iter().filter_map(Json::as_str).collect();
                                intersect_types(&prev, &allowed)
                            }
                            Some(_) => allowed
                                .into_iter()
                                .map(|s| Json::String(s.into()))
                                .collect(),
                        };
                        let ty = match kept.len() {
                            0 => return Err(unsatisfiable("type")),
                            1 => kept.into_iter().next().unwrap(),
                            _ => Json::Array(kept),
                        };
                        into.insert("type".into(), ty);
                    }
                    "maxItems" => {
                        if let Some(n) = value.as_u64() {
                            let merged_max = match into.get("maxItems").and_then(Json::as_u64) {
                                Some(prev) => prev.min(n),
                                None => n,
                            };
                            into.insert("maxItems".into(), Json::from(merged_max));
                        }
                    }
                    "enum" => {
                        let Some(incoming) = value.as_array() else {
                            continue;
                        };
                        if incoming.is_empty() {
                            return Err(Error::EmptyEnum {
                                place: place.describe(),
                            });
                        }
                        if let Some(c) = into.get("const")
                            && !incoming.iter().any(|v| json_values_equal(v, c))
                        {
                            return Err(unsatisfiable("enum"));
                        }
                        match into.get("enum").and_then(Json::as_array) {
                            None => {
                                into.insert("enum".into(), Json::Array(incoming.clone()));
                            }
                            Some(before) => {
                                let kept: Vec<Json> = before
                                    .iter()
                                    .filter(|a| incoming.iter().any(|b| json_values_equal(a, b)))
                                    .cloned()
                                    .collect();
                                if kept.is_empty() {
                                    return Err(unsatisfiable("enum"));
                                }
                                into.insert("enum".into(), Json::Array(kept));
                            }
                        }
                    }
                    "const" => {
                        if let Some(en) = into.get("enum").and_then(Json::as_array)
                            && !en.iter().any(|v| json_values_equal(v, value))
                        {
                            return Err(unsatisfiable("const"));
                        }
                        match into.get("const") {
                            None => {
                                into.insert("const".into(), value.clone());
                            }
                            Some(before) if json_values_equal(before, value) => {}
                            Some(_) => return Err(unsatisfiable("const")),
                        }
                    }
                    "anyOf" | "oneOf" | "x-nu" | "format" | "contentEncoding" | "discriminator" => {
                        match into.get(keyword) {
                            None => {
                                into.insert(keyword.clone(), value.clone());
                            }
                            Some(before) if before == value => {}
                            Some(_) => return Err(unsatisfiable(keyword)),
                        }
                    }
                    // Not read: a description, a numeric bound, etc.
                    _ => {}
                }
            }
        }

        // Intersect `properties` and `additionalProperties` respecting each branch's own
        // `properties` exclusions: a property declared in one branch still receives another
        // branch's `additionalProperties` when that branch does not declare the property itself.
        let has_any_props = branches
            .iter()
            .any(|b| b.get("properties").is_some_and(Json::is_object));
        let mut prop_names: Vec<String> = Vec::new();
        for b in branches {
            if let Some(props) = b.get("properties").and_then(Json::as_object) {
                for name in props.keys() {
                    if !prop_names.contains(name) {
                        prop_names.push(name.clone());
                    }
                }
            }
        }
        let branch_has_prop = |b: &serde_json::Map<String, Json>, name: &str| -> bool {
            b.get("properties")
                .and_then(Json::as_object)
                .is_some_and(|props| props.contains_key(name))
        };
        let any_addl_false = branches
            .iter()
            .any(|b| b.get("additionalProperties") == Some(&Json::Bool(false)));
        let any_addl_true = branches
            .iter()
            .any(|b| b.get("additionalProperties") == Some(&Json::Bool(true)));
        let mut addl_schemas: Vec<Json> = Vec::new();
        for b in branches {
            if let Some(addl) = b.get("additionalProperties")
                && addl.is_object()
            {
                push_unique_schema(&mut addl_schemas, addl);
            }
        }
        let strictly_object = match into.get("type") {
            None => true,
            Some(Json::String(s)) => s == "object",
            Some(Json::Array(arr)) => {
                !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("object"))
            }
            _ => false,
        };
        if any_addl_false
            && strictly_object
            && let Some(reqs) = into.get("required").and_then(Json::as_array)
        {
            for req in reqs.iter().filter_map(Json::as_str) {
                let forbidden = branches.iter().any(|b| {
                    b.get("additionalProperties") == Some(&Json::Bool(false))
                        && !branch_has_prop(b, req)
                });
                if forbidden {
                    return Err(unsatisfiable("additionalProperties"));
                }
            }
        }
        if has_any_props {
            let mut merged_props = serde_json::Map::new();
            for name in prop_names {
                let forbidden_by_addl = branches.iter().any(|b| {
                    b.get("additionalProperties") == Some(&Json::Bool(false))
                        && !branch_has_prop(b, &name)
                });
                if forbidden_by_addl {
                    continue;
                }
                let mut constraints: Vec<Json> = Vec::new();
                let mut prop_false = false;
                for b in branches {
                    if let Some(prop) = b
                        .get("properties")
                        .and_then(Json::as_object)
                        .and_then(|props| props.get(&name))
                    {
                        if prop == &Json::Bool(false) {
                            prop_false = true;
                        } else if prop != &Json::Bool(true) {
                            push_unique_schema(&mut constraints, prop);
                        }
                    } else if let Some(addl) = b.get("additionalProperties")
                        && addl.is_object()
                    {
                        push_unique_schema(&mut constraints, addl);
                    }
                }
                if prop_false {
                    let is_req = into
                        .get("required")
                        .and_then(Json::as_array)
                        .is_some_and(|reqs| reqs.iter().any(|r| r.as_str() == Some(name.as_str())));
                    if is_req && strictly_object {
                        return Err(unsatisfiable("properties"));
                    }
                    continue;
                }
                merged_props.insert(name, combine_schemas(constraints));
            }
            into.insert("properties".into(), Json::Object(merged_props));
        }
        if any_addl_false {
            into.insert("additionalProperties".into(), Json::Bool(false));
        } else if !addl_schemas.is_empty() {
            into.insert("additionalProperties".into(), combine_schemas(addl_schemas));
        } else if any_addl_true {
            into.insert("additionalProperties".into(), Json::Bool(true));
        }

        // Intersect `prefixItems` and `items` respecting each branch's own prefix length: a
        // branch without `prefixItems` (or with a shorter prefix) applies its `items` to every
        // index from its prefix length onward, including positions covered by another branch's
        // `prefixItems`.
        let has_any_prefix = branches
            .iter()
            .any(|b| b.get("prefixItems").is_some_and(Json::is_array));
        let max_prefix_len = branches
            .iter()
            .filter_map(|b| b.get("prefixItems").and_then(Json::as_array))
            .map(Vec::len)
            .max()
            .unwrap_or(0);
        let tail_false = branches
            .iter()
            .any(|b| b.get("items") == Some(&Json::Bool(false)));
        let tail_true = branches
            .iter()
            .any(|b| b.get("items") == Some(&Json::Bool(true)));
        let mut tail_schemas: Vec<Json> = Vec::new();
        for b in branches {
            if let Some(items) = b.get("items")
                && items.is_object()
            {
                push_unique_schema(&mut tail_schemas, items);
            }
        }
        if has_any_prefix {
            let mut merged_prefix = Vec::new();
            for idx in 0..max_prefix_len {
                let mut idx_schemas: Vec<Json> = Vec::new();
                let mut forbidden = false;
                for b in branches {
                    let b_prefix = b.get("prefixItems").and_then(Json::as_array);
                    let constraint = match b_prefix {
                        Some(arr) if idx < arr.len() => arr.get(idx),
                        _ => b.get("items"),
                    };
                    match constraint {
                        Some(Json::Bool(false)) => {
                            forbidden = true;
                            break;
                        }
                        Some(Json::Bool(true)) | None => {}
                        Some(schema) => push_unique_schema(&mut idx_schemas, schema),
                    }
                }
                if forbidden {
                    let limit = idx as u64;
                    let merged_max = match into.get("maxItems").and_then(Json::as_u64) {
                        Some(prev) => prev.min(limit),
                        None => limit,
                    };
                    into.insert("maxItems".into(), Json::from(merged_max));
                    break;
                }
                merged_prefix.push(combine_schemas(idx_schemas));
            }
            into.insert("prefixItems".into(), Json::Array(merged_prefix));
        }
        if tail_false {
            into.insert("items".into(), Json::Bool(false));
        } else if !tail_schemas.is_empty() {
            into.insert("items".into(), combine_schemas(tail_schemas));
        } else if tail_true {
            into.insert("items".into(), Json::Bool(true));
        }

        Ok(Json::Object(into))
    }

    fn union(
        &mut self,
        keyword: &str,
        members: &[Json],
        object: &serde_json::Map<String, Json>,
        place: &Place,
    ) -> Result<String, Error> {
        if members.is_empty() {
            return Err(Error::EmptyUnion {
                place: place.describe(),
                keyword: keyword.to_string(),
            });
        }
        // If constraining sibling keywords sit beside `anyOf`/`oneOf` (e.g. shared `properties`/`required`/`type`), apply them to each branch while retaining original `$ref` identities and expanded ref cycle tracking.
        let mut siblings = serde_json::Map::new();
        for (k, v) in object {
            if k != keyword && k != "discriminator" && is_constraining_keyword(k) {
                siblings.insert(k.clone(), v.clone());
            }
        }
        let effective: Vec<UnionMember> = if siblings.is_empty() {
            members
                .iter()
                .map(|member| UnionMember {
                    schema: member.clone(),
                    raw_ref: member
                        .get("$ref")
                        .and_then(Json::as_str)
                        .map(str::to_string),
                    expanded_refs: Vec::new(),
                })
                .collect()
        } else {
            let mut surviving = Vec::new();
            for member in members {
                let raw_ref = member
                    .get("$ref")
                    .and_then(Json::as_str)
                    .map(str::to_string);
                let combined =
                    serde_json::json!({"allOf": [Json::Object(siblings.clone()), member]});
                match self.merged(combined.as_object().unwrap(), place) {
                    Ok(merged) => surviving.push(UnionMember {
                        schema: merged.schema,
                        raw_ref,
                        expanded_refs: merged.refs,
                    }),
                    Err(Error::Unsatisfiable { .. }) => {}
                    Err(other) => return Err(other),
                }
            }
            if surviving.is_empty() {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                });
            }
            if surviving.len() == 1 {
                let only = &surviving[0];
                return self.with_refs(&only.expanded_refs, |this| this.node(&only.schema, place));
            }
            surviving
        };

        let nullable = effective
            .iter()
            .any(|member| self.is_null_schema(&member.schema));
        let non_null_indices: Vec<usize> = effective
            .iter()
            .enumerate()
            .filter(|(_, member)| !self.is_null_schema(&member.schema))
            .map(|(i, _)| i)
            .collect();
        let base_place = place.or_null(nullable);

        // A value or null is one shape; several shapes need a discriminator for conversions.
        if non_null_indices.len() <= 1 {
            let mut types = Vec::new();
            for member in &effective {
                types.push(self.with_refs(&member.expanded_refs, |this| {
                    this.node(&member.schema, &base_place)
                })?);
            }
            return Ok(oneof(types));
        }

        if let Some((disc_field, branch_tags)) =
            self.detect_discriminator(object, &effective, &non_null_indices)
        {
            let mut types = Vec::new();
            for (idx, member) in effective.iter().enumerate() {
                if let Some(tags) = &branch_tags[idx] {
                    let branch_place = base_place.discriminated(disc_field.clone(), tags.clone());
                    types.push(self.with_refs(&member.expanded_refs, |this| {
                        this.node(&member.schema, &branch_place)
                    })?);
                } else {
                    types.push("nothing".to_string());
                }
            }
            return Ok(oneof(types));
        }

        let member_place = base_place.undiscriminated_member();
        let before = self.conversions.len();
        let mut types = Vec::new();
        for member in &effective {
            types.push(self.with_refs(&member.expanded_refs, |this| {
                this.node(&member.schema, &member_place)
            })?);
        }
        self.converted_in_union(&member_place, before)?;
        Ok(oneof(types))
    }

    /// Detect whether all non-null branches of a union are object schemas discriminated by a single property with pairwise-disjoint literal values (either via an explicit OpenAPI `discriminator` or via a common required property constrained by `const`/`enum`).
    fn detect_discriminator(
        &self,
        object: &serde_json::Map<String, Json>,
        members: &[UnionMember],
        non_null_indices: &[usize],
    ) -> Option<(String, Vec<Option<Vec<Json>>>)> {
        let mut resolved_branches: Vec<Option<serde_json::Map<String, Json>>> =
            vec![None; members.len()];
        for &idx in non_null_indices {
            let branch = members[idx].schema.as_object()?;
            let merged = self.merged(branch, &Place::top()).ok()?;
            let obj = merged.schema.as_object()?.clone();
            let is_obj = obj.get("type").and_then(Json::as_str) == Some("object")
                || obj.contains_key("properties");
            if !is_obj {
                return None;
            }
            resolved_branches[idx] = Some(obj);
        }

        // 1. Explicit OpenAPI `discriminator: { propertyName, mapping? }`.
        if let Some(disc) = object.get("discriminator").and_then(Json::as_object)
            && let Some(prop_name) = disc.get("propertyName").and_then(Json::as_str)
        {
            let mapping = disc.get("mapping").and_then(Json::as_object);
            let mut tags: Vec<Option<Vec<Json>>> = vec![None; members.len()];
            let mut all_valid = true;
            for &idx in non_null_indices {
                let raw_ref = members[idx].raw_ref.as_deref();
                let mut branch_vals: Vec<Json> = Vec::new();
                if let Some(map) = mapping
                    && let Some(reference) = raw_ref
                {
                    let ref_name = reference.rsplit('/').next();
                    for (tag, target) in map {
                        if let Some(target_str) = target.as_str()
                            && (target_str == reference
                                || ref_name.is_some_and(|name| target_str == name))
                        {
                            branch_vals.push(Json::String(tag.clone()));
                        }
                    }
                }
                if branch_vals.is_empty()
                    && let Some(obj) = &resolved_branches[idx]
                    && let Some(prop) = obj
                        .get("properties")
                        .and_then(Json::as_object)
                        .and_then(|props| props.get(prop_name))
                    && let Some(lits) = self.extract_literal_values(prop)
                {
                    branch_vals = lits;
                }
                if branch_vals.is_empty()
                    && let Some(reference) = raw_ref
                    && let Some(name) = reference.rsplit('/').next()
                    && !name.is_empty()
                {
                    branch_vals.push(Json::String(name.to_string()));
                }
                if branch_vals.is_empty() {
                    all_valid = false;
                    break;
                }
                tags[idx] = Some(branch_vals);
            }
            if all_valid && tag_sets_disjoint(&tags) {
                return Some((prop_name.to_string(), tags));
            }
        }

        // 2. Implicit discriminator: a property required by every non-null branch whose schema in each branch constrains it to pairwise-disjoint literal values via `const` or `enum`.
        let first = resolved_branches[non_null_indices[0]].as_ref()?;
        let first_req: Vec<&str> = first
            .get("required")
            .and_then(Json::as_array)?
            .iter()
            .filter_map(Json::as_str)
            .collect();
        for candidate in first_req {
            let mut tags: Vec<Option<Vec<Json>>> = vec![None; members.len()];
            let mut ok = true;
            for &idx in non_null_indices {
                let obj = resolved_branches[idx].as_ref()?;
                let is_req = obj
                    .get("required")
                    .and_then(Json::as_array)
                    .is_some_and(|arr| arr.iter().any(|r| r.as_str() == Some(candidate)));
                if !is_req {
                    ok = false;
                    break;
                }
                let Some(prop) = obj
                    .get("properties")
                    .and_then(Json::as_object)
                    .and_then(|props| props.get(candidate))
                else {
                    ok = false;
                    break;
                };
                let Some(lits) = self.extract_literal_values(prop) else {
                    ok = false;
                    break;
                };
                tags[idx] = Some(lits);
            }
            if ok && tag_sets_disjoint(&tags) {
                return Some((candidate.to_string(), tags));
            }
        }
        None
    }

    fn extract_literal_values(&self, schema: &Json) -> Option<Vec<Json>> {
        let obj = schema.as_object()?;
        let merged = self.merged(obj, &Place::top()).ok()?;
        let obj = merged.schema.as_object()?;
        if let Some(c) = obj.get("const") {
            if is_primitive_json(c) {
                return Some(vec![c.clone()]);
            }
            return None;
        }
        if let Some(arr) = obj.get("enum").and_then(Json::as_array)
            && !arr.is_empty()
            && arr.iter().all(is_primitive_json)
        {
            return Some(arr.clone());
        }
        None
    }

    fn is_null_schema(&self, schema: &Json) -> bool {
        self.is_null_schema_within(schema, 0)
    }

    fn is_null_schema_within(&self, schema: &Json, depth: usize) -> bool {
        if depth > 32 {
            return false;
        }
        let Some(obj) = schema.as_object() else {
            return false;
        };
        if let Some(reference) = obj.get("$ref").and_then(Json::as_str)
            && !obj
                .keys()
                .any(|k| k != "$ref" && is_constraining_keyword(k))
        {
            return reference
                .strip_prefix('#')
                .and_then(|pointer| self.root.pointer(pointer))
                .is_some_and(|target| self.is_null_schema_within(target, depth + 1));
        }
        obj.get("type").and_then(Json::as_str) == Some("null")
            || obj.get("const").is_some_and(Json::is_null)
            || obj
                .get("enum")
                .and_then(Json::as_array)
                .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Json::is_null))
    }

    /// A conversion inside an undiscriminated union of several shapes would run on every member.
    fn converted_in_union(&self, place: &Place, before: usize) -> Result<(), Error> {
        if place.in_undiscriminated_union && self.conversions.len() > before {
            let what = self.conversions[before].ty.clone();
            return Err(Error::ConvertedInUnion {
                place: place.describe(),
                what,
            });
        }
        Ok(())
    }

    /// `x-nu`: a number counting units of a duration, a file size or a datetime.
    fn counted(&mut self, nu: &Json, ty: Option<&str>, place: &Place) -> Result<String, Error> {
        let counted = |why| Error::Counted {
            place: place.describe(),
            why,
        };
        let kind = nu
            .get("type")
            .and_then(Json::as_str)
            .ok_or_else(|| counted(CountedError::NoType))?;
        let unit = nu
            .get("unit")
            .and_then(Json::as_str)
            .ok_or_else(|| counted(CountedError::NoUnit))?;
        if !matches!(ty, Some("integer" | "number")) {
            return Err(counted(CountedError::NotANumber(
                ty.unwrap_or("untyped").to_string(),
            )));
        }
        let units = match kind {
            "duration" => UNITS_OF_DURATION,
            "datetime" => UNITS_OF_DATETIME,
            "filesize" => UNITS_OF_FILESIZE,
            other => return Err(counted(CountedError::UnknownKind(other.to_string()))),
        };
        if !units.contains(&unit) {
            return Err(counted(CountedError::UnknownUnit {
                kind: kind.to_string(),
                unit: unit.to_string(),
                units: units.iter().map(|unit| unit.to_string()).collect(),
            }));
        }
        self.convert(place, kind, Some(unit));
        Ok(kind.to_string())
    }

    fn object(
        &mut self,
        object: &serde_json::Map<String, Json>,
        place: &Place,
    ) -> Result<String, Error> {
        let mut columns = Vec::new();
        let mut fixed_names = Vec::new();
        if let Some(properties) = object.get("properties").and_then(Json::as_object) {
            let required: Vec<&str> = object
                .get("required")
                .and_then(Json::as_array)
                .map(|names| names.iter().filter_map(Json::as_str).collect())
                .unwrap_or_default();
            for (name, property) in properties {
                fixed_names.push(name.clone());
                let optional = !required.contains(&name.as_str());
                let filled = optional && place.reached();
                let field = place.field(name, optional, filled);
                if filled {
                    // Before anything under it, so the field is there when its own are filled;
                    // and only where the record is one: a `null` on the way, the record itself
                    // included, has no field to fill.
                    self.fills.push(Fill {
                        path: field.path.clone(),
                        nullable: place.nullable.clone(),
                        tables: place.tables.clone(),
                    });
                }
                let ty = self.node(property, &field)?;
                if !optional {
                    columns.push(format!("{}: {ty}", column(name)));
                } else if filled {
                    let ty = oneof(vec![ty, "nothing".to_string()]);
                    columns.push(format!("{}: {ty}", column(name)));
                }
                // An optional property no fill reaches is left out: a record may carry fields
                // its type does not name, and must carry the ones it does.
            }
        }
        if let Some(addl) = object.get("additionalProperties")
            && addl.is_object()
        {
            let map_place = place.map_values(fixed_names);
            let _ = self.node(addl, &map_place)?;
        }
        if columns.is_empty() {
            Ok("record".to_string())
        } else {
            Ok(format!("record<{}>", columns.join(", ")))
        }
    }

    fn array(
        &mut self,
        object: &serde_json::Map<String, Json>,
        place: &Place,
    ) -> Result<String, Error> {
        if let Some(prefix) = object.get("prefixItems").and_then(Json::as_array) {
            let max_items = object
                .get("maxItems")
                .and_then(Json::as_u64)
                .map(|n| n as usize);
            let limit = max_items.map_or(prefix.len(), |m| prefix.len().min(m));
            let mut elem_types = Vec::new();
            for (idx, item_schema) in prefix.iter().take(limit).enumerate() {
                let elem_place = place.tuple_item(idx);
                elem_types.push(self.node(item_schema, &elem_place)?);
            }
            let tail_forbidden = object.get("items") == Some(&Json::Bool(false))
                || max_items.is_some_and(|m| m <= prefix.len());
            if tail_forbidden {
                return Ok(if elem_types.is_empty() {
                    "list<any>".to_string()
                } else {
                    format!("list<{}>", oneof(elem_types))
                });
            }
            if let Some(tail) = object.get("items")
                && tail.is_object()
            {
                let tail_place = place.list_item(prefix.len());
                elem_types.push(self.node(tail, &tail_place)?);
                return Ok(format!("list<{}>", oneof(elem_types)));
            }
            return Ok("list<any>".to_string());
        }

        let Some(items) = object.get("items") else {
            return Ok("list<any>".to_string());
        };
        // A column of a table is a cell path, as a record's field is, where the table is
        // reached; the items of any other list use explicit `Step::Each` navigation.
        let rows = self.is_structured_object(items);
        let item_place = if rows {
            place.field_less()
        } else {
            place.list_item(0)
        };
        let ty = self.node(items, &item_place)?;
        Ok(if rows {
            match ty.strip_prefix("record<") {
                Some(rest) => format!("table<{rest}"),
                None => format!("list<{ty}>"),
            }
        } else {
            format!("list<{ty}>")
        })
    }

    /// Whether every valid item of `schema` is a non-null structured object with named `properties`, following local `$ref`, siblings, and `allOf`.
    fn is_structured_object(&self, schema: &Json) -> bool {
        let Some(obj) = schema.as_object() else {
            return false;
        };
        let Ok(merged) = self.merged(obj, &Place::top()) else {
            return false;
        };
        let Some(obj) = merged.schema.as_object() else {
            return false;
        };
        if obj.contains_key("anyOf") || obj.contains_key("oneOf") {
            return false;
        }
        match obj.get("type") {
            None => {}
            Some(Json::String(s)) if s == "object" => {}
            Some(Json::Array(arr))
                if !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("object")) => {}
            _ => return false,
        }
        if let Some(en) = obj.get("enum").and_then(Json::as_array)
            && (en.is_empty() || !en.iter().all(Json::is_object))
        {
            return false;
        }
        if let Some(c) = obj.get("const")
            && !c.is_object()
        {
            return false;
        }
        obj.get("properties")
            .and_then(Json::as_object)
            .is_some_and(|props| !props.is_empty())
    }

    fn convert(&mut self, place: &Place, ty: &str, unit: Option<&str>) {
        self.conversions.push(Conversion {
            path: place.path.clone(),
            ty: ty.to_string(),
            unit: unit.map(str::to_string),
            nullable: place.nullable.clone(),
            tables: place.tables.clone(),
            steps: if place.needs_steps {
                place.steps.clone()
            } else {
                Vec::new()
            },
        });
    }
}

/// JSON Schema type intersection: `integer` is a subtype of `number`, so `number` ∩ `integer` = `integer`.
fn intersect_types(before: &[&str], allowed: &[&str]) -> Vec<Json> {
    let allows = |set: &[&str], ty: &str| -> bool {
        set.contains(&ty) || (ty == "integer" && set.contains(&"number"))
    };
    let mut kept: Vec<&str> = Vec::new();
    for &ty in before {
        if allows(allowed, ty) {
            if !kept.contains(&ty) {
                kept.push(ty);
            }
        } else if ty == "number" && allows(allowed, "integer") && !kept.contains(&"integer") {
            kept.push("integer");
        }
    }
    for &ty in allowed {
        if allows(before, ty) && !kept.contains(&ty) {
            kept.push(ty);
        }
    }
    if kept.contains(&"number") && kept.contains(&"integer") {
        kept.retain(|ty| *ty != "integer");
    }
    kept.into_iter().map(|s| Json::String(s.into())).collect()
}

fn push_unique_schema(out: &mut Vec<Json>, schema: &Json) {
    if !out.iter().any(|existing| existing == schema) {
        out.push(schema.clone());
    }
}

fn combine_schemas(mut schemas: Vec<Json>) -> Json {
    match schemas.len() {
        0 => Json::Bool(true),
        1 => schemas.pop().unwrap(),
        _ => serde_json::json!({"allOf": schemas}),
    }
}

fn json_number_as_i128(n: &serde_json::Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        Some(i128::from(i))
    } else {
        n.as_u64().map(i128::from)
    }
}

/// Compare an exact JSON integer (`i64`/`u64`, widened to `i128`) against a JSON float without `f64` precision loss on integers above `2^53`.
fn exact_i128_eq_f64(i: i128, f: f64) -> bool {
    const MIN_I64_F64: f64 = i64::MIN as f64;
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
    f.is_finite() && f.fract() == 0.0 && (MIN_I64_F64..TWO_POW_64).contains(&f) && (f as i128) == i
}

/// JSON Schema value equality (exact numeric `1 == 1.0` without losing 64-bit integer precision, recursive for arrays and objects).
fn json_values_equal(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Null, Json::Null) => true,
        (Json::Bool(x), Json::Bool(y)) => x == y,
        (Json::String(x), Json::String(y)) => x == y,
        (Json::Number(x), Json::Number(y)) => {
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
        (Json::Array(xs), Json::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| json_values_equal(x, y))
        }
        (Json::Object(xs), Json::Object(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .all(|(k, v)| ys.get(k).is_some_and(|w| json_values_equal(v, w)))
        }
        _ => false,
    }
}

fn is_primitive_json(v: &Json) -> bool {
    matches!(
        v,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::String(_)
    )
}

fn tag_sets_disjoint(sets: &[Option<Vec<Json>>]) -> bool {
    let mut seen: Vec<&Json> = Vec::new();
    for values in sets.iter().flatten() {
        for v in values {
            if seen.iter().any(|prev| json_values_equal(prev, v)) {
                return false;
            }
            seen.push(v);
        }
    }
    true
}

fn value_matches_json_type(value: &Json, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => match value.as_number() {
            Some(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            None => false,
        },
        _ => false,
    }
}

/// `oneof<a, b>` of the distinct members, or the one member.
fn oneof(members: Vec<String>) -> String {
    let mut distinct: Vec<String> = Vec::new();
    for member in members {
        // A union of unions flattens.
        let parts: Vec<String> = match member
            .strip_prefix("oneof<")
            .and_then(|r| r.strip_suffix('>'))
        {
            Some(inner) => split_top_level(inner),
            None => vec![member],
        };
        for part in parts {
            if !distinct.contains(&part) {
                distinct.push(part);
            }
        }
    }
    if distinct.iter().any(|part| part == "any") {
        return "any".to_string();
    }
    if distinct.iter().any(|part| part == "number") {
        distinct.retain(|part| part != "int" && part != "float");
    }
    match distinct.len() {
        0 => "any".to_string(),
        1 => distinct.pop().unwrap(),
        _ => format!("oneof<{}>", distinct.join(", ")),
    }
}

/// The members of a `oneof<…>` body, split at the commas outside any nested `<…>`.
fn split_top_level(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut current = String::new();
    for c in inner.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(current.trim().to_string());
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(c);
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn literal_type(value: &Json) -> String {
    match value {
        Json::String(_) => "string",
        Json::Number(n) if n.is_i64() || n.is_u64() => "int",
        Json::Number(_) => "float",
        Json::Bool(_) => "bool",
        Json::Null => "nothing",
        Json::Array(_) => "list<any>",
        Json::Object(_) => "record",
    }
    .to_string()
}

/// A record column as a type writes it: bare when it is a word, else quoted.
fn column(name: &str) -> String {
    if nu_utils::needs_quoting(name) {
        nu_utils::escape_quote_string(name)
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(schema: &str) -> String {
        shape(schema).unwrap().ty.0
    }

    fn fill(path: &[&str], nullable: &[usize], tables: &[usize]) -> Fill {
        Fill {
            path: path.iter().map(|part| part.to_string()).collect(),
            nullable: nullable.to_vec(),
            tables: tables.to_vec(),
        }
    }

    #[test]
    fn scalars_and_containers() {
        assert_eq!(ty(r#"{"type": "integer"}"#), "int");
        assert_eq!(ty(r#"{"type": "number"}"#), "number");
        assert_eq!(
            ty(r#"{"type": "array", "items": {"type": "string"}}"#),
            "list<string>"
        );
        assert_eq!(ty(r#"{"type": "array"}"#), "list<any>");
        assert_eq!(ty(r#"{"type": "object"}"#), "record");
        assert_eq!(ty("true"), "any");
    }

    #[test]
    fn arrays_of_bare_or_map_objects_are_list_of_record() {
        assert_eq!(
            ty(r#"{"type": "array", "items": {"type": "object"}}"#),
            "list<record>"
        );
        assert_eq!(
            ty(
                r#"{"type": "array", "items": {"type": "object", "additionalProperties": {"type": "string"}}}"#
            ),
            "list<record>"
        );
        assert_eq!(
            ty(r#"{"type": "array", "items": {"type": "object", "properties": {}}}"#),
            "list<record>"
        );
        assert_eq!(
            ty(
                r##"{"$defs": {"map": {"type": "object", "additionalProperties": {"type": "integer"}}}, "type": "array", "items": {"$ref": "#/$defs/map"}}"##
            ),
            "list<record>"
        );
    }

    #[test]
    fn objects_are_records_and_rows_are_tables() {
        let schema = r#"{"type": "object", "properties": {"ok": {"type": "boolean"}, "name": {"type": "string"}}, "required": ["ok"]}"#;
        let shape = shape(schema).unwrap();
        assert_eq!(shape.ty.0, "record<ok: bool, name: oneof<string, nothing>>");
        assert_eq!(shape.fills, vec![fill(&["name"], &[], &[])]);
        let rows = format!(r#"{{"type": "array", "items": {schema}}}"#);
        assert_eq!(ty(&rows), "table<ok: bool, name: oneof<string, nothing>>");
        let referenced = format!(
            r##"{{"$defs": {{"row": {schema}}}, "type": "array", "items": {{"$ref": "#/$defs/row"}}}}"##
        );
        assert_eq!(
            ty(&referenced),
            "table<ok: bool, name: oneof<string, nothing>>"
        );
    }

    #[test]
    fn an_optional_property_no_fill_reaches_is_left_out() {
        // A list of strings or records, as mise writes a task's dependencies: the records
        // are no table's rows, so `args` cannot be filled, and a type naming it would be
        // wrong for every record that lacks it.
        let schema = r#"{"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "object",
            "required": ["task"], "properties": {"task": {"type": "string"},
            "args": {"type": "array", "items": {"type": "string"}}}}]}}"#;
        let listed = shape(schema).unwrap();
        assert_eq!(listed.ty.0, "list<oneof<string, record<task: string>>>");
        assert!(listed.fills.is_empty(), "{:?}", listed.fills);
        // A table nested in a record is still filled, column by column, recording its table depth.
        let nested = r#"{"type": "object", "required": ["rows"], "properties": {"rows": {"type":
            "array", "items": {"type": "object", "required": ["id"], "properties": {"id": {"type":
            "integer"}, "note": {"type": "string"}}}}}}"#;
        let tabled = shape(nested).unwrap();
        assert_eq!(
            tabled.ty.0,
            "record<rows: table<id: int, note: oneof<string, nothing>>>"
        );
        assert_eq!(tabled.fills, vec![fill(&["rows", "note"], &[], &[1])]);
    }

    #[test]
    fn nested_optional_fields_inside_tables_track_table_depths() {
        let schema = r#"{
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
        }"#;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.fills,
            vec![
                fill(&["rows", "meta"], &[], &[1]),
                fill(&["rows", "meta", "opt"], &[2], &[1]),
                fill(&["rows", "sub"], &[], &[1]),
                fill(&["rows", "sub", "v"], &[2], &[1, 2]),
            ]
        );
    }

    #[test]
    fn a_union_of_shapes_is_filled_for_none_of_them() {
        // A map of lists or a list, as `mise ls --json` writes with and without a tool: a
        // fill for the rows' optional column would add it to the map as a key.
        let schema = r##"{"$defs": {"version": {"type": "object", "required": ["version"],
            "properties": {"version": {"type": "string"}, "source": {"type": "string"}}}},
            "oneOf": [{"type": "object", "additionalProperties": {"type": "array", "items":
            {"$ref": "#/$defs/version"}}}, {"type": "array", "items": {"$ref": "#/$defs/version"}}]}"##;
        let shape = shape(schema).unwrap();
        assert_eq!(shape.ty.0, "oneof<record, table<version: string>>");
        assert!(shape.fills.is_empty(), "{:?}", shape.fills);
        // A conversion in an undiscriminated union would run on the wrong shape too.
        let converted = r#"{"oneOf": [{"type": "string"}, {"type": "object", "required": ["at"],
            "properties": {"at": {"type": "string", "format": "date-time"}}}]}"#;
        assert!(super::shape(converted).is_err());
        // A shape or null is not such a union: the one shape is still filled, where it is
        // not the null.
        let nullable = r#"{"oneOf": [{"type": "null"}, {"type": "object", "required": ["id"],
            "properties": {"id": {"type": "integer"}, "note": {"type": "string"}}}]}"#;
        let shape = super::shape(nullable).unwrap();
        assert_eq!(
            shape.ty.0,
            "oneof<nothing, record<id: int, note: oneof<string, nothing>>>"
        );
        assert_eq!(shape.fills, vec![fill(&["note"], &[0], &[])]);
    }

    #[test]
    fn a_fill_knows_what_may_be_null_on_the_way() {
        // `peer` may be left out or null, and `port` left out of it: the fill of `port`
        // is for the records that have a `peer`.
        let schema = r#"{"type": "object", "properties": {"peer": {"oneOf": [{"type": "null"},
            {"type": "object", "required": ["host"], "properties": {"host": {"type": "string"},
            "port": {"type": "integer"}}}]}}}"#;
        let shape = shape(schema).unwrap();
        assert_eq!(
            shape.ty.0,
            "record<peer: oneof<nothing, record<host: string, port: oneof<int, nothing>>>>"
        );
        // The record's own field first: `peer` is there when `port` is filled under it.
        assert_eq!(
            shape.fills,
            vec![
                fill(&["peer"], &[], &[]),
                fill(&["peer", "port"], &[1], &[])
            ]
        );
    }

    #[test]
    fn what_json_cannot_carry_is_converted() {
        let schema = r#"{"type": "object", "required": ["took", "at", "size", "data", "url_data", "ttl"], "properties": {
            "took": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
            "at": {"type": "string", "format": "date-time"},
            "size": {"type": "integer", "x-nu": {"type": "filesize", "unit": "kB"}},
            "data": {"type": "string", "contentEncoding": "base64"},
            "url_data": {"type": "string", "contentEncoding": "base64url"},
            "ttl": {"type": "string", "format": "duration"},
            "seen": {"type": "integer", "x-nu": {"type": "datetime", "unit": "sec"}}}}"#;
        let shape = shape(schema).unwrap();
        assert_eq!(
            shape.ty.0,
            "record<took: duration, at: datetime, size: filesize, data: binary, url_data: binary, ttl: duration, seen: oneof<datetime, nothing>>"
        );
        let conversions: Vec<(String, String, Option<String>, Vec<usize>)> = shape
            .conversions
            .iter()
            .map(|c| {
                (
                    c.path.join("."),
                    c.ty.clone(),
                    c.unit.clone(),
                    c.nullable.clone(),
                )
            })
            .collect();
        assert_eq!(
            conversions,
            vec![
                ("took".into(), "duration".into(), Some("ms".into()), vec![]),
                ("at".into(), "datetime".into(), None, vec![]),
                ("size".into(), "filesize".into(), Some("kB".into()), vec![]),
                ("data".into(), "base64".into(), None, vec![]),
                ("url_data".into(), "base64url".into(), None, vec![]),
                ("ttl".into(), "iso-duration".into(), None, vec![]),
                (
                    "seen".into(),
                    "datetime".into(),
                    Some("sec".into()),
                    vec![1]
                ),
            ]
        );
    }

    #[test]
    fn nullable_x_nu_produces_nullable_conversion() {
        let s =
            shape(r#"{"type": ["integer", "null"], "x-nu": {"type": "duration", "unit": "ms"}}"#)
                .unwrap();
        assert_eq!(s.ty.0, "oneof<duration, nothing>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].ty, "duration");
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));
        assert_eq!(s.conversions[0].nullable, vec![0]);

        // Also via OpenAPI 3.0 `nullable: true`.
        let mut oa = serde_json::json!({
            "type": "integer",
            "nullable": true,
            "x-nu": {"type": "duration", "unit": "ms"}
        });
        crate::dialect::from_openapi_30(&mut oa);
        let s2 = shape_of(&oa).unwrap();
        assert_eq!(s2.ty.0, "oneof<duration, nothing>");
        assert_eq!(s2.conversions.len(), 1);
        assert_eq!(s2.conversions[0].nullable, vec![0]);

        // Non-numeric nullable type with x-nu is still rejected.
        assert!(
            shape(r#"{"type": ["string", "null"], "x-nu": {"type": "duration", "unit": "ms"}}"#)
                .is_err()
        );
        assert!(
            shape(r#"{"type": ["integer", "string"], "x-nu": {"type": "duration", "unit": "ms"}}"#)
                .is_err()
        );
    }

    #[test]
    fn ref_siblings_are_merged() {
        let schema = r##"{
            "$defs": {
                "Base": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {"id": {"type": "integer"}}
                },
                "Millis": {"type": "integer"}
            },
            "$ref": "#/$defs/Base",
            "required": ["took"],
            "properties": {
                "took": {"$ref": "#/$defs/Millis", "x-nu": {"type": "duration", "unit": "ms"}},
                "note": {"type": "string"}
            }
        }"##;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.ty.0,
            "record<id: int, took: duration, note: oneof<string, nothing>>"
        );
        assert_eq!(s.fills, vec![fill(&["note"], &[], &[])]);
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].path, ["took"]);
        assert_eq!(s.conversions[0].ty, "duration");
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));
    }

    #[test]
    fn enum_and_const_respect_conversions_and_reject_empty_enum() {
        let dt_enum =
            shape(r#"{"type": "string", "format": "date-time", "enum": ["2026-01-01T00:00:00Z"]}"#)
                .unwrap();
        assert_eq!(dt_enum.ty.0, "datetime");
        assert_eq!(dt_enum.conversions.len(), 1);

        let dt_const =
            shape(r#"{"type": "string", "format": "date-time", "const": "2026-01-01T00:00:00Z"}"#)
                .unwrap();
        assert_eq!(dt_const.ty.0, "datetime");
        assert_eq!(dt_const.conversions.len(), 1);

        let dur_enum = shape(
            r#"{"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}, "enum": [100, 200]}"#,
        )
        .unwrap();
        assert_eq!(dur_enum.ty.0, "duration");
        assert_eq!(dur_enum.conversions.len(), 1);
        assert_eq!(dur_enum.conversions[0].unit.as_deref(), Some("ms"));

        let b64_const =
            shape(r#"{"type": "string", "contentEncoding": "base64", "const": "AQID"}"#).unwrap();
        assert_eq!(b64_const.ty.0, "binary");
        assert_eq!(b64_const.conversions.len(), 1);

        assert!(matches!(
            shape(r#"{"enum": []}"#),
            Err(Error::EmptyEnum { .. })
        ));
        assert!(matches!(
            shape(r#"{"type": "string", "enum": []}"#),
            Err(Error::EmptyEnum { .. })
        ));
        assert!(matches!(
            shape(r#"{"type": "string", "enum": [1, 2]}"#),
            Err(Error::EmptyEnum { .. })
        ));
        assert!(
            shape(
                r#"{"type": "string", "x-nu": {"type": "duration", "unit": "ms"}, "enum": ["a"]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn unions_refs_and_enums() {
        assert_eq!(
            ty(r#"{"type": ["string", "null"]}"#),
            "oneof<string, nothing>"
        );
        assert_eq!(
            ty(r#"{"anyOf": [{"type": "integer"}, {"type": "string"}, {"type": "integer"}]}"#),
            "oneof<int, string>"
        );
        assert_eq!(ty(r#"{"enum": ["a", "b"]}"#), "string");
        assert_eq!(ty(r#"{"const": 3}"#), "int");
        let defs = r##"{"$defs": {"id": {"type": "integer"}}, "type": "object", "required": ["id"], "properties": {"id": {"$ref": "#/$defs/id"}}}"##;
        assert_eq!(ty(defs), "record<id: int>");
        let cyclic = r##"{"$defs": {"node": {"type": "object", "required": ["next"], "properties": {"next": {"$ref": "#/$defs/node"}}}}, "$ref": "#/$defs/node"}"##;
        assert_eq!(ty(cyclic), "record<next: any>");
    }

    #[test]
    fn all_of_is_read_as_what_its_branches_say_together() {
        // Inheritance as OpenAPI writes it: a pet is a new pet with an id.
        let schema = r##"{"$defs": {"NewPet": {"type": "object", "required": ["name"],
            "properties": {"name": {"type": "string"}, "tag": {"type": "string"},
            "born": {"type": "string", "format": "date-time"}}}},
            "allOf": [{"$ref": "#/$defs/NewPet"}, {"type": "object", "required": ["id"],
            "properties": {"id": {"type": "integer"}}}]}"##;
        let pet = shape(schema).unwrap();
        assert_eq!(
            pet.ty.0,
            "record<name: string, tag: oneof<string, nothing>, born: oneof<datetime, nothing>, id: int>"
        );
        assert_eq!(
            pet.fills,
            vec![fill(&["tag"], &[], &[]), fill(&["born"], &[], &[])]
        );
        assert_eq!(pet.conversions.len(), 1);
        assert_eq!(pet.conversions[0].path, ["born"]);
        // The rows of a table, and what the keywords beside `allOf` add.
        let rows = r##"{"$defs": {"NewPet": {"type": "object", "required": ["name"],
            "properties": {"name": {"type": "string"}, "tag": {"type": "string"},
            "born": {"type": "string", "format": "date-time"}}},
            "Pet": {"allOf": [{"$ref": "#/$defs/NewPet"}, {"type": "object", "required": ["id"],
            "properties": {"id": {"type": "integer"}}}]}},
            "type": "array", "items": {"allOf": [{"$ref": "#/$defs/Pet"}],
            "properties": {"sold": {"type": "boolean"}}}}"##;
        assert_eq!(
            ty(rows),
            "table<name: string, tag: oneof<string, nothing>, born: oneof<datetime, nothing>, id: int, sold: oneof<bool, nothing>>"
        );
        // A property several branches describe is what they say together: required by
        // one, typed by the other; nullable by one, not by the other.
        let together = r#"{"allOf": [{"type": "object", "properties": {"id": {"type": "integer"},
            "tag": {"type": ["string", "null"]}}}, {"required": ["id"], "properties":
            {"id": {"minimum": 1}, "tag": {"type": "string"}}}]}"#;
        assert_eq!(ty(together), "record<id: int, tag: oneof<string, nothing>>");
        // `number` + `integer` intersection narrows cleanly to `int`.
        assert_eq!(
            ty(r#"{"allOf": [{"type": "number"}, {"type": "integer"}]}"#),
            "int"
        );
        assert_eq!(
            ty(r#"{"allOf": [{"type": "integer"}, {"type": "number"}]}"#),
            "int"
        );
        assert_eq!(
            ty(r#"{"allOf": [{"type": ["number", "null"]}, {"type": ["integer", "null"]}]}"#),
            "oneof<int, nothing>"
        );
        // Multi-branch `items` and `enum` merge cleanly.
        assert_eq!(
            ty(r#"{"allOf": [
                {"type": "array", "items": {"type": "object", "required": ["a"], "properties": {"a": {"type": "integer"}}}},
                {"items": {"required": ["b"], "properties": {"b": {"type": "string"}}}}
            ]}"#),
            "table<a: int, b: string>"
        );
        assert_eq!(
            ty(r#"{"allOf": [{"enum": ["a", "b"]}, {"enum": ["b", "c"]}]}"#),
            "string"
        );
        assert!(matches!(
            shape(r#"{"allOf": [{"enum": ["a"]}, {"enum": ["b"]}]}"#),
            Err(Error::Unsatisfiable { .. })
        ));
        // Branches that cannot all hold.
        for schema in [
            r#"{"allOf": [{"type": "string"}, {"type": "integer"}]}"#,
            r#"{"allOf": [{"type": "string", "format": "date-time"}, {"type": "string", "format": "email"}]}"#,
        ] {
            assert!(
                matches!(shape(schema), Err(Error::Unsatisfiable { .. })),
                "{schema}"
            );
        }
        // A branch naming itself adds nothing the second time round.
        let cyclic = r##"{"$defs": {"Node": {"allOf": [{"$ref": "#/$defs/Node"}, {"type": "object",
            "required": ["next"], "properties": {"next": {"$ref": "#/$defs/Node"}}}]}},
            "$ref": "#/$defs/Node"}"##;
        assert_eq!(ty(cyclic), "record<next: any>");
    }

    #[test]
    fn list_tuple_map_and_discriminated_union_conversions() {
        // List of date-time.
        let list_dt =
            shape(r#"{"type": "array", "items": {"type": "string", "format": "date-time"}}"#)
                .unwrap();
        assert_eq!(list_dt.ty.0, "list<datetime>");
        assert_eq!(list_dt.conversions.len(), 1);
        assert_eq!(list_dt.conversions[0].steps, vec![Step::Each { from: 0 }]);

        // Closed prefixItems tuple with conversion.
        let tuple = shape(
            r#"{"type": "array", "prefixItems": [{"type": "string", "format": "date-time"}, {"type": "integer"}], "items": false}"#,
        )
        .unwrap();
        assert_eq!(tuple.ty.0, "list<oneof<datetime, int>>");
        assert_eq!(tuple.conversions.len(), 1);
        assert_eq!(tuple.conversions[0].steps, vec![Step::Index { index: 0 }]);

        // prefixItems with typed tail items.
        let tuple_tail = shape(
            r#"{"type": "array", "prefixItems": [{"type": "string"}], "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}"#,
        )
        .unwrap();
        assert_eq!(tuple_tail.ty.0, "list<oneof<string, duration>>");
        assert_eq!(tuple_tail.conversions.len(), 1);
        assert_eq!(
            tuple_tail.conversions[0].steps,
            vec![Step::Each { from: 1 }]
        );

        // Typed additionalProperties map with conversion.
        let map = shape(
            r#"{"type": "object", "properties": {"label": {"type": "string"}}, "required": ["label"], "additionalProperties": {"type": "string", "format": "date-time"}}"#,
        )
        .unwrap();
        assert_eq!(map.ty.0, "record<label: string>");
        assert_eq!(map.conversions.len(), 1);
        assert_eq!(
            map.conversions[0].steps,
            vec![Step::Values {
                exclude: vec!["label".into()]
            }]
        );

        // Discriminated oneOf union with conversion on one arm.
        let disc = shape(
            r#"{
                "oneOf": [
                    {"type": "object", "required": ["kind", "at"], "properties": {"kind": {"const": "event"}, "at": {"type": "string", "format": "date-time"}}},
                    {"type": "object", "required": ["kind", "n"], "properties": {"kind": {"const": "count"}, "n": {"type": "integer"}}}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            disc.ty.0,
            "oneof<record<kind: string, at: datetime>, record<kind: string, n: int>>"
        );
        assert_eq!(disc.conversions.len(), 1);
        assert_eq!(
            disc.conversions[0].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::String("event".into())],
                },
                Step::Field {
                    name: "at".into(),
                    optional: false,
                },
            ]
        );
    }

    #[test]
    fn what_cannot_be_read_is_an_error() {
        assert!(
            shape(r#"{"type": "string", "x-nu": {"type": "duration", "unit": "ms"}}"#).is_err()
        );
        assert!(
            shape(r#"{"type": "integer", "x-nu": {"type": "duration", "unit": "parsecs"}}"#)
                .is_err()
        );
        assert!(shape(r##"{"$ref": "https://example.com/x.json"}"##).is_err());
    }

    #[test]
    fn recursive_all_of_and_union_sibling_merges_terminate_without_stack_overflow() {
        // Blocker 1a: recursive root `#` inside `allOf`.
        let root_all_of =
            r##"{"type": "object", "properties": {"child": {"allOf": [{"$ref": "#"}]}}}"##;
        let s = shape(root_all_of).unwrap();
        assert_eq!(s.ty.0, "record<child: any>");

        // Blocker 1b: recursive `$defs` node entered through `allOf` (not direct `$ref`).
        let defs_all_of = r##"{
            "$defs": {
                "Node": {
                    "type": "object",
                    "required": ["val"],
                    "properties": {
                        "val": {"type": "integer"},
                        "child": {"allOf": [{"$ref": "#/$defs/Node"}]}
                    }
                }
            },
            "type": "object",
            "required": ["root"],
            "properties": {
                "root": {"allOf": [{"$ref": "#/$defs/Node"}]}
            }
        }"##;
        let s = shape(defs_all_of).unwrap();
        assert_eq!(s.ty.0, "record<root: record<val: int, child: any>>");

        // Blocker 1c: recursive root `#` inside union with sibling constraints.
        let root_union_sib = r##"{
            "type": "object",
            "properties": {
                "child": {
                    "type": "object",
                    "oneOf": [{"$ref": "#"}, {"type": "null"}]
                }
            }
        }"##;
        let s = shape(root_union_sib).unwrap();
        assert_eq!(s.ty.0, "record<child: oneof<record, nothing>>");

        // Blocker 1d: recursive `$defs` node inside union with sibling constraints (single survivor and multi-branch).
        let defs_union_sib = r##"{
            "$defs": {
                "Node": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "integer"},
                        "next": {
                            "type": "object",
                            "oneOf": [{"$ref": "#/$defs/Node"}, {"type": "string"}]
                        }
                    }
                }
            },
            "type": "object",
            "required": ["start"],
            "properties": {
                "start": {
                    "type": "object",
                    "oneOf": [{"$ref": "#/$defs/Node"}, {"type": "string"}]
                }
            }
        }"##;
        let s = shape(defs_union_sib).unwrap();
        assert_eq!(
            s.ty.0,
            "record<start: record<id: int, next: oneof<record, nothing>>>"
        );

        // Blocker 1e: mutual recursion across `$defs` through union sibling merging.
        let mutual = r##"{
            "$defs": {
                "A": {
                    "type": "object",
                    "oneOf": [{"$ref": "#/$defs/B"}, {"type": "null"}]
                },
                "B": {
                    "type": "object",
                    "required": ["kind"],
                    "properties": {
                        "kind": {"const": "b"},
                        "back": {"$ref": "#/$defs/A"}
                    }
                }
            },
            "$ref": "#/$defs/A"
        }"##;
        let s = shape(mutual).unwrap();
        assert_eq!(s.ty.0, "record<kind: string, back: any>");
    }

    #[test]
    fn nullable_row_objects_use_list_steps_with_if_not_null_instead_of_table_paths() {
        // Blocker 3: `items` with `type: ["object", "null"]` cannot be a table.
        let schema = r#"{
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
                                    "opt": {"type": "integer"}
                                }
                            }
                        }
                    }
                }
            }
        }"#;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.ty.0,
            "record<outer: list<oneof<record<at: datetime>, nothing>>>"
        );
        assert!(s.fills.is_empty(), "fills should be empty: {:?}", s.fills);
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(
            s.conversions[0].steps,
            vec![
                Step::Field {
                    name: "outer".into(),
                    optional: false,
                },
                Step::Each { from: 0 },
                Step::IfNotNull,
                Step::Field {
                    name: "at".into(),
                    optional: false,
                },
            ]
        );
    }

    #[test]
    fn all_of_preserves_branch_local_items_prefix_items_and_additional_properties_scope() {
        // Blocker 4a: `items` in branch 1 still applies to index 0 alongside branch 2's `prefixItems`.
        let arr_schema = r#"{
            "type": "array",
            "allOf": [
                {"items": {"type": "string", "format": "date-time"}},
                {"prefixItems": [{"type": "string"}]}
            ]
        }"#;
        let arr = shape(arr_schema).unwrap();
        assert_eq!(arr.ty.0, "list<datetime>");
        assert_eq!(arr.conversions.len(), 2);
        assert_eq!(arr.conversions[0].steps, vec![Step::Index { index: 0 }]);
        assert_eq!(arr.conversions[0].ty, "datetime");
        assert_eq!(arr.conversions[1].steps, vec![Step::Each { from: 1 }]);
        assert_eq!(arr.conversions[1].ty, "datetime");

        // Blocker 4b: branch 1's `properties` still receive branch 2's `additionalProperties`.
        let obj_schema = r#"{
            "type": "object",
            "allOf": [
                {
                    "required": ["a"],
                    "properties": {"a": {"type": "string"}}
                },
                {
                    "additionalProperties": {"type": "string", "format": "date-time"}
                }
            ]
        }"#;
        let obj = shape(obj_schema).unwrap();
        assert_eq!(obj.ty.0, "record<a: datetime>");
        assert_eq!(obj.conversions.len(), 2);
        assert_eq!(obj.conversions[0].path, vec!["a"]);
        assert_eq!(obj.conversions[0].ty, "datetime");
        assert_eq!(
            obj.conversions[1].steps,
            vec![Step::Values {
                exclude: vec!["a".into()],
            }]
        );
        assert_eq!(obj.conversions[1].ty, "datetime");

        // Blocker 4c: branch 2's own `properties` are excluded from branch 2's `additionalProperties`,
        // while branch 1's `properties` are NOT excluded from branch 2's `additionalProperties`.
        let mixed_schema = r#"{
            "type": "object",
            "allOf": [
                {"required": ["a"], "properties": {"a": {"type": "string"}}},
                {
                    "required": ["b"],
                    "properties": {"b": {"type": "integer"}},
                    "additionalProperties": {"type": "string", "format": "date-time"}
                }
            ]
        }"#;
        let mixed = shape(mixed_schema).unwrap();
        assert_eq!(mixed.ty.0, "record<a: datetime, b: int>");
        assert_eq!(mixed.conversions.len(), 2);
        assert_eq!(mixed.conversions[0].path, vec!["a"]);
        assert_eq!(
            mixed.conversions[1].steps,
            vec![Step::Values {
                exclude: vec!["a".into(), "b".into()],
            }]
        );

        // Blocker 4d: branch-local `additionalProperties: false` forbids a sibling branch's required property.
        let forbidden_req = r#"{
            "type": "object",
            "allOf": [
                {"required": ["x"], "properties": {"x": {"type": "string"}}},
                {"additionalProperties": false}
            ]
        }"#;
        assert!(matches!(
            shape(forbidden_req),
            Err(Error::Unsatisfiable { .. })
        ));
    }

    #[test]
    fn explicit_discriminator_mapping_survives_union_sibling_constraints() {
        // Blocker 5: `"type": "object"` beside `discriminator.mapping` + `oneOf` of `$ref` branches.
        let schema = r##"{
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
                    "cnt": "Count"
                }
            },
            "oneOf": [
                {"$ref": "#/$defs/Event"},
                {"$ref": "#/$defs/Count"}
            ]
        }"##;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.ty.0,
            "oneof<record<kind: string, at: datetime>, record<kind: string, n: int>>"
        );
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(
            s.conversions[0].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::String("evt".into())],
                },
                Step::Field {
                    name: "at".into(),
                    optional: false,
                },
            ]
        );
    }

    #[test]
    fn json_integer_equality_is_exact_above_f64_precision() {
        // Non-blocking 1: 2^53 (9007199254740992) != 2^53 + 1 (9007199254740993), even though both
        // cast to the same f64.
        let disjoint = r#"{
            "allOf": [
                {"const": 9007199254740992},
                {"const": 9007199254740993}
            ]
        }"#;
        assert!(matches!(shape(disjoint), Err(Error::Unsatisfiable { .. })));

        // Exact integer equals its exact float representation, but not an adjacent integer.
        let same = r#"{
            "allOf": [
                {"const": 9007199254740992},
                {"const": 9007199254740992.0}
            ]
        }"#;
        assert_eq!(ty(same), "int");

        let diff_float = r#"{
            "allOf": [
                {"const": 9007199254740993},
                {"const": 9007199254740992.0}
            ]
        }"#;
        assert!(matches!(
            shape(diff_float),
            Err(Error::Unsatisfiable { .. })
        ));
    }
}
