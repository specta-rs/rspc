//! Declarative pagination cursors validated against directional Serde shapes.

use std::{
    collections::{BTreeMap, HashSet},
    marker::PhantomData,
    sync::Arc,
};

use rspc_procedure::freshness::CursorStepper;
use serde_json::Value;
use specta::{
    Types as SpectaTypes,
    datatype::{DataType, Field, Fields, NamedReference, NamedReferenceType, Reference},
};
use specta_serde::Phase;

use crate::{manifest::canonical_datatype_value, serde_format::resolve_serde_types};

const CURSOR_INPUT_MARKER: &str = "rspc:cursor:input";
const CURSOR_NEXT_MARKER: &str = "rspc:cursor:next";
const CURSOR_PREV_MARKER: &str = "rspc:cursor:previous";

/// How the client represents the initial (first-page) cursor value on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorInitial {
    /// Input cursor accepts explicit JSON `null` (`cursor: T | null` or `cursor?: T | null`).
    Null,
    /// Input cursor is omitted on the first page (`cursor?: T`, non-nullable optional).
    Omit,
    /// Input cursor is required and non-nullable; caller must supply `initialPageParam`.
    Required,
}

impl CursorInitial {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Omit => "omit",
            Self::Required => "required",
        }
    }
}

/// Validated, Serde-resolved wire cursor contract for a paginated query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCursor {
    /// Top-level wire field name in the query's Deserialize input object.
    pub field: String,
    /// Wire path segments in the query's Serialize output object holding the next cursor.
    pub next: Vec<String>,
    /// Optional wire path segments in the query's Serialize output object holding the previous cursor.
    pub previous: Option<Vec<String>>,
    /// Wire representation for the initial page parameter.
    pub initial: CursorInitial,
    /// Whether the `next` field may be omitted on the wire (e.g. `skip_serializing_if`).
    pub next_optional: bool,
}

impl ResolvedCursor {
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("field".into(), Value::String(self.field.clone()));
        map.insert(
            "next".into(),
            Value::Array(self.next.iter().cloned().map(Value::String).collect()),
        );
        if let Some(prev) = &self.previous {
            map.insert(
                "previous".into(),
                Value::Array(prev.iter().cloned().map(Value::String).collect()),
            );
        }
        map.insert(
            "initial".into(),
            Value::String(self.initial.as_str().to_owned()),
        );
        map.insert("nextOptional".into(), Value::Bool(self.next_optional));
        Value::Object(map)
    }
}

/// Field path accepted by [`CursorBuilder::next`] and [`Cursor::previous`].
pub trait CursorPath {
    fn into_segments(self) -> Vec<String>;
}

impl CursorPath for &'static str {
    fn into_segments(self) -> Vec<String> {
        vec![self.to_owned()]
    }
}

impl CursorPath for String {
    fn into_segments(self) -> Vec<String> {
        vec![self]
    }
}

impl<const N: usize> CursorPath for [&'static str; N] {
    fn into_segments(self) -> Vec<String> {
        self.into_iter().map(str::to_owned).collect()
    }
}

impl CursorPath for &'static [&'static str] {
    fn into_segments(self) -> Vec<String> {
        self.iter().map(|s| (*s).to_owned()).collect()
    }
}

impl CursorPath for Vec<String> {
    fn into_segments(self) -> Vec<String> {
        self
    }
}

/// Intermediate builder returned by [`Cursor::field`].
#[derive(Clone, Debug)]
pub struct CursorBuilder {
    field: String,
}

impl CursorBuilder {
    /// Specify the output wire field (or nested path like `["pageInfo", "endCursor"]`)
    /// containing the next-page cursor.
    pub fn next(self, path: impl CursorPath) -> Cursor {
        Cursor {
            field: self.field,
            next: path.into_segments(),
            previous: None,
        }
    }
}

/// Declarative wire-name cursor descriptor for [`crate::Query::paginated`] / [`crate::Route::paginated`].
///
/// Field names match the post-Serde wire shape (as emitted in TypeScript bindings) and are
/// validated during [`crate::Router::compile`] / [`crate::Router::build`].
///
/// For compile-time Rust field verification with automatic Serde rename resolution, use
/// [`crate::cursor!`] instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    field: String,
    next: Vec<String>,
    previous: Option<Vec<String>>,
}

impl Cursor {
    /// Start a wire-name cursor descriptor naming the input cursor field.
    pub fn field(name: impl Into<String>) -> CursorBuilder {
        CursorBuilder { field: name.into() }
    }

    /// Also declare the output wire field (or nested path) holding the previous-page cursor
    /// for bidirectional pagination (`getPreviousPageParam`).
    pub fn previous(mut self, path: impl CursorPath) -> Self {
        self.previous = Some(path.into_segments());
        self
    }

    pub(crate) fn into_pending(self) -> PendingCursor {
        PendingCursor::WirePaths {
            field: self.field,
            next: self.next,
            previous: self.previous,
        }
    }
}

/// Compile-time checked cursor descriptor produced by [`crate::cursor!`].
///
/// Rust verifies that `I` and `O` have the named fields with matching `Option<C>` cursor types,
/// and [`crate::Router::compile`] automatically resolves Serde renames (`rename`, `rename_all`,
/// directional renames) to the exact wire names.
pub struct TypedCursor<I, O, C> {
    input_field: &'static str,
    next_field: &'static str,
    previous_field: Option<&'static str>,
    _marker: PhantomData<fn(&I, &O) -> Option<C>>,
}

impl<I, O, C> Clone for TypedCursor<I, O, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<I, O, C> Copy for TypedCursor<I, O, C> {}

impl<I, O, C> TypedCursor<I, O, C> {
    #[doc(hidden)]
    pub const fn __new(
        input_field: &'static str,
        next_field: &'static str,
        previous_field: Option<&'static str>,
        _check_input: for<'a> fn(&'a I) -> &'a Option<C>,
        _check_next: for<'a> fn(&'a O) -> &'a Option<C>,
        _check_prev: Option<for<'a> fn(&'a O) -> &'a Option<C>>,
    ) -> Self {
        Self {
            input_field,
            next_field,
            previous_field,
            _marker: PhantomData,
        }
    }

    pub(crate) fn into_pending(self) -> PendingCursor {
        PendingCursor::RustFields {
            input: self.input_field,
            next: self.next_field,
            previous: self.previous_field,
        }
    }
}

/// Construct a compile-time-verified cursor descriptor for `.cursor(...)`.
///
/// Rust verifies that the input struct has `Option<C>` at the input field and the output struct
/// has `Option<C>` at the next (and optional previous) field with the exact same cursor type `C`.
/// Serde renames (`#[serde(rename = ...)]`, `#[serde(rename_all = "camelCase")]`, directional
/// renames) are resolved automatically during [`crate::Router::compile`].
///
/// ```ignore
/// query(list_posts).cursor(rspc::cursor!(cursor => next_cursor))
/// query(list_posts).cursor(rspc::cursor!(cursor => next_cursor, prev_cursor))
/// ```
#[macro_export]
macro_rules! cursor {
    ($input:ident => $next:ident) => {
        $crate::TypedCursor::__new(
            stringify!($input),
            stringify!($next),
            ::core::option::Option::None,
            |i| &i.$input,
            |o| &o.$next,
            ::core::option::Option::None,
        )
    };
    ($input:ident => $next:ident, $prev:ident) => {
        $crate::TypedCursor::__new(
            stringify!($input),
            stringify!($next),
            ::core::option::Option::Some(stringify!($prev)),
            |i| &i.$input,
            |o| &o.$next,
            ::core::option::Option::Some(|o| &o.$prev),
        )
    };
}

#[derive(Clone, Debug)]
pub(crate) enum PendingCursor {
    RustFields {
        input: &'static str,
        next: &'static str,
        previous: Option<&'static str>,
    },
    WirePaths {
        field: String,
        next: Vec<String>,
        previous: Option<Vec<String>>,
    },
}

/// Validate and resolve a procedure's [`PendingCursor`] against its directional Serde shapes.
pub(crate) fn resolve_cursor(
    pending: &PendingCursor,
    raw_input: &DataType,
    raw_output: &DataType,
    types: &SpectaTypes,
) -> Result<ResolvedCursor, String> {
    match pending {
        PendingCursor::RustFields {
            input,
            next,
            previous,
        } => resolve_rust_fields(input, next, *previous, raw_input, raw_output, types),
        PendingCursor::WirePaths {
            field,
            next,
            previous,
        } => resolve_wire_paths(
            field,
            next,
            previous.as_deref(),
            raw_input,
            raw_output,
            types,
        ),
    }
}

fn resolve_rust_fields(
    input_name: &str,
    next_name: &str,
    prev_name: Option<&str>,
    raw_input: &DataType,
    raw_output: &DataType,
    types: &SpectaTypes,
) -> Result<ResolvedCursor, String> {
    let mut working = types.clone();
    let mut de_input = raw_input.clone();
    let mut ser_output = raw_output.clone();

    if !mark_rust_field(&mut de_input, &mut working, input_name, CURSOR_INPUT_MARKER) {
        return Err(format!(
            "input cursor field '{input_name}' was not found as a named struct field in the Specta definition (skipped or flattened fields must use Cursor::field(...) or .next_page(...))"
        ));
    }
    if !mark_rust_field(&mut ser_output, &mut working, next_name, CURSOR_NEXT_MARKER) {
        return Err(format!(
            "output cursor field '{next_name}' was not found as a named struct field in the Specta definition"
        ));
    }
    if let Some(prev) = prev_name
        && !mark_rust_field(&mut ser_output, &mut working, prev, CURSOR_PREV_MARKER)
    {
        return Err(format!(
            "output previous-cursor field '{prev}' was not found as a named struct field in the Specta definition"
        ));
    }

    let resolved_types = resolve_serde_types(working, |visit| {
        visit(&mut de_input, Phase::Deserialize);
        visit(&mut ser_output, Phase::Serialize);
    })
    .map_err(|err| format!("failed to resolve directional Serde shapes for cursor: {err}"))?;

    let input_fields = collect_object_fields(&de_input, &resolved_types).ok_or_else(|| {
        "declarative pagination requires a struct/object input; use .next_page(...) for custom inputs".to_owned()
    })?;
    let output_fields = collect_object_fields(&ser_output, &resolved_types).ok_or_else(|| {
        "declarative pagination requires a struct/object output; use .next_page(...) for custom outputs".to_owned()
    })?;

    let (input_wire, input_field) =
        find_marked_field(&input_fields, CURSOR_INPUT_MARKER).ok_or_else(|| {
            format!(
                "input cursor field '{input_name}' is not deserialized on the wire (check #[serde(skip_deserializing)] or flattening)"
            )
        })?;
    let (next_wire, next_field) =
        find_marked_field(&output_fields, CURSOR_NEXT_MARKER).ok_or_else(|| {
            format!(
                "output cursor field '{next_name}' is not serialized on the wire (check #[serde(skip_serializing)] or flattening)"
            )
        })?;
    let prev_resolved = match prev_name {
        Some(prev) => {
            let (wire, field) =
                find_marked_field(&output_fields, CURSOR_PREV_MARKER).ok_or_else(|| {
                    format!(
                        "output previous-cursor field '{prev}' is not serialized on the wire (check #[serde(skip_serializing)] or flattening)"
                    )
                })?;
            Some((vec![wire], field))
        }
        None => None,
    };

    finalize_cursor(
        input_wire,
        input_field,
        vec![next_wire],
        next_field,
        prev_resolved,
        &resolved_types,
    )
}

fn resolve_wire_paths(
    field_name: &str,
    next_path: &[String],
    prev_path: Option<&[String]>,
    raw_input: &DataType,
    raw_output: &DataType,
    types: &SpectaTypes,
) -> Result<ResolvedCursor, String> {
    if field_name.is_empty() {
        return Err("cursor input field name must not be empty".to_owned());
    }
    if next_path.is_empty() || next_path.iter().any(String::is_empty) {
        return Err("cursor next path must have at least one non-empty segment".to_owned());
    }
    if let Some(prev) = prev_path
        && (prev.is_empty() || prev.iter().any(String::is_empty))
    {
        return Err("cursor previous path must have at least one non-empty segment".to_owned());
    }

    let mut de_input = raw_input.clone();
    let mut ser_output = raw_output.clone();
    let resolved_types = resolve_serde_types(types.clone(), |visit| {
        visit(&mut de_input, Phase::Deserialize);
        visit(&mut ser_output, Phase::Serialize);
    })
    .map_err(|err| format!("failed to resolve directional Serde shapes for cursor: {err}"))?;

    let input_fields = collect_object_fields(&de_input, &resolved_types).ok_or_else(|| {
        "declarative pagination requires a struct/object input; use .next_page(...) for custom inputs".to_owned()
    })?;
    let input_field = input_fields
        .get(field_name)
        .ok_or_else(|| missing_field_error("input", field_name, &input_fields))?;

    let next_field = lookup_output_path(&ser_output, next_path, &resolved_types, "next")?;
    let prev_resolved = match prev_path {
        Some(prev) => Some((
            prev.to_vec(),
            lookup_output_path(&ser_output, prev, &resolved_types, "previous")?,
        )),
        None => None,
    };

    finalize_cursor(
        field_name.to_owned(),
        input_field,
        next_path.to_vec(),
        next_field,
        prev_resolved,
        &resolved_types,
    )
}

fn finalize_cursor(
    input_wire: String,
    input_field: &Field,
    next_wire: Vec<String>,
    next_field: &Field,
    prev_resolved: Option<(Vec<String>, &Field)>,
    types: &SpectaTypes,
) -> Result<ResolvedCursor, String> {
    let input_ty = input_field
        .ty
        .as_ref()
        .ok_or_else(|| format!("input cursor field '{input_wire}' is skipped on the wire"))?;
    let next_ty = next_field.ty.as_ref().ok_or_else(|| {
        format!(
            "output cursor field '{}' is skipped on the wire",
            next_wire.join(".")
        )
    })?;

    let next_nullable = matches!(next_ty, DataType::Nullable(_));
    if !next_nullable && !next_field.optional {
        return Err(format!(
            "output cursor field '{}' must be nullable (Option<T>) or optional so pagination can terminate",
            next_wire.join(".")
        ));
    }

    let input_inner = unwrap_nullable(input_ty);
    let next_inner = unwrap_nullable(next_ty);
    let input_canon = canonical_datatype_value(input_inner, types);
    let next_canon = canonical_datatype_value(next_inner, types);
    if input_canon != next_canon {
        return Err(format!(
            "cursor type mismatch between input field '{input_wire}' and output field '{}'",
            next_wire.join(".")
        ));
    }

    let previous = if let Some((prev_wire, prev_field)) = prev_resolved {
        let prev_ty = prev_field.ty.as_ref().ok_or_else(|| {
            format!(
                "output previous-cursor field '{}' is skipped on the wire",
                prev_wire.join(".")
            )
        })?;
        let prev_nullable = matches!(prev_ty, DataType::Nullable(_));
        if !prev_nullable && !prev_field.optional {
            return Err(format!(
                "output previous-cursor field '{}' must be nullable (Option<T>) or optional",
                prev_wire.join(".")
            ));
        }
        let prev_canon = canonical_datatype_value(unwrap_nullable(prev_ty), types);
        if input_canon != prev_canon {
            return Err(format!(
                "cursor type mismatch between input field '{input_wire}' and output previous field '{}'",
                prev_wire.join(".")
            ));
        }
        Some(prev_wire)
    } else {
        None
    };

    let initial = if matches!(input_ty, DataType::Nullable(_)) {
        CursorInitial::Null
    } else if input_field.optional {
        CursorInitial::Omit
    } else {
        CursorInitial::Required
    };

    Ok(ResolvedCursor {
        field: input_wire,
        next: next_wire,
        previous,
        initial,
        next_optional: next_field.optional,
    })
}

fn unwrap_nullable(dt: &DataType) -> &DataType {
    match dt {
        DataType::Nullable(inner) => inner.as_ref(),
        other => other,
    }
}

fn mark_rust_field(
    dt: &mut DataType,
    types: &mut SpectaTypes,
    target: &str,
    marker: &'static str,
) -> bool {
    match dt {
        DataType::Struct(s) => {
            if let Fields::Named(named) = &mut s.fields {
                for (name, field) in &mut named.fields {
                    if name == target && field.ty.is_some() {
                        field.attributes.insert(marker, true);
                        return true;
                    }
                }
            }
            false
        }
        DataType::Reference(Reference::Named(r)) => match &mut r.inner {
            NamedReferenceType::Inline { dt: inner, .. } => {
                mark_rust_field(inner, types, target, marker)
            }
            NamedReferenceType::Reference { .. } => {
                let key = r.with_generics(Vec::new());
                let Some(mut cloned_ty) = types.get(&key).and_then(|ndt| ndt.ty.clone()) else {
                    return false;
                };
                if !mark_rust_field(&mut cloned_ty, types, target, marker) {
                    return false;
                }
                if let Some(ndt) = types.get_mut(&key) {
                    ndt.ty = Some(cloned_ty);
                }
                true
            }
            NamedReferenceType::Recursive(_) => false,
        },
        _ => false,
    }
}

fn find_marked_field<'a>(
    fields: &'a BTreeMap<String, &'a Field>,
    marker: &str,
) -> Option<(String, &'a Field)> {
    let mut matches = fields
        .iter()
        .filter(|(_, field)| field.attributes.get_as::<bool>(marker) == Some(&true));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((first.0.clone(), *first.1))
}

fn collect_object_fields<'a>(
    dt: &'a DataType,
    types: &'a SpectaTypes,
) -> Option<BTreeMap<String, &'a Field>> {
    let mut out = BTreeMap::new();
    let mut visiting = HashSet::new();
    if collect_object_fields_inner(dt, types, &mut visiting, &mut out) {
        Some(out)
    } else {
        None
    }
}

fn collect_object_fields_inner<'a>(
    dt: &'a DataType,
    types: &'a SpectaTypes,
    visiting: &mut HashSet<NamedReference>,
    out: &mut BTreeMap<String, &'a Field>,
) -> bool {
    match dt {
        DataType::Struct(s) => {
            let Fields::Named(named) = &s.fields else {
                return false;
            };
            for (name, field) in &named.fields {
                let Some(ty) = &field.ty else { continue };
                let is_flatten = field
                    .attributes
                    .get_as::<bool>("serde:field:flatten")
                    .copied()
                    .unwrap_or(false);
                if is_flatten {
                    if !collect_object_fields_inner(ty, types, visiting, out) {
                        return false;
                    }
                } else {
                    out.insert(name.as_ref().to_owned(), field);
                }
            }
            true
        }
        DataType::Intersection(parts) => {
            let mut any = false;
            for part in parts {
                if !collect_object_fields_inner(part, types, visiting, out) {
                    return false;
                }
                any = true;
            }
            any
        }
        DataType::Reference(Reference::Named(r)) => match &r.inner {
            NamedReferenceType::Inline { dt: inner, .. } => {
                collect_object_fields_inner(inner, types, visiting, out)
            }
            NamedReferenceType::Reference { .. } => {
                let key = r.with_generics(Vec::new());
                if !visiting.insert(key.clone()) {
                    return false;
                }
                let ok = types
                    .get(&key)
                    .and_then(|ndt| ndt.ty.as_ref())
                    .is_some_and(|inner| collect_object_fields_inner(inner, types, visiting, out));
                visiting.remove(&key);
                ok
            }
            NamedReferenceType::Recursive(_) => false,
        },
        _ => false,
    }
}

fn lookup_output_path<'a>(
    root: &'a DataType,
    path: &[String],
    types: &'a SpectaTypes,
    role: &str,
) -> Result<&'a Field, String> {
    let mut current = root;
    for (idx, seg) in path.iter().enumerate() {
        let obj_ty = if idx > 0 {
            unwrap_nullable(current)
        } else {
            current
        };
        let fields = collect_object_fields(obj_ty, types).ok_or_else(|| {
            if idx == 0 {
                "declarative pagination requires a struct/object output; use .next_page(...) for custom outputs".to_owned()
            } else {
                format!(
                    "output {role} cursor path '{}' could not descend into '{}' because it is not an object",
                    path.join("."),
                    path[..idx].join(".")
                )
            }
        })?;
        let field = fields
            .get(seg)
            .ok_or_else(|| missing_field_error(&format!("output ({role})"), seg, &fields))?;
        if idx + 1 == path.len() {
            return Ok(field);
        }
        current = field.ty.as_ref().ok_or_else(|| {
            format!(
                "output {role} cursor segment '{}' in '{}' is skipped on the wire",
                seg,
                path.join(".")
            )
        })?;
    }
    Err(format!("empty output {role} cursor path"))
}

fn missing_field_error(
    side: &str,
    requested: &str,
    available: &BTreeMap<String, &Field>,
) -> String {
    let names: Vec<&str> = available.keys().map(String::as_str).collect();
    let norm = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect::<String>()
    };
    let req_norm = norm(requested);
    let suggestion = names
        .iter()
        .copied()
        .find(|cand| norm(cand) == req_norm)
        .map(|s| format!("; did you mean '{s}'?"))
        .unwrap_or_default();
    format!(
        "no {side} wire field '{requested}'{suggestion} (available wire fields: [{}])",
        names.join(", ")
    )
}

/// Build a JSON-level server-side cursor stepper for 1-RTT infinite SFM.
///
/// Operates directly on wire JSON objects, so input types only require `Deserialize`
/// and output types only require `Serialize`.
pub(crate) fn build_json_cursor_stepper(resolved: &ResolvedCursor) -> CursorStepper {
    let field = resolved.field.clone();
    let next = resolved.next.clone();
    let next_optional = resolved.next_optional;

    Arc::new(move |input_json: &str, output_json: &str| {
        let mut input_val: Value =
            serde_json::from_str(input_json).map_err(|e| format!("invalid cursor input: {e}"))?;
        let output_val: Value =
            serde_json::from_str(output_json).map_err(|e| format!("invalid cursor output: {e}"))?;

        let input_obj = input_val
            .as_object_mut()
            .ok_or_else(|| "cursor input is not a JSON object".to_owned())?;

        let mut cur = &output_val;
        for (idx, seg) in next.iter().enumerate() {
            let obj = match cur.as_object() {
                Some(obj) => obj,
                None if idx > 0 && cur.is_null() => return Ok(None),
                None => {
                    return Err(format!(
                        "cursor output path '{}' is not a JSON object",
                        next[..idx].join(".")
                    ));
                }
            };
            match obj.get(seg) {
                Some(v) => cur = v,
                None if idx + 1 == next.len() && next_optional => return Ok(None),
                None if idx > 0 => return Ok(None),
                None => {
                    return Err(format!("missing cursor output field '{}'", next.join(".")));
                }
            }
        }

        if cur.is_null() {
            return Ok(None);
        }

        if let Some(prev) = input_obj.get(&field)
            && !prev.is_null()
            && prev == cur
        {
            return Err(format!(
                "pagination cursor '{field}' did not advance (repeated cursor value)"
            ));
        }

        input_obj.insert(field.clone(), cur.clone());
        serde_json::to_string(&input_val)
            .map(Some)
            .map_err(|e| format!("failed to serialize next page input: {e}"))
    })
}
