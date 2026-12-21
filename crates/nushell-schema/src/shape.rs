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
    /// Every dynamic property value of an object (`additionalProperties`), skipping fixed `properties` and sibling `patternProperties`.
    Values {
        /// Fixed property names excluded from `additionalProperties`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude: Vec<String>,
        /// Regex patterns (from sibling `patternProperties`) excluded from `additionalProperties`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude_patterns: Vec<String>,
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
    #[error(
        "{place}: `$ref` {reference:?} is not local; only local `#/...` pointers and `#<anchor>` references are followed"
    )]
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
    /// A conversion inside `patternProperties`, where overlapping regexes can disagree on how to convert a property.
    #[error(
        "{place}: a {what} inside `patternProperties` `{pattern}` cannot be converted after \
         decoding"
    )]
    ConvertedInPattern {
        /// Where in the value.
        place: String,
        /// The regex pattern.
        pattern: String,
        /// The conversion's type.
        what: String,
    },
    /// A `patternProperties` key that is not a valid regular expression.
    #[error("{place}: invalid `patternProperties` regex `{pattern}`: {why}")]
    InvalidPattern {
        /// Where in the value.
        place: String,
        /// The invalid regex pattern.
        pattern: String,
        /// Why compilation failed.
        why: String,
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
    };
    let root_expr = SchemaExpr::single(
        schema.clone(),
        String::new(),
        String::new(),
        vec![String::new()],
    );
    let ty = reader.eval_expr(&root_expr, &Place::top())?;
    Ok(Shape {
        ty: NuType(ty),
        fills: reader.fills,
        conversions: reader.conversions,
    })
}

/// A JSON Schema node paired with its document pointer, active `$id` resource pointer, and `$ref` ancestry along the path that produced it.
#[derive(Clone, PartialEq)]
struct ScopedSchema {
    schema: Json,
    pointer: String,
    resource_ptr: String,
    refs: Vec<String>,
}

/// One or more independently scoped schema nodes that must all hold simultaneously (`allOf`).
#[derive(Clone)]
struct SchemaExpr(Vec<ScopedSchema>);

impl SchemaExpr {
    fn single(schema: Json, pointer: String, resource_ptr: String, refs: Vec<String>) -> Self {
        Self(vec![ScopedSchema {
            schema,
            pointer,
            resource_ptr,
            refs,
        }])
    }
}

#[derive(Clone)]
struct ScopedBranch {
    object: serde_json::Map<String, Json>,
    pointer: String,
    resource_ptr: String,
    refs: Vec<String>,
    /// Active member subschema from a stripped `oneOf`/`anyOf` that supplies evaluation annotations to this branch's `unevaluatedItems`/`unevaluatedProperties`.
    uneval_children: Vec<ScopedSchema>,
    /// Alternate sibling members from a stripped `anyOf` that may also validate and dynamically evaluate extra items/properties.
    uneval_alt_children: Vec<ScopedSchema>,
}

#[derive(Clone, Default)]
struct ItemEvalScope {
    uncond_all: bool,
    uncond_prefix: usize,
    dyn_all: bool,
    dyn_prefix: usize,
    opaque_or_contains: bool,
}

impl ItemEvalScope {
    fn is_dynamic(&self) -> bool {
        !self.uncond_all
            && (self.opaque_or_contains || self.dyn_all || self.dyn_prefix > self.uncond_prefix)
    }

    fn merge_uncond(&mut self, other: &Self) {
        self.uncond_all |= other.uncond_all;
        self.uncond_prefix = self.uncond_prefix.max(other.uncond_prefix);
        self.dyn_all |= other.dyn_all;
        self.dyn_prefix = self.dyn_prefix.max(other.dyn_prefix);
        self.opaque_or_contains |= other.opaque_or_contains;
    }

    fn merge_dyn(&mut self, other: &Self) {
        self.dyn_all |= other.uncond_all || other.dyn_all;
        self.dyn_prefix = self
            .dyn_prefix
            .max(other.uncond_prefix.max(other.dyn_prefix));
        self.opaque_or_contains |= other.opaque_or_contains;
    }
}

#[derive(Clone, Default)]
struct PropEvalScope {
    uncond_all: bool,
    uncond_props: Vec<String>,
    uncond_patterns: Vec<String>,
    dyn_all: bool,
    dyn_props: Vec<String>,
    dyn_patterns: Vec<String>,
    opaque: bool,
}

impl PropEvalScope {
    fn push_unique(dst: &mut Vec<String>, item: &str) {
        if !dst.iter().any(|s| s == item) {
            dst.push(item.to_string());
        }
    }

    fn merge_uncond(&mut self, other: &Self) {
        self.uncond_all |= other.uncond_all;
        for p in &other.uncond_props {
            Self::push_unique(&mut self.uncond_props, p);
        }
        for pat in &other.uncond_patterns {
            Self::push_unique(&mut self.uncond_patterns, pat);
        }
        self.dyn_all |= other.dyn_all;
        for p in &other.dyn_props {
            Self::push_unique(&mut self.dyn_props, p);
        }
        for pat in &other.dyn_patterns {
            Self::push_unique(&mut self.dyn_patterns, pat);
        }
        self.opaque |= other.opaque;
    }

    fn merge_dyn(&mut self, other: &Self) {
        self.dyn_all |= other.uncond_all || other.dyn_all;
        for p in other.uncond_props.iter().chain(&other.dyn_props) {
            Self::push_unique(&mut self.dyn_props, p);
        }
        for pat in other.uncond_patterns.iter().chain(&other.dyn_patterns) {
            Self::push_unique(&mut self.dyn_patterns, pat);
        }
        self.opaque |= other.opaque;
    }

    fn covers_prop(&self, key: &str, place: &Place) -> Result<bool, Error> {
        if self.uncond_all || self.uncond_props.iter().any(|k| k == key) {
            return Ok(true);
        }
        for pat in &self.uncond_patterns {
            if pattern_matches(pat, key, place)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_dynamic(&self, place: &Place) -> Result<bool, Error> {
        if self.uncond_all {
            return Ok(false);
        }
        if self.opaque || self.dyn_all {
            return Ok(true);
        }
        for p in &self.dyn_props {
            if !self.covers_prop(p, place)? {
                return Ok(true);
            }
        }
        for pat in &self.dyn_patterns {
            if !self.uncond_patterns.iter().any(|u| u == pat) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Clone)]
enum MergedItems {
    False,
    Schema(SchemaExpr),
}

#[derive(Clone)]
struct ScopedUnion {
    keyword: &'static str,
    raw: Json,
    resource_ptr: String,
    refs: Vec<String>,
    members: Vec<ScopedSchema>,
}

#[derive(Clone)]
struct MergedNode {
    branches: Vec<ScopedBranch>,
    ty: Option<Json>,
    required: Vec<String>,
    min_items: Option<u64>,
    max_items: Option<u64>,
    enum_values: Option<Vec<Json>>,
    const_value: Option<Json>,
    x_nu: Option<Json>,
    formats: Vec<String>,
    content_encodings: Vec<String>,
    unions: Vec<ScopedUnion>,
    properties: Option<Vec<(String, SchemaExpr)>>,
    has_additional_properties: bool,
    additional_properties: Option<(SchemaExpr, Vec<String>, Vec<String>)>,
    has_pattern_properties: bool,
    pattern_checks: Vec<(String, SchemaExpr)>,
    dynamic_uneval_props: Vec<ScopedSchema>,
    object_unsatisfiable: Option<&'static str>,
    array_unsatisfiable: Option<&'static str>,
    prefix_items: Option<Vec<SchemaExpr>>,
    items: Option<MergedItems>,
    dynamic_uneval_items: Vec<ScopedSchema>,
}

struct ContainerObjects {
    uncond: Vec<ScopedBranch>,
    branch: Vec<ScopedBranch>,
    has_opaque_ref: bool,
}

struct UnionMember {
    merged: MergedNode,
    raw_ref: Option<String>,
}

struct Reader<'a> {
    root: &'a Json,
    fills: Vec<Fill>,
    conversions: Vec<Conversion>,
}

/// Where in the value a schema node sits: its cell path, whether a list, union, or unfilled optional property stands between it and the top (where no fill reaches), whether an undiscriminated union stands above it (where conversions cannot run), whether any enclosing array enforces `uniqueItems: true`, whether any enclosing scope encountered an unresolved `$ref`, `$dynamicRef`, or `$recursiveRef`, the prefixes of its path that may be null or are tables, any unconditional or conditional container literals constraining this position, and the full navigation steps when crossing lists, tuples, dynamic maps, or discriminated unions.
#[derive(Clone)]
struct Place {
    path: Vec<String>,
    in_list: bool,
    in_union: bool,
    in_undiscriminated_union: bool,
    widen_integer: bool,
    in_unfilled_optional: bool,
    in_unique_array: bool,
    in_opaque_ref: bool,
    nullable: Vec<usize>,
    tables: Vec<usize>,
    steps: Vec<Step>,
    needs_steps: bool,
    container_literals: Option<Vec<Json>>,
    branch_container_literals: Vec<Vec<Json>>,
    uncond_subschemas: Vec<ScopedSchema>,
    branch_subschemas: Vec<ScopedSchema>,
    presence_subschemas: Vec<ScopedSchema>,
}

impl Place {
    fn top() -> Self {
        Place {
            path: Vec::new(),
            in_list: false,
            in_union: false,
            in_undiscriminated_union: false,
            widen_integer: false,
            in_unfilled_optional: false,
            in_unique_array: false,
            in_opaque_ref: false,
            nullable: Vec::new(),
            tables: Vec::new(),
            steps: Vec::new(),
            needs_steps: false,
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
        }
    }

    fn with_widen_integer(mut self) -> Self {
        self.widen_integer = true;
        self
    }

    fn with_presence_subschemas(mut self, presence_subschemas: Vec<ScopedSchema>) -> Self {
        self.presence_subschemas = presence_subschemas;
        self
    }

    fn with_unique_array(mut self, in_unique: bool) -> Self {
        self.in_unique_array |= in_unique;
        self
    }

    fn with_opaque_ref(mut self, in_opaque: bool) -> Self {
        self.in_opaque_ref |= in_opaque;
        self
    }

    fn with_container_literals(mut self, container_literals: Option<Vec<Json>>) -> Self {
        self.container_literals = container_literals;
        self
    }

    fn with_branch_container_literals(mut self, branch_container_literals: Vec<Vec<Json>>) -> Self {
        self.branch_container_literals = branch_container_literals;
        self
    }

    fn with_uncond_subschemas(mut self, uncond_subschemas: Vec<ScopedSchema>) -> Self {
        self.uncond_subschemas = uncond_subschemas;
        self
    }

    fn with_branch_subschemas(mut self, branch_subschemas: Vec<ScopedSchema>) -> Self {
        self.branch_subschemas = branch_subschemas;
        self
    }

    /// Whether a cell path reaches this place in every value the schema describes (for `Fill`).
    fn reached(&self) -> bool {
        !self.in_list && !self.in_union && !self.in_unfilled_optional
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional || (optional && !filled),
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable,
            tables: self.tables.clone(),
            steps,
            needs_steps: self.needs_steps || (optional && !filled),
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: nulls,
            tables: self.tables.clone(),
            steps,
            needs_steps: self.needs_steps,
            container_literals: self.container_literals.clone(),
            branch_container_literals: self.branch_container_literals.clone(),
            uncond_subschemas: self.uncond_subschemas.clone(),
            branch_subschemas: self.branch_subschemas.clone(),
            presence_subschemas: self.presence_subschemas.clone(),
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
        }
    }

    fn map_values(&self, exclude: Vec<String>, exclude_patterns: Vec<String>) -> Self {
        let mut steps = self.steps.clone();
        steps.push(Step::Values {
            exclude,
            exclude_patterns,
        });
        Place {
            path: self.path.clone(),
            in_list: true,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables,
            steps,
            needs_steps: self.needs_steps,
            container_literals: None,
            branch_container_literals: Vec::new(),
            uncond_subschemas: Vec::new(),
            branch_subschemas: Vec::new(),
            presence_subschemas: Vec::new(),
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
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps,
            needs_steps: true,
            container_literals: self.container_literals.clone(),
            branch_container_literals: self.branch_container_literals.clone(),
            uncond_subschemas: self.uncond_subschemas.clone(),
            branch_subschemas: self.branch_subschemas.clone(),
            presence_subschemas: self.presence_subschemas.clone(),
        }
    }

    /// The same place inside an untyped container schema (`properties`, `additionalProperties`, `patternProperties`, `items`, or `prefixItems` without an explicit constraining `type`): scalars and other JSON types remain valid, so no optional-field `Fill` may be emitted and every conversion beneath it must navigate with explicit runtime-guarded `Step`s.
    fn untyped_container(&self) -> Self {
        Place {
            path: self.path.clone(),
            in_list: true,
            in_union: self.in_union,
            in_undiscriminated_union: self.in_undiscriminated_union,
            widen_integer: self.widen_integer,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps: self.steps.clone(),
            needs_steps: true,
            container_literals: self.container_literals.clone(),
            branch_container_literals: self.branch_container_literals.clone(),
            uncond_subschemas: self.uncond_subschemas.clone(),
            branch_subschemas: self.branch_subschemas.clone(),
            presence_subschemas: self.presence_subschemas.clone(),
        }
    }

    /// The same place, as one member of an undiscriminated union of several shapes sees it.
    fn undiscriminated_member(&self) -> Self {
        Place {
            path: self.path.clone(),
            in_list: self.in_list,
            in_union: true,
            in_undiscriminated_union: true,
            widen_integer: true,
            in_unfilled_optional: self.in_unfilled_optional,
            in_unique_array: self.in_unique_array,
            in_opaque_ref: self.in_opaque_ref,
            nullable: self.nullable.clone(),
            tables: self.tables.clone(),
            steps: self.steps.clone(),
            needs_steps: self.needs_steps,
            container_literals: self.container_literals.clone(),
            branch_container_literals: self.branch_container_literals.clone(),
            uncond_subschemas: self.uncond_subschemas.clone(),
            branch_subschemas: self.branch_subschemas.clone(),
            presence_subschemas: self.presence_subschemas.clone(),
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
            | "not"
            | "$dynamicRef"
            | "$recursiveRef"
            | "type"
            | "properties"
            | "patternProperties"
            | "propertyNames"
            | "required"
            | "dependentRequired"
            | "minProperties"
            | "maxProperties"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "items"
            | "prefixItems"
            | "unevaluatedItems"
            | "contains"
            | "minContains"
            | "maxContains"
            | "uniqueItems"
            | "minItems"
            | "maxItems"
            | "pattern"
            | "minLength"
            | "maxLength"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "enum"
            | "const"
            | "x-nu"
            | "format"
            | "contentEncoding"
            | "discriminator"
            | "if"
            | "then"
            | "else"
            | "dependentSchemas"
    )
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

fn embedded_resource_id(object: &serde_json::Map<String, Json>) -> Option<&str> {
    let id = object.get("$id")?.as_str()?;
    let base = id.split('#').next().unwrap_or("");
    if base.is_empty() { None } else { Some(base) }
}

fn escape_json_pointer_segment(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn unescape_json_pointer_segment(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

/// Resolve an unambiguous local `$anchor` or `$dynamicAnchor` within the schema resource rooted at `resource_ptr`, stopping at nested `$id` resource boundaries and ignoring non-schema literal payloads.
fn resolve_local_anchor<'a>(
    resource_root: &'a Json,
    resource_ptr: &str,
    anchor: &str,
) -> Option<(&'a Json, String, String)> {
    fn visit<'a>(
        node: &'a Json,
        pointer: &str,
        is_resource_root: bool,
        anchor: &str,
        found: &mut Option<(&'a Json, String)>,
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
            .and_then(Json::as_str)
            .is_some_and(|a| a == anchor)
            || obj
                .get("$dynamicAnchor")
                .and_then(Json::as_str)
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
                    let child_ptr = format!("{pointer}/{}", escape_json_pointer_segment(kw));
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
                            let child_ptr =
                                format!("{pointer}/{kw}/{}", escape_json_pointer_segment(k));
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
    found.map(|(target, ptr)| (target, ptr, resource_ptr.to_string()))
}

/// Resolve a local JSON Pointer (`""` or `"/..."`) or plain-name `$anchor` / `$dynamicAnchor` fragment relative to `resource_ptr`, updating the active resource pointer if traversal crosses an embedded `$id`.
fn resolve_local_ref<'a>(
    root: &'a Json,
    resource_ptr: &str,
    local_pointer: &str,
) -> Option<(&'a Json, String, String)> {
    let mut cur_val = root.pointer(resource_ptr)?;
    let mut cur_ptr = resource_ptr.to_string();
    let mut cur_res = resource_ptr.to_string();
    if local_pointer.is_empty() {
        return Some((cur_val, cur_ptr, cur_res));
    }
    if let Some(rest) = local_pointer.strip_prefix('/') {
        for raw_seg in rest.split('/') {
            let seg = unescape_json_pointer_segment(raw_seg);
            cur_val = match cur_val {
                Json::Object(map) => map.get(&seg)?,
                Json::Array(arr) => arr.get(seg.parse::<usize>().ok()?)?,
                _ => return None,
            };
            cur_ptr.push('/');
            cur_ptr.push_str(&escape_json_pointer_segment(&seg));
            if cur_val.as_object().and_then(embedded_resource_id).is_some() {
                cur_res = cur_ptr.clone();
            }
        }
        return Some((cur_val, cur_ptr, cur_res));
    }
    resolve_local_anchor(cur_val, resource_ptr, local_pointer)
}

/// Translate an ECMA-262 regex pattern into an equivalent Rust `fancy-regex` pattern and verify compilation.
pub fn translate_ecma_regex(pattern: &str) -> Result<String, String> {
    let translated = jsonschema_regex::to_rust_regex(pattern)
        .map_err(|()| format!("invalid ECMA-262 regex `{pattern}`"))?;
    fancy_regex::Regex::new(&translated)
        .map_err(|err| format!("invalid regex `{pattern}`: {err}"))?;
    Ok(translated.into_owned())
}

/// Test whether `text` matches an ECMA-262 regex pattern using the same translation and `fancy-regex` engine as `jsonschema` and Nushell `=~`.
pub fn ecma_regex_is_match(pattern: &str, text: &str) -> Result<bool, String> {
    let translated = jsonschema_regex::to_rust_regex(pattern)
        .map_err(|()| format!("invalid ECMA-262 regex `{pattern}`"))?;
    let re = fancy_regex::Regex::new(&translated)
        .map_err(|err| format!("invalid regex `{pattern}`: {err}"))?;
    re.is_match(text)
        .map_err(|err| format!("failed matching regex `{pattern}`: {err}"))
}

fn compile_pattern(pattern: &str, place: &Place) -> Result<fancy_regex::Regex, Error> {
    let translated = translate_ecma_regex(pattern).map_err(|why| Error::InvalidPattern {
        place: place.describe(),
        pattern: pattern.to_string(),
        why,
    })?;
    fancy_regex::Regex::new(&translated).map_err(|err| Error::InvalidPattern {
        place: place.describe(),
        pattern: pattern.to_string(),
        why: err.to_string(),
    })
}

fn pattern_matches(pattern: &str, text: &str, place: &Place) -> Result<bool, Error> {
    let re = compile_pattern(pattern, place)?;
    re.is_match(text).map_err(|err| Error::InvalidPattern {
        place: place.describe(),
        pattern: pattern.to_string(),
        why: err.to_string(),
    })
}

/// Validate that a schema object carrying `x-nu` declares a valid local numeric `type` and recognized `x-nu` kind/unit, matching `vocab.schema.json`.
fn validate_local_x_nu(object: &serde_json::Map<String, Json>, place: &Place) -> Result<(), Error> {
    let Some(nu) = object.get("x-nu") else {
        return Ok(());
    };
    let counted = |why| Error::Counted {
        place: place.describe(),
        why,
    };
    let not_a_number = |what: String| counted(CountedError::NotANumber(what));
    match object.get("type") {
        Some(Json::String(s)) if matches!(s.as_str(), "integer" | "number") => {}
        Some(Json::String(other)) => return Err(not_a_number(other.clone())),
        Some(Json::Array(arr)) => {
            let mut has_numeric = false;
            for item in arr {
                match item.as_str() {
                    Some("integer" | "number") => has_numeric = true,
                    Some("null") => {}
                    Some(other) => return Err(not_a_number(other.to_string())),
                    None => return Err(not_a_number("untyped".to_string())),
                }
            }
            if !has_numeric {
                if arr.iter().any(|v| v.as_str() == Some("null")) {
                    return Err(not_a_number("null".to_string()));
                }
                return Err(not_a_number("untyped".to_string()));
            }
        }
        _ => return Err(not_a_number("untyped".to_string())),
    }
    let kind = nu
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| counted(CountedError::NoType))?;
    let unit = nu
        .get("unit")
        .and_then(Json::as_str)
        .ok_or_else(|| counted(CountedError::NoUnit))?;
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
            units: units.iter().map(|u| u.to_string()).collect(),
        }));
    }
    Ok(())
}

impl Reader<'_> {
    fn eval_expr(&mut self, expr: &SchemaExpr, place: &Place) -> Result<String, Error> {
        let Some(branches) = self.collect_expr_branches(expr, place)? else {
            return Err(Error::Unsatisfiable {
                place: place.describe(),
                keyword: "false".to_string(),
            });
        };
        if branches.is_empty() {
            return Ok("any".to_string());
        }
        let merged = self.merge_branches(&branches, place)?;
        self.eval_merged(&merged, place)
    }

    fn eval_merged(&mut self, merged: &MergedNode, place: &Place) -> Result<String, Error> {
        if let Some(target_union) = merged.unions.iter().min_by_key(|u| u.members.len()) {
            return self.union(target_union, merged, place);
        }
        let mut types: Vec<&str> = Vec::new();
        match merged.ty.as_ref() {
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
            return self.multi_type(merged, &types, place);
        }
        let ty = types.first().copied();
        if let Some(values) = &merged.enum_values {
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
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: "enum".to_string(),
                });
            }
            if matched.iter().all(|val| val.is_null()) {
                return Ok("nothing".to_string());
            }
            return self.eval_literals(merged, ty, &matched, "enum", place);
        }
        if let Some(value) = &merged.const_value {
            if let Some(t) = ty
                && !value_matches_json_type(value, t)
            {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: "const".to_string(),
                });
            }
            if value.is_null() {
                return Ok("nothing".to_string());
            }
            return self.eval_literals(merged, ty, &[value], "const", place);
        }
        if let Some(nu) = &merged.x_nu {
            if ty == Some("null") {
                return Ok("nothing".to_string());
            }
            return self.counted(merged, nu, ty, place);
        }
        match ty {
            Some("object") => self.object(merged, place),
            Some("array") => self.array(merged, place),
            Some("string") => Ok(self.string_type(merged, place)),
            Some("integer") => {
                if place.widen_integer {
                    Ok("number".to_string())
                } else {
                    self.convert(place, "int", None);
                    Ok("int".to_string())
                }
            }
            Some("number") => Ok("number".to_string()),
            Some("boolean") => Ok("bool".to_string()),
            Some("null") => Ok("nothing".to_string()),
            Some(other) => Err(Error::UnknownType {
                place: place.describe(),
                ty: other.to_string(),
            }),
            None => {
                let has_obj = merged.properties.is_some()
                    || merged.has_additional_properties
                    || merged.has_pattern_properties
                    || !merged.dynamic_uneval_props.is_empty();
                let has_arr = merged.items.is_some()
                    || merged.prefix_items.is_some()
                    || !merged.dynamic_uneval_items.is_empty();
                if has_obj || has_arr {
                    let untyped_place = place.untyped_container();
                    if has_obj {
                        let fills_len = self.fills.len();
                        let convs_len = self.conversions.len();
                        match self.object(merged, &untyped_place) {
                            Ok(_) => {}
                            Err(Error::Unsatisfiable { .. }) => {
                                self.fills.truncate(fills_len);
                                self.conversions.truncate(convs_len);
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    if has_arr {
                        let fills_len = self.fills.len();
                        let convs_len = self.conversions.len();
                        match self.array(merged, &untyped_place) {
                            Ok(_) => {}
                            Err(Error::Unsatisfiable { .. }) => {
                                self.fills.truncate(fills_len);
                                self.conversions.truncate(convs_len);
                            }
                            Err(err) => return Err(err),
                        }
                    }
                }
                Ok("any".to_string())
            }
        }
    }

    /// Evaluate `enum`/`const` schemas without short-circuiting structural derivation on objects or arrays, so nested conversions and fills are preserved while structurally unsatisfiable container literals are still rejected.
    fn eval_literals(
        &mut self,
        merged: &MergedNode,
        ty: Option<&str>,
        matched: &[&Json],
        keyword: &str,
        place: &Place,
    ) -> Result<String, Error> {
        let has_null = matched.iter().any(|val| val.is_null());
        let has_obj = matched.iter().any(|val| val.is_object());
        let has_arr = matched.iter().any(|val| val.is_array());
        let has_scalar = matched
            .iter()
            .any(|val| !val.is_null() && !val.is_object() && !val.is_array());

        if has_obj && !has_arr && !has_scalar {
            let any_valid_obj = matched.iter().any(|val| {
                val.as_object()
                    .is_some_and(|obj| self.object_literal_compatible(merged, obj, place))
            });
            if !any_valid_obj {
                if has_null {
                    return Ok("nothing".to_string());
                }
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                });
            }
            let obj_ty = self.object(merged, &place.or_null(has_null))?;
            return Ok(if has_null {
                oneof(vec![obj_ty, "nothing".to_string()])
            } else {
                obj_ty
            });
        }

        if has_arr && !has_obj && !has_scalar {
            let prefix_len = merged.prefix_items.as_ref().map_or(0, Vec::len);
            let any_valid_arr = matched.iter().any(|val| {
                val.as_array().is_some_and(|arr| {
                    merged.min_items.is_none_or(|min| (arr.len() as u64) >= min)
                        && merged.max_items.is_none_or(|max| (arr.len() as u64) <= max)
                        && !(matches!(merged.items, Some(MergedItems::False))
                            && arr.len() > prefix_len)
                })
            });
            if !any_valid_arr {
                if has_null {
                    return Ok("nothing".to_string());
                }
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                });
            }
            let arr_ty = self.array(merged, &place.or_null(has_null))?;
            return Ok(if has_null {
                oneof(vec![arr_ty, "nothing".to_string()])
            } else {
                arr_ty
            });
        }

        if has_obj || has_arr {
            let mut inferred_types: Vec<&str> = Vec::new();
            for val in matched {
                let kind = match val {
                    Json::Null => "null",
                    Json::Bool(_) => "boolean",
                    Json::String(_) => "string",
                    Json::Object(_) => "object",
                    Json::Array(_) => "array",
                    Json::Number(_) => "number",
                };
                if !inferred_types.contains(&kind) {
                    inferred_types.push(kind);
                }
            }
            if inferred_types.contains(&"number") && inferred_types.contains(&"integer") {
                inferred_types.retain(|t| *t != "integer");
            }
            return self.multi_type(merged, &inferred_types, place);
        }

        if let Some(nu) = &merged.x_nu {
            return self.counted(merged, nu, ty, place);
        }
        if let Some(converted) = self.string_conversion_for_literals(merged, ty, matched, place)? {
            return Ok(converted);
        }
        Ok(oneof(matched.iter().map(|val| literal_type(val)).collect()))
    }

    fn object_literal_compatible(
        &self,
        merged: &MergedNode,
        obj: &serde_json::Map<String, Json>,
        place: &Place,
    ) -> bool {
        self.object_literal_compatible_with_branches(merged, &merged.branches, obj, place)
    }

    fn object_literal_compatible_with_branches(
        &self,
        merged: &MergedNode,
        branches: &[ScopedBranch],
        obj: &serde_json::Map<String, Json>,
        place: &Place,
    ) -> bool {
        if !merged.required.iter().all(|req| obj.contains_key(req)) {
            return false;
        }
        for key in obj.keys() {
            for b in branches {
                if self.object_branch_rejects_property_name(
                    &b.object,
                    &b.pointer,
                    &b.resource_ptr,
                    key,
                ) {
                    return false;
                }
                let prop = b
                    .object
                    .get("properties")
                    .and_then(Json::as_object)
                    .and_then(|props| props.get(key));
                if prop == Some(&Json::Bool(false)) {
                    return false;
                }
                let mut matched_local = prop.is_some();
                if let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object)
                {
                    for (pat, pat_schema) in patterns {
                        if pattern_matches(pat, key, place).unwrap_or(false) {
                            matched_local = true;
                            if pat_schema == &Json::Bool(false) {
                                return false;
                            }
                        }
                    }
                }
                if !matched_local
                    && b.object.get("additionalProperties") == Some(&Json::Bool(false))
                {
                    return false;
                }
            }
        }
        true
    }

    fn multi_type(
        &mut self,
        merged: &MergedNode,
        types: &[&str],
        place: &Place,
    ) -> Result<String, Error> {
        if let Some(values) = &merged.enum_values
            && values.is_empty()
        {
            return Err(Error::EmptyEnum {
                place: place.describe(),
            });
        }
        // Validate `x-nu` before splitting branches: every non-null type must be numeric.
        if merged.x_nu.is_some() {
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
        let mut active_types: Vec<&str> = if let Some(values) = &merged.enum_values {
            let kept: Vec<&str> = types
                .iter()
                .copied()
                .filter(|t| values.iter().any(|v| value_matches_json_type(v, t)))
                .collect();
            if kept.is_empty() {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: "enum".to_string(),
                });
            }
            kept
        } else if let Some(val) = &merged.const_value {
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
        if let Some(keyword) = merged.object_unsatisfiable {
            active_types.retain(|t| *t != "object");
            if active_types.is_empty() {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                });
            }
        }
        if let Some(keyword) = merged.array_unsatisfiable {
            active_types.retain(|t| *t != "array");
            if active_types.is_empty() {
                return Err(Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                });
            }
        }

        let nullable = active_types.contains(&"null");
        let base_place = place.or_null(nullable);
        let non_null_count = active_types.iter().filter(|ty| **ty != "null").count();
        let member_place = if non_null_count > 1 {
            base_place.undiscriminated_member()
        } else {
            base_place.clone()
        };
        let before = self.conversions.len();
        let mut members = Vec::new();
        let mut first_unsat = None;
        for &ty in &active_types {
            if ty == "null" {
                members.push("nothing".to_string());
                continue;
            }
            let mut one = merged.clone();
            one.ty = Some(Json::String(ty.to_string()));
            if let Some(values) = &mut one.enum_values {
                values.retain(|v| value_matches_json_type(v, ty));
            }
            if ty != "string" {
                one.formats.clear();
                one.content_encodings.clear();
            }
            if ty != "object" {
                one.properties = None;
                one.required.clear();
                one.has_additional_properties = false;
                one.additional_properties = None;
                one.has_pattern_properties = false;
                one.pattern_checks.clear();
                one.dynamic_uneval_props.clear();
                one.object_unsatisfiable = None;
            }
            if ty != "array" {
                one.items = None;
                one.prefix_items = None;
                one.min_items = None;
                one.max_items = None;
                one.dynamic_uneval_items.clear();
                one.array_unsatisfiable = None;
            }
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            match self.eval_merged(&one, &member_place) {
                Ok(t) => members.push(t),
                Err(err @ Error::Unsatisfiable { .. }) => {
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                    if first_unsat.is_none() {
                        first_unsat = Some(err);
                    }
                }
                Err(other) => return Err(other),
            }
        }
        if members.is_empty() {
            return Err(first_unsat.unwrap_or_else(|| Error::Unsatisfiable {
                place: place.describe(),
                keyword: "type".to_string(),
            }));
        }
        let surviving_non_null = members.iter().filter(|m| m.as_str() != "nothing").count();
        if (place.in_undiscriminated_union || surviving_non_null > 1)
            && self.conversions.len() > before
        {
            let what = self.conversions[before].ty.clone();
            return Err(Error::ConvertedInUnion {
                place: member_place.describe(),
                what,
            });
        }
        Ok(oneof(members))
    }

    fn string_conversion_kind(merged: &MergedNode) -> Option<(&'static str, &'static str)> {
        let mut conv: Option<(&'static str, &'static str)> = None;
        for format in &merged.formats {
            let candidate = match format.as_str() {
                "date-time" => Some(("datetime", "datetime")),
                "duration" => Some(("iso-duration", "duration")),
                _ => None,
            };
            if let Some(c) = candidate {
                if conv.is_some_and(|prev| prev != c) {
                    return None;
                }
                conv = Some(c);
            }
        }
        for encoding in &merged.content_encodings {
            let candidate = match encoding.as_str() {
                "base64" => Some(("base64", "binary")),
                "base64url" => Some(("base64url", "binary")),
                _ => None,
            };
            if let Some(c) = candidate {
                if conv.is_some_and(|prev| prev != c) {
                    return None;
                }
                conv = Some(c);
            }
        }
        conv
    }

    /// Whether a string conversion maps multiple distinct JSON wire spellings onto the same native Nushell value.
    fn is_many_to_one_string_conversion(conv_ty: &str) -> bool {
        matches!(conv_ty, "datetime" | "iso-duration" | "base64url")
    }

    /// Whether a many-to-one string leaf is subject to any wire-spelling-sensitive constraint in its own schema or any applicable ancestor, branch, conditional, `not`, `contains`, `dependentSchemas`, unresolved `$ref`/`$dynamicRef`/`$recursiveRef`, or enclosing `uniqueItems: true` array scope.
    ///
    /// When `true`, declining the lossy conversion and keeping plain `string` guarantees exact O(1) lossless wire round-tripping in both `nus schema-value` and generated Nushell wrappers.
    fn is_wire_spelling_constrained(
        &self,
        merged: &MergedNode,
        place: &Place,
        conv_ty: &str,
    ) -> bool {
        if !Self::is_many_to_one_string_conversion(conv_ty) {
            return false;
        }
        if place.in_unique_array || place.in_opaque_ref {
            return true;
        }
        let containers = self.collect_active_and_branch_objects(&merged.branches, place);
        if containers.has_opaque_ref {
            return true;
        }
        let uncond_objs = &containers.uncond;
        let branch_objs = &containers.branch;
        let own_format = match conv_ty {
            "datetime" => Some("date-time"),
            "iso-duration" => Some("duration"),
            _ => None,
        };
        let own_encoding = match conv_ty {
            "base64url" => Some("base64url"),
            _ => None,
        };
        let has_string_spelling_kw = |obj: &serde_json::Map<String, Json>| {
            obj.contains_key("pattern")
                || obj.contains_key("minLength")
                || obj.contains_key("maxLength")
                || obj.contains_key("contentMediaType")
                || obj.get("format").is_some_and(|v| v.as_str() != own_format)
                || obj
                    .get("contentEncoding")
                    .is_some_and(|v| v.as_str() != own_encoding)
        };
        if uncond_objs
            .iter()
            .chain(branch_objs)
            .any(|b| has_string_spelling_kw(&b.object))
        {
            return true;
        }
        if branch_objs.iter().any(|b| {
            b.object.get("const").is_some_and(Json::is_string)
                || b.object
                    .get("enum")
                    .and_then(Json::as_array)
                    .is_some_and(|arr| arr.iter().any(Json::is_string))
        }) {
            return true;
        }
        if place
            .branch_container_literals
            .iter()
            .any(|pool| pool.iter().any(Json::is_string))
        {
            return true;
        }

        // Check whether the unconditional literal domain contains two distinct wire strings that
        // collapse to the same native value (or an unconvertible wire spelling).
        let mut literal_pool: Option<Vec<Json>> = place.container_literals.clone();
        let intersect_pool = |pool: &mut Option<Vec<Json>>, incoming: Vec<Json>| match pool {
            None => *pool = Some(incoming),
            Some(prev) => prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b))),
        };
        if let Some(c) = &merged.const_value {
            intersect_pool(&mut literal_pool, vec![c.clone()]);
        }
        if let Some(values) = &merged.enum_values {
            intersect_pool(&mut literal_pool, values.clone());
        }
        for pool in Self::pools_from_objects(uncond_objs) {
            intersect_pool(&mut literal_pool, pool);
        }
        if let Some(pool) = literal_pool {
            let mut seen_raw: std::collections::HashSet<&str> = std::collections::HashSet::new();
            let mut seen_native: std::collections::HashSet<NativeStringKey> =
                std::collections::HashSet::new();
            for s in pool.iter().filter_map(Json::as_str) {
                if !seen_raw.insert(s) {
                    continue;
                }
                let Some(key) = native_string_key(conv_ty, s) else {
                    return true;
                };
                if !seen_native.insert(key) {
                    return true;
                }
            }
        }
        false
    }

    /// Whether a non-integer `type: "number"` `x-nu` conversion (`filesize`, `duration`, `datetime`) is subject to any uniqueness, opaque-ref, numeric-bound, `multipleOf`, branch/conditional, or fractional-literal constraint that could observe quantization.
    ///
    /// Integer `x-nu` (`type: "integer"` or `type: ["integer", "null"]`) is provably exact/injective and always returns `false`.
    fn is_lossy_x_nu_constrained(
        &self,
        merged: &MergedNode,
        place: &Place,
        ty: Option<&str>,
    ) -> bool {
        if ty != Some("number") {
            return false;
        }
        if place.in_unique_array || place.in_opaque_ref {
            return true;
        }
        let containers = self.collect_active_and_branch_objects(&merged.branches, place);
        if containers.has_opaque_ref {
            return true;
        }
        let has_uncond_quantization_kw = |obj: &serde_json::Map<String, Json>| {
            obj.contains_key("multipleOf")
                || obj.contains_key("minimum")
                || obj.contains_key("maximum")
                || obj.contains_key("exclusiveMinimum")
                || obj.contains_key("exclusiveMaximum")
        };
        if containers
            .uncond
            .iter()
            .any(|b| has_uncond_quantization_kw(&b.object))
        {
            return true;
        }
        let has_branch_numeric_kw = |obj: &serde_json::Map<String, Json>| {
            obj.contains_key("multipleOf")
                || obj.contains_key("minimum")
                || obj.contains_key("maximum")
                || obj.contains_key("exclusiveMinimum")
                || obj.contains_key("exclusiveMaximum")
                || obj.get("const").is_some_and(Json::is_number)
                || obj
                    .get("enum")
                    .and_then(Json::as_array)
                    .is_some_and(|arr| arr.iter().any(Json::is_number))
                || match obj.get("type") {
                    Some(Json::String(s)) => s == "integer",
                    Some(Json::Array(arr)) => {
                        arr.iter().any(|v| v.as_str() == Some("integer"))
                            && !arr.iter().any(|v| v.as_str() == Some("number"))
                    }
                    _ => false,
                }
        };
        if containers
            .branch
            .iter()
            .any(|b| has_branch_numeric_kw(&b.object))
        {
            return true;
        }
        if place
            .branch_container_literals
            .iter()
            .any(|pool| pool.iter().any(Json::is_number))
        {
            return true;
        }
        let mut literal_pool: Option<Vec<Json>> = place.container_literals.clone();
        let intersect_pool = |pool: &mut Option<Vec<Json>>, incoming: Vec<Json>| match pool {
            None => *pool = Some(incoming),
            Some(prev) => prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b))),
        };
        if let Some(c) = &merged.const_value {
            intersect_pool(&mut literal_pool, vec![c.clone()]);
        }
        if let Some(values) = &merged.enum_values {
            intersect_pool(&mut literal_pool, values.clone());
        }
        for pool in Self::pools_from_objects(&containers.uncond) {
            intersect_pool(&mut literal_pool, pool);
        }
        if let Some(pool) = literal_pool
            && pool
                .iter()
                .any(|v| v.is_number() && !is_safe_exact_integer_json(v))
        {
            return true;
        }
        false
    }

    fn string_type(&mut self, merged: &MergedNode, place: &Place) -> String {
        if let Some((conv_ty, nu_ty)) = Self::string_conversion_kind(merged)
            && !self.is_wire_spelling_constrained(merged, place, conv_ty)
        {
            self.convert(place, conv_ty, None);
            nu_ty.to_string()
        } else {
            "string".to_string()
        }
    }

    /// Apply string `format` / `contentEncoding` conversions to an `enum` or `const` schema when its allowed values include strings.
    fn string_conversion_for_literals(
        &mut self,
        merged: &MergedNode,
        ty: Option<&str>,
        values: &[&Json],
        place: &Place,
    ) -> Result<Option<String>, Error> {
        let Some((conv_ty, nu_ty)) = Self::string_conversion_kind(merged) else {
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
        if self.is_wire_spelling_constrained(merged, place, conv_ty) {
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

    /// Collect all object branches from `expr`, expanding local `$ref` and `allOf` with strictly per-branch cycle ancestry.
    /// Returns `Ok(None)` when any branch is literal `false` (unsatisfiable).
    fn collect_expr_branches(
        &self,
        expr: &SchemaExpr,
        place: &Place,
    ) -> Result<Option<Vec<ScopedBranch>>, Error> {
        let mut branches = Vec::new();
        for item in &expr.0 {
            if !self.collect_scoped_branches(
                &item.schema,
                &item.pointer,
                &item.resource_ptr,
                &item.refs,
                place,
                &mut branches,
            )? {
                return Ok(None);
            }
        }
        Ok(Some(branches))
    }

    fn collect_scoped_branches(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        refs: &[String],
        place: &Place,
        branches: &mut Vec<ScopedBranch>,
    ) -> Result<bool, Error> {
        match schema {
            Json::Bool(false) => Ok(false),
            Json::Bool(true) => Ok(true),
            Json::Object(object) => {
                let active_resource_ptr = if embedded_resource_id(object).is_some() {
                    pointer
                } else {
                    resource_ptr
                };
                if let Some(reference) = object.get("$ref").and_then(Json::as_str) {
                    let Some(raw_frag) = reference.strip_prefix('#') else {
                        return Err(Error::ForeignReference {
                            place: place.describe(),
                            reference: reference.to_string(),
                        });
                    };
                    let local_pointer = decode_uri_fragment(raw_frag);
                    let (target, target_ptr, target_res_ptr) =
                        resolve_local_ref(self.root, active_resource_ptr, &local_pointer)
                            .ok_or_else(|| Error::DanglingReference {
                                place: place.describe(),
                                reference: reference.to_string(),
                            })?;
                    if target_ptr != pointer && !refs.iter().any(|visited| visited == &target_ptr) {
                        let mut child_refs = refs.to_vec();
                        if !child_refs.iter().any(|visited| visited == pointer) {
                            child_refs.push(pointer.to_string());
                        }
                        child_refs.push(target_ptr.clone());
                        if !self.collect_scoped_branches(
                            target,
                            &target_ptr,
                            &target_res_ptr,
                            &child_refs,
                            place,
                            branches,
                        )? {
                            return Ok(false);
                        }
                    }
                }
                if let Some(sub_branches) = object.get("allOf").and_then(Json::as_array) {
                    for (i, branch) in sub_branches.iter().enumerate() {
                        let child_ptr = format!("{pointer}/allOf/{i}");
                        if !self.collect_scoped_branches(
                            branch,
                            &child_ptr,
                            active_resource_ptr,
                            refs,
                            place,
                            branches,
                        )? {
                            return Ok(false);
                        }
                    }
                }
                if object.keys().any(|k| k != "$ref" && k != "allOf") {
                    branches.push(ScopedBranch {
                        object: object.clone(),
                        pointer: pointer.to_string(),
                        resource_ptr: active_resource_ptr.to_string(),
                        refs: refs.to_vec(),
                        uneval_children: Vec::new(),
                        uneval_alt_children: Vec::new(),
                    });
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    fn eval_item_annotations_node(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        include_own_unevaluated: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
    ) -> ItemEvalScope {
        match schema {
            Json::Object(obj) => self.eval_item_annotations_obj(
                obj,
                pointer,
                resource_ptr,
                &[],
                &[],
                include_own_unevaluated,
                visited,
            ),
            _ => ItemEvalScope::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_item_annotations_obj(
        &self,
        obj: &serde_json::Map<String, Json>,
        pointer: &str,
        resource_ptr: &str,
        uneval_children: &[ScopedSchema],
        uneval_alt_children: &[ScopedSchema],
        include_own_unevaluated: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
    ) -> ItemEvalScope {
        if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
            return ItemEvalScope {
                opaque_or_contains: true,
                ..ItemEvalScope::default()
            };
        }
        let active_res = if embedded_resource_id(obj).is_some() {
            pointer
        } else {
            resource_ptr
        };
        let mut scope = ItemEvalScope::default();
        if let Some(prefix) = obj.get("prefixItems").and_then(Json::as_array) {
            scope.uncond_prefix = scope.uncond_prefix.max(prefix.len());
        }
        if obj.contains_key("items") {
            scope.uncond_all = true;
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedItems") {
            scope.uncond_all = true;
        }
        if obj.contains_key("contains") {
            scope.opaque_or_contains = true;
        }
        if obj.contains_key("$dynamicRef") || obj.contains_key("$recursiveRef") {
            scope.opaque_or_contains = true;
        }
        if let Some(ref_val) = obj.get("$ref") {
            match ref_val
                .as_str()
                .and_then(|r| r.strip_prefix('#'))
                .and_then(|frag| {
                    resolve_local_ref(self.root, active_res, &decode_uri_fragment(frag))
                }) {
                Some((target, target_ptr, target_res)) => {
                    let sub = self.eval_item_annotations_node(
                        target,
                        &target_ptr,
                        &target_res,
                        true,
                        visited,
                    );
                    scope.merge_uncond(&sub);
                }
                None => scope.opaque_or_contains = true,
            }
        }
        if let Some(branches) = obj.get("allOf").and_then(Json::as_array) {
            for (i, sub) in branches.iter().enumerate() {
                let s = self.eval_item_annotations_node(
                    sub,
                    &format!("{pointer}/allOf/{i}"),
                    active_res,
                    true,
                    visited,
                );
                scope.merge_uncond(&s);
            }
        }
        for child in uneval_children {
            let s = self.eval_item_annotations_node(
                &child.schema,
                &child.pointer,
                &child.resource_ptr,
                true,
                visited,
            );
            scope.merge_uncond(&s);
        }
        for alt in uneval_alt_children {
            if alt.schema == Json::Bool(false) {
                continue;
            }
            let s = self.eval_item_annotations_node(
                &alt.schema,
                &alt.pointer,
                &alt.resource_ptr,
                true,
                visited,
            );
            scope.merge_dyn(&s);
        }
        if let Some(if_val) = obj.get("if") {
            match if_val {
                Json::Bool(true) => {
                    if let Some(then_val) = obj.get("then") {
                        let s = self.eval_item_annotations_node(
                            then_val,
                            &format!("{pointer}/then"),
                            active_res,
                            true,
                            visited,
                        );
                        scope.merge_uncond(&s);
                    }
                }
                Json::Bool(false) => {
                    if let Some(else_val) = obj.get("else") {
                        let s = self.eval_item_annotations_node(
                            else_val,
                            &format!("{pointer}/else"),
                            active_res,
                            true,
                            visited,
                        );
                        scope.merge_uncond(&s);
                    }
                }
                _ => {
                    let mut true_b = self.eval_item_annotations_node(
                        if_val,
                        &format!("{pointer}/if"),
                        active_res,
                        true,
                        visited,
                    );
                    if let Some(then_val) = obj.get("then") {
                        let s_then = self.eval_item_annotations_node(
                            then_val,
                            &format!("{pointer}/then"),
                            active_res,
                            true,
                            visited,
                        );
                        true_b.merge_uncond(&s_then);
                    }
                    let false_b = obj
                        .get("else")
                        .map(|else_val| {
                            self.eval_item_annotations_node(
                                else_val,
                                &format!("{pointer}/else"),
                                active_res,
                                true,
                                visited,
                            )
                        })
                        .unwrap_or_default();
                    scope.uncond_all |= true_b.uncond_all && false_b.uncond_all;
                    scope.uncond_prefix = scope
                        .uncond_prefix
                        .max(true_b.uncond_prefix.min(false_b.uncond_prefix));
                    scope.merge_dyn(&true_b);
                    scope.merge_dyn(&false_b);
                }
            }
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(members) = obj.get(kw).and_then(Json::as_array) {
                let mut subs = Vec::new();
                for (i, m) in members.iter().enumerate() {
                    if m == &Json::Bool(false) {
                        continue;
                    }
                    subs.push(self.eval_item_annotations_node(
                        m,
                        &format!("{pointer}/{kw}/{i}"),
                        active_res,
                        true,
                        visited,
                    ));
                }
                if !subs.is_empty() {
                    scope.uncond_all |= subs.iter().all(|s| s.uncond_all);
                    let common_prefix = subs.iter().map(|s| s.uncond_prefix).min().unwrap_or(0);
                    scope.uncond_prefix = scope.uncond_prefix.max(common_prefix);
                    for s in &subs {
                        scope.merge_dyn(s);
                    }
                }
            }
        }
        visited.remove(&(pointer.to_string(), include_own_unevaluated));
        scope
    }

    fn eval_prop_annotations_node(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        include_own_unevaluated: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
    ) -> PropEvalScope {
        match schema {
            Json::Object(obj) => self.eval_prop_annotations_obj(
                obj,
                pointer,
                resource_ptr,
                &[],
                &[],
                include_own_unevaluated,
                visited,
            ),
            _ => PropEvalScope::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_prop_annotations_obj(
        &self,
        obj: &serde_json::Map<String, Json>,
        pointer: &str,
        resource_ptr: &str,
        uneval_children: &[ScopedSchema],
        uneval_alt_children: &[ScopedSchema],
        include_own_unevaluated: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
    ) -> PropEvalScope {
        if !visited.insert((pointer.to_string(), include_own_unevaluated)) {
            return PropEvalScope {
                opaque: true,
                ..PropEvalScope::default()
            };
        }
        let active_res = if embedded_resource_id(obj).is_some() {
            pointer
        } else {
            resource_ptr
        };
        let mut scope = PropEvalScope::default();
        if let Some(props) = obj.get("properties").and_then(Json::as_object) {
            for k in props.keys() {
                PropEvalScope::push_unique(&mut scope.uncond_props, k);
            }
        }
        if let Some(pats) = obj.get("patternProperties").and_then(Json::as_object) {
            for pat in pats.keys() {
                PropEvalScope::push_unique(&mut scope.uncond_patterns, pat);
            }
        }
        if obj.contains_key("additionalProperties") {
            scope.uncond_all = true;
        }
        if include_own_unevaluated && obj.contains_key("unevaluatedProperties") {
            scope.uncond_all = true;
        }
        if obj.contains_key("$dynamicRef") || obj.contains_key("$recursiveRef") {
            scope.opaque = true;
        }
        if let Some(ref_val) = obj.get("$ref") {
            match ref_val
                .as_str()
                .and_then(|r| r.strip_prefix('#'))
                .and_then(|frag| {
                    resolve_local_ref(self.root, active_res, &decode_uri_fragment(frag))
                }) {
                Some((target, target_ptr, target_res)) => {
                    let sub = self.eval_prop_annotations_node(
                        target,
                        &target_ptr,
                        &target_res,
                        true,
                        visited,
                    );
                    scope.merge_uncond(&sub);
                }
                None => scope.opaque = true,
            }
        }
        if let Some(branches) = obj.get("allOf").and_then(Json::as_array) {
            for (i, sub) in branches.iter().enumerate() {
                let s = self.eval_prop_annotations_node(
                    sub,
                    &format!("{pointer}/allOf/{i}"),
                    active_res,
                    true,
                    visited,
                );
                scope.merge_uncond(&s);
            }
        }
        for child in uneval_children {
            let s = self.eval_prop_annotations_node(
                &child.schema,
                &child.pointer,
                &child.resource_ptr,
                true,
                visited,
            );
            scope.merge_uncond(&s);
        }
        for alt in uneval_alt_children {
            if alt.schema == Json::Bool(false) {
                continue;
            }
            let s = self.eval_prop_annotations_node(
                &alt.schema,
                &alt.pointer,
                &alt.resource_ptr,
                true,
                visited,
            );
            scope.merge_dyn(&s);
        }
        if let Some(if_val) = obj.get("if") {
            match if_val {
                Json::Bool(true) => {
                    if let Some(then_val) = obj.get("then") {
                        let s = self.eval_prop_annotations_node(
                            then_val,
                            &format!("{pointer}/then"),
                            active_res,
                            true,
                            visited,
                        );
                        scope.merge_uncond(&s);
                    }
                }
                Json::Bool(false) => {
                    if let Some(else_val) = obj.get("else") {
                        let s = self.eval_prop_annotations_node(
                            else_val,
                            &format!("{pointer}/else"),
                            active_res,
                            true,
                            visited,
                        );
                        scope.merge_uncond(&s);
                    }
                }
                _ => {
                    let mut true_b = self.eval_prop_annotations_node(
                        if_val,
                        &format!("{pointer}/if"),
                        active_res,
                        true,
                        visited,
                    );
                    if let Some(then_val) = obj.get("then") {
                        let s_then = self.eval_prop_annotations_node(
                            then_val,
                            &format!("{pointer}/then"),
                            active_res,
                            true,
                            visited,
                        );
                        true_b.merge_uncond(&s_then);
                    }
                    let false_b = obj
                        .get("else")
                        .map(|else_val| {
                            self.eval_prop_annotations_node(
                                else_val,
                                &format!("{pointer}/else"),
                                active_res,
                                true,
                                visited,
                            )
                        })
                        .unwrap_or_default();
                    scope.uncond_all |= true_b.uncond_all && false_b.uncond_all;
                    if true_b.uncond_all {
                        for k in &false_b.uncond_props {
                            PropEvalScope::push_unique(&mut scope.uncond_props, k);
                        }
                        for pat in &false_b.uncond_patterns {
                            PropEvalScope::push_unique(&mut scope.uncond_patterns, pat);
                        }
                    } else if false_b.uncond_all {
                        for k in &true_b.uncond_props {
                            PropEvalScope::push_unique(&mut scope.uncond_props, k);
                        }
                        for pat in &true_b.uncond_patterns {
                            PropEvalScope::push_unique(&mut scope.uncond_patterns, pat);
                        }
                    } else {
                        for k in &true_b.uncond_props {
                            if false_b.uncond_props.iter().any(|o| o == k) {
                                PropEvalScope::push_unique(&mut scope.uncond_props, k);
                            }
                        }
                        for pat in &true_b.uncond_patterns {
                            if false_b.uncond_patterns.iter().any(|o| o == pat) {
                                PropEvalScope::push_unique(&mut scope.uncond_patterns, pat);
                            }
                        }
                    }
                    scope.merge_dyn(&true_b);
                    scope.merge_dyn(&false_b);
                }
            }
        }
        if let Some(deps) = obj.get("dependentSchemas").and_then(Json::as_object) {
            for (k, dep) in deps {
                let s = self.eval_prop_annotations_node(
                    dep,
                    &format!(
                        "{pointer}/dependentSchemas/{}",
                        escape_json_pointer_segment(k)
                    ),
                    active_res,
                    true,
                    visited,
                );
                scope.merge_dyn(&s);
            }
        }
        for kw in ["anyOf", "oneOf"] {
            if let Some(members) = obj.get(kw).and_then(Json::as_array) {
                let mut subs = Vec::new();
                for (i, m) in members.iter().enumerate() {
                    if m == &Json::Bool(false) {
                        continue;
                    }
                    subs.push(self.eval_prop_annotations_node(
                        m,
                        &format!("{pointer}/{kw}/{i}"),
                        active_res,
                        true,
                        visited,
                    ));
                }
                if !subs.is_empty() {
                    scope.uncond_all |= subs.iter().all(|s| s.uncond_all);
                    if let Some((first, rest)) = subs.split_first() {
                        for k in &first.uncond_props {
                            if rest
                                .iter()
                                .all(|s| s.uncond_all || s.uncond_props.iter().any(|o| o == k))
                            {
                                PropEvalScope::push_unique(&mut scope.uncond_props, k);
                            }
                        }
                        for pat in &first.uncond_patterns {
                            if rest
                                .iter()
                                .all(|s| s.uncond_all || s.uncond_patterns.iter().any(|o| o == pat))
                            {
                                PropEvalScope::push_unique(&mut scope.uncond_patterns, pat);
                            }
                        }
                    }
                    for s in &subs {
                        scope.merge_dyn(s);
                    }
                }
            }
        }
        visited.remove(&(pointer.to_string(), include_own_unevaluated));
        scope
    }

    fn property_names_rejects_all_strings(pn: &Json) -> bool {
        match pn {
            Json::Bool(false) => true,
            Json::Object(obj) => {
                if let Some(ty) = obj.get("type") {
                    let allows_string = match ty {
                        Json::String(s) => s == "string",
                        Json::Array(arr) => arr.iter().any(|v| v.as_str() == Some("string")),
                        _ => true,
                    };
                    if !allows_string {
                        return true;
                    }
                }
                if let Some(c) = obj.get("const")
                    && !c.is_string()
                {
                    return true;
                }
                if let Some(arr) = obj.get("enum").and_then(Json::as_array)
                    && !arr.iter().any(Json::is_string)
                {
                    return true;
                }
                if let (Some(min), Some(max)) = (
                    obj.get("minLength").and_then(Json::as_u64),
                    obj.get("maxLength").and_then(Json::as_u64),
                ) && min > max
                {
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn merge_branches(
        &self,
        branches: &[ScopedBranch],
        place: &Place,
    ) -> Result<MergedNode, Error> {
        self.merge_branches_with_depth(branches, place, 0)
    }

    fn merge_branches_with_depth(
        &self,
        branches: &[ScopedBranch],
        place: &Place,
        req_sat_depth: usize,
    ) -> Result<MergedNode, Error> {
        let unsatisfiable = |keyword: &str| Error::Unsatisfiable {
            place: place.describe(),
            keyword: keyword.to_string(),
        };

        let mut ty: Option<Json> = None;
        let mut required: Vec<String> = Vec::new();
        let mut min_properties: Option<u64> = None;
        let mut max_properties: Option<u64> = None;
        let mut min_items: Option<u64> = None;
        let mut max_items: Option<u64> = None;
        let mut enum_values: Option<Vec<Json>> = None;
        let mut const_value: Option<Json> = None;
        let mut x_nu: Option<Json> = None;
        let mut formats: Vec<String> = Vec::new();
        let mut content_encodings: Vec<String> = Vec::new();
        let mut unions: Vec<ScopedUnion> = Vec::new();

        for branch in branches {
            validate_local_x_nu(&branch.object, place)?;
            if let Some(patterns) = branch
                .object
                .get("patternProperties")
                .and_then(Json::as_object)
            {
                for pat in patterns.keys() {
                    let _ = compile_pattern(pat, place)?;
                }
            }
            for (keyword, value) in &branch.object {
                match keyword.as_str() {
                    "$ref"
                    | "allOf"
                    | "properties"
                    | "patternProperties"
                    | "additionalProperties"
                    | "unevaluatedProperties"
                    | "items"
                    | "prefixItems"
                    | "unevaluatedItems" => {}
                    "required" => {
                        let Some(names) = value.as_array() else {
                            continue;
                        };
                        for name in names.iter().filter_map(Json::as_str) {
                            if !required.iter().any(|r| r == name) {
                                required.push(name.to_string());
                            }
                        }
                    }
                    "minProperties" => {
                        if let Some(n) = non_negative_int_u64(value) {
                            min_properties = Some(min_properties.map_or(n, |prev| prev.max(n)));
                        }
                    }
                    "maxProperties" => {
                        if let Some(n) = non_negative_int_u64(value) {
                            max_properties = Some(max_properties.map_or(n, |prev| prev.min(n)));
                        }
                    }
                    "type" => {
                        let allowed: Vec<&str> = match value {
                            Json::String(s) => vec![s.as_str()],
                            Json::Array(many) => many.iter().filter_map(Json::as_str).collect(),
                            _ => continue,
                        };
                        let kept: Vec<Json> = match &ty {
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
                        ty = Some(match kept.len() {
                            0 => return Err(unsatisfiable("type")),
                            1 => kept.into_iter().next().unwrap(),
                            _ => Json::Array(kept),
                        });
                    }
                    "minItems" => {
                        if let Some(n) = non_negative_int_u64(value) {
                            min_items = Some(min_items.map_or(n, |prev| prev.max(n)));
                        }
                    }
                    "maxItems" => {
                        if let Some(n) = non_negative_int_u64(value) {
                            max_items = Some(max_items.map_or(n, |prev| prev.min(n)));
                        }
                    }
                    "not" => {
                        if value == &Json::Bool(true)
                            || value.as_object().is_some_and(serde_json::Map::is_empty)
                        {
                            return Err(unsatisfiable("not"));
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
                        if let Some(c) = &const_value
                            && !incoming.iter().any(|v| json_values_equal(v, c))
                        {
                            return Err(unsatisfiable("enum"));
                        }
                        match &mut enum_values {
                            None => {
                                enum_values = Some(incoming.clone());
                            }
                            Some(before) => {
                                before.retain(|a| incoming.iter().any(|b| json_values_equal(a, b)));
                                if before.is_empty() {
                                    return Err(unsatisfiable("enum"));
                                }
                            }
                        }
                    }
                    "const" => {
                        if let Some(en) = &enum_values
                            && !en.iter().any(|v| json_values_equal(v, value))
                        {
                            return Err(unsatisfiable("const"));
                        }
                        match &const_value {
                            None => const_value = Some(value.clone()),
                            Some(before) if json_values_equal(before, value) => {}
                            Some(_) => return Err(unsatisfiable("const")),
                        }
                    }
                    "x-nu" => match &x_nu {
                        None => x_nu = Some(value.clone()),
                        Some(before) if before == value => {}
                        Some(_) => return Err(unsatisfiable("x-nu")),
                    },
                    "format" => {
                        if let Some(s) = value.as_str()
                            && !formats.iter().any(|existing| existing == s)
                        {
                            formats.push(s.to_string());
                        }
                    }
                    "contentEncoding" => {
                        if let Some(s) = value.as_str()
                            && !content_encodings.iter().any(|existing| existing == s)
                        {
                            content_encodings.push(s.to_string());
                        }
                    }
                    "anyOf" | "oneOf" => {
                        let kw: &'static str = if keyword == "anyOf" { "anyOf" } else { "oneOf" };
                        if let Some(arr) = value.as_array() {
                            let duplicate = unions.iter().any(|existing| {
                                existing.keyword == kw
                                    && existing.raw == *value
                                    && existing.resource_ptr == branch.resource_ptr
                                    && existing.refs == branch.refs
                            });
                            if !duplicate {
                                let members = arr
                                    .iter()
                                    .enumerate()
                                    .map(|(i, m)| ScopedSchema {
                                        schema: m.clone(),
                                        pointer: format!("{}/{kw}/{i}", branch.pointer),
                                        resource_ptr: branch.resource_ptr.clone(),
                                        refs: branch.refs.clone(),
                                    })
                                    .collect();
                                unions.push(ScopedUnion {
                                    keyword: kw,
                                    raw: value.clone(),
                                    resource_ptr: branch.resource_ptr.clone(),
                                    refs: branch.refs.clone(),
                                    members,
                                });
                            }
                        }
                    }
                    // Not read: a description, a numeric bound, etc.
                    _ => {}
                }
            }
        }

        // Across multiple merged branches, if `type` and `enum` disagree completely, the conjunction is unsatisfiable.
        if branches.len() > 1
            && let (Some(ty_val), Some(en)) = (&ty, &enum_values)
        {
            let allowed: Vec<&str> = match ty_val {
                Json::String(s) => vec![s.as_str()],
                Json::Array(arr) => arr.iter().filter_map(Json::as_str).collect(),
                _ => Vec::new(),
            };
            if !allowed.is_empty()
                && !en
                    .iter()
                    .any(|v| allowed.iter().any(|t| value_matches_json_type(v, t)))
            {
                return Err(unsatisfiable("enum"));
            }
        }

        // Intersect `properties`, `patternProperties`, and `additionalProperties` respecting each
        // branch's own exclusions: a property declared in one branch still receives another
        // branch's `additionalProperties` unless that branch declares it in `properties` or
        // matches it via `patternProperties`.
        let has_any_props = branches
            .iter()
            .any(|b| b.object.get("properties").is_some_and(Json::is_object));
        let has_pattern_properties = branches.iter().any(|b| {
            b.object
                .get("patternProperties")
                .is_some_and(Json::is_object)
        });
        let has_additional_properties = branches.iter().any(|b| {
            b.object.contains_key("additionalProperties")
                || b.object.contains_key("unevaluatedProperties")
        });
        let mut prop_names: Vec<String> = Vec::new();
        for b in branches {
            if let Some(props) = b.object.get("properties").and_then(Json::as_object) {
                for name in props.keys() {
                    if !prop_names.contains(name) {
                        prop_names.push(name.clone());
                    }
                }
            }
        }
        let branch_has_prop = |b: &ScopedBranch, name: &str| -> bool {
            b.object
                .get("properties")
                .and_then(Json::as_object)
                .is_some_and(|props| props.contains_key(name))
        };
        let branch_matches_pattern = |b: &ScopedBranch, name: &str| -> Result<bool, Error> {
            let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object) else {
                return Ok(false);
            };
            for pat in patterns.keys() {
                if pattern_matches(pat, name, place)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };

        // Compute static vs dynamic evaluation annotation scopes for every branch declaring
        // `unevaluatedProperties` (per JSON Schema 2020-12 section 11.3).
        let mut branch_uneval_prop_scopes: Vec<Option<(PropEvalScope, bool)>> =
            Vec::with_capacity(branches.len());
        let mut dynamic_uneval_props: Vec<ScopedSchema> = Vec::new();
        for b in branches {
            if let Some(uneval) = b.object.get("unevaluatedProperties") {
                let mut visited = std::collections::HashSet::new();
                let scope = self.eval_prop_annotations_obj(
                    &b.object,
                    &b.pointer,
                    &b.resource_ptr,
                    &b.uneval_children,
                    &b.uneval_alt_children,
                    false,
                    &mut visited,
                );
                let is_dyn = scope.is_dynamic(place)?;
                if is_dyn && uneval.is_object() {
                    push_unique_scoped(
                        &mut dynamic_uneval_props,
                        uneval.clone(),
                        format!("{}/unevaluatedProperties", b.pointer),
                        &b.resource_ptr,
                        &b.refs,
                    );
                }
                branch_uneval_prop_scopes.push(Some((scope, is_dyn)));
            } else {
                branch_uneval_prop_scopes.push(None);
            }
        }

        let any_addl_false = branches.iter().enumerate().any(|(bi, b)| {
            b.object.get("additionalProperties") == Some(&Json::Bool(false))
                || (b.object.get("unevaluatedProperties") == Some(&Json::Bool(false))
                    && matches!(
                        &branch_uneval_prop_scopes[bi],
                        Some((scope, false)) if !scope.uncond_all
                    ))
        });
        let mut addl_schemas: Vec<ScopedSchema> = Vec::new();
        let mut addl_exclude_names: Vec<String> = Vec::new();
        let mut addl_exclude_patterns: Vec<String> = Vec::new();
        for (bi, b) in branches.iter().enumerate() {
            if let Some(addl) = b.object.get("additionalProperties")
                && addl.is_object()
            {
                push_unique_scoped(
                    &mut addl_schemas,
                    addl.clone(),
                    format!("{}/additionalProperties", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
                if let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object)
                {
                    for pat in patterns.keys() {
                        if !addl_exclude_patterns.contains(pat) {
                            addl_exclude_patterns.push(pat.clone());
                        }
                    }
                }
            }
            if let Some(uneval) = b.object.get("unevaluatedProperties")
                && uneval.is_object()
                && let Some((scope, false)) = &branch_uneval_prop_scopes[bi]
                && !scope.uncond_all
            {
                push_unique_scoped(
                    &mut addl_schemas,
                    uneval.clone(),
                    format!("{}/unevaluatedProperties", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
                for k in &scope.uncond_props {
                    if !addl_exclude_names.contains(k) {
                        addl_exclude_names.push(k.clone());
                    }
                }
                for pat in &scope.uncond_patterns {
                    if !addl_exclude_patterns.contains(pat) {
                        addl_exclude_patterns.push(pat.clone());
                    }
                }
            }
        }
        let strictly_object = match &ty {
            Some(Json::String(s)) => s == "object",
            Some(Json::Array(arr)) => {
                !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("object"))
            }
            _ => false,
        };
        let mut object_unsatisfiable: Option<&'static str> = None;
        if let (Some(min), Some(max)) = (min_properties, max_properties)
            && min > max
        {
            object_unsatisfiable.get_or_insert("minProperties");
        }
        if let Some(max) = max_properties
            && (required.len() as u64) > max
        {
            object_unsatisfiable.get_or_insert("maxProperties");
        }
        if object_unsatisfiable.is_none() {
            for req in &required {
                for (bi, b) in branches.iter().enumerate() {
                    if self.object_branch_rejects_property_name(
                        &b.object,
                        &b.pointer,
                        &b.resource_ptr,
                        req,
                    ) {
                        object_unsatisfiable.get_or_insert("propertyNames");
                        break;
                    }
                    if b.object.get("additionalProperties") == Some(&Json::Bool(false))
                        && !branch_has_prop(b, req)
                        && !branch_matches_pattern(b, req)?
                    {
                        object_unsatisfiable.get_or_insert("additionalProperties");
                        break;
                    }
                    if b.object.get("unevaluatedProperties") == Some(&Json::Bool(false))
                        && let Some((scope, false)) = &branch_uneval_prop_scopes[bi]
                        && !scope.covers_prop(req, place)?
                    {
                        object_unsatisfiable.get_or_insert("unevaluatedProperties");
                        break;
                    }
                }
                if object_unsatisfiable.is_some() {
                    break;
                }
            }
        }
        if min_properties.is_some_and(|min| min > 0) && object_unsatisfiable.is_none() {
            for (bi, b) in branches.iter().enumerate() {
                if let Some(pn) = b.object.get("propertyNames")
                    && Self::property_names_rejects_all_strings(pn)
                {
                    object_unsatisfiable.get_or_insert("propertyNames");
                    break;
                }
                if b.object.get("additionalProperties") == Some(&Json::Bool(false)) {
                    let any_prop_ok = b
                        .object
                        .get("properties")
                        .and_then(Json::as_object)
                        .is_some_and(|props| props.values().any(|v| v != &Json::Bool(false)));
                    let any_pat_ok = b
                        .object
                        .get("patternProperties")
                        .and_then(Json::as_object)
                        .is_some_and(|pats| pats.values().any(|v| v != &Json::Bool(false)));
                    if !any_prop_ok && !any_pat_ok {
                        object_unsatisfiable.get_or_insert("minProperties");
                        break;
                    }
                }
                if b.object.get("unevaluatedProperties") == Some(&Json::Bool(false))
                    && let Some((scope, false)) = &branch_uneval_prop_scopes[bi]
                    && !scope.uncond_all
                    && scope.uncond_props.is_empty()
                    && scope.uncond_patterns.is_empty()
                {
                    object_unsatisfiable.get_or_insert("minProperties");
                    break;
                }
            }
        }
        if has_pattern_properties && object_unsatisfiable.is_none() {
            'req_pat: for req in &required {
                for b in branches {
                    if let Some(patterns) =
                        b.object.get("patternProperties").and_then(Json::as_object)
                    {
                        for (pat, pat_schema) in patterns {
                            if pat_schema == &Json::Bool(false) && pattern_matches(pat, req, place)?
                            {
                                object_unsatisfiable.get_or_insert("patternProperties");
                                break 'req_pat;
                            }
                        }
                    }
                }
            }
        }
        let properties = if has_any_props {
            let mut merged_props = Vec::new();
            for name in prop_names {
                let mut forbidden_by_addl = false;
                for (bi, b) in branches.iter().enumerate() {
                    if b.object.get("additionalProperties") == Some(&Json::Bool(false))
                        && !branch_has_prop(b, &name)
                        && !branch_matches_pattern(b, &name)?
                    {
                        forbidden_by_addl = true;
                        break;
                    }
                    if b.object.get("unevaluatedProperties") == Some(&Json::Bool(false))
                        && let Some((scope, false)) = &branch_uneval_prop_scopes[bi]
                        && !scope.covers_prop(&name, place)?
                    {
                        forbidden_by_addl = true;
                        break;
                    }
                }
                if forbidden_by_addl {
                    continue;
                }
                let mut constraints: Vec<ScopedSchema> = Vec::new();
                let mut prop_false = false;
                for (bi, b) in branches.iter().enumerate() {
                    let mut matched_local = false;
                    if let Some(prop) = b
                        .object
                        .get("properties")
                        .and_then(Json::as_object)
                        .and_then(|props| props.get(&name))
                    {
                        matched_local = true;
                        if prop == &Json::Bool(false) {
                            prop_false = true;
                        } else if prop != &Json::Bool(true) {
                            push_unique_scoped(
                                &mut constraints,
                                prop.clone(),
                                format!(
                                    "{}/properties/{}",
                                    b.pointer,
                                    escape_json_pointer_segment(&name)
                                ),
                                &b.resource_ptr,
                                &b.refs,
                            );
                        }
                    }
                    if let Some(patterns) =
                        b.object.get("patternProperties").and_then(Json::as_object)
                    {
                        for (pat, pat_schema) in patterns {
                            if pattern_matches(pat, &name, place)? {
                                matched_local = true;
                                if pat_schema == &Json::Bool(false) {
                                    prop_false = true;
                                } else if pat_schema != &Json::Bool(true) {
                                    push_unique_scoped(
                                        &mut constraints,
                                        pat_schema.clone(),
                                        format!(
                                            "{}/patternProperties/{}",
                                            b.pointer,
                                            escape_json_pointer_segment(pat)
                                        ),
                                        &b.resource_ptr,
                                        &b.refs,
                                    );
                                }
                            }
                        }
                    }
                    if !matched_local
                        && let Some(addl) = b.object.get("additionalProperties")
                        && addl.is_object()
                    {
                        push_unique_scoped(
                            &mut constraints,
                            addl.clone(),
                            format!("{}/additionalProperties", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                    if let Some(uneval) = b.object.get("unevaluatedProperties")
                        && uneval.is_object()
                        && let Some((scope, false)) = &branch_uneval_prop_scopes[bi]
                        && !scope.covers_prop(&name, place)?
                    {
                        push_unique_scoped(
                            &mut constraints,
                            uneval.clone(),
                            format!("{}/unevaluatedProperties", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                }
                let is_req = required.iter().any(|r| r == &name);
                if !prop_false && is_req && !constraints.is_empty() && req_sat_depth < 4 {
                    match self.collect_expr_branches(&SchemaExpr(constraints.clone()), place) {
                        Ok(None) => prop_false = true,
                        Ok(Some(sub_bs)) if !sub_bs.is_empty() => {
                            if matches!(
                                self.merge_branches_with_depth(&sub_bs, place, req_sat_depth + 1),
                                Err(Error::Unsatisfiable { .. } | Error::EmptyEnum { .. })
                            ) {
                                prop_false = true;
                            }
                        }
                        _ => {}
                    }
                }
                if prop_false {
                    if is_req {
                        object_unsatisfiable.get_or_insert("properties");
                    }
                    continue;
                }
                merged_props.push((name, SchemaExpr(constraints)));
            }
            Some(merged_props)
        } else {
            None
        };

        let additional_properties = if any_addl_false || addl_schemas.is_empty() {
            None
        } else {
            Some((
                SchemaExpr(addl_schemas),
                addl_exclude_names,
                addl_exclude_patterns.clone(),
            ))
        };

        // Collect `patternProperties` subschemas to check for unsupported conversions (including
        // sibling-branch `additionalProperties`/`unevaluatedProperties` that would apply to keys
        // excluded from the merged `additionalProperties` pass).
        let mut pattern_checks = Vec::new();
        for (bi, b) in branches.iter().enumerate() {
            let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object) else {
                continue;
            };
            for (pat, pat_schema) in patterns {
                if pat_schema == &Json::Bool(false) {
                    continue;
                }
                let mut constraints: Vec<ScopedSchema> = Vec::new();
                if pat_schema != &Json::Bool(true) {
                    push_unique_scoped(
                        &mut constraints,
                        pat_schema.clone(),
                        format!(
                            "{}/patternProperties/{}",
                            b.pointer,
                            escape_json_pointer_segment(pat)
                        ),
                        &b.resource_ptr,
                        &b.refs,
                    );
                }
                let excluded_from_addl = any_addl_false || addl_exclude_patterns.contains(pat);
                if excluded_from_addl {
                    let mut forbidden_by_other = false;
                    for (other_i, other) in branches.iter().enumerate() {
                        if other_i == bi {
                            continue;
                        }
                        let other_has_same_pat = other
                            .object
                            .get("patternProperties")
                            .and_then(Json::as_object)
                            .is_some_and(|p| p.contains_key(pat));
                        if other_has_same_pat {
                            continue;
                        }
                        if other.object.get("additionalProperties") == Some(&Json::Bool(false))
                            && !other.object.contains_key("patternProperties")
                        {
                            forbidden_by_other = true;
                            break;
                        }
                        if let Some(addl) = other.object.get("additionalProperties")
                            && addl.is_object()
                        {
                            push_unique_scoped(
                                &mut constraints,
                                addl.clone(),
                                format!("{}/additionalProperties", other.pointer),
                                &other.resource_ptr,
                                &other.refs,
                            );
                        }
                        if let Some(uneval) = other.object.get("unevaluatedProperties")
                            && let Some((scope, false)) = &branch_uneval_prop_scopes[other_i]
                            && !scope.uncond_all
                            && !scope.uncond_patterns.iter().any(|p| p == pat)
                        {
                            if uneval == &Json::Bool(false) && scope.uncond_patterns.is_empty() {
                                forbidden_by_other = true;
                                break;
                            } else if uneval.is_object() {
                                push_unique_scoped(
                                    &mut constraints,
                                    uneval.clone(),
                                    format!("{}/unevaluatedProperties", other.pointer),
                                    &other.resource_ptr,
                                    &other.refs,
                                );
                            }
                        }
                    }
                    if forbidden_by_other {
                        continue;
                    }
                }
                pattern_checks.push((pat.clone(), SchemaExpr(constraints)));
            }
        }

        // Compute static vs dynamic evaluation annotation scopes for every branch declaring
        // `unevaluatedItems` (per JSON Schema 2020-12 section 11.2).
        let mut branch_uneval_item_scopes: Vec<Option<(ItemEvalScope, bool)>> =
            Vec::with_capacity(branches.len());
        let mut dynamic_uneval_items: Vec<ScopedSchema> = Vec::new();
        for b in branches {
            if let Some(uneval) = b.object.get("unevaluatedItems") {
                let mut visited = std::collections::HashSet::new();
                let scope = self.eval_item_annotations_obj(
                    &b.object,
                    &b.pointer,
                    &b.resource_ptr,
                    &b.uneval_children,
                    &b.uneval_alt_children,
                    false,
                    &mut visited,
                );
                let is_dyn = scope.is_dynamic();
                if is_dyn && uneval.is_object() {
                    push_unique_scoped(
                        &mut dynamic_uneval_items,
                        uneval.clone(),
                        format!("{}/unevaluatedItems", b.pointer),
                        &b.resource_ptr,
                        &b.refs,
                    );
                }
                branch_uneval_item_scopes.push(Some((scope, is_dyn)));
            } else {
                branch_uneval_item_scopes.push(None);
            }
        }

        // Intersect `prefixItems`, `items`, and static `unevaluatedItems` respecting each branch's
        // own prefix length and evaluation annotations.
        let max_uneval_prefix = branch_uneval_item_scopes
            .iter()
            .filter_map(|opt| match opt {
                Some((scope, false)) if !scope.uncond_all => Some(scope.uncond_prefix),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let has_any_prefix = branches
            .iter()
            .any(|b| b.object.get("prefixItems").is_some_and(Json::is_array))
            || max_uneval_prefix > 0;
        let max_prefix_len = branches
            .iter()
            .filter_map(|b| b.object.get("prefixItems").and_then(Json::as_array))
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(max_uneval_prefix);
        let tail_false = branches.iter().enumerate().any(|(bi, b)| {
            b.object.get("items") == Some(&Json::Bool(false))
                || (b.object.get("unevaluatedItems") == Some(&Json::Bool(false))
                    && matches!(
                        &branch_uneval_item_scopes[bi],
                        Some((scope, false)) if !scope.uncond_all
                    ))
        });
        let mut tail_schemas: Vec<ScopedSchema> = Vec::new();
        for (bi, b) in branches.iter().enumerate() {
            if let Some(items) = b.object.get("items")
                && items.is_object()
            {
                push_unique_scoped(
                    &mut tail_schemas,
                    items.clone(),
                    format!("{}/items", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(uneval) = b.object.get("unevaluatedItems")
                && uneval.is_object()
                && let Some((scope, false)) = &branch_uneval_item_scopes[bi]
                && !scope.uncond_all
            {
                push_unique_scoped(
                    &mut tail_schemas,
                    uneval.clone(),
                    format!("{}/unevaluatedItems", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        let prefix_items = if has_any_prefix {
            let mut merged_prefix = Vec::new();
            for idx in 0..max_prefix_len {
                let mut idx_schemas: Vec<ScopedSchema> = Vec::new();
                let mut forbidden = false;
                for (bi, b) in branches.iter().enumerate() {
                    let b_prefix = b.object.get("prefixItems").and_then(Json::as_array);
                    let (constraint, child_ptr) = match b_prefix {
                        Some(arr) if idx < arr.len() => {
                            (arr.get(idx), format!("{}/prefixItems/{idx}", b.pointer))
                        }
                        _ => (b.object.get("items"), format!("{}/items", b.pointer)),
                    };
                    match constraint {
                        Some(Json::Bool(false)) => {
                            forbidden = true;
                            break;
                        }
                        Some(Json::Bool(true)) | None => {}
                        Some(schema) => push_unique_scoped(
                            &mut idx_schemas,
                            schema.clone(),
                            child_ptr,
                            &b.resource_ptr,
                            &b.refs,
                        ),
                    }
                    if let Some(uneval) = b.object.get("unevaluatedItems")
                        && let Some((scope, false)) = &branch_uneval_item_scopes[bi]
                        && !scope.uncond_all
                        && idx >= scope.uncond_prefix
                    {
                        match uneval {
                            Json::Bool(false) => {
                                forbidden = true;
                                break;
                            }
                            Json::Object(_) => push_unique_scoped(
                                &mut idx_schemas,
                                uneval.clone(),
                                format!("{}/unevaluatedItems", b.pointer),
                                &b.resource_ptr,
                                &b.refs,
                            ),
                            _ => {}
                        }
                    }
                }
                if forbidden {
                    let limit = idx as u64;
                    max_items = Some(max_items.map_or(limit, |prev| prev.min(limit)));
                    break;
                }
                merged_prefix.push(SchemaExpr(idx_schemas));
            }
            Some(merged_prefix)
        } else {
            None
        };
        let items = if tail_false {
            Some(MergedItems::False)
        } else if !tail_schemas.is_empty() {
            Some(MergedItems::Schema(SchemaExpr(tail_schemas)))
        } else {
            None
        };

        let mut array_unsatisfiable: Option<&'static str> = None;
        if let (Some(min), Some(max)) = (min_items, max_items)
            && min > max
        {
            array_unsatisfiable.get_or_insert("minItems");
        }
        if matches!(items, Some(MergedItems::False)) {
            let cap = prefix_items.as_ref().map_or(0, Vec::len) as u64;
            if min_items.is_some_and(|min| min > cap) {
                array_unsatisfiable.get_or_insert("items");
            }
        }
        // Per JSON Schema 2020-12 sections 6.4.4-6.4.5 and 10.3.1.3, `minContains` and
        // `maxContains` apply only to `contains` within the same schema object (and have no effect
        // when `contains` is absent). `minContains: 0` remains satisfiable by `[]`.
        if array_unsatisfiable.is_none() {
            for b in branches {
                let Some(contains) = b.object.get("contains") else {
                    continue;
                };
                let eff_min = b
                    .object
                    .get("minContains")
                    .and_then(non_negative_int_u64)
                    .unwrap_or(1);
                let max_contains = b.object.get("maxContains").and_then(non_negative_int_u64);
                if max_contains.is_some_and(|max_c| eff_min > max_c) {
                    array_unsatisfiable.get_or_insert("minContains");
                    break;
                }
                if eff_min == 0 {
                    continue;
                }
                if max_items.is_some_and(|max_i| eff_min > max_i) {
                    array_unsatisfiable.get_or_insert("minContains");
                    break;
                }
                if matches!(items, Some(MergedItems::False)) {
                    let cap = prefix_items.as_ref().map_or(0, Vec::len) as u64;
                    if eff_min > cap {
                        array_unsatisfiable.get_or_insert("items");
                        break;
                    }
                }
                if contains == &Json::Bool(false) {
                    array_unsatisfiable.get_or_insert("contains");
                    break;
                }
                if contains.is_object() && req_sat_depth < 4 {
                    let mut constraints = vec![ScopedSchema {
                        schema: contains.clone(),
                        pointer: format!("{}/contains", b.pointer),
                        resource_ptr: b.resource_ptr.clone(),
                        refs: b.refs.clone(),
                    }];
                    if prefix_items.is_none()
                        && let Some(MergedItems::Schema(tail_expr)) = &items
                    {
                        for s in &tail_expr.0 {
                            push_unique_scoped(
                                &mut constraints,
                                s.schema.clone(),
                                s.pointer.clone(),
                                &s.resource_ptr,
                                &s.refs,
                            );
                        }
                    }
                    let sub_unsat =
                        match self.collect_expr_branches(&SchemaExpr(constraints), place) {
                            Ok(None) => true,
                            Ok(Some(sub_bs)) if !sub_bs.is_empty() => match self
                                .merge_branches_with_depth(&sub_bs, place, req_sat_depth + 1)
                            {
                                Err(Error::Unsatisfiable { .. } | Error::EmptyEnum { .. }) => true,
                                Ok(sub_merged) if !sub_merged.unions.is_empty() => {
                                    let mut probe = Reader {
                                        root: self.root,
                                        fills: Vec::new(),
                                        conversions: Vec::new(),
                                    };
                                    matches!(
                                        probe.eval_merged(&sub_merged, place),
                                        Err(Error::Unsatisfiable { .. } | Error::EmptyEnum { .. })
                                    )
                                }
                                _ => false,
                            },
                            _ => false,
                        };
                    if sub_unsat {
                        array_unsatisfiable.get_or_insert("contains");
                        break;
                    }
                }
            }
        }

        // Prune unsatisfiable `"object"` / `"array"` types from `ty`, `enum_values`, and
        // `const_value` so contradictory nullable branches (`type: ["object", "null"]` with
        // unsatisfiable object constraints) reduce cleanly to `"null"` (and strictly unsatisfiable
        // branches error with `Unsatisfiable` so enclosing unions prune them).
        let mut properties = properties;
        let mut has_additional_properties = has_additional_properties;
        let mut additional_properties = additional_properties;
        let mut has_pattern_properties = has_pattern_properties;
        if let Some(kw) = object_unsatisfiable {
            if strictly_object {
                return Err(unsatisfiable(kw));
            }
            if let Some(Json::Array(arr)) = &mut ty
                && arr.iter().any(|v| v.as_str() == Some("object"))
            {
                arr.retain(|v| v.as_str() != Some("object"));
                match arr.len() {
                    0 => return Err(unsatisfiable(kw)),
                    1 => ty = Some(arr.remove(0)),
                    _ => {}
                }
                object_unsatisfiable = None;
                properties = None;
                required.clear();
                has_additional_properties = false;
                additional_properties = None;
                has_pattern_properties = false;
                pattern_checks.clear();
                dynamic_uneval_props.clear();
            }
            if let Some(c) = &const_value
                && c.is_object()
            {
                return Err(unsatisfiable(kw));
            }
            if let Some(en) = &mut enum_values {
                en.retain(|v| !v.is_object());
                if en.is_empty() {
                    return Err(unsatisfiable(kw));
                }
            }
        }
        let mut prefix_items = prefix_items;
        let mut items = items;
        if let Some(kw) = array_unsatisfiable {
            let strictly_array = match &ty {
                Some(Json::String(s)) => s == "array",
                Some(Json::Array(arr)) => {
                    !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("array"))
                }
                _ => false,
            };
            if strictly_array {
                return Err(unsatisfiable(kw));
            }
            if let Some(Json::Array(arr)) = &mut ty
                && arr.iter().any(|v| v.as_str() == Some("array"))
            {
                arr.retain(|v| v.as_str() != Some("array"));
                match arr.len() {
                    0 => return Err(unsatisfiable(kw)),
                    1 => ty = Some(arr.remove(0)),
                    _ => {}
                }
                array_unsatisfiable = None;
                prefix_items = None;
                items = None;
                min_items = None;
                max_items = None;
                dynamic_uneval_items.clear();
            }
            if let Some(c) = &const_value
                && c.is_array()
            {
                return Err(unsatisfiable(kw));
            }
            if let Some(en) = &mut enum_values {
                en.retain(|v| !v.is_array());
                if en.is_empty() {
                    return Err(unsatisfiable(kw));
                }
            }
        }
        if let Some(ty_val) = &ty {
            let allowed: Vec<&str> = match ty_val {
                Json::String(s) => vec![s.as_str()],
                Json::Array(arr) => arr.iter().filter_map(Json::as_str).collect(),
                _ => Vec::new(),
            };
            if !allowed.is_empty() {
                if let Some(c) = &const_value
                    && !allowed.iter().any(|t| value_matches_json_type(c, t))
                {
                    return Err(unsatisfiable("const"));
                }
                if let Some(en) = &enum_values
                    && !en
                        .iter()
                        .any(|v| allowed.iter().any(|t| value_matches_json_type(v, t)))
                {
                    return Err(unsatisfiable("enum"));
                }
            }
        }

        Ok(MergedNode {
            branches: branches.to_vec(),
            ty,
            required,
            min_items,
            max_items,
            enum_values,
            const_value,
            x_nu,
            formats,
            content_encodings,
            unions,
            properties,
            has_additional_properties,
            additional_properties,
            has_pattern_properties,
            pattern_checks,
            dynamic_uneval_props,
            object_unsatisfiable,
            array_unsatisfiable,
            prefix_items,
            items,
            dynamic_uneval_items,
        })
    }

    fn union(
        &mut self,
        target: &ScopedUnion,
        merged: &MergedNode,
        place: &Place,
    ) -> Result<String, Error> {
        let keyword = target.keyword;
        let members = &target.members;
        if members.is_empty() {
            return Err(Error::EmptyUnion {
                place: place.describe(),
                keyword: keyword.to_string(),
            });
        }
        // Apply constraining sibling keywords sitting beside this union to each member while
        // preserving each member's original `$ref` identity, per-branch ref ancestry, and any
        // distinct sibling unions (including identical raw unions in different `$id` resources).
        let matches_target = |b: &ScopedBranch, k: &str, v: &Json| -> bool {
            k == keyword
                && v == &target.raw
                && b.resource_ptr == target.resource_ptr
                && b.refs == target.refs
        };
        let mut target_discriminator: Option<&Json> = None;
        let mut unionless_discriminator: Option<&Json> = None;
        let mut sibling_branches: Vec<(bool, ScopedBranch)> = Vec::new();
        for b in &merged.branches {
            let owns_target = b
                .object
                .get(keyword)
                .is_some_and(|v| matches_target(b, keyword, v));
            let has_other_union = b
                .object
                .iter()
                .any(|(k, v)| (k == "anyOf" || k == "oneOf") && !matches_target(b, k, v));
            if let Some(disc) = b.object.get("discriminator") {
                if owns_target {
                    target_discriminator = Some(disc);
                } else if !has_other_union {
                    unionless_discriminator = Some(disc);
                }
            }
            let mut stripped = serde_json::Map::new();
            for (k, v) in &b.object {
                if matches_target(b, k, v) {
                    continue;
                }
                if k == "discriminator" && !has_other_union {
                    continue;
                }
                if is_constraining_keyword(k) {
                    stripped.insert(k.clone(), v.clone());
                }
            }
            if !stripped.is_empty() {
                sibling_branches.push((
                    owns_target,
                    ScopedBranch {
                        object: stripped,
                        pointer: b.pointer.clone(),
                        resource_ptr: b.resource_ptr.clone(),
                        refs: b.refs.clone(),
                        uneval_children: b.uneval_children.clone(),
                        uneval_alt_children: b.uneval_alt_children.clone(),
                    },
                ));
            }
        }
        let disc_for_union = target_discriminator.or(unionless_discriminator);

        let mut effective = Vec::new();
        for (member_idx, member) in members.iter().enumerate() {
            let raw_ref = member
                .schema
                .get("$ref")
                .and_then(Json::as_str)
                .map(str::to_string);
            let mut combined: Vec<ScopedBranch> = sibling_branches
                .iter()
                .map(|(owns_target, sb)| {
                    let mut copy = sb.clone();
                    if *owns_target
                        && (copy.object.contains_key("unevaluatedProperties")
                            || copy.object.contains_key("unevaluatedItems"))
                    {
                        copy.uneval_children.push(member.clone());
                        if keyword == "anyOf" {
                            for (other_idx, other_m) in members.iter().enumerate() {
                                if other_idx != member_idx && other_m.schema != Json::Bool(false) {
                                    copy.uneval_alt_children.push(other_m.clone());
                                }
                            }
                        }
                    }
                    copy
                })
                .collect();
            if !self.collect_scoped_branches(
                &member.schema,
                &member.pointer,
                &member.resource_ptr,
                &member.refs,
                place,
                &mut combined,
            )? {
                continue;
            }
            if combined.is_empty() {
                // `true` / `{}` / recursive cycle member with no sibling constraints.
                effective.push(UnionMember {
                    merged: MergedNode {
                        branches: Vec::new(),
                        ty: None,
                        required: Vec::new(),
                        min_items: None,
                        max_items: None,
                        enum_values: None,
                        const_value: None,
                        x_nu: None,
                        formats: Vec::new(),
                        content_encodings: Vec::new(),
                        unions: Vec::new(),
                        properties: None,
                        has_additional_properties: false,
                        additional_properties: None,
                        has_pattern_properties: false,
                        pattern_checks: Vec::new(),
                        dynamic_uneval_props: Vec::new(),
                        object_unsatisfiable: None,
                        array_unsatisfiable: None,
                        prefix_items: None,
                        items: None,
                        dynamic_uneval_items: Vec::new(),
                    },
                    raw_ref,
                });
                continue;
            }
            match self.merge_branches(&combined, place) {
                Ok(m) => effective.push(UnionMember { merged: m, raw_ref }),
                Err(Error::Unsatisfiable { .. }) => {}
                Err(other) => return Err(other),
            }
        }
        if effective.is_empty() {
            return Err(Error::Unsatisfiable {
                place: place.describe(),
                keyword: keyword.to_string(),
            });
        }
        if effective.len() == 1 {
            return self.eval_merged(&effective[0].merged, place);
        }

        let nullable = effective
            .iter()
            .any(|member| is_null_merged(&member.merged));
        let non_null_indices: Vec<usize> = effective
            .iter()
            .enumerate()
            .filter(|(_, member)| !is_null_merged(&member.merged))
            .map(|(i, _)| i)
            .collect();
        let base_place = place.or_null(nullable);

        // A value or null is one shape; several shapes need a discriminator for conversions.
        if non_null_indices.len() <= 1 {
            let mut types = Vec::new();
            let mut first_unsat = None;
            for member in &effective {
                let fills_len = self.fills.len();
                let convs_len = self.conversions.len();
                match self.eval_merged(&member.merged, &base_place) {
                    Ok(t) => types.push(t),
                    Err(err @ Error::Unsatisfiable { .. }) => {
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        if first_unsat.is_none() {
                            first_unsat = Some(err);
                        }
                    }
                    Err(other) => return Err(other),
                }
            }
            if types.is_empty() {
                return Err(first_unsat.unwrap_or_else(|| Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                }));
            }
            return Ok(oneof(types));
        }

        if let Some((disc_field, branch_tags)) =
            self.detect_discriminator(disc_for_union, &effective, &non_null_indices)
        {
            let mut types = Vec::new();
            let mut first_unsat = None;
            for (idx, member) in effective.iter().enumerate() {
                if let Some(tags) = &branch_tags[idx] {
                    let branch_place = base_place.discriminated(disc_field.clone(), tags.clone());
                    let fills_len = self.fills.len();
                    let convs_len = self.conversions.len();
                    match self.eval_merged(&member.merged, &branch_place) {
                        Ok(t) => types.push(t),
                        Err(err @ Error::Unsatisfiable { .. }) => {
                            self.fills.truncate(fills_len);
                            self.conversions.truncate(convs_len);
                            if first_unsat.is_none() {
                                first_unsat = Some(err);
                            }
                        }
                        Err(other) => return Err(other),
                    }
                } else {
                    types.push("nothing".to_string());
                }
            }
            if types.is_empty() {
                return Err(first_unsat.unwrap_or_else(|| Error::Unsatisfiable {
                    place: place.describe(),
                    keyword: keyword.to_string(),
                }));
            }
            return Ok(oneof(types));
        }

        let member_place = base_place.undiscriminated_member();
        let fills_before = self.fills.len();
        let before = self.conversions.len();
        let mut types = Vec::new();
        let mut surviving_indices = Vec::new();
        let mut first_unsat = None;
        for (idx, member) in effective.iter().enumerate() {
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            match self.eval_merged(&member.merged, &member_place) {
                Ok(t) => {
                    types.push(t);
                    surviving_indices.push(idx);
                }
                Err(err @ Error::Unsatisfiable { .. }) => {
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                    if first_unsat.is_none() {
                        first_unsat = Some(err);
                    }
                }
                Err(other) => return Err(other),
            }
        }
        if types.is_empty() {
            return Err(first_unsat.unwrap_or_else(|| Error::Unsatisfiable {
                place: place.describe(),
                keyword: keyword.to_string(),
            }));
        }
        let surviving_non_null = surviving_indices
            .iter()
            .filter(|&&idx| !is_null_merged(&effective[idx].merged))
            .count();
        if surviving_indices.len() < effective.len() && surviving_non_null <= 1 {
            // Other members collapsed to `Unsatisfiable` (e.g. via nested union intersection),
            // leaving at most one non-null shape; re-evaluate cleanly without undiscriminated-union restriction.
            self.fills.truncate(fills_before);
            self.conversions.truncate(before);
            let surviving_nullable = surviving_indices
                .iter()
                .any(|&idx| is_null_merged(&effective[idx].merged));
            let single_place = place.or_null(surviving_nullable);
            let mut single_types = Vec::new();
            for idx in surviving_indices {
                single_types.push(self.eval_merged(&effective[idx].merged, &single_place)?);
            }
            return Ok(oneof(single_types));
        }
        self.converted_in_union(&member_place, before)?;
        Ok(oneof(types))
    }

    /// Whether `branch` emits any post-decode conversion anywhere inside it (probed in isolation).
    fn branch_has_conversions(&self, branch: &MergedNode) -> bool {
        let mut probe = Reader {
            root: self.root,
            fills: Vec::new(),
            conversions: Vec::new(),
        };
        match probe.eval_merged(branch, &Place::top()) {
            Ok(_) => !probe.conversions.is_empty(),
            Err(_) => true,
        }
    }

    /// Collect all `ScopedSchema` constraints applying to property `prop_name` on `branch`, returning `None` when `branch` unconditionally forbids `prop_name`.
    fn property_constraints_on_branch(
        &self,
        branch: &MergedNode,
        prop_name: &str,
    ) -> Option<SchemaExpr> {
        let mut constraints: Vec<ScopedSchema> = Vec::new();
        for b in &branch.branches {
            let mut matched_local = false;
            if let Some(prop) = b
                .object
                .get("properties")
                .and_then(Json::as_object)
                .and_then(|props| props.get(prop_name))
            {
                matched_local = true;
                if prop == &Json::Bool(false) {
                    return None;
                }
                if prop != &Json::Bool(true) {
                    push_unique_scoped(
                        &mut constraints,
                        prop.clone(),
                        format!(
                            "{}/properties/{}",
                            b.pointer,
                            escape_json_pointer_segment(prop_name)
                        ),
                        &b.resource_ptr,
                        &b.refs,
                    );
                }
            }
            if let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object) {
                for (pat, pat_schema) in patterns {
                    if pattern_matches(pat, prop_name, &Place::top()).unwrap_or(false) {
                        matched_local = true;
                        if pat_schema == &Json::Bool(false) {
                            return None;
                        }
                        if pat_schema != &Json::Bool(true) {
                            push_unique_scoped(
                                &mut constraints,
                                pat_schema.clone(),
                                format!(
                                    "{}/patternProperties/{}",
                                    b.pointer,
                                    escape_json_pointer_segment(pat)
                                ),
                                &b.resource_ptr,
                                &b.refs,
                            );
                        }
                    }
                }
            }
            if !matched_local {
                match b.object.get("additionalProperties") {
                    Some(Json::Bool(false)) => return None,
                    Some(addl) if addl.is_object() => {
                        push_unique_scoped(
                            &mut constraints,
                            addl.clone(),
                            format!("{}/additionalProperties", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                    _ => {}
                }
            }
        }
        Some(SchemaExpr(constraints))
    }

    /// Whether `expr` unconditionally rejects the primitive JSON literal `value`.
    fn expr_rejects_value(&self, expr: &SchemaExpr, value: &Json) -> bool {
        let Ok(branches_opt) = self.collect_expr_branches(expr, &Place::top()) else {
            return false;
        };
        let Some(branches) = branches_opt else {
            return true;
        };
        if branches.is_empty() {
            return false;
        }
        let merged = match self.merge_branches(&branches, &Place::top()) {
            Ok(m) => m,
            Err(Error::Unsatisfiable { .. } | Error::EmptyEnum { .. }) => return true,
            Err(_) => return false,
        };
        if let Some(ty_val) = &merged.ty {
            let matches_ty = match ty_val {
                Json::String(t) => value_matches_json_type(value, t),
                Json::Array(arr) => arr
                    .iter()
                    .filter_map(Json::as_str)
                    .any(|t| value_matches_json_type(value, t)),
                _ => true,
            };
            if !matches_ty {
                return true;
            }
        }
        if let Some(c) = &merged.const_value
            && !json_values_equal(c, value)
        {
            return true;
        }
        if let Some(en) = &merged.enum_values
            && !en.iter().any(|e| json_values_equal(e, value))
        {
            return true;
        }
        for u in &merged.unions {
            if u.members.is_empty()
                || u.members
                    .iter()
                    .all(|m| self.expr_rejects_value(&SchemaExpr(vec![m.clone()]), value))
            {
                return true;
            }
        }
        false
    }

    /// Whether `branch` unconditionally rejects every object whose `prop_name` equals `value`.
    fn branch_rejects_property_value(
        &self,
        branch: &MergedNode,
        prop_name: &str,
        value: &Json,
    ) -> bool {
        if branch.object_unsatisfiable.is_some() {
            return true;
        }
        if let Some(c) = &branch.const_value {
            let compatible = c
                .as_object()
                .and_then(|o| o.get(prop_name))
                .is_some_and(|v| json_values_equal(v, value));
            if !compatible {
                return true;
            }
        }
        if let Some(en) = &branch.enum_values {
            let compatible = en.iter().any(|item| {
                item.as_object()
                    .and_then(|o| o.get(prop_name))
                    .is_some_and(|v| json_values_equal(v, value))
            });
            if !compatible {
                return true;
            }
        }
        match self.property_constraints_on_branch(branch, prop_name) {
            None => return true,
            Some(prop_expr) => {
                if !prop_expr.0.is_empty() && self.expr_rejects_value(&prop_expr, value) {
                    return true;
                }
            }
        }
        for u in &branch.unions {
            if u.members.is_empty() {
                return true;
            }
            let all_reject = u.members.iter().all(|m| {
                let expr = SchemaExpr(vec![m.clone()]);
                match self.collect_expr_branches(&expr, &Place::top()) {
                    Ok(None) => true,
                    Ok(Some(bs)) if !bs.is_empty() => {
                        match self.merge_branches(&bs, &Place::top()) {
                            Ok(sub) => self.branch_rejects_property_value(&sub, prop_name, value),
                            Err(Error::Unsatisfiable { .. } | Error::EmptyEnum { .. }) => true,
                            Err(_) => false,
                        }
                    }
                    _ => false,
                }
            });
            if all_reject {
                return true;
            }
        }
        false
    }

    /// When every valid instance of `branch` MUST contain `prop_name` equal to one of a finite set of supported discriminator literals, return that exact set.
    fn branch_required_literal_values(
        &self,
        branch: &MergedNode,
        prop_name: &str,
    ) -> Option<Vec<Json>> {
        if branch.object_unsatisfiable.is_some() {
            return None;
        }
        if let Some(Json::Object(o)) = &branch.const_value {
            let v = o.get(prop_name)?;
            return is_supported_discriminator_literal(v).then(|| vec![v.clone()]);
        }
        if let Some(en) = &branch.enum_values
            && !en.is_empty()
        {
            let mut vals = Vec::new();
            let mut all_ok = true;
            for item in en {
                if let Some(v) = item.as_object().and_then(|o| o.get(prop_name))
                    && is_supported_discriminator_literal(v)
                {
                    if !vals.iter().any(|prev| json_values_equal(prev, v)) {
                        vals.push(v.clone());
                    }
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok && !vals.is_empty() {
                return Some(vals);
            }
        }
        let strictly_object = match &branch.ty {
            Some(Json::String(s)) => s == "object",
            Some(Json::Array(arr)) => {
                !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("object"))
            }
            _ => false,
        };
        if !strictly_object || !branch.required.iter().any(|r| r == prop_name) {
            return None;
        }
        let prop_expr = self.property_constraints_on_branch(branch, prop_name)?;
        if prop_expr.0.is_empty() {
            return None;
        }
        self.extract_literal_values(&prop_expr)
    }

    /// Verify that `tags` on `prop_name` unambiguously identify branch membership across all non-null members:
    ///
    /// 1. Every tag is a supported discriminator literal (string, exact `i64`, bool, or null) and tag sets are pairwise disjoint across branches.
    /// 2. For every branch `idx` and tag value `T` in `tags[idx]`, EVERY OTHER branch in the union unconditionally rejects `prop_name == T` (via `const`, `enum`, type exclusion, or forbidding the property).
    /// 3. Every branch carrying conversions MUST require `prop_name` and restrict it to a subset of `tags[idx]`, so `Step::When` never misses or mis-triggers on a valid document.
    fn discriminator_is_unambiguous(
        &self,
        prop_name: &str,
        members: &[UnionMember],
        non_null_indices: &[usize],
        tags: &[Option<Vec<Json>>],
    ) -> bool {
        if !tag_sets_disjoint(tags) {
            return false;
        }
        for &idx in non_null_indices {
            let Some(branch_tags) = &tags[idx] else {
                return false;
            };
            if branch_tags.is_empty() || !branch_tags.iter().all(is_supported_discriminator_literal)
            {
                return false;
            }
            for &other_idx in non_null_indices {
                if other_idx == idx {
                    continue;
                }
                for tag in branch_tags {
                    if !self.branch_rejects_property_value(
                        &members[other_idx].merged,
                        prop_name,
                        tag,
                    ) {
                        return false;
                    }
                }
            }
            if self.branch_has_conversions(&members[idx].merged) {
                let Some(allowed) =
                    self.branch_required_literal_values(&members[idx].merged, prop_name)
                else {
                    return false;
                };
                if !allowed
                    .iter()
                    .all(|v| branch_tags.iter().any(|t| json_values_equal(t, v)))
                {
                    return false;
                }
            }
        }
        true
    }

    /// Whether `expr` emits any post-decode conversion (probed in isolation).
    fn expr_has_conversions(&self, expr: &SchemaExpr) -> bool {
        let mut probe = Reader {
            root: self.root,
            fills: Vec::new(),
            conversions: Vec::new(),
        };
        match probe.eval_expr(expr, &Place::top()) {
            Ok(_) => !probe.conversions.is_empty(),
            Err(_) => true,
        }
    }

    /// Whether `prop_name` is converted in `branch` (via `properties`, `patternProperties`, or `additionalProperties`).
    fn branch_converts_property(&self, branch: &MergedNode, prop_name: &str) -> bool {
        if let Some(props) = &branch.properties
            && let Some((_, expr)) = props.iter().find(|(k, _)| k == prop_name)
        {
            return self.expr_has_conversions(expr);
        }
        let mut matched_pattern = false;
        for (pat, expr) in &branch.pattern_checks {
            if pattern_matches(pat, prop_name, &Place::top()).unwrap_or(true) {
                matched_pattern = true;
                if self.expr_has_conversions(expr) {
                    return true;
                }
            }
        }
        if !matched_pattern
            && let Some((addl_expr, exclude_names, exclude_patterns)) =
                &branch.additional_properties
            && !exclude_names.iter().any(|n| n == prop_name)
            && !exclude_patterns
                .iter()
                .any(|pat| pattern_matches(pat, prop_name, &Place::top()).unwrap_or(true))
            && self.expr_has_conversions(addl_expr)
        {
            return true;
        }
        false
    }

    /// Detect whether all non-null branches of a union are object schemas unambiguously discriminated by a single unconverted property with pairwise-disjoint literal values (either via an explicit OpenAPI `discriminator` or via a common required property constrained by `const`/`enum`).
    fn detect_discriminator(
        &self,
        discriminator: Option<&Json>,
        members: &[UnionMember],
        non_null_indices: &[usize],
    ) -> Option<(String, Vec<Option<Vec<Json>>>)> {
        for &idx in non_null_indices {
            let m = &members[idx].merged;
            let is_obj = m.ty.as_ref().and_then(Json::as_str) == Some("object")
                || (m.properties.is_some() && m.items.is_none() && m.prefix_items.is_none());
            if !is_obj {
                return None;
            }
        }

        // 1. Explicit OpenAPI `discriminator: { propertyName, mapping? }`.
        if let Some(disc) = discriminator.and_then(Json::as_object)
            && let Some(prop_name) = disc.get("propertyName").and_then(Json::as_str)
            && !non_null_indices
                .iter()
                .any(|&idx| self.branch_converts_property(&members[idx].merged, prop_name))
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
                    && let Some(lits) =
                        self.branch_required_literal_values(&members[idx].merged, prop_name)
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
            if all_valid
                && self.discriminator_is_unambiguous(prop_name, members, non_null_indices, &tags)
            {
                return Some((prop_name.to_string(), tags));
            }
        }

        // 2. Implicit discriminator: an unconverted property required by every non-null branch
        // whose schema in each branch constrains it to pairwise-disjoint literal values via `const`
        // or `enum`.
        let first = &members[non_null_indices[0]].merged;
        for candidate in &first.required {
            if non_null_indices
                .iter()
                .any(|&idx| self.branch_converts_property(&members[idx].merged, candidate))
            {
                continue;
            }
            let mut tags: Vec<Option<Vec<Json>>> = vec![None; members.len()];
            let mut ok = true;
            for &idx in non_null_indices {
                let Some(lits) =
                    self.branch_required_literal_values(&members[idx].merged, candidate)
                else {
                    ok = false;
                    break;
                };
                tags[idx] = Some(lits);
            }
            if ok && self.discriminator_is_unambiguous(candidate, members, non_null_indices, &tags)
            {
                return Some((candidate.clone(), tags));
            }
        }
        None
    }

    fn extract_literal_values(&self, expr: &SchemaExpr) -> Option<Vec<Json>> {
        let branches = self.collect_expr_branches(expr, &Place::top()).ok()??;
        let merged = self.merge_branches(&branches, &Place::top()).ok()?;
        let matches_ty = |val: &Json| -> bool {
            match &merged.ty {
                None => true,
                Some(Json::String(t)) => value_matches_json_type(val, t),
                Some(Json::Array(arr)) => arr
                    .iter()
                    .filter_map(Json::as_str)
                    .any(|t| value_matches_json_type(val, t)),
                _ => true,
            }
        };
        if let Some(c) = merged.const_value {
            if matches_ty(&c) && is_supported_discriminator_literal(&c) {
                return Some(vec![c]);
            }
            return None;
        }
        if let Some(arr) = merged.enum_values {
            let admissible: Vec<Json> = arr.into_iter().filter(&matches_ty).collect();
            if admissible.is_empty() || !admissible.iter().all(is_supported_discriminator_literal) {
                return None;
            }
            return Some(admissible);
        }
        for u in &merged.unions {
            if u.members.is_empty() {
                return None;
            }
            let mut union_vals: Vec<Json> = Vec::new();
            let mut all_ok = true;
            for m in &u.members {
                if let Some(lits) = self.extract_literal_values(&SchemaExpr(vec![m.clone()])) {
                    for lit in lits {
                        if matches_ty(&lit)
                            && !union_vals.iter().any(|prev| json_values_equal(prev, &lit))
                        {
                            union_vals.push(lit);
                        }
                    }
                } else {
                    all_ok = false;
                    break;
                }
            }
            if all_ok && !union_vals.is_empty() {
                return Some(union_vals);
            }
        }
        None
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
    fn counted(
        &mut self,
        merged: &MergedNode,
        nu: &Json,
        ty: Option<&str>,
        place: &Place,
    ) -> Result<String, Error> {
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
        if self.is_lossy_x_nu_constrained(merged, place, ty) {
            return Ok("number".to_string());
        }
        self.convert(place, kind, Some(unit));
        Ok(kind.to_string())
    }

    /// Evaluate whether a `propertyNames` subschema accepts (`Some(true)`), rejects (`Some(false)`), or cannot statically decide (`None`) the string property name `key`.
    fn eval_property_name_schema(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        key: &str,
        visited: &mut std::collections::HashSet<String>,
    ) -> Option<bool> {
        match schema {
            Json::Bool(b) => Some(*b),
            Json::Object(obj) => {
                if !visited.insert(pointer.to_string()) {
                    return None;
                }
                let res = (|| {
                    let active_res = if embedded_resource_id(obj).is_some() {
                        pointer
                    } else {
                        resource_ptr
                    };
                    let mut all_known = true;
                    let char_len = key.chars().count() as u64;
                    for (kw, val) in obj {
                        match kw.as_str() {
                            "type" => {
                                let ok = match val {
                                    Json::String(s) => s == "string",
                                    Json::Array(arr) => {
                                        arr.iter().any(|v| v.as_str() == Some("string"))
                                    }
                                    _ => true,
                                };
                                if !ok {
                                    return Some(false);
                                }
                            }
                            "const" => {
                                if val.as_str() != Some(key) {
                                    return Some(false);
                                }
                            }
                            "enum" => {
                                if let Some(arr) = val.as_array()
                                    && !arr.iter().any(|v| v.as_str() == Some(key))
                                {
                                    return Some(false);
                                }
                            }
                            "pattern" => {
                                if let Some(pat) = val.as_str() {
                                    match ecma_regex_is_match(pat, key) {
                                        Ok(false) => return Some(false),
                                        Ok(true) => {}
                                        Err(_) => all_known = false,
                                    }
                                }
                            }
                            "minLength" => {
                                if let Some(min) = val.as_u64() {
                                    if char_len < min {
                                        return Some(false);
                                    }
                                } else if let Some(min_f) = val.as_f64() {
                                    if (char_len as f64) < min_f {
                                        return Some(false);
                                    }
                                } else {
                                    all_known = false;
                                }
                            }
                            "maxLength" => {
                                if let Some(max) = val.as_u64() {
                                    if char_len > max {
                                        return Some(false);
                                    }
                                } else if let Some(max_f) = val.as_f64() {
                                    if (char_len as f64) > max_f {
                                        return Some(false);
                                    }
                                } else {
                                    all_known = false;
                                }
                            }
                            "$ref" => {
                                let Some(reference) = val.as_str() else {
                                    all_known = false;
                                    continue;
                                };
                                let Some(raw_frag) = reference.strip_prefix('#') else {
                                    all_known = false;
                                    continue;
                                };
                                let local_pointer = decode_uri_fragment(raw_frag);
                                let Some((target, target_ptr, target_res)) =
                                    resolve_local_ref(self.root, active_res, &local_pointer)
                                else {
                                    all_known = false;
                                    continue;
                                };
                                match self.eval_property_name_schema(
                                    target,
                                    &target_ptr,
                                    &target_res,
                                    key,
                                    visited,
                                ) {
                                    Some(false) => return Some(false),
                                    Some(true) => {}
                                    None => all_known = false,
                                }
                            }
                            "allOf" => {
                                if let Some(branches) = val.as_array() {
                                    for (i, b) in branches.iter().enumerate() {
                                        match self.eval_property_name_schema(
                                            b,
                                            &format!("{pointer}/allOf/{i}"),
                                            active_res,
                                            key,
                                            visited,
                                        ) {
                                            Some(false) => return Some(false),
                                            Some(true) => {}
                                            None => all_known = false,
                                        }
                                    }
                                }
                            }
                            "anyOf" => {
                                if let Some(branches) = val.as_array() {
                                    let mut any_true = false;
                                    let mut any_unknown = false;
                                    for (i, b) in branches.iter().enumerate() {
                                        match self.eval_property_name_schema(
                                            b,
                                            &format!("{pointer}/anyOf/{i}"),
                                            active_res,
                                            key,
                                            visited,
                                        ) {
                                            Some(true) => {
                                                any_true = true;
                                                break;
                                            }
                                            Some(false) => {}
                                            None => any_unknown = true,
                                        }
                                    }
                                    if !any_true {
                                        if !any_unknown {
                                            return Some(false);
                                        }
                                        all_known = false;
                                    }
                                }
                            }
                            "oneOf" => {
                                if let Some(branches) = val.as_array() {
                                    let mut true_count = 0usize;
                                    let mut unknown_count = 0usize;
                                    for (i, b) in branches.iter().enumerate() {
                                        match self.eval_property_name_schema(
                                            b,
                                            &format!("{pointer}/oneOf/{i}"),
                                            active_res,
                                            key,
                                            visited,
                                        ) {
                                            Some(true) => true_count += 1,
                                            Some(false) => {}
                                            None => unknown_count += 1,
                                        }
                                    }
                                    if true_count > 1 || (true_count == 0 && unknown_count == 0) {
                                        return Some(false);
                                    }
                                    if unknown_count > 0 {
                                        all_known = false;
                                    }
                                }
                            }
                            "not" => match self.eval_property_name_schema(
                                val,
                                &format!("{pointer}/not"),
                                active_res,
                                key,
                                visited,
                            ) {
                                Some(true) => return Some(false),
                                Some(false) => {}
                                None => all_known = false,
                            },
                            "if" => match self.eval_property_name_schema(
                                val,
                                &format!("{pointer}/if"),
                                active_res,
                                key,
                                visited,
                            ) {
                                Some(true) => {
                                    if let Some(then_val) = obj.get("then") {
                                        match self.eval_property_name_schema(
                                            then_val,
                                            &format!("{pointer}/then"),
                                            active_res,
                                            key,
                                            visited,
                                        ) {
                                            Some(false) => return Some(false),
                                            Some(true) => {}
                                            None => all_known = false,
                                        }
                                    }
                                }
                                Some(false) => {
                                    if let Some(else_val) = obj.get("else") {
                                        match self.eval_property_name_schema(
                                            else_val,
                                            &format!("{pointer}/else"),
                                            active_res,
                                            key,
                                            visited,
                                        ) {
                                            Some(false) => return Some(false),
                                            Some(true) => {}
                                            None => all_known = false,
                                        }
                                    }
                                }
                                None => all_known = false,
                            },
                            "then"
                            | "else"
                            | "$id"
                            | "$schema"
                            | "$defs"
                            | "definitions"
                            | "$comment"
                            | "$anchor"
                            | "$dynamicAnchor"
                            | "$vocabulary"
                            | "title"
                            | "description"
                            | "default"
                            | "examples"
                            | "readOnly"
                            | "writeOnly"
                            | "deprecated"
                            | "contentMediaType"
                            | "contentEncoding"
                            | "contentSchema"
                            | "properties"
                            | "patternProperties"
                            | "additionalProperties"
                            | "unevaluatedProperties"
                            | "propertyNames"
                            | "required"
                            | "dependentRequired"
                            | "dependentSchemas"
                            | "minProperties"
                            | "maxProperties"
                            | "items"
                            | "prefixItems"
                            | "unevaluatedItems"
                            | "contains"
                            | "minContains"
                            | "maxContains"
                            | "minItems"
                            | "maxItems"
                            | "uniqueItems"
                            | "minimum"
                            | "maximum"
                            | "exclusiveMinimum"
                            | "exclusiveMaximum"
                            | "multipleOf" => {}
                            _ => {
                                all_known = false;
                            }
                        }
                    }
                    if all_known { Some(true) } else { None }
                })();
                visited.remove(pointer);
                res
            }
            _ => Some(true),
        }
    }

    fn object_branch_rejects_property_name(
        &self,
        obj: &serde_json::Map<String, Json>,
        pointer: &str,
        resource_ptr: &str,
        key: &str,
    ) -> bool {
        let Some(pn) = obj.get("propertyNames") else {
            return false;
        };
        let active_res = if embedded_resource_id(obj).is_some() {
            pointer
        } else {
            resource_ptr
        };
        let mut visited = std::collections::HashSet::new();
        self.eval_property_name_schema(
            pn,
            &format!("{pointer}/propertyNames"),
            active_res,
            key,
            &mut visited,
        ) == Some(false)
    }

    /// Collect effective unconditional and conditional/branch schema objects at the current container from `branches` and any subschemas propagated through `place`, following local `$ref` (including unambiguous local `$anchor`), `allOf`, `if`/`then`/`else` (treating literal `if: true` -> `then` and `if: false` -> `else` as unconditional), `dependentSchemas`, `oneOf`, `anyOf`, and `not` (always branch-scoped), while recording whether any unresolved `$ref`, `$dynamicRef`, or `$recursiveRef` was encountered so callers fail closed.
    fn collect_active_and_branch_objects(
        &self,
        branches: &[ScopedBranch],
        place: &Place,
    ) -> ContainerObjects {
        let mut uncond_objs = Vec::new();
        let mut branch_objs = Vec::new();
        let mut has_opaque_ref = place.in_opaque_ref;
        let mut visited = std::collections::HashSet::new();
        for b in branches {
            self.collect_container_objects_obj(
                &b.object,
                &b.pointer,
                &b.resource_ptr,
                &b.refs,
                true,
                &mut visited,
                &mut uncond_objs,
                &mut branch_objs,
                &mut has_opaque_ref,
            );
        }
        for s in &place.uncond_subschemas {
            self.collect_container_objects_node(
                &s.schema,
                &s.pointer,
                &s.resource_ptr,
                &s.refs,
                true,
                &mut visited,
                &mut uncond_objs,
                &mut branch_objs,
                &mut has_opaque_ref,
            );
        }
        for s in &place.branch_subschemas {
            self.collect_container_objects_node(
                &s.schema,
                &s.pointer,
                &s.resource_ptr,
                &s.refs,
                false,
                &mut visited,
                &mut uncond_objs,
                &mut branch_objs,
                &mut has_opaque_ref,
            );
        }
        ContainerObjects {
            uncond: uncond_objs,
            branch: branch_objs,
            has_opaque_ref,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_container_objects_node(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        refs: &[String],
        unconditional: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
        uncond_objs: &mut Vec<ScopedBranch>,
        branch_objs: &mut Vec<ScopedBranch>,
        has_opaque_ref: &mut bool,
    ) {
        let Some(obj) = schema.as_object() else {
            return;
        };
        self.collect_container_objects_obj(
            obj,
            pointer,
            resource_ptr,
            refs,
            unconditional,
            visited,
            uncond_objs,
            branch_objs,
            has_opaque_ref,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_container_objects_obj(
        &self,
        obj: &serde_json::Map<String, Json>,
        pointer: &str,
        resource_ptr: &str,
        refs: &[String],
        unconditional: bool,
        visited: &mut std::collections::HashSet<(String, bool)>,
        uncond_objs: &mut Vec<ScopedBranch>,
        branch_objs: &mut Vec<ScopedBranch>,
        has_opaque_ref: &mut bool,
    ) {
        if !visited.insert((pointer.to_string(), unconditional)) {
            return;
        }
        let active_res = if embedded_resource_id(obj).is_some() {
            pointer
        } else {
            resource_ptr
        };
        let scoped = ScopedBranch {
            object: obj.clone(),
            pointer: pointer.to_string(),
            resource_ptr: active_res.to_string(),
            refs: refs.to_vec(),
            uneval_children: Vec::new(),
            uneval_alt_children: Vec::new(),
        };
        if unconditional {
            uncond_objs.push(scoped);
        } else {
            branch_objs.push(scoped);
        }
        if obj.contains_key("$dynamicRef") || obj.contains_key("$recursiveRef") {
            *has_opaque_ref = true;
        }
        if let Some(ref_val) = obj.get("$ref") {
            match ref_val
                .as_str()
                .and_then(|reference| reference.strip_prefix('#'))
                .and_then(|raw_frag| {
                    let local_pointer = decode_uri_fragment(raw_frag);
                    resolve_local_ref(self.root, active_res, &local_pointer)
                }) {
                Some((target, target_ptr, target_res)) => {
                    self.collect_container_objects_node(
                        target,
                        &target_ptr,
                        &target_res,
                        refs,
                        unconditional,
                        visited,
                        uncond_objs,
                        branch_objs,
                        has_opaque_ref,
                    );
                }
                None => {
                    *has_opaque_ref = true;
                }
            }
        }
        if let Some(sub_branches) = obj.get("allOf").and_then(Json::as_array) {
            for (i, sub) in sub_branches.iter().enumerate() {
                self.collect_container_objects_node(
                    sub,
                    &format!("{pointer}/allOf/{i}"),
                    active_res,
                    refs,
                    unconditional,
                    visited,
                    uncond_objs,
                    branch_objs,
                    has_opaque_ref,
                );
            }
        }
        if let Some(if_val) = obj.get("if") {
            match if_val {
                Json::Bool(true) => {
                    if let Some(then_val) = obj.get("then") {
                        self.collect_container_objects_node(
                            then_val,
                            &format!("{pointer}/then"),
                            active_res,
                            refs,
                            unconditional,
                            visited,
                            uncond_objs,
                            branch_objs,
                            has_opaque_ref,
                        );
                    }
                }
                Json::Bool(false) => {
                    if let Some(else_val) = obj.get("else") {
                        self.collect_container_objects_node(
                            else_val,
                            &format!("{pointer}/else"),
                            active_res,
                            refs,
                            unconditional,
                            visited,
                            uncond_objs,
                            branch_objs,
                            has_opaque_ref,
                        );
                    }
                }
                _ => {
                    if obj.contains_key("then") || obj.contains_key("else") {
                        for kw in ["if", "then", "else"] {
                            if let Some(target) = obj.get(kw) {
                                self.collect_container_objects_node(
                                    target,
                                    &format!("{pointer}/{kw}"),
                                    active_res,
                                    refs,
                                    false,
                                    visited,
                                    uncond_objs,
                                    branch_objs,
                                    has_opaque_ref,
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some(deps) = obj.get("dependentSchemas").and_then(Json::as_object) {
            for (k, dep) in deps {
                self.collect_container_objects_node(
                    dep,
                    &format!(
                        "{pointer}/dependentSchemas/{}",
                        escape_json_pointer_segment(k)
                    ),
                    active_res,
                    refs,
                    false,
                    visited,
                    uncond_objs,
                    branch_objs,
                    has_opaque_ref,
                );
            }
        }
        for kw in ["oneOf", "anyOf"] {
            if let Some(members) = obj.get(kw).and_then(Json::as_array) {
                for (i, m) in members.iter().enumerate() {
                    self.collect_container_objects_node(
                        m,
                        &format!("{pointer}/{kw}/{i}"),
                        active_res,
                        refs,
                        false,
                        visited,
                        uncond_objs,
                        branch_objs,
                        has_opaque_ref,
                    );
                }
            }
        }
        if let Some(not_val) = obj.get("not") {
            self.collect_container_objects_node(
                not_val,
                &format!("{pointer}/not"),
                active_res,
                refs,
                false,
                visited,
                uncond_objs,
                branch_objs,
                has_opaque_ref,
            );
        }
    }

    /// Whether `schema` can reject JSON `null`, failing closed whenever uncertain (including `false`, `type` excluding `"null"`, `const`/`enum` excluding `null`, `not`, `oneOf`, conditionals, `$dynamicRef`/`$recursiveRef`, unresolved `$ref`, or cyclic/unknown schemas).
    fn subschema_can_reject_null(
        &self,
        schema: &Json,
        pointer: &str,
        resource_ptr: &str,
        visited: &mut std::collections::HashSet<String>,
    ) -> bool {
        match schema {
            Json::Bool(true) => false,
            Json::Bool(false) => true,
            Json::Object(obj) => {
                if !visited.insert(pointer.to_string()) {
                    return true;
                }
                let active_res = if embedded_resource_id(obj).is_some() {
                    pointer
                } else {
                    resource_ptr
                };
                let mut can_reject = false;
                for (kw, val) in obj {
                    let kw_rejects = match kw.as_str() {
                        "$schema" | "$id" | "$defs" | "definitions" | "$anchor"
                        | "$dynamicAnchor" | "$vocabulary" | "$comment" | "title"
                        | "description" | "default" | "examples" | "readOnly" | "writeOnly"
                        | "deprecated" | "discriminator" | "x-nu" => false,
                        "type" => match val {
                            Json::String(s) => s != "null",
                            Json::Array(arr) => !arr.iter().any(|v| v.as_str() == Some("null")),
                            _ => true,
                        },
                        "const" => !val.is_null(),
                        "enum" => !val
                            .as_array()
                            .is_some_and(|arr| arr.iter().any(Json::is_null)),
                        "$ref" => match val
                            .as_str()
                            .and_then(|reference| reference.strip_prefix('#'))
                            .and_then(|raw_frag| {
                                let local_pointer = decode_uri_fragment(raw_frag);
                                resolve_local_ref(self.root, active_res, &local_pointer)
                            }) {
                            Some((target, target_ptr, target_res)) => self
                                .subschema_can_reject_null(
                                    target,
                                    &target_ptr,
                                    &target_res,
                                    visited,
                                ),
                            None => true,
                        },
                        "allOf" => match val.as_array() {
                            Some(arr) => arr.iter().enumerate().any(|(i, sub)| {
                                self.subschema_can_reject_null(
                                    sub,
                                    &format!("{pointer}/allOf/{i}"),
                                    active_res,
                                    visited,
                                )
                            }),
                            None => true,
                        },
                        "anyOf" => match val.as_array() {
                            Some(arr) => !arr.iter().enumerate().any(|(i, sub)| {
                                !self.subschema_can_reject_null(
                                    sub,
                                    &format!("{pointer}/anyOf/{i}"),
                                    active_res,
                                    visited,
                                )
                            }),
                            None => true,
                        },
                        _ => true,
                    };
                    if kw_rejects {
                        can_reject = true;
                        break;
                    }
                }
                visited.remove(pointer);
                can_reject
            }
            _ => true,
        }
    }

    /// Whether container schema `b` constrains property `name` (via `properties[name]`, a matching `patternProperties` entry, or a covering `additionalProperties`/`unevaluatedProperties`) with a subschema that can reject JSON `null`.
    fn object_property_constraint_can_reject_null(
        &self,
        b: &ScopedBranch,
        name: &str,
        place: &Place,
    ) -> bool {
        let mut visited = std::collections::HashSet::new();
        let mut matched_local = false;
        if let Some(prop) = b
            .object
            .get("properties")
            .and_then(Json::as_object)
            .and_then(|props| props.get(name))
        {
            matched_local = true;
            if self.subschema_can_reject_null(
                prop,
                &format!(
                    "{}/properties/{}",
                    b.pointer,
                    escape_json_pointer_segment(name)
                ),
                &b.resource_ptr,
                &mut visited,
            ) {
                return true;
            }
        }
        if let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object) {
            for (pat, pat_schema) in patterns {
                match pattern_matches(pat, name, place) {
                    Ok(true) => {
                        matched_local = true;
                        if self.subschema_can_reject_null(
                            pat_schema,
                            &format!(
                                "{}/patternProperties/{}",
                                b.pointer,
                                escape_json_pointer_segment(pat)
                            ),
                            &b.resource_ptr,
                            &mut visited,
                        ) {
                            return true;
                        }
                    }
                    Ok(false) => {}
                    Err(_) => return true,
                }
            }
        }
        if !matched_local {
            if let Some(addl) = b.object.get("additionalProperties") {
                return self.subschema_can_reject_null(
                    addl,
                    &format!("{}/additionalProperties", b.pointer),
                    &b.resource_ptr,
                    &mut visited,
                );
            }
            if let Some(uneval) = b.object.get("unevaluatedProperties") {
                return self.subschema_can_reject_null(
                    uneval,
                    &format!("{}/unevaluatedProperties", b.pointer),
                    &b.resource_ptr,
                    &mut visited,
                );
            }
        }
        false
    }

    /// Whether `expr` can accept JSON `null`.
    fn expr_may_allow_null(&self, expr: &SchemaExpr) -> bool {
        let Ok(Some(branches)) = self.collect_expr_branches(expr, &Place::top()) else {
            return false;
        };
        if branches.is_empty() {
            return true;
        }
        let Ok(merged) = self.merge_branches(&branches, &Place::top()) else {
            return false;
        };
        if let Some(ty_val) = &merged.ty {
            let allows = match ty_val {
                Json::String(s) => s == "null",
                Json::Array(arr) => arr.iter().any(|v| v.as_str() == Some("null")),
                _ => true,
            };
            if !allows {
                return false;
            }
        }
        if let Some(c) = &merged.const_value
            && !c.is_null()
        {
            return false;
        }
        if let Some(en) = &merged.enum_values
            && !en.iter().any(Json::is_null)
        {
            return false;
        }
        for u in &merged.unions {
            if !u
                .members
                .iter()
                .any(|m| self.expr_may_allow_null(&SchemaExpr(vec![m.clone()])))
            {
                return false;
            }
        }
        true
    }

    /// Collect all schema objects reachable inside `not` branches of `uncond_objs`/`branch_objs` or inside `place.presence_subschemas` (propagated from enclosing `contains` / `not`), to detect presence-sensitive constraints (`required`, `dependentRequired`, `dependentSchemas`, `minProperties`, `maxProperties`, `propertyNames`) that distinguish absent keys from explicit `null`.
    fn collect_not_or_contains_objects(
        &self,
        uncond_objs: &[ScopedBranch],
        branch_objs: &[ScopedBranch],
        place: &Place,
        has_opaque_ref: &mut bool,
    ) -> Vec<ScopedBranch> {
        let mut ignored_uncond = Vec::new();
        let mut out = Vec::new();
        let mut visited = std::collections::HashSet::new();
        for b in uncond_objs.iter().chain(branch_objs) {
            if let Some(not_val) = b.object.get("not") {
                self.collect_container_objects_node(
                    not_val,
                    &format!("{}/not", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                    false,
                    &mut visited,
                    &mut ignored_uncond,
                    &mut out,
                    has_opaque_ref,
                );
            }
        }
        for s in &place.presence_subschemas {
            self.collect_container_objects_node(
                &s.schema,
                &s.pointer,
                &s.resource_ptr,
                &s.refs,
                false,
                &mut visited,
                &mut ignored_uncond,
                &mut out,
                has_opaque_ref,
            );
        }
        out
    }

    fn object_inspects_property_presence(&self, b: &ScopedBranch, name: &str) -> bool {
        let obj = &b.object;
        if obj.contains_key("minProperties") || obj.contains_key("maxProperties") {
            return true;
        }
        if let Some(pn) = obj.get("propertyNames") {
            let active_res = if embedded_resource_id(obj).is_some() {
                b.pointer.as_str()
            } else {
                b.resource_ptr.as_str()
            };
            let mut visited = std::collections::HashSet::new();
            if self.eval_property_name_schema(
                pn,
                &format!("{}/propertyNames", b.pointer),
                active_res,
                name,
                &mut visited,
            ) != Some(true)
            {
                return true;
            }
        }
        if obj
            .get("required")
            .and_then(Json::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(name)))
        {
            return true;
        }
        if obj
            .get("dependentRequired")
            .and_then(Json::as_object)
            .is_some_and(|deps| {
                deps.contains_key(name)
                    || deps.values().any(|v| {
                        v.as_array()
                            .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(name)))
                    })
            })
        {
            return true;
        }
        if obj
            .get("dependentSchemas")
            .and_then(Json::as_object)
            .is_some_and(|deps| deps.contains_key(name))
        {
            return true;
        }
        false
    }

    fn pools_from_objects(objs: &[ScopedBranch]) -> Vec<Vec<Json>> {
        let mut pools = Vec::new();
        for b in objs {
            if let Some(c) = b.object.get("const") {
                pools.push(vec![c.clone()]);
            }
            if let Some(arr) = b.object.get("enum").and_then(Json::as_array)
                && !arr.is_empty()
            {
                pools.push(arr.clone());
            }
        }
        pools
    }

    fn project_property_subschemas(
        objs: &[ScopedBranch],
        name: &str,
        place: &Place,
    ) -> (Vec<ScopedSchema>, Vec<ScopedSchema>, bool) {
        let mut out = Vec::new();
        let mut uneval_out = Vec::new();
        let mut forbidden = false;
        for b in objs {
            let mut matched_local = false;
            if let Some(prop) = b
                .object
                .get("properties")
                .and_then(Json::as_object)
                .and_then(|props| props.get(name))
            {
                matched_local = true;
                if prop == &Json::Bool(false) {
                    forbidden = true;
                } else if prop != &Json::Bool(true) {
                    push_unique_scoped(
                        &mut out,
                        prop.clone(),
                        format!(
                            "{}/properties/{}",
                            b.pointer,
                            escape_json_pointer_segment(name)
                        ),
                        &b.resource_ptr,
                        &b.refs,
                    );
                }
            }
            if let Some(patterns) = b.object.get("patternProperties").and_then(Json::as_object) {
                for (pat, pat_schema) in patterns {
                    match pattern_matches(pat, name, place) {
                        Ok(true) => {
                            matched_local = true;
                            if pat_schema == &Json::Bool(false) {
                                forbidden = true;
                            } else if pat_schema != &Json::Bool(true) {
                                push_unique_scoped(
                                    &mut out,
                                    pat_schema.clone(),
                                    format!(
                                        "{}/patternProperties/{}",
                                        b.pointer,
                                        escape_json_pointer_segment(pat)
                                    ),
                                    &b.resource_ptr,
                                    &b.refs,
                                );
                            }
                        }
                        Ok(false) => {}
                        Err(_) => {
                            // Conservatively treat an uncheckable pattern as matching so
                            // `additionalProperties` is never projected outside its scope.
                            matched_local = true;
                        }
                    }
                }
            }
            if !matched_local {
                match b.object.get("additionalProperties") {
                    Some(Json::Bool(false)) => forbidden = true,
                    Some(addl) if addl.is_object() => {
                        push_unique_scoped(
                            &mut out,
                            addl.clone(),
                            format!("{}/additionalProperties", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                    _ => {
                        if let Some(uneval) = b.object.get("unevaluatedProperties")
                            && uneval.is_object()
                        {
                            push_unique_scoped(
                                &mut uneval_out,
                                uneval.clone(),
                                format!("{}/unevaluatedProperties", b.pointer),
                                &b.resource_ptr,
                                &b.refs,
                            );
                        }
                    }
                }
            }
        }
        (out, uneval_out, forbidden)
    }

    /// Project subschemas applicable to keys matched by an object's `additionalProperties` map.
    ///
    /// A branch's own `additionalProperties` is only unconditional when every key in that branch's `properties` and every pattern in its `patternProperties` is already excluded by the enclosing map; otherwise it applies only to unmatched keys and stays in branch scope.
    fn project_additional_property_subschemas(
        uncond_objs: &[ScopedBranch],
        branch_objs: &[ScopedBranch],
        fixed_names: &[String],
        exclude_patterns: &[String],
        place: &Place,
    ) -> (Vec<ScopedSchema>, Vec<ScopedSchema>) {
        let mut uncond_out = Vec::new();
        let mut branch_out = Vec::new();
        let key_excluded = |key: &str| {
            fixed_names.iter().any(|n| n == key)
                || exclude_patterns
                    .iter()
                    .any(|pat| matches!(pattern_matches(pat, key, place), Ok(true)))
        };
        let addl_covers_all_map_keys = |b: &ScopedBranch| {
            let props_excluded = b
                .object
                .get("properties")
                .and_then(Json::as_object)
                .is_none_or(|props| props.keys().all(|k| key_excluded(k)));
            let pats_excluded = b
                .object
                .get("patternProperties")
                .and_then(Json::as_object)
                .is_none_or(|pats| {
                    pats.keys()
                        .all(|pat| exclude_patterns.iter().any(|p| p == pat))
                });
            props_excluded && pats_excluded
        };
        let push_partial_members = |b: &ScopedBranch, out: &mut Vec<ScopedSchema>| {
            if let Some(props) = b.object.get("properties").and_then(Json::as_object) {
                for (k, prop) in props {
                    if !key_excluded(k) && prop.is_object() {
                        push_unique_scoped(
                            out,
                            prop.clone(),
                            format!(
                                "{}/properties/{}",
                                b.pointer,
                                escape_json_pointer_segment(k)
                            ),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                }
            }
            if let Some(pats) = b.object.get("patternProperties").and_then(Json::as_object) {
                for (pat, pat_schema) in pats {
                    if !exclude_patterns.iter().any(|p| p == pat) && pat_schema.is_object() {
                        push_unique_scoped(
                            out,
                            pat_schema.clone(),
                            format!(
                                "{}/patternProperties/{}",
                                b.pointer,
                                escape_json_pointer_segment(pat)
                            ),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                }
            }
            if let Some(uneval) = b.object.get("unevaluatedProperties")
                && uneval.is_object()
            {
                push_unique_scoped(
                    out,
                    uneval.clone(),
                    format!("{}/unevaluatedProperties", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        };
        for b in uncond_objs {
            if let Some(addl) = b.object.get("additionalProperties")
                && addl.is_object()
            {
                let dst = if addl_covers_all_map_keys(b) {
                    &mut uncond_out
                } else {
                    &mut branch_out
                };
                push_unique_scoped(
                    dst,
                    addl.clone(),
                    format!("{}/additionalProperties", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            push_partial_members(b, &mut branch_out);
        }
        for b in branch_objs {
            if let Some(addl) = b.object.get("additionalProperties")
                && addl.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    addl.clone(),
                    format!("{}/additionalProperties", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            push_partial_members(b, &mut branch_out);
        }
        (uncond_out, branch_out)
    }

    /// Project subschemas applicable to a specific tuple prefix index `idx`.
    ///
    /// Any `contains` subschema constrains only matching element(s), never unconditionally every element, so it is always projected into branch scope (`branch_out`).
    fn project_prefix_item_subschemas(
        uncond_objs: &[ScopedBranch],
        branch_objs: &[ScopedBranch],
        idx: usize,
    ) -> (Vec<ScopedSchema>, Vec<ScopedSchema>) {
        let mut uncond_out = Vec::new();
        let mut branch_out = Vec::new();
        let project_elem = |b: &ScopedBranch, dst: &mut Vec<ScopedSchema>| {
            let b_prefix = b.object.get("prefixItems").and_then(Json::as_array);
            let (constraint, child_ptr) = match b_prefix {
                Some(arr) if idx < arr.len() => {
                    (arr.get(idx), format!("{}/prefixItems/{idx}", b.pointer))
                }
                _ => (b.object.get("items"), format!("{}/items", b.pointer)),
            };
            if let Some(schema) = constraint
                && schema.is_object()
            {
                push_unique_scoped(dst, schema.clone(), child_ptr, &b.resource_ptr, &b.refs);
            }
        };
        for b in uncond_objs {
            project_elem(b, &mut uncond_out);
            let b_prefix_len = b
                .object
                .get("prefixItems")
                .and_then(Json::as_array)
                .map_or(0, Vec::len);
            if idx >= b_prefix_len
                && !b.object.contains_key("items")
                && let Some(uneval) = b.object.get("unevaluatedItems")
                && uneval.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    uneval.clone(),
                    format!("{}/unevaluatedItems", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(contains) = b.object.get("contains")
                && contains.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    contains.clone(),
                    format!("{}/contains", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        for b in branch_objs {
            project_elem(b, &mut branch_out);
            let b_prefix_len = b
                .object
                .get("prefixItems")
                .and_then(Json::as_array)
                .map_or(0, Vec::len);
            if idx >= b_prefix_len
                && !b.object.contains_key("items")
                && let Some(uneval) = b.object.get("unevaluatedItems")
                && uneval.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    uneval.clone(),
                    format!("{}/unevaluatedItems", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(contains) = b.object.get("contains")
                && contains.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    contains.clone(),
                    format!("{}/contains", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        (uncond_out, branch_out)
    }

    /// Project subschemas applicable to array elements at indices `>= tail_start`.
    ///
    /// A branch's `items` is only unconditional across `>= tail_start` when its own `prefixItems` length is at most `tail_start`; otherwise it applies only to later indices and stays in branch scope alongside any `prefixItems` entries at indices `>= tail_start`.
    /// Any `contains` subschema constrains only matching element(s) rather than every element, so it is always projected into branch scope (`branch_out`).
    fn project_tail_item_subschemas(
        uncond_objs: &[ScopedBranch],
        branch_objs: &[ScopedBranch],
        tail_start: usize,
    ) -> (Vec<ScopedSchema>, Vec<ScopedSchema>) {
        let mut uncond_out = Vec::new();
        let mut branch_out = Vec::new();
        for b in uncond_objs {
            let b_prefix = b.object.get("prefixItems").and_then(Json::as_array);
            let b_prefix_len = b_prefix.map_or(0, Vec::len);
            if let Some(items) = b.object.get("items")
                && items.is_object()
            {
                let dst = if b_prefix_len <= tail_start {
                    &mut uncond_out
                } else {
                    &mut branch_out
                };
                push_unique_scoped(
                    dst,
                    items.clone(),
                    format!("{}/items", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(arr) = b_prefix {
                for (idx, schema) in arr.iter().enumerate().skip(tail_start) {
                    if schema.is_object() {
                        push_unique_scoped(
                            &mut branch_out,
                            schema.clone(),
                            format!("{}/prefixItems/{idx}", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                }
            }
            if let Some(contains) = b.object.get("contains")
                && contains.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    contains.clone(),
                    format!("{}/contains", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(uneval) = b.object.get("unevaluatedItems")
                && uneval.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    uneval.clone(),
                    format!("{}/unevaluatedItems", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        for b in branch_objs {
            if let Some(items) = b.object.get("items")
                && items.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    items.clone(),
                    format!("{}/items", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(arr) = b.object.get("prefixItems").and_then(Json::as_array) {
                for (idx, schema) in arr.iter().enumerate().skip(tail_start) {
                    if schema.is_object() {
                        push_unique_scoped(
                            &mut branch_out,
                            schema.clone(),
                            format!("{}/prefixItems/{idx}", b.pointer),
                            &b.resource_ptr,
                            &b.refs,
                        );
                    }
                }
            }
            if let Some(contains) = b.object.get("contains")
                && contains.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    contains.clone(),
                    format!("{}/contains", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
            if let Some(uneval) = b.object.get("unevaluatedItems")
                && uneval.is_object()
            {
                push_unique_scoped(
                    &mut branch_out,
                    uneval.clone(),
                    format!("{}/unevaluatedItems", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        (uncond_out, branch_out)
    }

    fn object(&mut self, merged: &MergedNode, place: &Place) -> Result<String, Error> {
        if let Some(keyword) = merged.object_unsatisfiable {
            return Err(Error::Unsatisfiable {
                place: place.describe(),
                keyword: keyword.to_string(),
            });
        }
        let mut literal_pool: Option<Vec<Json>> = place.container_literals.clone();
        let intersect_pool = |pool: &mut Option<Vec<Json>>, incoming: Vec<Json>| match pool {
            None => *pool = Some(incoming),
            Some(prev) => prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b))),
        };
        if let Some(c) = &merged.const_value {
            intersect_pool(&mut literal_pool, vec![c.clone()]);
        }
        if let Some(values) = &merged.enum_values {
            intersect_pool(&mut literal_pool, values.clone());
        }
        let ContainerObjects {
            uncond: uncond_objs,
            branch: branch_objs,
            mut has_opaque_ref,
        } = self.collect_active_and_branch_objects(&merged.branches, place);
        let presence_objs = self.collect_not_or_contains_objects(
            &uncond_objs,
            &branch_objs,
            place,
            &mut has_opaque_ref,
        );
        let uncond_pools = Self::pools_from_objects(&uncond_objs);
        let mut branch_pools = Self::pools_from_objects(&branch_objs);
        for pool in uncond_pools {
            intersect_pool(&mut literal_pool, pool);
        }
        branch_pools.extend(place.branch_container_literals.iter().cloned());

        let allowed_literal_objs: Option<Vec<&serde_json::Map<String, Json>>> =
            literal_pool.as_ref().and_then(|values| {
                let objs: Vec<&serde_json::Map<String, Json>> = values
                    .iter()
                    .filter_map(Json::as_object)
                    .filter(|obj| {
                        self.object_literal_compatible_with_branches(
                            merged,
                            &uncond_objs,
                            obj,
                            place,
                        )
                    })
                    .collect();
                (!objs.is_empty()).then_some(objs)
            });
        let compatible_branch_pools: Vec<Vec<&serde_json::Map<String, Json>>> = branch_pools
            .iter()
            .filter_map(|values| {
                let objs: Vec<&serde_json::Map<String, Json>> = values
                    .iter()
                    .filter_map(Json::as_object)
                    .filter(|obj| {
                        self.object_literal_compatible_with_branches(
                            merged,
                            &uncond_objs,
                            obj,
                            place,
                        )
                    })
                    .collect();
                (!objs.is_empty()).then_some(objs)
            })
            .collect();

        let mut columns = Vec::new();
        let mut fixed_names = Vec::new();
        if let Some(properties) = &merged.properties {
            for (name, prop_expr) in properties {
                fixed_names.push(name.clone());
                let optional = !merged.required.iter().any(|r| r == name);
                let (child_uncond_subschemas, uncond_uneval_subschemas, forbidden_by_uncond_prop) =
                    Self::project_property_subschemas(&uncond_objs, name, place);
                let (mut child_branch_subschemas, branch_uneval_subschemas, _) =
                    Self::project_property_subschemas(&branch_objs, name, place);
                let (child_presence_subschemas, presence_uneval_subschemas, _) =
                    Self::project_property_subschemas(&presence_objs, name, place);
                let mut child_presence_subschemas = child_presence_subschemas;
                for s in presence_uneval_subschemas {
                    push_unique_scoped(
                        &mut child_presence_subschemas,
                        s.schema,
                        s.pointer,
                        &s.resource_ptr,
                        &s.refs,
                    );
                }
                for s in uncond_uneval_subschemas
                    .into_iter()
                    .chain(branch_uneval_subschemas)
                {
                    push_unique_scoped(
                        &mut child_branch_subschemas,
                        s.schema,
                        s.pointer,
                        &s.resource_ptr,
                        &s.refs,
                    );
                }
                let forbidden_by_property_names = optional
                    && uncond_objs.iter().any(|b| {
                        self.object_branch_rejects_property_name(
                            &b.object,
                            &b.pointer,
                            &b.resource_ptr,
                            name,
                        )
                    });
                let forbidden_by_uncond =
                    optional && (forbidden_by_uncond_prop || forbidden_by_property_names);
                let forbidden_by_container_literal = optional
                    && allowed_literal_objs
                        .as_ref()
                        .is_some_and(|objs| !objs.iter().any(|obj| obj.contains_key(name)));
                let forbidden_by_branch_literal = optional
                    && compatible_branch_pools
                        .iter()
                        .any(|objs| !objs.iter().any(|obj| obj.contains_key(name)));
                // When one admissible container literal (root or conditional/branch) omits `name`
                // and another sets `name: null` — or when a conditional/branch/`contains`/`not`
                // literal explicitly checks for `name: null` or omits `name` while the opposite
                // state is otherwise allowed, or a `uniqueItems` / `not` / `contains` / branch
                // property constraint or unresolved `$ref`/`$dynamicRef` distinguishes absent keys
                // from explicit `null` — filling missing `name` with `null` would erase the
                // distinction on round trip.
                let ambiguous_absent_vs_null = optional && {
                    let branch_absent = compatible_branch_pools
                        .iter()
                        .any(|objs| objs.iter().any(|obj| !obj.contains_key(name)));
                    let any_absent = allowed_literal_objs
                        .as_ref()
                        .is_some_and(|objs| objs.iter().any(|obj| !obj.contains_key(name)))
                        || branch_absent;
                    let branch_null = compatible_branch_pools.iter().any(|objs| {
                        objs.iter()
                            .any(|obj| obj.get(name).is_some_and(Json::is_null))
                    });
                    let any_null = allowed_literal_objs.as_ref().is_some_and(|objs| {
                        objs.iter()
                            .any(|obj| obj.get(name).is_some_and(Json::is_null))
                    }) || branch_null;
                    let presence_sensitive = (place.in_unique_array
                        || has_opaque_ref
                        || uncond_objs
                            .iter()
                            .chain(&branch_objs)
                            .chain(&presence_objs)
                            .any(|b| self.object_inspects_property_presence(b, name))
                        || branch_objs.iter().chain(&presence_objs).any(|b| {
                            self.object_property_constraint_can_reject_null(b, name, place)
                        }))
                        && self.expr_may_allow_null(prop_expr);
                    (any_absent && any_null)
                        || (allowed_literal_objs.is_none() && (branch_null || branch_absent))
                        || presence_sensitive
                };
                let filled = optional
                    && place.reached()
                    && !forbidden_by_container_literal
                    && !forbidden_by_branch_literal
                    && !ambiguous_absent_vs_null
                    && !forbidden_by_uncond;
                let projected_literals = allowed_literal_objs.as_ref().and_then(|objs| {
                    let vals: Vec<Json> = objs
                        .iter()
                        .filter_map(|obj| obj.get(name).cloned())
                        .collect();
                    (!vals.is_empty()).then_some(vals)
                });
                let projected_branch_literals: Vec<Vec<Json>> = compatible_branch_pools
                    .iter()
                    .filter_map(|objs| {
                        let vals: Vec<Json> = objs
                            .iter()
                            .filter_map(|obj| obj.get(name).cloned())
                            .collect();
                        (!vals.is_empty()).then_some(vals)
                    })
                    .collect();
                let field = place
                    .field(name, optional, filled)
                    .with_opaque_ref(has_opaque_ref)
                    .with_container_literals(projected_literals)
                    .with_branch_container_literals(projected_branch_literals)
                    .with_uncond_subschemas(child_uncond_subschemas)
                    .with_branch_subschemas(child_branch_subschemas)
                    .with_presence_subschemas(child_presence_subschemas);
                let fills_len = self.fills.len();
                let convs_len = self.conversions.len();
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
                let ty = match self.eval_expr(prop_expr, &field) {
                    Ok(ty) => ty,
                    Err(Error::Unsatisfiable { .. }) if optional => {
                        // An unsatisfiable optional property is forbidden rather than invalidating the enclosing object.
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if forbidden_by_container_literal || forbidden_by_uncond {
                    // Optional properties forbidden by container literals, `propertyNames`, or
                    // unconditional conditional branches cannot appear in any valid instance, so
                    // drop any fills or conversions under them.
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                    continue;
                }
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
        for (pat, pat_expr) in &merged.pattern_checks {
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            let probe_place = place
                .list_item(0)
                .with_opaque_ref(has_opaque_ref)
                .with_widen_integer();
            match self.eval_expr(pat_expr, &probe_place) {
                Ok(_) => {
                    if self.conversions.len() > convs_len {
                        let what = self.conversions[convs_len].ty.clone();
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        return Err(Error::ConvertedInPattern {
                            place: place.describe(),
                            pattern: pat.clone(),
                            what,
                        });
                    }
                    self.fills.truncate(fills_len);
                }
                Err(Error::Unsatisfiable { .. }) => {
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                }
                Err(err) => return Err(err),
            }
        }
        for uneval_schema in &merged.dynamic_uneval_props {
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            let probe_place = place
                .list_item(0)
                .with_opaque_ref(has_opaque_ref)
                .with_widen_integer();
            match self.eval_expr(&SchemaExpr(vec![uneval_schema.clone()]), &probe_place) {
                Ok(_) => {
                    if self.conversions.len() > convs_len {
                        let what = self.conversions[convs_len].ty.clone();
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        return Err(Error::ConvertedInUnion {
                            place: place.describe(),
                            what,
                        });
                    }
                    self.fills.truncate(fills_len);
                }
                Err(Error::Unsatisfiable { .. }) => {
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                }
                Err(err) => return Err(err),
            }
        }
        if let Some((addl_expr, extra_exclude_names, exclude_patterns)) =
            &merged.additional_properties
        {
            let mut all_exclude_names = fixed_names;
            for name in extra_exclude_names {
                if !all_exclude_names.contains(name) {
                    all_exclude_names.push(name.clone());
                }
            }
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            let (map_uncond_subschemas, map_branch_subschemas) =
                Self::project_additional_property_subschemas(
                    &uncond_objs,
                    &branch_objs,
                    &all_exclude_names,
                    exclude_patterns,
                    place,
                );
            let is_dynamic_key = |key: &str| {
                !all_exclude_names.iter().any(|n| n == key)
                    && !exclude_patterns
                        .iter()
                        .any(|pat| matches!(pattern_matches(pat, key, place), Ok(true)))
            };
            let map_lits = allowed_literal_objs.as_ref().and_then(|objs| {
                let vals: Vec<Json> = objs
                    .iter()
                    .flat_map(|obj| {
                        obj.iter()
                            .filter(|(k, _)| is_dynamic_key(k))
                            .map(|(_, v)| v.clone())
                    })
                    .collect();
                (!vals.is_empty()).then_some(vals)
            });
            let map_branch_lits: Vec<Vec<Json>> = compatible_branch_pools
                .iter()
                .filter_map(|objs| {
                    let vals: Vec<Json> = objs
                        .iter()
                        .flat_map(|obj| {
                            obj.iter()
                                .filter(|(k, _)| is_dynamic_key(k))
                                .map(|(_, v)| v.clone())
                        })
                        .collect();
                    (!vals.is_empty()).then_some(vals)
                })
                .collect();
            let map_place = place
                .map_values(all_exclude_names, exclude_patterns.clone())
                .with_opaque_ref(has_opaque_ref)
                .with_container_literals(map_lits)
                .with_branch_container_literals(map_branch_lits)
                .with_uncond_subschemas(map_uncond_subschemas)
                .with_branch_subschemas(map_branch_subschemas);
            match self.eval_expr(addl_expr, &map_place) {
                Ok(_) => {}
                Err(Error::Unsatisfiable { .. }) => {
                    // Unsatisfiable `additionalProperties` forbids extra keys without invalidating `{}`.
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                }
                Err(err) => return Err(err),
            }
        }
        if columns.is_empty() {
            Ok("record".to_string())
        } else {
            Ok(format!("record<{}>", columns.join(", ")))
        }
    }

    fn array(&mut self, merged: &MergedNode, place: &Place) -> Result<String, Error> {
        if let Some(keyword) = merged.array_unsatisfiable {
            return Err(Error::Unsatisfiable {
                place: place.describe(),
                keyword: keyword.to_string(),
            });
        }
        if let (Some(min), Some(max)) = (merged.min_items, merged.max_items)
            && min > max
        {
            return Err(Error::Unsatisfiable {
                place: place.describe(),
                keyword: "minItems".to_string(),
            });
        }
        let mut literal_pool: Option<Vec<Json>> = place.container_literals.clone();
        let intersect_pool = |pool: &mut Option<Vec<Json>>, incoming: Vec<Json>| match pool {
            None => *pool = Some(incoming),
            Some(prev) => prev.retain(|a| incoming.iter().any(|b| json_values_equal(a, b))),
        };
        if let Some(c) = &merged.const_value {
            intersect_pool(&mut literal_pool, vec![c.clone()]);
        }
        if let Some(values) = &merged.enum_values {
            intersect_pool(&mut literal_pool, values.clone());
        }
        let ContainerObjects {
            uncond: uncond_objs,
            branch: branch_objs,
            mut has_opaque_ref,
        } = self.collect_active_and_branch_objects(&merged.branches, place);
        let presence_objs = self.collect_not_or_contains_objects(
            &uncond_objs,
            &branch_objs,
            place,
            &mut has_opaque_ref,
        );
        let mut contains_subschemas: Vec<ScopedSchema> = Vec::new();
        for b in uncond_objs.iter().chain(&branch_objs) {
            if let Some(contains) = b.object.get("contains")
                && contains.is_object()
            {
                push_unique_scoped(
                    &mut contains_subschemas,
                    contains.clone(),
                    format!("{}/contains", b.pointer),
                    &b.resource_ptr,
                    &b.refs,
                );
            }
        }
        let has_unique_items = uncond_objs
            .iter()
            .chain(&branch_objs)
            .any(|b| b.object.get("uniqueItems") == Some(&Json::Bool(true)));
        let uncond_pools = Self::pools_from_objects(&uncond_objs);
        let mut branch_pools = Self::pools_from_objects(&branch_objs);
        for pool in uncond_pools {
            intersect_pool(&mut literal_pool, pool);
        }
        branch_pools.extend(place.branch_container_literals.iter().cloned());
        let allowed_literal_arrs: Option<Vec<&Vec<Json>>> =
            literal_pool.as_ref().and_then(|values| {
                let arrs: Vec<&Vec<Json>> = values.iter().filter_map(Json::as_array).collect();
                (!arrs.is_empty()).then_some(arrs)
            });
        let branch_literal_arrs: Vec<Vec<&Vec<Json>>> = branch_pools
            .iter()
            .filter_map(|values| {
                let arrs: Vec<&Vec<Json>> = values.iter().filter_map(Json::as_array).collect();
                (!arrs.is_empty()).then_some(arrs)
            })
            .collect();
        for uneval_schema in &merged.dynamic_uneval_items {
            let fills_len = self.fills.len();
            let convs_len = self.conversions.len();
            let probe_place = place
                .list_item(0)
                .with_unique_array(has_unique_items)
                .with_opaque_ref(has_opaque_ref)
                .with_widen_integer();
            match self.eval_expr(&SchemaExpr(vec![uneval_schema.clone()]), &probe_place) {
                Ok(_) => {
                    if self.conversions.len() > convs_len {
                        let what = self.conversions[convs_len].ty.clone();
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        return Err(Error::ConvertedInUnion {
                            place: place.describe(),
                            what,
                        });
                    }
                    self.fills.truncate(fills_len);
                }
                Err(Error::Unsatisfiable { .. }) => {
                    self.fills.truncate(fills_len);
                    self.conversions.truncate(convs_len);
                }
                Err(err) => return Err(err),
            }
        }
        if let Some(prefix) = &merged.prefix_items {
            let mut effective_max = merged.max_items.map(|n| n as usize);
            let limit = effective_max.map_or(prefix.len(), |m| prefix.len().min(m));
            let mut elem_types = Vec::new();
            for (idx, item_expr) in prefix.iter().take(limit).enumerate() {
                let idx_lits = allowed_literal_arrs.as_ref().and_then(|arrs| {
                    let vals: Vec<Json> = arrs.iter().filter_map(|a| a.get(idx).cloned()).collect();
                    (!vals.is_empty()).then_some(vals)
                });
                let idx_branch_lits: Vec<Vec<Json>> = branch_literal_arrs
                    .iter()
                    .filter_map(|arrs| {
                        let vals: Vec<Json> =
                            arrs.iter().filter_map(|a| a.get(idx).cloned()).collect();
                        (!vals.is_empty()).then_some(vals)
                    })
                    .collect();
                let (elem_uncond_subschemas, elem_branch_subschemas) =
                    Self::project_prefix_item_subschemas(&uncond_objs, &branch_objs, idx);
                let (_, mut elem_presence_subschemas) =
                    Self::project_prefix_item_subschemas(&[], &presence_objs, idx);
                for s in &contains_subschemas {
                    push_unique_scoped(
                        &mut elem_presence_subschemas,
                        s.schema.clone(),
                        s.pointer.clone(),
                        &s.resource_ptr,
                        &s.refs,
                    );
                }
                let elem_place = place
                    .tuple_item(idx)
                    .with_unique_array(has_unique_items)
                    .with_opaque_ref(has_opaque_ref)
                    .with_container_literals(idx_lits)
                    .with_branch_container_literals(idx_branch_lits)
                    .with_uncond_subschemas(elem_uncond_subschemas)
                    .with_branch_subschemas(elem_branch_subschemas)
                    .with_presence_subschemas(elem_presence_subschemas);
                let fills_len = self.fills.len();
                let convs_len = self.conversions.len();
                match self.eval_expr(item_expr, &elem_place) {
                    Ok(ty) => elem_types.push(ty),
                    Err(Error::Unsatisfiable { .. }) => {
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        if merged.min_items.is_some_and(|min| min > idx as u64) {
                            return Err(Error::Unsatisfiable {
                                place: place.describe(),
                                keyword: "prefixItems".to_string(),
                            });
                        }
                        effective_max = Some(effective_max.map_or(idx, |m| m.min(idx)));
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            let tail_forbidden = matches!(merged.items, Some(MergedItems::False))
                || effective_max.is_some_and(|m| m <= prefix.len());
            if tail_forbidden {
                let cap = effective_max.unwrap_or(prefix.len());
                if merged.min_items.is_some_and(|min| min > cap as u64) {
                    return Err(Error::Unsatisfiable {
                        place: place.describe(),
                        keyword: "minItems".to_string(),
                    });
                }
                return Ok(if elem_types.is_empty() {
                    "list<any>".to_string()
                } else {
                    format!("list<{}>", oneof(elem_types))
                });
            }
            if let Some(MergedItems::Schema(tail_expr)) = &merged.items {
                let tail_lits = allowed_literal_arrs.as_ref().and_then(|arrs| {
                    let vals: Vec<Json> = arrs
                        .iter()
                        .flat_map(|a| a.iter().skip(prefix.len()).cloned())
                        .collect();
                    (!vals.is_empty()).then_some(vals)
                });
                let tail_branch_lits: Vec<Vec<Json>> = branch_literal_arrs
                    .iter()
                    .filter_map(|arrs| {
                        let vals: Vec<Json> = arrs
                            .iter()
                            .flat_map(|a| a.iter().skip(prefix.len()).cloned())
                            .collect();
                        (!vals.is_empty()).then_some(vals)
                    })
                    .collect();
                let (tail_uncond_subschemas, tail_branch_subschemas) =
                    Self::project_tail_item_subschemas(&uncond_objs, &branch_objs, prefix.len());
                let (_, mut tail_presence_subschemas) =
                    Self::project_tail_item_subschemas(&[], &presence_objs, prefix.len());
                for s in &contains_subschemas {
                    push_unique_scoped(
                        &mut tail_presence_subschemas,
                        s.schema.clone(),
                        s.pointer.clone(),
                        &s.resource_ptr,
                        &s.refs,
                    );
                }
                let tail_place = place
                    .list_item(prefix.len())
                    .with_unique_array(has_unique_items)
                    .with_opaque_ref(has_opaque_ref)
                    .with_container_literals(tail_lits)
                    .with_branch_container_literals(tail_branch_lits)
                    .with_uncond_subschemas(tail_uncond_subschemas)
                    .with_branch_subschemas(tail_branch_subschemas)
                    .with_presence_subschemas(tail_presence_subschemas);
                let fills_len = self.fills.len();
                let convs_len = self.conversions.len();
                match self.eval_expr(tail_expr, &tail_place) {
                    Ok(ty) => {
                        elem_types.push(ty);
                        return Ok(format!("list<{}>", oneof(elem_types)));
                    }
                    Err(Error::Unsatisfiable { .. }) => {
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        if merged
                            .min_items
                            .is_some_and(|min| min > prefix.len() as u64)
                        {
                            return Err(Error::Unsatisfiable {
                                place: place.describe(),
                                keyword: "items".to_string(),
                            });
                        }
                        return Ok(if elem_types.is_empty() {
                            "list<any>".to_string()
                        } else {
                            format!("list<{}>", oneof(elem_types))
                        });
                    }
                    Err(err) => return Err(err),
                }
            }
            return Ok("list<any>".to_string());
        }

        let Some(items) = &merged.items else {
            return Ok("list<any>".to_string());
        };
        match items {
            MergedItems::False => {
                if merged.min_items.is_some_and(|min| min > 0) {
                    return Err(Error::Unsatisfiable {
                        place: place.describe(),
                        keyword: "items".to_string(),
                    });
                }
                Ok("list<any>".to_string())
            }
            MergedItems::Schema(items_expr) => {
                if merged.max_items == Some(0) {
                    return Ok("list<any>".to_string());
                }
                let item_lits = allowed_literal_arrs.as_ref().and_then(|arrs| {
                    let vals: Vec<Json> = arrs.iter().flat_map(|a| a.iter().cloned()).collect();
                    (!vals.is_empty()).then_some(vals)
                });
                let item_branch_lits: Vec<Vec<Json>> = branch_literal_arrs
                    .iter()
                    .filter_map(|arrs| {
                        let vals: Vec<Json> = arrs.iter().flat_map(|a| a.iter().cloned()).collect();
                        (!vals.is_empty()).then_some(vals)
                    })
                    .collect();
                let (item_uncond_subschemas, item_branch_subschemas) =
                    Self::project_tail_item_subschemas(&uncond_objs, &branch_objs, 0);
                let (_, mut item_presence_subschemas) =
                    Self::project_tail_item_subschemas(&[], &presence_objs, 0);
                for s in &contains_subschemas {
                    push_unique_scoped(
                        &mut item_presence_subschemas,
                        s.schema.clone(),
                        s.pointer.clone(),
                        &s.resource_ptr,
                        &s.refs,
                    );
                }
                // A column of a table is a cell path, as a record's field is, where the table is
                // reached; the items of any other list use explicit `Step::Each` navigation.
                let rows = self.is_structured_object(items_expr);
                let item_place = if rows {
                    place.field_less()
                } else {
                    place.list_item(0)
                }
                .with_unique_array(has_unique_items)
                .with_opaque_ref(has_opaque_ref)
                .with_container_literals(item_lits)
                .with_branch_container_literals(item_branch_lits)
                .with_uncond_subschemas(item_uncond_subschemas)
                .with_branch_subschemas(item_branch_subschemas)
                .with_presence_subschemas(item_presence_subschemas);
                let fills_len = self.fills.len();
                let convs_len = self.conversions.len();
                let ty = match self.eval_expr(items_expr, &item_place) {
                    Ok(ty) => ty,
                    Err(Error::Unsatisfiable { .. }) => {
                        self.fills.truncate(fills_len);
                        self.conversions.truncate(convs_len);
                        if merged.min_items.is_some_and(|min| min > 0) {
                            return Err(Error::Unsatisfiable {
                                place: place.describe(),
                                keyword: "items".to_string(),
                            });
                        }
                        return Ok("list<any>".to_string());
                    }
                    Err(err) => return Err(err),
                };
                Ok(if rows {
                    match ty.strip_prefix("record<") {
                        Some(rest) => format!("table<{rest}"),
                        None => format!("list<{ty}>"),
                    }
                } else {
                    format!("list<{ty}>")
                })
            }
        }
    }

    /// Whether every valid item of `expr` is a non-null structured object with named `properties`, following local `$ref`, siblings, and `allOf`.
    fn is_structured_object(&self, expr: &SchemaExpr) -> bool {
        let Ok(Some(branches)) = self.collect_expr_branches(expr, &Place::top()) else {
            return false;
        };
        let Ok(merged) = self.merge_branches(&branches, &Place::top()) else {
            return false;
        };
        if !merged.unions.is_empty() || merged.object_unsatisfiable.is_some() {
            return false;
        }
        match &merged.ty {
            Some(Json::String(s)) if s == "object" => {}
            Some(Json::Array(arr))
                if !arr.is_empty() && arr.iter().all(|v| v.as_str() == Some("object")) => {}
            None if merged.const_value.as_ref().is_some_and(Json::is_object)
                || merged
                    .enum_values
                    .as_ref()
                    .is_some_and(|en| !en.is_empty() && en.iter().all(Json::is_object)) => {}
            _ => return false,
        }
        if let Some(en) = &merged.enum_values
            && (en.is_empty() || !en.iter().all(Json::is_object))
        {
            return false;
        }
        if let Some(c) = &merged.const_value
            && !c.is_object()
        {
            return false;
        }
        merged
            .properties
            .as_ref()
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NativeStringKey {
    Binary(Vec<u8>),
    Duration(i64),
    DateTime {
        year: i32,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        nanos: u32,
        offset_secs: i32,
    },
}

fn native_string_key(conv_ty: &str, s: &str) -> Option<NativeStringKey> {
    match conv_ty {
        "base64url" => parse_base64url_key(s).map(NativeStringKey::Binary),
        "iso-duration" => parse_iso_duration_key(s).map(NativeStringKey::Duration),
        "datetime" => parse_rfc3339_datetime_key(s),
        _ => None,
    }
}

fn parse_base64url_key(s: &str) -> Option<Vec<u8>> {
    let core = if s.contains('=') {
        if s.is_empty() || !s.len().is_multiple_of(4) {
            return None;
        }
        let stripped = s.trim_end_matches('=');
        let pad_len = s.len() - stripped.len();
        if pad_len > 2 || stripped.contains('=') {
            return None;
        }
        stripped
    } else {
        if s.len() % 4 == 1 {
            return None;
        }
        s
    };
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let bytes = core.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let (chunks, remainder) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let (v0, v1, v2, v3) = (
            val(chunk[0])?,
            val(chunk[1])?,
            val(chunk[2])?,
            val(chunk[3])?,
        );
        out.push((v0 << 2) | (v1 >> 4));
        out.push((v1 << 4) | (v2 >> 2));
        out.push((v2 << 6) | v3);
    }
    match remainder {
        [] => {}
        [b0, b1] => {
            let (v0, v1) = (val(*b0)?, val(*b1)?);
            if (v1 & 0x0F) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
        }
        [b0, b1, b2] => {
            let (v0, v1, v2) = (val(*b0)?, val(*b1)?, val(*b2)?);
            if (v2 & 0x03) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        }
        _ => return None,
    }
    Some(out)
}

fn parse_iso_duration_key(input: &str) -> Option<i64> {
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
        return None;
    }
    i += 1;
    if i >= bytes.len() {
        return None;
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
                return None;
            }
            in_time = true;
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            continue;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start || i >= bytes.len() {
            return None;
        }
        let whole: i128 = input[num_start..i].parse().ok()?;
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
                return None;
            }
            let frac_str = &input[frac_start..i];
            let mut scale = 100_000_000_i128;
            for (idx, ch) in frac_str.bytes().enumerate() {
                if idx < 9 {
                    frac_ns += ((ch - b'0') as i128) * scale;
                    scale /= 10;
                } else if ch != b'0' {
                    return None;
                }
            }
        }
        let unit = bytes[i];
        i += 1;
        saw_any = true;
        if !in_time {
            if has_frac {
                return None;
            }
            match unit {
                b'W' => {
                    if last_date_order > 0 || i != bytes.len() {
                        return None;
                    }
                    seen_week = true;
                    total_ns =
                        total_ns.checked_add(whole.checked_mul(7 * 86_400 * 1_000_000_000)?)?;
                }
                b'Y' => {
                    if last_date_order >= 1 || whole != 0 {
                        return None;
                    }
                    last_date_order = 1;
                }
                b'M' => {
                    if last_date_order >= 2 || whole != 0 {
                        return None;
                    }
                    last_date_order = 2;
                }
                b'D' => {
                    if last_date_order >= 3 {
                        return None;
                    }
                    last_date_order = 3;
                    total_ns = total_ns.checked_add(whole.checked_mul(86_400 * 1_000_000_000)?)?;
                }
                _ => return None,
            }
        } else {
            saw_time_component = true;
            match unit {
                b'H' => {
                    if has_frac || last_time_order >= 1 {
                        return None;
                    }
                    last_time_order = 1;
                    total_ns = total_ns.checked_add(whole.checked_mul(3_600 * 1_000_000_000)?)?;
                }
                b'M' => {
                    if has_frac || last_time_order >= 2 {
                        return None;
                    }
                    last_time_order = 2;
                    total_ns = total_ns.checked_add(whole.checked_mul(60 * 1_000_000_000)?)?;
                }
                b'S' => {
                    if last_time_order >= 3 {
                        return None;
                    }
                    last_time_order = 3;
                    let sec_ns = whole.checked_mul(1_000_000_000)?.checked_add(frac_ns)?;
                    total_ns = total_ns.checked_add(sec_ns)?;
                }
                _ => return None,
            }
        }
    }
    if !saw_any || (in_time && !saw_time_component) {
        return None;
    }
    let signed = if negative { -total_ns } else { total_ns };
    i64::try_from(signed).ok()
}

fn parse_rfc3339_datetime_key(input: &str) -> Option<NativeStringKey> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let parse_u = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = input.get(range)?;
        if !slice.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        slice.parse().ok()
    };
    let year = parse_u(0..4)? as i32;
    let month = parse_u(5..7)? as u8;
    let day = parse_u(8..10)? as u8;
    let hour = parse_u(11..13)? as u8;
    let minute = parse_u(14..16)? as u8;
    let second = parse_u(17..19)? as u8;
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > max_day {
        return None;
    }
    let mut i = 19;
    let mut nanos: u32 = 0;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return None;
        }
        let mut scale = 100_000_000_u32;
        for (idx, ch) in input[frac_start..i].bytes().enumerate() {
            if idx < 9 {
                nanos += ((ch - b'0') as u32) * scale;
                scale /= 10;
            } else if ch != b'0' {
                return None;
            }
        }
    }
    let offset_secs = match bytes.get(i) {
        Some(b'Z' | b'z') => {
            i += 1;
            0
        }
        Some(sign @ (b'+' | b'-')) => {
            if i + 6 != bytes.len() || bytes[i + 3] != b':' {
                return None;
            }
            let oh = parse_u((i + 1)..(i + 3))? as i32;
            let om = parse_u((i + 4)..(i + 6))? as i32;
            if oh > 23 || om > 59 {
                return None;
            }
            i += 6;
            let mag = oh * 3600 + om * 60;
            if *sign == b'-' { -mag } else { mag }
        }
        _ => return None,
    };
    if i != bytes.len() {
        return None;
    }
    Some(NativeStringKey::DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset_secs,
    })
}

fn is_null_merged(m: &MergedNode) -> bool {
    m.ty.as_ref().and_then(Json::as_str) == Some("null")
        || m.const_value.as_ref().is_some_and(Json::is_null)
        || m.enum_values
            .as_ref()
            .is_some_and(|arr| !arr.is_empty() && arr.iter().all(Json::is_null))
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

fn push_unique_scoped(
    out: &mut Vec<ScopedSchema>,
    schema: Json,
    pointer: String,
    resource_ptr: &str,
    refs: &[String],
) {
    if !out.iter().any(|existing| {
        existing.schema == schema
            && existing.pointer == pointer
            && existing.resource_ptr == resource_ptr
            && existing.refs == refs
    }) {
        out.push(ScopedSchema {
            schema,
            pointer,
            resource_ptr: resource_ptr.to_string(),
            refs: refs.to_vec(),
        });
    }
}

fn is_safe_exact_integer_json(v: &Json) -> bool {
    const MAX_SAFE_INT_I64: i64 = 9_007_199_254_740_992; // 2^53
    const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_992.0;
    let Some(n) = v.as_number() else {
        return false;
    };
    if let Some(i) = n.as_i64() {
        return (-MAX_SAFE_INT_I64..=MAX_SAFE_INT_I64).contains(&i);
    }
    if let Some(u) = n.as_u64() {
        return u <= MAX_SAFE_INT_I64 as u64;
    }
    n.as_f64().is_some_and(|f| {
        f.is_finite() && f.fract() == 0.0 && f > -MAX_SAFE_INT_F64 && f < MAX_SAFE_INT_F64
    })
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

/// Whether `v` is supported as an exact discriminator guard literal in generated Nushell code.
/// Excludes containers (`Array`/`Object`) and floating-point / out-of-`i64`-range JSON numbers so Nushell's approximate float `==` cannot conflate distinct numeric branches.
fn is_supported_discriminator_literal(v: &Json) -> bool {
    match v {
        Json::Null | Json::Bool(_) | Json::String(_) => true,
        Json::Number(n) => n.as_i64().is_some(),
        Json::Array(_) | Json::Object(_) => false,
    }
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

/// The members of a `oneof<…>` body, split at the commas outside any nested `<…>` or quoted column names.
fn split_top_level(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut current = String::new();
    for c in inner.chars() {
        if in_quotes {
            current.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quotes = false;
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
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

fn non_negative_int_u64(value: &Json) -> Option<u64> {
    value.as_u64().or_else(|| {
        let f = value.as_f64()?;
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f < 9_007_199_254_740_992.0 {
            Some(f as u64)
        } else {
            None
        }
    })
}

fn literal_type(value: &Json) -> String {
    match value {
        Json::String(_) => "string",
        Json::Number(_) => "number",
        Json::Bool(_) => "bool",
        Json::Null => "nothing",
        Json::Array(_) => "list<any>",
        Json::Object(_) => "record",
    }
    .to_string()
}

/// Format a Nushell record/table column or cell-path field name: bare when it is a plain safe ASCII identifier (`[A-Za-z_][A-Za-z0-9_-]*` and not a Nushell keyword), else single-line double-quoted so redirections (`out>`, `err>`, `o+e>`), delimiters (`<`, `>`, `:`, `,`, `|`), flags (`--kind`), numbers (`123`), keywords (`null`, `true`), and control characters never misparse.
pub fn quote_nu_field(name: &str) -> String {
    let mut chars = name.chars();
    let is_safe = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        && !matches!(
            name,
            "null"
                | "true"
                | "false"
                | "in"
                | "not"
                | "and"
                | "or"
                | "xor"
                | "mod"
                | "as"
                | "if"
                | "else"
                | "match"
                | "let"
                | "mut"
                | "const"
                | "def"
                | "do"
                | "for"
                | "while"
                | "loop"
                | "try"
                | "catch"
                | "return"
                | "break"
                | "continue"
                | "use"
                | "export"
                | "module"
                | "where"
        );
    if is_safe {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// A record column as a type writes it: bare when it is a safe bareword field, else double-quoted on a single line.
fn column(name: &str) -> String {
    quote_nu_field(name)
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
                "Millis": {"type": "integer", "minimum": 0}
            },
            "$ref": "#/$defs/Base",
            "required": ["took"],
            "properties": {
                "took": {
                    "$ref": "#/$defs/Millis",
                    "type": "integer",
                    "x-nu": {"type": "duration", "unit": "ms"}
                },
                "note": {"type": "string"}
            }
        }"##;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.ty.0,
            "record<id: int, took: duration, note: oneof<string, nothing>>"
        );
        assert_eq!(s.fills, vec![fill(&["note"], &[], &[])]);
        assert_eq!(s.conversions.len(), 2);
        assert_eq!(s.conversions[0].path, ["id"]);
        assert_eq!(s.conversions[0].ty, "int");
        assert_eq!(s.conversions[1].path, ["took"]);
        assert_eq!(s.conversions[1].ty, "duration");
        assert_eq!(s.conversions[1].unit.as_deref(), Some("ms"));

        // Dialect boundary: `x-nu` without a local numeric `type` alongside `$ref` is rejected by
        // both `shape_of` and `Schema::new`.
        let missing_local_type = r##"{
            "$defs": {"Millis": {"type": "integer"}},
            "$ref": "#/$defs/Millis",
            "x-nu": {"type": "duration", "unit": "ms"}
        }"##;
        assert!(matches!(
            shape(missing_local_type),
            Err(Error::Counted {
                why: CountedError::NotANumber(_),
                ..
            })
        ));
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
            Err(Error::Unsatisfiable { .. })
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
            "oneof<number, string>"
        );
        assert_eq!(ty(r#"{"enum": ["a", "b"]}"#), "string");
        assert_eq!(ty(r#"{"const": 3}"#), "number");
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
        assert_eq!(pet.conversions.len(), 2);
        assert_eq!(pet.conversions[0].path, ["born"]);
        assert_eq!(pet.conversions[0].ty, "datetime");
        assert_eq!(pet.conversions[1].path, ["id"]);
        assert_eq!(pet.conversions[1].ty, "int");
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
            r#"{"allOf": [{"type": "string", "const": "a"}, {"type": "string", "const": "b"}]}"#,
            r#"{"allOf": [{"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}, {"type": "integer", "x-nu": {"type": "duration", "unit": "sec"}}]}"#,
        ] {
            assert!(
                matches!(shape(schema), Err(Error::Unsatisfiable { .. })),
                "{schema}"
            );
        }
        // Multiple `format` constraints across `allOf` are not inherently mutually exclusive
        // (e.g. `duration` + `hostname` accepts `"P1D"`, `date-time` + `regex` accepts timestamps)
        // and decline lossy conversion to plain lossless `string`.
        let multi_fmt = shape(
            r#"{"allOf": [{"type": "string", "format": "date-time"}, {"type": "string", "format": "email"}]}"#,
        )
        .unwrap();
        assert_eq!(multi_fmt.ty.0, "string");
        assert!(multi_fmt.conversions.is_empty());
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
        assert_eq!(tuple.conversions.len(), 2);
        assert_eq!(tuple.conversions[0].steps, vec![Step::Index { index: 0 }]);
        assert_eq!(tuple.conversions[0].ty, "datetime");
        assert_eq!(tuple.conversions[1].steps, vec![Step::Index { index: 1 }]);
        assert_eq!(tuple.conversions[1].ty, "int");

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
                exclude: vec!["label".into()],
                exclude_patterns: vec![],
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
        assert_eq!(disc.conversions.len(), 2);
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
        assert_eq!(disc.conversions[1].ty, "int");
        assert_eq!(
            disc.conversions[1].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::String("count".into())],
                },
                Step::Field {
                    name: "n".into(),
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
        assert_eq!(s.conversions.len(), 2);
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
        assert_eq!(s.conversions[1].ty, "int");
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
                exclude_patterns: vec![],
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
        assert_eq!(mixed.conversions.len(), 3);
        assert_eq!(mixed.conversions[0].path, vec!["a"]);
        assert_eq!(mixed.conversions[1].path, vec!["b"]);
        assert_eq!(mixed.conversions[1].ty, "int");
        assert_eq!(
            mixed.conversions[2].steps,
            vec![Step::Values {
                exclude: vec!["a".into(), "b".into()],
                exclude_patterns: vec![],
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
        // Blocker 5 / Re-review #3 blocker 3: `"type": "object"` beside `discriminator.mapping` +
        // `oneOf` of `$ref` branches succeeds when each branch constrains `kind` unambiguously.
        let schema = r##"{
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
        assert_eq!(s.conversions.len(), 2);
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
        assert_eq!(s.conversions[1].ty, "int");
    }

    #[test]
    fn ambiguous_discriminator_branches_are_rejected_as_converted_in_union() {
        // Re-review #3 blocker 3: when another branch declares open `"kind": {"type": "string"}`,
        // `{"kind": "a", "n": 1}` validates under B while `Step::When` would mis-convert it as A.
        let both_open = r##"{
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
        assert!(matches!(
            shape(both_open),
            Err(Error::ConvertedInUnion { .. })
        ));

        // Even when A constrains `kind: {"const": "a"}`, an open `kind: {"type": "string"}` on B
        // still accepts `"a"` and makes the tag ambiguous.
        let b_open = r##"{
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
        assert!(matches!(shape(b_open), Err(Error::ConvertedInUnion { .. })));

        // Disjoint `const`/`enum` on every branch is unambiguous and succeeds.
        let disjoint = r##"{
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
                        "kind": {"enum": ["b", "b2"]},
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
        let s = shape(disjoint).unwrap();
        assert_eq!(s.conversions.len(), 3);
        assert_eq!(
            s.conversions[0].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::String("a".into())],
                },
                Step::Field {
                    name: "n".into(),
                    optional: false,
                },
            ]
        );
        assert_eq!(s.conversions[1].ty, "int");
        assert_eq!(s.conversions[2].ty, "int");

        // Plain-JSON unions with open discriminator strings and NO conversions still succeed.
        let plain = r##"{
            "$defs": {
                "A": {
                    "type": "object",
                    "required": ["kind", "a"],
                    "properties": {"kind": {"type": "string"}, "a": {"type": "integer"}}
                },
                "B": {
                    "type": "object",
                    "required": ["kind", "b"],
                    "properties": {"kind": {"type": "string"}, "b": {"type": "string"}}
                }
            },
            "discriminator": {
                "propertyName": "kind",
                "mapping": {"a": "#/$defs/A", "b": "#/$defs/B"}
            },
            "oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}]
        }"##;
        let p = shape(plain).unwrap();
        assert!(p.conversions.is_empty());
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
        assert_eq!(ty(same), "number");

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

    #[test]
    fn repeated_sibling_refs_in_all_of_keep_conversions_without_false_cycle() {
        // Re-review blocker 1: expanding `#/$defs/Base` in branch 0 must NOT suppress an
        // independent `#/$defs/Base` reference in sibling branch 1's property `nested`.
        let schema = r##"{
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
        let s = shape(schema).unwrap();
        assert_eq!(s.ty.0, "record<at: datetime, nested: record<at: datetime>>");
        let paths: Vec<Vec<String>> = s.conversions.iter().map(|c| c.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                vec!["at".to_string()],
                vec!["nested".to_string(), "at".to_string()]
            ]
        );
    }

    #[test]
    fn unsatisfiable_optional_properties_and_tuple_positions_do_not_invalidate_satisfiable_schemas()
    {
        // Re-review blocker 4a: optional `x` is impossible (`integer` ∩ `date-time`), so `{}`
        // and `{"y": "..."}` are still valid; `x` is omitted with no fill.
        let opt_obj = r#"{
            "type": "object",
            "allOf": [
                {"properties": {"x": {"type": "integer"}}},
                {"additionalProperties": {"type": "string", "format": "date-time"}}
            ]
        }"#;
        let s = shape(opt_obj).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(
            s.conversions[0].steps,
            vec![Step::Values {
                exclude: vec!["x".into()],
                exclude_patterns: vec![],
            }]
        );

        // Requiring `x` makes the object genuinely unsatisfiable.
        let req_obj = r#"{
            "type": "object",
            "required": ["x"],
            "allOf": [
                {"properties": {"x": {"type": "integer"}}},
                {"additionalProperties": {"type": "string", "format": "date-time"}}
            ]
        }"#;
        assert!(matches!(shape(req_obj), Err(Error::Unsatisfiable { .. })));

        // Re-review blocker 4b: index 0 is impossible (`integer` ∩ `date-time`), so `[]` is
        // still valid with length capped at 0 and no tail conversions.
        let opt_arr = r#"{
            "type": "array",
            "allOf": [
                {"prefixItems": [{"type": "integer"}]},
                {"items": {"type": "string", "format": "date-time"}}
            ]
        }"#;
        let s = shape(opt_arr).unwrap();
        assert_eq!(s.ty.0, "list<any>");
        assert!(s.conversions.is_empty(), "{:?}", s.conversions);

        // Requiring `minItems: 1` makes the array genuinely unsatisfiable.
        let req_arr = r#"{
            "type": "array",
            "minItems": 1,
            "allOf": [
                {"prefixItems": [{"type": "integer"}]},
                {"items": {"type": "string", "format": "date-time"}}
            ]
        }"#;
        assert!(matches!(shape(req_arr), Err(Error::Unsatisfiable { .. })));

        // Tuple where index 0 succeeds (`date-time`) and index 1 is unsatisfiable caps at length 1.
        let partial_tuple = r#"{
            "type": "array",
            "minItems": 1,
            "allOf": [
                {"prefixItems": [{"type": "string", "format": "date-time"}, {"type": "integer"}]},
                {"prefixItems": [{"type": "string"}], "items": {"type": "string"}}
            ]
        }"#;
        let s = shape(partial_tuple).unwrap();
        assert_eq!(s.ty.0, "list<datetime>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].steps, vec![Step::Index { index: 0 }]);

        let impossible_partial = r#"{
            "type": "array",
            "minItems": 2,
            "allOf": [
                {"prefixItems": [{"type": "string", "format": "date-time"}, {"type": "integer"}]},
                {"prefixItems": [{"type": "string"}], "items": {"type": "string"}}
            ]
        }"#;
        assert!(matches!(
            shape(impossible_partial),
            Err(Error::Unsatisfiable { .. })
        ));
    }

    #[test]
    fn converted_discriminator_fields_are_rejected_unless_another_plain_discriminator_exists() {
        // Re-review blocker 5: `kind` is converted (`x-nu: ms`), so it cannot serve as a
        // discriminator for subsequent `Step::When` checks or reverse encoding.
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
        assert!(matches!(
            shape(converted_disc),
            Err(Error::ConvertedInUnion { .. })
        ));

        // Explicit OpenAPI `discriminator` naming a converted field is rejected too.
        let explicit_converted = r##"{
            "$defs": {
                "A": {
                    "type": "object",
                    "required": ["kind", "val"],
                    "properties": {
                        "kind": {"type": "string", "format": "date-time"},
                        "val": {"type": "integer"}
                    }
                },
                "B": {
                    "type": "object",
                    "required": ["kind", "val"],
                    "properties": {
                        "kind": {"type": "string"},
                        "val": {"type": "integer"}
                    }
                }
            },
            "discriminator": {
                "propertyName": "kind",
                "mapping": {"2026-01-01T00:00:00Z": "#/$defs/A", "other": "#/$defs/B"}
            },
            "oneOf": [{"$ref": "#/$defs/A"}, {"$ref": "#/$defs/B"}]
        }"##;
        assert!(matches!(
            shape(explicit_converted),
            Err(Error::ConvertedInUnion { .. })
        ));

        // If another unconverted required discriminator (`tag`) is present, it is selected instead.
        let with_plain_tag = r#"{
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
        }"#;
        let s = shape(with_plain_tag).unwrap();
        assert_eq!(s.conversions.len(), 3);
        assert!(s.conversions.iter().all(|c| matches!(
            c.steps.first(),
            Some(Step::When { field, .. }) if field == "tag"
        )));
    }

    #[test]
    fn pattern_properties_exclude_matching_keys_from_additional_properties() {
        // Re-review blocker 8: `patternProperties` excludes `^x` from sibling `additionalProperties`.
        let schema = r#"{
            "type": "object",
            "patternProperties": {"^x": {"type": "integer"}},
            "additionalProperties": {"type": "string", "format": "date-time"}
        }"#;
        let s = shape(schema).unwrap();
        assert_eq!(s.ty.0, "record");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(
            s.conversions[0].steps,
            vec![Step::Values {
                exclude: vec![],
                exclude_patterns: vec!["^x".into()],
            }]
        );

        // Conversions inside `patternProperties` are rejected explicitly rather than silently dropped.
        let converted_pat = r#"{
            "type": "object",
            "patternProperties": {"^at_": {"type": "string", "format": "date-time"}}
        }"#;
        assert!(matches!(
            shape(converted_pat),
            Err(Error::ConvertedInPattern { .. })
        ));

        // Branch-local `allOf`: branch 1's `additionalProperties` has no sibling `patternProperties`,
        // so branch 0's compatible `^x` pattern still receives branch 1's `date-time` conversion.
        let cross_branch = r#"{
            "type": "object",
            "allOf": [
                {"patternProperties": {"^x": {"type": "string"}}},
                {"additionalProperties": {"type": "string", "format": "date-time"}}
            ]
        }"#;
        let s2 = shape(cross_branch).unwrap();
        assert_eq!(s2.conversions.len(), 1);
        assert_eq!(
            s2.conversions[0].steps,
            vec![Step::Values {
                exclude: vec![],
                exclude_patterns: vec![],
            }]
        );
    }

    #[test]
    fn ecma_regex_translation_matches_ascii_digits_only() {
        // Re-review #2 blocker 3: `\d` in ECMA-262 matches ASCII `[0-9]` only,
        // never Arabic-Indic `٢` (U+0662).
        assert_eq!(translate_ecma_regex(r"^\d+$").unwrap(), "^[0-9]+$");
        assert!(ecma_regex_is_match(r"^\d+$", "42").unwrap());
        assert!(!ecma_regex_is_match(r"^\d+$", "٢").unwrap());

        // Cross-branch `allOf`: `"٢"` is NOT matched by branch 1's `^\d+$`,
        // so it receives branch 1's `additionalProperties` date-time conversion,
        // whereas ASCII `"7"` IS matched by `^\d+$` and stays a plain string.
        let schema = r#"{
            "type": "object",
            "allOf": [
                {"properties": {"٢": {"type": "string"}, "7": {"type": "string"}}},
                {
                    "patternProperties": {"^\\d+$": true},
                    "additionalProperties": {"type": "string", "format": "date-time"}
                }
            ]
        }"#;
        let s = shape(schema).unwrap();
        assert_eq!(
            s.ty.0,
            "record<\"٢\": oneof<datetime, nothing>, \"7\": oneof<string, nothing>>"
        );
        assert_eq!(s.conversions.len(), 2);
    }

    #[test]
    fn nested_id_resolves_local_refs_against_embedded_resource() {
        // Re-review #2 blocker 4: `#/$defs/N` inside `sub` resolves against
        // `sub`'s embedded `$id` resource, not the outer document root.
        let schema = r##"{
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
        }"##;
        let s = shape(schema).unwrap();
        assert_eq!(s.ty.0, "record<sub: oneof<int, nothing>>");

        // Embedded `$id` self-reference terminates cleanly.
        let self_ref = r##"{
            "type": "object",
            "properties": {
                "sub": {
                    "$id": "https://example.test/inner",
                    "$ref": "#"
                }
            }
        }"##;
        assert_eq!(shape(self_ref).unwrap().ty.0, "record<sub: any>");

        // Relative nested `$id` with an `x-nu` definition resolves locally too.
        let rel_id = r##"{
            "$defs": {"N": {"type": "string"}},
            "type": "object",
            "required": ["sub"],
            "properties": {
                "sub": {
                    "$id": "inner.json",
                    "$defs": {"N": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
                    "$ref": "#/$defs/N"
                }
            }
        }"##;
        let rel = shape(rel_id).unwrap();
        assert_eq!(rel.ty.0, "record<sub: duration>");
        assert_eq!(rel.conversions.len(), 1);
    }

    #[test]
    fn nullable_x_nu_narrowed_to_null_by_oneof_or_allof_succeeds() {
        // Re-review #2 blocker 5: narrowing a nullable numeric `x-nu` to `null`
        // suppresses numeric conversion on the null branch.
        let oneof_schema = r#"{
            "type": ["integer", "null"],
            "x-nu": {"type": "duration", "unit": "ms"},
            "oneOf": [{"type": "integer"}, {"type": "null"}]
        }"#;
        let s = shape(oneof_schema).unwrap();
        assert_eq!(s.ty.0, "oneof<duration, nothing>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].ty, "duration");
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));
        assert_eq!(s.conversions[0].nullable, vec![0]);

        let allof_schema = r#"{
            "allOf": [
                {"type": ["integer", "null"], "x-nu": {"type": "duration", "unit": "ms"}},
                {"type": "null"}
            ]
        }"#;
        let s2 = shape(allof_schema).unwrap();
        assert_eq!(s2.ty.0, "nothing");
        assert!(s2.conversions.is_empty());

        let const_null = r#"{
            "type": ["integer", "null"],
            "x-nu": {"type": "duration", "unit": "ms"},
            "const": null
        }"#;
        let s3 = shape(const_null).unwrap();
        assert_eq!(s3.ty.0, "nothing");
        assert!(s3.conversions.is_empty());

        // Still reject invalid local `x-nu` even when narrowed to `null`.
        let bad_unit = r#"{
            "allOf": [
                {"type": ["integer", "null"], "x-nu": {"type": "duration", "unit": "parsecs"}},
                {"type": "null"}
            ]
        }"#;
        assert!(matches!(
            shape(bad_unit),
            Err(Error::Counted {
                why: CountedError::UnknownUnit { .. },
                ..
            })
        ));
        let pure_null = r#"{"type": "null", "x-nu": {"type": "duration", "unit": "ms"}}"#;
        assert!(matches!(
            shape(pure_null),
            Err(Error::Counted {
                why: CountedError::NotANumber(_),
                ..
            })
        ));
    }

    #[test]
    fn incompatible_nonempty_enum_is_unsatisfiable_for_optional_containers() {
        // Re-review #2 blocker 8: non-empty enum with zero values matching `type`
        // is `Unsatisfiable`, not `EmptyEnum`, so optional containers still succeed.
        let opt_prop = r#"{
            "type": "object",
            "properties": {"x": {"type": "integer", "enum": ["hello"]}}
        }"#;
        let s = shape(opt_prop).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty());

        // Required incompatible enum still propagates `Unsatisfiable`.
        let req_prop = r#"{
            "type": "object",
            "required": ["x"],
            "properties": {"x": {"type": "integer", "enum": ["hello"]}}
        }"#;
        assert!(matches!(shape(req_prop), Err(Error::Unsatisfiable { .. })));

        // Optional `prefixItems` and `items` with incompatible non-empty enum allow `[]`.
        let prefix = r#"{
            "type": "array",
            "prefixItems": [{"type": "integer", "enum": ["hello"]}]
        }"#;
        assert_eq!(shape(prefix).unwrap().ty.0, "list<any>");
        let prefix_req = r#"{
            "type": "array",
            "minItems": 1,
            "prefixItems": [{"type": "integer", "enum": ["hello"]}]
        }"#;
        assert!(matches!(
            shape(prefix_req),
            Err(Error::Unsatisfiable { .. })
        ));

        let items = r#"{
            "type": "array",
            "items": {"type": ["integer", "boolean"], "enum": ["hello"]}
        }"#;
        assert_eq!(shape(items).unwrap().ty.0, "list<any>");
        let items_req = r#"{
            "type": "array",
            "minItems": 1,
            "items": {"type": ["integer", "boolean"], "enum": ["hello"]}
        }"#;
        assert!(matches!(shape(items_req), Err(Error::Unsatisfiable { .. })));

        // Explicitly empty `"enum": []` still returns `Error::EmptyEnum`.
        let empty_enum_opt = r#"{
            "type": "object",
            "properties": {"x": {"type": "integer", "enum": []}}
        }"#;
        assert!(matches!(
            shape(empty_enum_opt),
            Err(Error::EmptyEnum { .. })
        ));
    }

    #[test]
    fn identical_unions_in_different_id_resources_preserve_conversions_in_both_orders() {
        // Re-review #3 blocker 1: identical raw `oneOf: [{"$ref": "#/$defs/N"}]` in two different
        // `$id` resources must not deduplicate across resource scopes in either `[a, b]` or `[b, a]` order.
        let ab = r##"{
            "allOf": [
                {"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]},
                {"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]}
            ]
        }"##;
        let ba = r##"{
            "allOf": [
                {"$id":"https://test.example/b","$defs":{"N":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},"oneOf":[{"$ref":"#/$defs/N"}]},
                {"$id":"https://test.example/a","$defs":{"N":{"type":"integer"}},"oneOf":[{"$ref":"#/$defs/N"}]}
            ]
        }"##;
        for schema in [ab, ba] {
            let s = shape(schema).unwrap();
            assert_eq!(s.ty.0, "duration", "{schema}");
            assert_eq!(s.conversions.len(), 1, "{schema}");
            assert_eq!(s.conversions[0].ty, "duration");
            assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));
        }
    }

    #[test]
    fn container_level_const_and_enum_preserve_nested_conversions() {
        // Re-review #3 blocker 4: object `const`, object `enum`, and array `const` must continue
        // structural derivation rather than short-circuiting to bare `record`/`list<any>`.
        let obj_const = r#"{
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
            },
            "const": {"n": 1}
        }"#;
        let s = shape(obj_const).unwrap();
        assert_eq!(s.ty.0, "record<n: oneof<duration, nothing>>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].path, vec!["n"]);
        assert_eq!(s.conversions[0].ty, "duration");
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));

        let obj_enum = r#"{
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
            },
            "enum": [{"n": 1}]
        }"#;
        let s = shape(obj_enum).unwrap();
        assert_eq!(s.ty.0, "record<n: oneof<duration, nothing>>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].path, vec!["n"]);
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));

        let arr_const = r#"{
            "type": "array",
            "items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
            "const": [1]
        }"#;
        let s = shape(arr_const).unwrap();
        assert_eq!(s.ty.0, "list<duration>");
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].steps, vec![Step::Each { from: 0 }]);
        assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"));

        // Unsatisfiable container `const` (missing required field or violating `minItems`) is still rejected.
        assert!(matches!(
            shape(
                r#"{"type":"object","required":["a"],"properties":{"a":{"type":"integer"}},"const":{"b":1}}"#
            ),
            Err(Error::Unsatisfiable { .. })
        ));
        assert!(matches!(
            shape(r#"{"type":"array","minItems":2,"const":[1]}"#),
            Err(Error::Unsatisfiable { .. })
        ));
    }

    #[test]
    fn mixed_type_discriminator_enum_rejects_incomplete_non_primitive_tags() {
        // Re-review #4 blocker 1: `kind: {"enum": ["a", {}]}` still admits `{}`, which cannot be
        // guarded as a discriminator literal, so the union must fail with `ConvertedInUnion`.
        let mixed_obj = r#"{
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
        assert!(matches!(
            shape(mixed_obj),
            Err(Error::ConvertedInUnion { .. })
        ));

        let mixed_arr = r#"{
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "n"],
                    "properties": {
                        "kind": {"enum": ["a", []]},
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
        assert!(matches!(
            shape(mixed_arr),
            Err(Error::ConvertedInUnion { .. })
        ));

        // When `"type": "string"` narrows `enum: ["a", {}]` so `{}` is inadmissible, `"a"` is complete.
        let narrowed = r#"{
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "n"],
                    "properties": {
                        "kind": {"type": "string", "enum": ["a", {}]},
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
        let s = shape(narrowed).unwrap();
        assert_eq!(s.conversions.len(), 2);
        assert_eq!(
            s.conversions[0].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::String("a".into())],
                },
                Step::Field {
                    name: "n".into(),
                    optional: false,
                },
            ]
        );
        assert_eq!(s.conversions[1].ty, "int");
    }

    #[test]
    fn floating_point_discriminator_tags_are_rejected_while_exact_integers_work() {
        // Re-review #4 blocker 2: `1.0` vs `1.0000000000000002` (and exact int `1` vs float
        // `1.0000000000000002`) must be rejected with `ConvertedInUnion` so Nu float `==` cannot
        // conflate branches.
        let float_vs_float = r#"{
            "oneOf": [
                {
                    "type": "object",
                    "required": ["kind", "n"],
                    "properties": {
                        "kind": {"const": 1.0},
                        "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}
                    }
                },
                {
                    "type": "object",
                    "required": ["kind", "n"],
                    "properties": {
                        "kind": {"const": 1.0000000000000002},
                        "n": {"type": "integer"}
                    }
                }
            ]
        }"#;
        assert!(matches!(
            shape(float_vs_float),
            Err(Error::ConvertedInUnion { .. })
        ));

        let int_vs_float = r#"{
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
                        "kind": {"const": 1.0000000000000002},
                        "n": {"type": "integer"}
                    }
                }
            ]
        }"#;
        assert!(matches!(
            shape(int_vs_float),
            Err(Error::ConvertedInUnion { .. })
        ));

        // Exact `i64` integer discriminators (`1` vs `2`) remain supported.
        let int_vs_int = r#"{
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
        }"#;
        let s = shape(int_vs_int).unwrap();
        assert_eq!(s.conversions.len(), 2);
        assert_eq!(
            s.conversions[0].steps,
            vec![
                Step::When {
                    field: "kind".into(),
                    values: vec![Json::from(1)],
                },
                Step::Field {
                    name: "n".into(),
                    optional: false,
                },
            ]
        );
        assert_eq!(s.conversions[1].ty, "int");
    }

    #[test]
    fn container_literals_omit_synthetic_fills_for_forbidden_optional_properties() {
        // Re-review #4 blocker 4: `const: {}` must not emit a synthetic fill for absent `x`.
        let const_empty = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "const": {}
        }"#;
        let s = shape(const_empty).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // `enum: [{"n": 1}]` preserves `n` conversion/fill while omitting forbidden `x`.
        let enum_n = r#"{
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]}
            },
            "enum": [{"n": 1}]
        }"#;
        let s = shape(enum_n).unwrap();
        assert_eq!(s.ty.0, "record<n: oneof<duration, nothing>>");
        assert_eq!(s.fills, vec![fill(&["n"], &[], &[])]);
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].path, vec!["n"]);

        // `const: {"x": null}` explicitly includes `x`, so its fill and column stay present.
        let const_null_x = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "const": {"x": null}
        }"#;
        let s = shape(const_null_x).unwrap();
        assert_eq!(s.ty.0, "record<x: oneof<string, nothing>>");
        assert_eq!(s.fills, vec![fill(&["x"], &[], &[])]);

        // Re-review #5 blocker 1: `enum: [{}, {"x": null}]` must NOT emit a synthetic null fill
        // for `x`, because `x` is absent in `{}` and explicitly `null` in `{"x": null}`.
        let enum_empty_or_null = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "enum": [{}, {"x": null}]
        }"#;
        let s = shape(enum_empty_or_null).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Re-review #5 blocker 1: `enum: [{"n":1,"z":null},{"n":2,"x":null,"y":null}]` omits
        // synthetic fills for `x`, `y`, `z` (each absent in one member and explicit `null` in
        // another) while preserving `n`'s duration conversion.
        let enum_n_xyz = r#"{
            "type": "object",
            "properties": {
                "n": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "x": {"type": ["string", "null"]},
                "y": {"type": ["string", "null"]},
                "z": {"type": ["string", "null"]}
            },
            "enum": [{"n": 1, "z": null}, {"n": 2, "x": null, "y": null}]
        }"#;
        let s = shape(enum_n_xyz).unwrap();
        assert_eq!(s.fills, vec![fill(&["n"], &[], &[])]);
        assert_eq!(s.conversions.len(), 1);
        assert_eq!(s.conversions[0].path, vec!["n"]);

        // Nested container `enum: [{"a": {}}, {"a": {"x": null}}]` propagates container literals
        // so `a.x` is not synthetically filled either.
        let nested_enum = r#"{
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                }
            },
            "enum": [{"a": {}}, {"a": {"x": null}}]
        }"#;
        let s = shape(nested_enum).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Re-review #6 blocker 2: unconditional boolean `if: true` -> `then` container `enum`
        // suppresses synthetic `null` fill when absent `x` and explicit `x: null` are distinct.
        let if_true_enum = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": true,
            "then": {"enum": [{}, {"x": null}]}
        }"#;
        let s = shape(if_true_enum).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Unconditional `if: false` -> `else` container `enum` likewise suppresses the fill.
        let if_false_else_enum = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": false,
            "else": {"enum": [{}, {"x": null}]}
        }"#;
        let s = shape(if_false_else_enum).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Non-boolean conditional `if`/`then` container `enum` also suppresses synthetic `null`
        // fill for `x` while preserving optional conversions on `x` if present.
        let cond_if_enum = r#"{
            "type": "object",
            "properties": {
                "kind": {"type": "string"},
                "x": {"type": ["string", "null"]}
            },
            "if": {"properties": {"kind": {"const": "a"}}},
            "then": {"enum": [{"kind": "a"}, {"kind": "a", "x": null}]}
        }"#;
        let s = shape(cond_if_enum).unwrap();
        assert_eq!(s.fills, vec![fill(&["kind"], &[], &[])]);

        // Nested `oneOf` inside `if: true` -> `then` distinguishing `{}` vs `{"x": null}`.
        let if_oneof_enum = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": true,
            "then": {"oneOf": [{"const": {}}, {"const": {"x": null}}]}
        }"#;
        let s = shape(if_oneof_enum).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Nested object inside conditional `if`/`then` container `enum`.
        let nested_cond_enum = r#"{
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                }
            },
            "if": {"type": "object"},
            "then": {"enum": [{"a": {}}, {"a": {"x": null}}]}
        }"#;
        let s = shape(nested_cond_enum).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);
    }

    #[test]
    fn property_names_omits_synthetic_fills_for_rejected_optional_properties() {
        // Re-review #7 blocker 1: 7 optional nullable properties `b..h` with
        // `propertyNames: {"pattern": "^[bdfh]$"}` omits fills for `c`, `e`, `g` regardless of
        // property order.
        let orders: [&[&str]; 2] = [
            &["b", "c", "d", "e", "f", "g", "h"],
            &["h", "c", "f", "g", "b", "e", "d"],
        ];
        for order in orders {
            let mut props = serde_json::Map::new();
            for &name in order {
                props.insert(name.into(), serde_json::json!({"type": ["string", "null"]}));
            }
            let schema = serde_json::json!({
                "type": "object",
                "properties": props.clone(),
                "propertyNames": {"pattern": "^[bdfh]$"}
            });
            let s = shape_of(&schema).unwrap();
            let fill_names: Vec<&str> = s.fills.iter().map(|f| f.path[0].as_str()).collect();
            for allowed in ["b", "d", "f", "h"] {
                assert!(fill_names.contains(&allowed), "{order:?}: {fill_names:?}");
            }
            for rejected in ["c", "e", "g"] {
                assert!(!fill_names.contains(&rejected), "{order:?}: {fill_names:?}");
            }

            // Adding `minProperties: 4` makes all nullable optional fields presence-sensitive,
            // so none receive synthetic `null` fills.
            let schema_with_min = serde_json::json!({
                "type": "object",
                "properties": props,
                "minProperties": 4,
                "propertyNames": {"pattern": "^[bdfh]$"}
            });
            let s_min = shape_of(&schema_with_min).unwrap();
            assert!(s_min.fills.is_empty(), "{order:?}: {:?}", s_min.fills);
        }

        // Nested `propertyNames` and `enum`/`minLength`/`not` constraints likewise omit rejected
        // optional fills.
        let nested = serde_json::json!({
            "type": "object",
            "required": ["nested"],
            "properties": {
                "nested": {
                    "type": "object",
                    "properties": {
                        "ok": {"type": ["string", "null"]},
                        "bad": {"type": ["string", "null"]},
                        "x": {"type": ["string", "null"]}
                    },
                    "propertyNames": {
                        "allOf": [
                            {"minLength": 2},
                            {"not": {"const": "bad"}}
                        ]
                    }
                }
            }
        });
        let s = shape_of(&nested).unwrap();
        assert_eq!(s.fills, vec![fill(&["nested", "ok"], &[], &[])]);
    }

    #[test]
    fn conditional_enums_beneath_properties_and_items_suppress_ambiguous_fills() {
        // Re-review #7 blocker 2: `if: true, then: {properties: {o: {enum: [{}, {"x": null}]}}}`
        // propagates `then.properties.o` into child `o` so `o.x` is not synthetically filled.
        let then_prop_o = r#"{
            "type": "object",
            "properties": {
                "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
            },
            "if": true,
            "then": {"properties": {"o": {"enum": [{}, {"x": null}]}}}
        }"#;
        let s = shape(then_prop_o).unwrap();
        assert_eq!(s.fills, vec![fill(&["o"], &[], &[])]);

        // Non-boolean conditional `if` -> `then.properties.o` also suppresses `o.x`.
        let cond_prop_o = r#"{
            "type": "object",
            "required": ["k", "o"],
            "properties": {
                "k": {"type": "string"},
                "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
            },
            "if": {"properties": {"k": {"const": "a"}}},
            "then": {"properties": {"o": {"enum": [{}, {"x": null}]}}}
        }"#;
        let s = shape(cond_prop_o).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Nested `items` conditional `enum: [{}, {"x": null}]` suppresses row `x` fill.
        let then_items = r#"{
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}}
            },
            "if": true,
            "then": {"items": {"enum": [{}, {"x": null}]}}
        }"#;
        let s = shape(then_items).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Multi-level `then.properties.a.properties.o.enum` and nullable `o` preserve propagation.
        let deep = r#"{
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": {
                    "type": "object",
                    "required": ["o"],
                    "properties": {
                        "o": {
                            "anyOf": [
                                {
                                    "type": "object",
                                    "properties": {"x": {"type": ["string", "null"]}}
                                },
                                {"type": "null"}
                            ]
                        }
                    }
                }
            },
            "if": true,
            "then": {
                "properties": {
                    "a": {"properties": {"o": {"enum": [{}, {"x": null}]}}}
                }
            }
        }"#;
        let s = shape(deep).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);
    }

    #[test]
    fn column_names_with_angle_brackets_or_type_delimiters_are_quoted() {
        let angle = r#"{
            "type": "object",
            "required": ["a>b", "c<d"],
            "properties": {
                "a>b": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                "c<d": {"type": "integer"}
            }
        }"#;
        let s = shape(angle).unwrap();
        assert_eq!(s.ty.0, r#"record<"a>b": duration, "c<d": int>"#);

        // Nullable union containing quoted `<`/`>`/`,` column names flattens cleanly in `oneof`.
        let nullable_angle = r#"{
            "oneOf": [
                {
                    "type": "object",
                    "required": ["a>b", "e,f"],
                    "properties": {
                        "a>b": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                        "e,f": {"type": "string"}
                    }
                },
                {"type": "null"}
            ]
        }"#;
        let s = shape(nullable_angle).unwrap();
        assert_eq!(
            s.ty.0,
            r#"oneof<record<"a>b": duration, "e,f": string>, nothing>"#
        );
    }

    #[test]
    fn container_enums_inside_if_guard_suppress_ambiguous_fills() {
        // Re-review #8 blocker 3: root `if: {"enum": [{}, {"x": null}]}` suppresses synthetic
        // `null` fill for `x` so `{}` and `{"x": null}` remain distinct.
        let root_if_enum = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "if": {"enum": [{}, {"x": null}]},
            "else": false
        }"#;
        let s = shape(root_if_enum).unwrap();
        assert_eq!(s.ty.0, "record");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Nested `if.properties.o: {"enum": [{}, {"x": null}]}` propagates through `o` so `o.x`
        // is not synthetically filled.
        let nested_if_enum = r#"{
            "type": "object",
            "properties": {
                "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
            },
            "if": {"properties": {"o": {"enum": [{}, {"x": null}]}}},
            "else": false
        }"#;
        let s = shape(nested_if_enum).unwrap();
        assert_eq!(s.fills, vec![fill(&["o"], &[], &[])]);

        // Nested `if.items: {"enum": [{}, {"x": null}]}` propagates through array items too.
        let array_if_enum = r#"{
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}}
            },
            "if": {"items": {"enum": [{}, {"x": null}]}},
            "else": false
        }"#;
        let s = shape(array_if_enum).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);
    }

    #[test]
    fn conditional_tail_constraints_preserve_conversions_outside_their_scope() {
        // Re-review #8 blocker 4 reproducer 1: `then.prefixItems: [true]` restricts `then.items`
        // to indices `>= 1`, so index 0 keeps `x`'s `base64url` conversion.
        let arr_tail = r#"{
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
        }"#;
        let s = shape(arr_tail).unwrap();
        assert_eq!(s.conversions.len(), 1, "{:?}", s.conversions);
        assert_eq!(s.conversions[0].ty, "base64url");
        assert_eq!(s.conversions[0].path, vec!["x"]);

        // Re-review #8 blocker 4 reproducer 2: map `additionalProperties` keeps `x`'s conversion
        // when `then` matches key `"a"` via `then.properties.a: true`.
        let map_tail = r#"{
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
        }"#;
        let s = shape(map_tail).unwrap();
        assert_eq!(s.conversions.len(), 1, "{:?}", s.conversions);
        assert_eq!(s.conversions[0].ty, "base64url");

        // `patternProperties` in `then` likewise keeps `then.additionalProperties` scoped to
        // unmatched keys only.
        let pattern_tail = r#"{
            "type": "object",
            "additionalProperties": {
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "if": true,
            "then": {
                "patternProperties": {"^a": true},
                "additionalProperties": {"propertyNames": false}
            }
        }"#;
        let s = shape(pattern_tail).unwrap();
        assert_eq!(s.conversions.len(), 1, "{:?}", s.conversions);
        assert_eq!(s.conversions[0].ty, "base64url");

        // Tuple with 1 root `prefixItems` + `items`, where `then` has 2 `prefixItems` + tail
        // `items: {"propertyNames": false}`: index 1 is still outside `then.items`.
        let tuple_tail = r#"{
            "type": "array",
            "prefixItems": [{
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            }],
            "items": {
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
            },
            "if": true,
            "then": {
                "prefixItems": [true, true],
                "items": {"propertyNames": false}
            }
        }"#;
        let s = shape(tuple_tail).unwrap();
        assert_eq!(s.conversions.len(), 2, "{:?}", s.conversions);
    }

    #[test]
    fn contains_container_enums_suppress_ambiguous_fills_without_unconditional_item_projection() {
        // Re-review #9 blocker 2: `if.contains: {"enum": [{}, {"x": null}]}` with `else: false`
        // suppresses synthetic `null` fill for `x` so absent vs explicit `null` stay distinct.
        let if_contains = r#"{
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}}
            },
            "if": {"contains": {"enum": [{}, {"x": null}]}},
            "else": false
        }"#;
        let s = shape(if_contains).unwrap();
        assert_eq!(s.ty.0, "list<record>");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // Root `contains`, `allOf`, `oneOf`, `anyOf`, `then`, `else`, and `dependentSchemas`
        // `contains` all suppress ambiguous fills on array items.
        for schema_src in [
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"enum": [{}, {"x": null}]}
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "allOf": [{"contains": {"enum": [{}, {"x": null}]}}]
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "oneOf": [{"contains": {"enum": [{}, {"x": null}]}}]
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "anyOf": [{"contains": {"enum": [{}, {"x": null}]}}]
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"const": {"x": null}},
                "maxContains": 1
            }"#,
        ] {
            let s = shape(schema_src).unwrap();
            assert!(s.fills.is_empty(), "{schema_src}: {:?}", s.fills);
        }

        // `dependentSchemas` + nested `properties.arr.contains` and nested `contains.properties.o`.
        let dep_contains = r#"{
            "type": "object",
            "required": ["flag", "arr"],
            "properties": {
                "flag": {"type": "boolean"},
                "arr": {
                    "type": "array",
                    "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
                }
            },
            "dependentSchemas": {
                "flag": {
                    "properties": {
                        "arr": {"contains": {"enum": [{}, {"x": null}]}}
                    }
                }
            }
        }"#;
        let s = shape(dep_contains).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        let nested_prop_contains = r#"{
            "type": "array",
            "items": {
                "type": "object",
                "required": ["o"],
                "properties": {
                    "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
                }
            },
            "contains": {"properties": {"o": {"enum": [{}, {"x": null}]}}}
        }"#;
        let s = shape(nested_prop_contains).unwrap();
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // `contains` must NOT be treated as an unconditional constraint on every element:
        // `contains: {"propertyNames": false}` (or `{"properties": {"x": false}}`) preserves
        // `base64url` conversions on array items.
        for non_uncond in [
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
                },
                "contains": {"propertyNames": false}
            }"#,
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": "string", "contentEncoding": "base64url"}}
                },
                "contains": {"properties": {"x": false}}
            }"#,
        ] {
            let s = shape(non_uncond).unwrap();
            assert_eq!(s.conversions.len(), 1, "{non_uncond}: {:?}", s.conversions);
            assert_eq!(s.conversions[0].ty, "base64url");
        }
    }

    #[test]
    fn not_branch_container_literals_and_presence_constraints_suppress_ambiguous_fills() {
        // Re-review #10 blocker 1: `contains.not.enum` suppresses synthetic `null` fill for `x`
        // so `[{"x": null}, {}]` and `[{}, {"x": null}]` remain distinct.
        let contains_not_enum = r#"{
            "type": "array",
            "items": {
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}}
            },
            "contains": {"not": {"enum": [{"x": null}]}},
            "maxContains": 1
        }"#;
        let s = shape(contains_not_enum).unwrap();
        assert_eq!(s.ty.0, "list<record>");
        assert!(s.fills.is_empty(), "{:?}", s.fills);

        // `not` at root, `allOf`, `oneOf`, `anyOf`, `if`/`then`/`else`, `dependentSchemas`,
        // `properties`, `items`, `prefixItems`, and presence-sensitive `contains`/`uniqueItems`.
        for schema_src in [
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "not": {"enum": [{"x": null}]}
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "allOf": [{"not": {"const": {"x": null}}}]
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "if": {"type": "object"},
                "then": {"not": {"enum": [{"x": null}]}}
            }"#,
            r#"{
                "type": "object",
                "required": ["flag", "o"],
                "properties": {
                    "flag": {"type": "boolean"},
                    "o": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}}
                },
                "dependentSchemas": {
                    "flag": {"properties": {"o": {"not": {"const": {"x": null}}}}}
                }
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "not": {"contains": {"const": {"x": null}}}
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"required": ["x"]},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"not": {"required": ["x"]}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "uniqueItems": true
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "not": {"required": ["x"]}
            }"#,
        ] {
            let s = shape(schema_src).unwrap();
            assert!(s.fills.is_empty(), "{schema_src}: {:?}", s.fills);
        }

        // `not` must remain strictly branch-scoped (never unconditional): `not: {"propertyNames": false}`
        // and `not: {"properties": {"x": false}}` preserve `base64url` conversions on `x`.
        for branch_only in [
            r#"{
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}},
                "not": {"propertyNames": false}
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": "string", "contentEncoding": "base64url"}},
                "not": {"properties": {"x": false}}
            }"#,
        ] {
            let s = shape(branch_only).unwrap();
            assert_eq!(s.conversions.len(), 1, "{branch_only}: {:?}", s.conversions);
            assert_eq!(s.conversions[0].ty, "base64url");
        }
    }

    #[test]
    fn wire_spelling_sensitive_constraints_decline_lossy_string_conversions_only() {
        // Re-review #10 blockers 2, 3, 4, 5: wire-spelling-sensitive constraints on many-to-one
        // string conversions (`date-time`, `duration`, `base64url`) decline conversion to plain
        // lossless `string`.
        for (schema_src, expected_ty) in [
            // Blocker 2a/5: `uniqueItems: true` + `contains: {"pattern": "Z$"}` on `date-time`.
            (
                r#"{"type":"array","items":{"type":"string","format":"date-time"},"uniqueItems":true,"contains":{"pattern":"Z$"}}"#,
                "list<string>",
            ),
            // Blocker 2b: `uniqueItems: true` + `contains: {"pattern": "S$"}` on `duration`.
            (
                r#"{"type":"array","items":{"type":"string","format":"duration"},"uniqueItems":true,"contains":{"pattern":"S$"}}"#,
                "list<string>",
            ),
            // Blocker 3a: `format: "date-time"` + `pattern: "\\.0Z$"`.
            (
                r#"{"type":"string","format":"date-time","pattern":"\\.0Z$"}"#,
                "string",
            ),
            // Blocker 3b: `uniqueItems: true` on `duration`.
            (
                r#"{"type":"array","items":{"type":"string","format":"duration"},"uniqueItems":true}"#,
                "list<string>",
            ),
            // Blocker 4: `base64url` + `contains: {"const": "AQ=="}` + `if.anyOf` + `then: false`.
            (
                r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"const":"AQ=="},"minContains":6,"maxContains":6,"if":{"anyOf":[{"prefixItems":[{"const":"AQ=="}]},{"prefixItems":[true,{"const":"AQ=="}]}]},"then":false}"#,
                "list<string>",
            ),
            // `minLength` / `maxLength` / `not` / colliding `enum` / nested `uniqueItems`.
            (
                r#"{"type":"string","contentEncoding":"base64url","minLength":4}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"date-time","maxLength":20}"#,
                "string",
            ),
            (
                r#"{"type":"string","contentEncoding":"base64url","not":{"const":"AQ"}}"#,
                "string",
            ),
            (
                r#"{"type":"string","contentEncoding":"base64url","enum":["AQ","AQ=="]}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"date-time","enum":["2024-01-01T00:00:00Z","2024-01-01T00:00:00+00:00"]}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"duration","enum":["PT60S","PT1M"]}"#,
                "string",
            ),
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":"object","required":["meta"],"properties":{"meta":{"type":"object","required":["at"],"properties":{"at":{"type":"string","format":"date-time"}}}}}}"#,
                "table<meta: record<at: string>>",
            ),
            // Dynamic map (`additionalProperties`) with colliding container literal spellings.
            (
                r#"{"type":"object","additionalProperties":{"type":"string","contentEncoding":"base64url"},"enum":[{"k":"AQ"},{"k":"AQ=="}]}"#,
                "record",
            ),
            // Nullable union carrying sibling `pattern` on `date-time`.
            (
                r#"{"oneOf":[{"type":"string","format":"date-time"},{"type":"null"}],"pattern":"Z$"}"#,
                "oneof<string, nothing>",
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            assert!(
                s.conversions.is_empty(),
                "expected no lossy conversion for {schema_src}, got {:?}",
                s.conversions
            );
        }

        // Precision checks: unconstrained many-to-one leaves, distinct-value `const`/`enum`,
        // injective conversions under `uniqueItems: true`, and benign `if`/`contains` on OTHER
        // fields MUST still convert!
        let plain_dt = shape(r#"{"type":"string","format":"date-time"}"#).unwrap();
        assert_eq!(plain_dt.ty.0, "datetime");
        assert_eq!(plain_dt.conversions.len(), 1);

        let plain_dur = shape(r#"{"type":"string","format":"duration"}"#).unwrap();
        assert_eq!(plain_dur.ty.0, "duration");
        assert_eq!(plain_dur.conversions.len(), 1);

        let plain_b64url = shape(r#"{"type":"string","contentEncoding":"base64url"}"#).unwrap();
        assert_eq!(plain_b64url.ty.0, "binary");
        assert_eq!(plain_b64url.conversions.len(), 1);

        let dt_const =
            shape(r#"{"type":"string","format":"date-time","const":"2024-01-01T00:00:00Z"}"#)
                .unwrap();
        assert_eq!(dt_const.ty.0, "datetime");
        assert_eq!(dt_const.conversions.len(), 1);

        let dt_distinct_enum = shape(
            r#"{"type":"string","format":"date-time","enum":["2024-01-01T00:00:00Z","2024-01-02T00:00:00Z"]}"#,
        )
        .unwrap();
        assert_eq!(dt_distinct_enum.ty.0, "datetime");
        assert_eq!(dt_distinct_enum.conversions.len(), 1);

        // Injective integer `x-nu` and strict canonical `base64` still convert under `uniqueItems: true`.
        let unique_xnu = shape(
            r#"{"type":"array","uniqueItems":true,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(unique_xnu.ty.0, "list<duration>");
        assert_eq!(unique_xnu.conversions.len(), 1);

        let unique_base64 = shape(
            r#"{"type":"array","uniqueItems":true,"items":{"type":"string","contentEncoding":"base64"}}"#,
        )
        .unwrap();
        assert_eq!(unique_base64.ty.0, "list<binary>");
        assert_eq!(unique_base64.conversions.len(), 1);

        // Benign `if`/`then` and `contains` constraining a different field (`kind`) still convert `at`.
        let benign_if = shape(
            r#"{
                "type": "object",
                "required": ["kind", "at"],
                "properties": {
                    "kind": {"type": "string"},
                    "at": {"type": "string", "format": "date-time"}
                },
                "if": {"properties": {"kind": {"const": "a"}}},
                "then": {"properties": {"at": {"type": "string", "format": "date-time"}}}
            }"#,
        )
        .unwrap();
        assert_eq!(benign_if.ty.0, "record<kind: string, at: datetime>");
        assert_eq!(benign_if.conversions.len(), 1);

        let benign_contains = shape(
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["kind", "at"],
                    "properties": {
                        "kind": {"type": "string"},
                        "at": {"type": "string", "format": "date-time"}
                    }
                },
                "contains": {"properties": {"kind": {"const": "special"}}}
            }"#,
        )
        .unwrap();
        assert_eq!(benign_contains.ty.0, "table<kind: string, at: datetime>");
        assert_eq!(benign_contains.conversions.len(), 1);
    }

    #[test]
    fn re_review_11_branch_property_subschemas_rejecting_null_suppress_synthetic_fills() {
        // Re-review #11 blocker 1: any branch/conditional/`contains`/`not`/`dependentSchemas`
        // container constraining optional nullable property `x` with a subschema that can reject
        // `null` suppresses synthetic `null` fill so `{}` and `{"x": null}` stay distinct.
        for schema_src in [
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"not": {"properties": {"x": {"type": "string"}}}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"type": "string"}}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": false}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"additionalProperties": false},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"patternProperties": {"^x$": {"type": "string"}}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"unevaluatedProperties": false},
                "maxContains": 1
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "if": {"properties": {"x": {"type": "string"}}},
                "then": {"properties": {"y": {"const": 1}}},
                "else": {"properties": {"y": {"const": 2}}}
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "flag": {"type": "boolean"},
                    "x": {"type": ["string", "null"]}
                },
                "dependentSchemas": {
                    "flag": {"properties": {"x": {"type": "string"}}}
                }
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "not": {"properties": {"x": {"type": "string"}}}
            }"#,
            r##"{
                "$defs": {"s": {"$anchor": "str", "type": "string"}},
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"$ref": "#str"}}},
                "maxContains": 1
            }"##,
            r##"{
                "$defs": {"s": {"type": "string"}},
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"$dynamicRef": "#/$defs/s"}}},
                "maxContains": 1
            }"##,
            r##"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"$ref": "#missing"}}},
                "maxContains": 1
            }"##,
        ] {
            let s = shape(schema_src).unwrap();
            assert!(
                !s.fills.iter().any(|f| f.path == ["x"]),
                "{schema_src}: unexpected fill {:?}",
                s.fills
            );
        }

        // Precision checks: trivially-accepting `true` / `{}` / nullable `["string", "null"]` or a
        // constraint on a different property `other` does NOT suppress synthetic `null` fill for `x`.
        for benign in [
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": true}}
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {}}}
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"x": {"type": ["string", "null"]}}}
            }"#,
            r#"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"properties": {"other": {"type": "string"}}}
            }"#,
        ] {
            let s = shape(benign).unwrap();
            assert_eq!(s.fills.len(), 1, "{benign}: {:?}", s.fills);
            assert_eq!(s.fills[0].path, vec!["x"]);
        }
    }

    #[test]
    fn re_review_11_anchor_dynamic_ref_and_unresolved_refs_fail_closed() {
        // Re-review #11 blocker 2: local `$anchor` resolves cleanly, while `$dynamicRef`,
        // `$recursiveRef`, and any unresolved or ambiguous `$ref` fail closed for both
        // wire-spelling constraints and synthetic `null` fills.
        for (schema_src, expected_ty) in [
            // Local `$anchor` under `contains`.
            (
                r##"{
                    "$defs": {"p": {"$anchor": "ends", "pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "#ends"}
                }"##,
                "list<string>",
            ),
            // Local `$anchor` at root.
            (
                r##"{
                    "$defs": {"p": {"$anchor": "ends", "pattern": "\\.0Z$"}},
                    "type": "string",
                    "format": "date-time",
                    "$ref": "#ends"
                }"##,
                "string",
            ),
            // `$dynamicRef` pointer under `contains`.
            (
                r##"{
                    "$defs": {"p": {"pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$dynamicRef": "#/$defs/p"}
                }"##,
                "list<string>",
            ),
            // `$dynamicRef` anchor under `contains`.
            (
                r##"{
                    "$defs": {"p": {"$dynamicAnchor": "ends", "pattern": "\\.0Z$"}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$dynamicRef": "#ends"}
                }"##,
                "list<string>",
            ),
            // `$dynamicRef` at root of leaf, root of array, and root of object.
            (
                r##"{
                    "$defs": {"p": {"pattern": "\\.0Z$"}},
                    "type": "string",
                    "format": "date-time",
                    "$dynamicRef": "#/$defs/p"
                }"##,
                "string",
            ),
            (
                r##"{
                    "$defs": {"p": {"items": {"pattern": "\\.0Z$"}}},
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "$dynamicRef": "#/$defs/p"
                }"##,
                "list<string>",
            ),
            // Unresolved `$ref` under `contains`: missing anchor, missing pointer, cross-resource
            // `$id` URI, and ambiguous duplicate `$anchor`.
            (
                r##"{
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "#missing"}
                }"##,
                "list<string>",
            ),
            (
                r##"{
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "#/$defs/Missing"}
                }"##,
                "list<string>",
            ),
            (
                r##"{
                    "$id": "https://example.test/root",
                    "$defs": {
                        "ext": {"$id": "https://example.test/ext", "pattern": "\\.0Z$"}
                    },
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "https://example.test/ext"}
                }"##,
                "list<string>",
            ),
            (
                r##"{
                    "$defs": {
                        "a": {"$anchor": "dup", "pattern": "a"},
                        "b": {"$anchor": "dup", "pattern": "b"}
                    },
                    "type": "array",
                    "items": {"type": "string", "format": "date-time"},
                    "contains": {"$ref": "#dup"}
                }"##,
                "list<string>",
            ),
            // `$dynamicRef` sibling beside nullable `oneOf`.
            (
                r##"{
                    "$defs": {"p": {"pattern": "\\.0Z$"}},
                    "oneOf": [{"type": "string", "format": "date-time"}, {"type": "null"}],
                    "$dynamicRef": "#/$defs/p"
                }"##,
                "oneof<string, nothing>",
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            assert!(
                s.conversions.is_empty(),
                "{schema_src}: unexpected conversions {:?}",
                s.conversions
            );
        }

        // Unresolved `$ref` and `$dynamicRef` also suppress synthetic `null` fills for nullable
        // optional properties under their scope.
        for fill_schema in [
            r##"{
                "$defs": {"p": {"properties": {"x": {"type": "string"}}}},
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "$dynamicRef": "#/$defs/p"
            }"##,
            r##"{
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"$ref": "#missing"}
            }"##,
            r##"{
                "$defs": {"p": {"properties": {"x": {"type": "string"}}}},
                "type": "array",
                "items": {"type": "object", "properties": {"x": {"type": ["string", "null"]}}},
                "contains": {"$dynamicRef": "#/$defs/p"}
            }"##,
        ] {
            let s = shape(fill_schema).unwrap();
            assert!(s.fills.is_empty(), "{fill_schema}: {:?}", s.fills);
        }

        // Precision check: unambiguous benign local `$anchor` constraining a different field
        // (`kind`) still converts sibling `at` to `datetime`.
        let benign_anchor = shape(
            r##"{
                "$defs": {
                    "special": {"$anchor": "special", "properties": {"kind": {"const": "special"}}}
                },
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["kind", "at"],
                    "properties": {
                        "kind": {"type": "string"},
                        "at": {"type": "string", "format": "date-time"}
                    }
                },
                "contains": {"$ref": "#special"}
            }"##,
        )
        .unwrap();
        assert_eq!(benign_anchor.ty.0, "table<kind: string, at: datetime>");
        assert_eq!(benign_anchor.conversions.len(), 1);
    }

    #[test]
    fn re_review_11_fractional_number_x_nu_is_treated_as_lossy_while_integer_x_nu_stays_injective()
    {
        // Re-review #11 blocker 3: fractional `type: "number"` `x-nu` is many-to-one and declines
        // conversion under `uniqueItems: true`, numeric/branch constraints, fractional literals,
        // or opaque refs.
        for (schema_src, expected_ty) in [
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"filesize","unit":"b"}}}"#,
                "list<oneof<number, nothing>>",
            ),
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"duration","unit":"ns"}}}"#,
                "list<oneof<number, nothing>>",
            ),
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["number","null"],"x-nu":{"type":"datetime","unit":"ns"}}}"#,
                "list<oneof<number, nothing>>",
            ),
            (
                r#"{"type":"number","minimum":1.5,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","maximum":1.5,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","exclusiveMinimum":1,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","exclusiveMaximum":2,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","multipleOf":0.1,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","const":1.5,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","enum":[1.1,1.2],"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","not":{"const":1},"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"number","not":{"type":"integer"},"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
            ),
            (
                r#"{"type":"array","items":{"type":"number","x-nu":{"type":"filesize","unit":"b"}},"contains":{"const":1},"maxContains":1}"#,
                "list<number>",
            ),
            (
                r#"{"oneOf":[{"type":"number","x-nu":{"type":"filesize","unit":"b"}},{"type":"null"}],"minimum":1.5}"#,
                "oneof<number, nothing>",
            ),
            (
                r##"{"$defs":{"p":{"minimum":1.5}},"type":"number","x-nu":{"type":"filesize","unit":"b"},"$dynamicRef":"#/$defs/p"}"##,
                "number",
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            assert!(
                s.conversions.is_empty(),
                "{schema_src}: expected no lossy x-nu conversion, got {:?}",
                s.conversions
            );
        }

        // Precision checks:
        // 1. Plain unconstrained `type: "number"` `x-nu` still converts, while any numeric bound
        //    (including integer `minimum: 0` or `minimum: 9007199254740971`) keeps `type: "number"`
        //    plain `number` and `type: "integer"` with `minimum: 0` still converts natively.
        let plain_num =
            shape(r#"{"type":"number","x-nu":{"type":"duration","unit":"sec"}}"#).unwrap();
        assert_eq!(plain_num.ty.0, "duration");
        assert_eq!(plain_num.conversions.len(), 1);

        for bounded_num in [
            r#"{"type":"number","minimum":0,"x-nu":{"type":"duration","unit":"sec"}}"#,
            r#"{"type":"number","maximum":10,"x-nu":{"type":"duration","unit":"sec"}}"#,
            r#"{"type":"number","minimum":9007199254740971,"x-nu":{"type":"filesize","unit":"kB"}}"#,
            r#"{"type":"number","maximum":9007199254740971,"x-nu":{"type":"filesize","unit":"kB"}}"#,
        ] {
            let s = shape(bounded_num).unwrap();
            assert_eq!(s.ty.0, "number", "{bounded_num}");
            assert!(
                s.conversions.is_empty(),
                "{bounded_num}: {:?}",
                s.conversions
            );
        }

        let nonneg_int =
            shape(r#"{"type":"integer","minimum":0,"x-nu":{"type":"duration","unit":"sec"}}"#)
                .unwrap();
        assert_eq!(nonneg_int.ty.0, "duration");
        assert_eq!(nonneg_int.conversions.len(), 1);

        // 2. Nullable integer `x-nu` under `uniqueItems: true` stays provably injective and converts!
        let unique_int = shape(
            r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"filesize","unit":"b"}}}"#,
        )
        .unwrap();
        assert_eq!(unique_int.ty.0, "list<oneof<filesize, nothing>>");
        assert_eq!(unique_int.conversions.len(), 1);
        assert_eq!(unique_int.conversions[0].ty, "filesize");

        // 3. Invalid `x-nu` unit still errors even on a constrained `number`.
        assert!(matches!(
            shape(r#"{"type":"number","minimum":1.5,"x-nu":{"type":"filesize","unit":"parsecs"}}"#),
            Err(Error::Counted {
                why: CountedError::UnknownUnit { .. },
                ..
            })
        ));
    }

    #[test]
    fn re_review_12_presence_constraints_scaled_bounds_asserted_formats_and_foreign_ref_wording() {
        // Blocker 1: conditional (`if`/`then`/`else`, `dependentSchemas`, `oneOf`) and
        // unconditional (`minProperties`/`maxProperties`, `dependentRequired`) presence
        // constraints suppress synthetic `null` fills on nullable optional properties, both at
        // root and inside arrays.
        for presence_schema in [
            r#"{
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "if": {"required": ["x"]},
                "then": {"maxProperties": 1},
                "else": {"required": ["y"]}
            }"#,
            r#"{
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
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "dependentSchemas": {
                    "x": {"maxProperties": 1},
                    "y": {"maxProperties": 1}
                }
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "minProperties": 1,
                "maxProperties": 1
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "dependentRequired": {"x": ["y"]}
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "x": {"type": ["string", "null"]},
                    "y": {"type": ["string", "null"]}
                },
                "oneOf": [{"required": ["x"]}, {"required": ["y"]}]
            }"#,
        ] {
            let s = shape(presence_schema).unwrap();
            assert!(s.fills.is_empty(), "{presence_schema}: {:?}", s.fills);
        }

        // Blocker 1 benign controls: unrelated `required`, unrelated `dependentRequired` /
        // `dependentSchemas`, and plain optional nullable `properties` still fill `x`.
        for benign in [
            r#"{
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": {"type": "integer"},
                    "x": {"type": ["string", "null"]}
                }
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "string"},
                    "x": {"type": ["string", "null"]}
                },
                "dependentRequired": {"a": ["b"]}
            }"#,
            r#"{
                "type": "object",
                "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "string"},
                    "x": {"type": ["string", "null"]}
                },
                "dependentSchemas": {"a": {"required": ["b"]}}
            }"#,
        ] {
            let s = shape(benign).unwrap();
            assert!(
                s.fills.iter().any(|f| f.path == ["x"]),
                "{benign}: expected `x` fill, got {:?}",
                s.fills
            );
        }

        // Blocker 2: scaled nullable integer `x-nu` under `uniqueItems: true` converts natively,
        // while `type: "number"` `x-nu` with any numeric bound (`minimum: 9007199254740971`,
        // `minimum: 1`) stays plain `number`.
        for (schema_src, expected_ty, expected_conv) in [
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"filesize","unit":"kB"}}}"#,
                "list<oneof<filesize, nothing>>",
                Some("filesize"),
            ),
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"duration","unit":"us"}}}"#,
                "list<oneof<duration, nothing>>",
                Some("duration"),
            ),
            (
                r#"{"type":"array","uniqueItems":true,"items":{"type":["integer","null"],"x-nu":{"type":"datetime","unit":"us"}}}"#,
                "list<oneof<datetime, nothing>>",
                Some("datetime"),
            ),
            (
                r#"{"type":"number","minimum":9007199254740971,"x-nu":{"type":"filesize","unit":"kB"}}"#,
                "number",
                None,
            ),
            (
                r#"{"type":"number","minimum":1,"x-nu":{"type":"filesize","unit":"b"}}"#,
                "number",
                None,
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            match expected_conv {
                Some(kind) => {
                    assert_eq!(s.conversions.len(), 1, "{schema_src}");
                    assert_eq!(s.conversions[0].ty, kind, "{schema_src}");
                }
                None => assert!(
                    s.conversions.is_empty(),
                    "{schema_src}: {:?}",
                    s.conversions
                ),
            }
        }

        // Blocker 3: asserted `format` (and `contentEncoding`/`contentMediaType`) constraints that
        // differ from the leaf's own converted format/encoding keep many-to-one string leaves as
        // plain lossless `string`.
        for (schema_src, expected_ty) in [
            (
                r#"{"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"format":"hostname"},"maxContains":1}"#,
                "list<string>",
            ),
            (
                r##"{"$defs":{"h":{"$anchor":"ends","format":"hostname"}},"type":"array","items":{"type":"string","contentEncoding":"base64url"},"contains":{"$ref":"#ends"},"maxContains":1}"##,
                "list<string>",
            ),
            (
                r#"{"type":"string","format":"date-time","allOf":[{"format":"idn-hostname"}]}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"duration","allOf":[{"format":"hostname"}]}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"date-time","allOf":[{"format":"regex"}]}"#,
                "string",
            ),
            (
                r#"{"type":"string","contentEncoding":"base64url","format":"hostname"}"#,
                "string",
            ),
            (
                r#"{"type":"string","contentEncoding":"base64url","contentMediaType":"application/octet-stream"}"#,
                "string",
            ),
            (
                r#"{"type":"string","format":"date-time","contentEncoding":"base64"}"#,
                "string",
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            assert!(
                s.conversions.is_empty(),
                "{schema_src}: unexpected conversions {:?}",
                s.conversions
            );
        }

        // Blocker 3 benign controls: plain `format: "date-time"`, `format: "duration"`,
        // `contentEncoding: "base64url"`, and `contains` repeating the leaf's own format still
        // convert natively.
        for (schema_src, expected_ty, expected_conv) in [
            (
                r#"{"type":"string","format":"date-time"}"#,
                "datetime",
                "datetime",
            ),
            (
                r#"{"type":"string","format":"duration"}"#,
                "duration",
                "iso-duration",
            ),
            (
                r#"{"type":"string","contentEncoding":"base64url"}"#,
                "binary",
                "base64url",
            ),
            (
                r#"{"type":"array","items":{"type":"string","format":"date-time"},"contains":{"format":"date-time"}}"#,
                "list<datetime>",
                "datetime",
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, expected_ty, "{schema_src}");
            assert_eq!(s.conversions.len(), 1, "{schema_src}");
            assert_eq!(s.conversions[0].ty, expected_conv, "{schema_src}");
        }

        // Non-blocking note: foreign `$ref` diagnostic accurately names `#/...` pointers and
        // `#<anchor>` references.
        let err = shape(r#"{"$ref": "https://example.test/other.json"}"#).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("#/..."), "{msg}");
        assert!(msg.contains("#<anchor>"), "{msg}");
    }

    #[test]
    fn re_review_13_branch_literal_omission_suppresses_synthetic_null_fill() {
        // Blocker 1: branch/conditional/`contains`/`not` container literals that mix absent `x`
        // (such as `{}`) with non-null `x` (such as `{"x": "s"}`) must suppress synthetic `null`
        // fill for `x` so `{}` and `{"x": null}` remain distinct.
        for schema_src in [
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"enum": [{}, {"x": "s"}]},
                "maxContains": 1
            }"#,
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {"x": {"type": ["string", "null"]}}
                },
                "contains": {"const": {}},
                "maxContains": 1
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "not": {"enum": [{}, {"x": "s"}]}
            }"#,
            r#"{
                "type": "object",
                "properties": {"x": {"type": ["string", "null"]}},
                "if": {"enum": [{}, {"x": "s"}]},
                "then": {}
            }"#,
            r#"{
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["a"],
                    "properties": {
                        "a": {
                            "type": "object",
                            "properties": {"x": {"type": ["string", "null"]}}
                        }
                    }
                },
                "contains": {"enum": [{"a": {}}, {"a": {"x": "s"}}]},
                "maxContains": 1
            }"#,
        ] {
            let s = shape(schema_src).unwrap();
            assert!(s.fills.is_empty(), "{schema_src}: {:?}", s.fills);
        }

        // Benign control: unconditional `enum: [{}, {"x": "s"}]` forbids `{"x": null}` altogether,
        // so synthetic `null` unambiguously represents absent `x`.
        let uncond_enum = r#"{
            "type": "object",
            "properties": {"x": {"type": ["string", "null"]}},
            "enum": [{}, {"x": "s"}]
        }"#;
        let s_uncond = shape(uncond_enum).unwrap();
        assert!(
            s_uncond.fills.iter().any(|f| f.path == ["x"]),
            "{:?}",
            s_uncond.fills
        );
    }

    #[test]
    fn re_review_14_implicit_untyped_containers_and_safe_float_bounds() {
        // Blocker 3: untyped container schemas (`items`, `prefixItems`, `additionalProperties`,
        // `properties`) without a constraining `type` permit arbitrary scalars (`42`, `"ok"`,
        // `null`, `true`, `{}` / `[]`), so their type widens to `any`, no unguarded optional
        // `Fill` is emitted, and every conversion navigates through explicit guarded `Step`s.
        for (schema_src, expected_steps) in [
            (
                r#"{"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
                vec![Step::Each { from: 0 }],
            ),
            (
                r#"{"prefixItems":[{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
                vec![Step::Index { index: 0 }],
            ),
            (
                r#"{"additionalProperties":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
                vec![Step::Values {
                    exclude: Vec::new(),
                    exclude_patterns: Vec::new(),
                }],
            ),
            (
                r#"{"properties":{"a":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"opt":{"type":"string"}}}"#,
                vec![Step::Field {
                    name: "a".into(),
                    optional: true,
                }],
            ),
            (
                r#"{"required":["a"],"properties":{"a":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"opt":{"type":"string"}}}"#,
                vec![Step::Field {
                    name: "a".into(),
                    optional: false,
                }],
            ),
            (
                r#"{"items":{"type":"object","required":["a"],"properties":{"a":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}},"opt":{"type":"string"}}}}"#,
                vec![
                    Step::Each { from: 0 },
                    Step::Field {
                        name: "a".into(),
                        optional: false,
                    },
                ],
            ),
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, "any", "{schema_src}");
            assert!(s.fills.is_empty(), "{schema_src}: {:?}", s.fills);
            assert_eq!(s.conversions.len(), 1, "{schema_src}");
            assert_eq!(s.conversions[0].steps, expected_steps, "{schema_src}");
        }

        // Combined untyped `properties` + `items` preserves both conversions with `any` type.
        let both = shape(
            r#"{
                "properties": {"a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}},
                "items": {"type": "integer", "x-nu": {"type": "filesize", "unit": "b"}}
            }"#,
        )
        .unwrap();
        assert_eq!(both.ty.0, "any");
        assert!(both.fills.is_empty());
        assert_eq!(both.conversions.len(), 2);
        assert_eq!(
            both.conversions[0].steps,
            vec![Step::Field {
                name: "a".into(),
                optional: true
            }]
        );
        assert_eq!(both.conversions[1].steps, vec![Step::Each { from: 0 }]);

        // Nested untyped container inside a required object property widens the property to `any`
        // without fills and prefixes conversions with `Step::Field`.
        let nested_items = shape(
            r#"{
                "type": "object",
                "required": ["v"],
                "properties": {
                    "v": {"items": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}}}
                }
            }"#,
        )
        .unwrap();
        assert_eq!(nested_items.ty.0, "record<v: any>");
        assert!(nested_items.fills.is_empty());
        assert_eq!(
            nested_items.conversions[0].steps,
            vec![
                Step::Field {
                    name: "v".into(),
                    optional: false
                },
                Step::Each { from: 0 }
            ]
        );

        // Typed `array` whose `items` is an untyped `properties` schema stays `list<any>` (never
        // `table<...>`) and emits no fills.
        let arr_untyped_obj = shape(
            r#"{
                "type": "array",
                "items": {
                    "properties": {
                        "a": {"type": "integer", "x-nu": {"type": "duration", "unit": "ms"}},
                        "opt": {"type": "string"}
                    }
                }
            }"#,
        )
        .unwrap();
        assert_eq!(arr_untyped_obj.ty.0, "list<any>");
        assert!(arr_untyped_obj.fills.is_empty());
        assert_eq!(
            arr_untyped_obj.conversions[0].steps,
            vec![
                Step::Each { from: 0 },
                Step::Field {
                    name: "a".into(),
                    optional: true
                }
            ]
        );

        // Untyped optional-only `properties` emits no fill.
        let untyped_opt = shape(r#"{"properties":{"opt":{"type":"string"}}}"#).unwrap();
        assert_eq!(untyped_opt.ty.0, "any");
        assert!(untyped_opt.fills.is_empty());

        // Blocker 1 helper consistency: float `±2^53` is NOT a safe exact integer literal, while
        // integer `±2^53` is.
        let float_2_53 = shape(
            r#"{"type":"number","const":9007199254740992.0,"x-nu":{"type":"filesize","unit":"b"}}"#,
        )
        .unwrap();
        assert_eq!(float_2_53.ty.0, "number");
        assert!(float_2_53.conversions.is_empty());
        let int_2_53 = shape(
            r#"{"type":"number","const":9007199254740992,"x-nu":{"type":"filesize","unit":"b"}}"#,
        )
        .unwrap();
        assert_eq!(int_2_53.ty.0, "filesize");
        assert_eq!(int_2_53.conversions.len(), 1);
    }

    #[test]
    fn re_review_15_contradictory_untyped_object_constraints_preserve_non_object_shapes() {
        // Standalone untyped schemas whose object-only keywords contradict each other remain
        // satisfiable for scalars, null, and arrays, keeping `items` / `prefixItems` conversions
        // under explicit guarded steps without leaking conversions from dead object properties.
        for schema_src in [
            r#"{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            r#"{"required":["a"],"properties":{"a":false},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            r#"{"required":["a"],"patternProperties":{"^a$":false},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            r#"{"required":["a"],"additionalProperties":false,"properties":{"b":{"type":"string","format":"date-time"}},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
            r#"{"required":["a"],"properties":{"a":false,"b":{"type":"string","format":"date-time"}},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
        ] {
            let s = shape(schema_src).unwrap();
            assert_eq!(s.ty.0, "any", "{schema_src}");
            assert!(s.fills.is_empty(), "{schema_src}: {:?}", s.fills);
            assert_eq!(s.conversions.len(), 1, "{schema_src}: {:?}", s.conversions);
            assert_eq!(s.conversions[0].ty, "duration", "{schema_src}");
            assert_eq!(s.conversions[0].unit.as_deref(), Some("ms"), "{schema_src}");
            assert_eq!(
                s.conversions[0].steps,
                vec![Step::Each { from: 0 }],
                "{schema_src}"
            );
        }

        // `prefixItems` conversion is likewise preserved when object constraints contradict.
        let prefix_untyped = shape(
            r#"{"required":["a"],"additionalProperties":false,"prefixItems":[{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}]}"#,
        )
        .unwrap();
        assert_eq!(prefix_untyped.ty.0, "any");
        assert!(prefix_untyped.fills.is_empty());
        assert_eq!(prefix_untyped.conversions.len(), 1);
        assert_eq!(
            prefix_untyped.conversions[0].steps,
            vec![Step::Index { index: 0 }]
        );

        // Inside `oneOf` / `anyOf` with `{"type": "null"}`, the branch is NOT dropped and keeps
        // its guarded `[Step::IfNotNull, Step::Each { from: 0 }]` conversion.
        for union_src in [
            r#"{"oneOf":[{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            r#"{"oneOf":[{"required":["a"],"properties":{"a":false},"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            r#"{"anyOf":[{"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
            r#"{"oneOf":[{"not":{"type":"null"},"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}},{"type":"null"}]}"#,
        ] {
            let s = shape(union_src).unwrap();
            assert_eq!(s.ty.0, "any", "{union_src}");
            assert!(s.fills.is_empty(), "{union_src}: {:?}", s.fills);
            assert_eq!(s.conversions.len(), 1, "{union_src}: {:?}", s.conversions);
            assert_eq!(
                s.conversions[0].steps,
                vec![Step::IfNotNull, Step::Each { from: 0 }],
                "{union_src}"
            );
        }

        // Multi-type `["object", "array"]` and `["object", "null"]` prune ONLY the unsatisfiable
        // `"object"` alternative while preserving the remaining viable type(s).
        let obj_or_arr = shape(
            r#"{"type":["object","array"],"required":["a"],"additionalProperties":false,"items":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(obj_or_arr.ty.0, "list<duration>");
        assert_eq!(obj_or_arr.conversions.len(), 1);
        assert_eq!(
            obj_or_arr.conversions[0].steps,
            vec![Step::Each { from: 0 }]
        );

        let obj_or_null = shape(
            r#"{"type":["object","null"],"required":["a"],"properties":{"a":false,"b":{"type":"string","format":"date-time"}}}"#,
        )
        .unwrap();
        assert_eq!(obj_or_null.ty.0, "nothing");
        assert!(obj_or_null.conversions.is_empty());

        // Explicit `"type": "object"` with contradictory constraints STILL rejects as Unsatisfiable.
        for dead_obj in [
            r#"{"type":"object","required":["a"],"additionalProperties":false}"#,
            r#"{"type":"object","required":["a"],"properties":{"a":false}}"#,
            r#"{"type":"object","required":["a"],"patternProperties":{"^a$":false}}"#,
        ] {
            assert!(
                matches!(shape(dead_obj), Err(Error::Unsatisfiable { .. })),
                "{dead_obj} should be unsatisfiable"
            );
        }
    }

    #[test]
    fn re_review_16_unevaluated_contradictory_unions_numeric_literals_and_field_quoting() {
        // Blocker 1: `unevaluatedItems` and `unevaluatedProperties` derive exact shapes & steps
        // respecting JSON Schema 2020-12 annotation scoping (`prefixItems`, `properties`, `allOf`,
        // `if`/`then`/`else`, `$ref`) and fail closed with `ConvertedInUnion` when dynamic
        // applicators vary which indices/keys are unevaluated.
        let uneval_items = shape(
            r#"{"type":"array","unevaluatedItems":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(uneval_items.ty.0, "list<duration>");
        assert_eq!(uneval_items.conversions.len(), 1);
        assert_eq!(
            uneval_items.conversions[0].steps,
            vec![Step::Each { from: 0 }]
        );

        let uneval_after_prefix = shape(
            r#"{"type":"array","allOf":[{"prefixItems":[{"type":"string"}]}],"unevaluatedItems":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(uneval_after_prefix.ty.0, "list<oneof<string, duration>>");
        assert_eq!(uneval_after_prefix.conversions.len(), 1);
        assert_eq!(
            uneval_after_prefix.conversions[0].steps,
            vec![Step::Each { from: 1 }]
        );

        let uneval_after_if_true = shape(
            r#"{"type":"array","if":true,"then":{"prefixItems":[{"type":"string"}]},"unevaluatedItems":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(uneval_after_if_true.conversions.len(), 1);
        assert_eq!(
            uneval_after_if_true.conversions[0].steps,
            vec![Step::Each { from: 1 }]
        );

        let uneval_props = shape(
            r#"{"type":"object","unevaluatedProperties":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(uneval_props.ty.0, "record");
        assert_eq!(uneval_props.conversions.len(), 1);
        assert_eq!(
            uneval_props.conversions[0].steps,
            vec![Step::Values {
                exclude: vec![],
                exclude_patterns: vec![],
            }]
        );

        let uneval_props_allof = shape(
            r#"{"type":"object","allOf":[{"properties":{"head":{"type":"string"}}}],"if":{"properties":{"head":{"const":"ok"}}},"then":{"required":["d"]},"unevaluatedProperties":{"type":"integer","minimum":1000,"x-nu":{"type":"duration","unit":"ms"}}}"#,
        )
        .unwrap();
        assert_eq!(uneval_props_allof.conversions.len(), 1);
        assert_eq!(
            uneval_props_allof.conversions[0].steps,
            vec![Step::Values {
                exclude: vec!["head".into()],
                exclude_patterns: vec![],
            }]
        );

        // Dynamic `if`/`then` changing the evaluated set with a converting `unevaluated*` fails
        // closed with `ConvertedInUnion`.
        let dynamic_uneval_items = r#"{"type":"array","if":{"minItems":2},"then":{"prefixItems":[{"type":"string"}]},"unevaluatedItems":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#;
        assert!(matches!(
            shape(dynamic_uneval_items),
            Err(Error::ConvertedInUnion { .. })
        ));
        let dynamic_uneval_props = r#"{"type":"object","if":{"properties":{"kind":{"const":"a"}}},"then":{"properties":{"x":{"type":"string"}}},"unevaluatedProperties":{"type":"integer","x-nu":{"type":"duration","unit":"ms"}}}"#;
        assert!(matches!(
            shape(dynamic_uneval_props),
            Err(Error::ConvertedInUnion { .. })
        ));

        // Blocker 2: Contradictory nullable object branches prune `"object"` and reduce cleanly
        // to `null` inside `oneOf` / `anyOf` unions without triggering `ConvertedInUnion`.
        for union_kw in ["oneOf", "anyOf"] {
            for dead_nullable_obj in [
                r#"{"type":["object","null"],"required":["a"],"additionalProperties":false}"#,
                r#"{"type":["object","null"],"required":["a"],"properties":{"a":false}}"#,
                r#"{"type":["object","null"],"required":["a"],"patternProperties":{"^a$":false}}"#,
                r#"{"type":["object","null"],"required":["a"],"unevaluatedProperties":false}"#,
                r#"{"type":["object","null"],"minProperties":2,"maxProperties":1}"#,
                r#"{"type":["object","null"],"propertyNames":false,"minProperties":1}"#,
            ] {
                let s = format!(
                    r#"{{"{union_kw}":[{dead_nullable_obj},{{"type":"array","items":{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}}}]}}"#
                );
                let derived = shape(&s).unwrap_or_else(|e| panic!("{s}: {e}"));
                assert_eq!(derived.ty.0, "oneof<nothing, list<duration>>", "{s}");
                assert_eq!(derived.conversions.len(), 1, "{s}");
                assert_eq!(
                    derived.conversions[0].steps,
                    vec![Step::IfNotNull, Step::Each { from: 0 }],
                    "{s}"
                );
            }
            // Non-nullable dead object branch is pruned completely from the union.
            let dead_only = format!(
                r#"{{"{union_kw}":[{{"type":"object","required":["a"],"additionalProperties":false}},{{"type":"array","items":{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}}}]}}"#
            );
            let derived = shape(&dead_only).unwrap_or_else(|e| panic!("{dead_only}: {e}"));
            assert_eq!(derived.ty.0, "list<duration>", "{dead_only}");
            assert_eq!(
                derived.conversions[0].steps,
                vec![Step::Each { from: 0 }],
                "{dead_only}"
            );
        }

        // Blocker 4: Numeric `const`/`enum` schemas derive `number` so both `1` (`int`) and
        // `1.0` (`float`) match generated Nu signatures.
        for schema_src in [
            r##"{"$defs":{"n":{"type":"number"}},"$ref":"#/$defs/n","const":1}"##,
            r##"{"$defs":{"n":{"type":"number"}},"$ref":"#/$defs/n","const":1.0}"##,
            r##"{"$defs":{"n":{"type":"number"}},"$ref":"#/$defs/n","enum":[1,2]}"##,
            r##"{"$defs":{"n":{"type":"number"}},"$ref":"#/$defs/n","enum":[1.0,2.0]}"##,
            r#"{"const":1}"#,
            r#"{"const":1.0}"#,
            r#"{"enum":[1,2]}"#,
            r#"{"type":"integer","const":1}"#,
            r#"{"type":"integer","enum":[1,2]}"#,
        ] {
            assert_eq!(ty(schema_src), "number", "{schema_src}");
        }

        // Blocker 5: Redirection-shaped, delimiter, numeric, and keyword field names are quoted.
        for name in [
            "out>", "err>", "o>", "e>", "o+e>", "e+o>", "a>b", "a<b", "a|b", "a:b", "a,b", "a b",
            "123", "null", "true", "false", "in",
        ] {
            let quoted = quote_nu_field(name);
            assert!(
                quoted.starts_with('"') && quoted.ends_with('"'),
                "{name:?} must be quoted, got {quoted:?}"
            );
        }
        for safe in ["ok", "dry-run", "a_1", "_tag"] {
            assert_eq!(quote_nu_field(safe), safe);
        }
    }

    #[test]
    fn re_review_17_contains_pruning_and_integer_normalization() {
        // Blocker 2: Contradictory `contains` branches inside nullable array schemas prune
        // `"array"` cleanly in `oneOf` and `anyOf`, while preserving `minContains: 0` and
        // `minContains` without `contains`.
        for union_kw in ["oneOf", "anyOf"] {
            for dead_nullable_arr in [
                r#"{"type":["array","null"],"contains":false}"#,
                r#"{"type":["array","null"],"contains":{"type":"string"},"minContains":3,"maxContains":2}"#,
                r#"{"type":["array","null"],"contains":{"type":"string"},"minContains":3,"maxItems":2}"#,
                r#"{"type":["array","null"],"contains":{"type":"string"},"items":false}"#,
                r#"{"type":["array","null"],"contains":{"type":"object","required":["a"],"additionalProperties":false}}"#,
                r#"{"type":["array","null"],"contains":{"type":"array","contains":false}}"#,
                r#"{"type":["array","null"],"contains":{"oneOf":[false]}}"#,
                r#"{"type":["array","null"],"items":{"type":"integer"},"contains":{"type":"string"}}"#,
            ] {
                let s = format!(
                    r#"{{"{union_kw}":[{dead_nullable_arr},{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}]}}"#
                );
                let derived = shape(&s).unwrap_or_else(|e| panic!("{s}: {e}"));
                assert_eq!(derived.ty.0, "oneof<nothing, duration>", "{s}");
                assert_eq!(derived.conversions.len(), 1, "{s}");
                assert_eq!(derived.conversions[0].ty, "duration", "{s}");
            }
            // Non-nullable contradictory `contains` branch is pruned completely.
            let dead_only = format!(
                r#"{{"{union_kw}":[{{"type":"array","contains":false}},{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}]}}"#
            );
            let derived = shape(&dead_only).unwrap_or_else(|e| panic!("{dead_only}: {e}"));
            assert_eq!(derived.ty.0, "duration", "{dead_only}");

            // `minContains: 0` with `contains: false` IS satisfiable by `[]` and must NOT prune.
            let zero_min = format!(
                r#"{{"{union_kw}":[{{"type":["array","null"],"contains":false,"minContains":0}},{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}]}}"#
            );
            assert!(
                matches!(shape(&zero_min), Err(Error::ConvertedInUnion { .. })),
                "minContains: 0 must not be pruned: {zero_min}"
            );

            // `minContains` / `maxContains` without `contains` are ignored per JSON Schema 2020-12.
            let no_contains = format!(
                r#"{{"{union_kw}":[{{"type":["array","null"],"minContains":3,"maxContains":1,"maxItems":2}},{{"type":"integer","x-nu":{{"type":"duration","unit":"ms"}}}}]}}"#
            );
            assert!(
                matches!(shape(&no_contains), Err(Error::ConvertedInUnion { .. })),
                "minContains without contains must not be pruned: {no_contains}"
            );
        }

        // Blocker 3: Standalone/container `type: "integer"` emits `int` with `"int"` normalization,
        // while undiscriminated unions widen to `number` without `ConvertedInUnion`.
        let scalar_int = shape(r#"{"type":"integer"}"#).unwrap();
        assert_eq!(scalar_int.ty.0, "int");
        assert_eq!(scalar_int.conversions.len(), 1);
        assert_eq!(scalar_int.conversions[0].ty, "int");

        let uneval_int =
            shape(r#"{"type":"array","unevaluatedItems":{"type":"integer"}}"#).unwrap();
        assert_eq!(uneval_int.ty.0, "list<int>");
        assert_eq!(uneval_int.conversions.len(), 1);
        assert_eq!(uneval_int.conversions[0].ty, "int");
        assert_eq!(
            uneval_int.conversions[0].steps,
            vec![Step::Each { from: 0 }]
        );

        let uneval_props_int =
            shape(r#"{"type":"object","unevaluatedProperties":{"type":"integer"}}"#).unwrap();
        assert_eq!(uneval_props_int.ty.0, "record");
        assert_eq!(uneval_props_int.conversions.len(), 1);
        assert_eq!(uneval_props_int.conversions[0].ty, "int");

        let union_int_str = shape(r#"{"oneOf":[{"type":"integer"},{"type":"string"}]}"#).unwrap();
        assert_eq!(union_int_str.ty.0, "oneof<number, string>");
        assert!(union_int_str.conversions.is_empty());

        let union_list_int_str =
            shape(r#"{"oneOf":[{"type":"array","items":{"type":"integer"}},{"type":"string"}]}"#)
                .unwrap();
        assert_eq!(union_list_int_str.ty.0, "oneof<list<number>, string>");
        assert!(union_list_int_str.conversions.is_empty());
    }
}
