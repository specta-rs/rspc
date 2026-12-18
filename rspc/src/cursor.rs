//! Declarative pagination cursors validated against directional Serde shapes.

use std::{
    collections::{BTreeMap, HashSet},
    marker::PhantomData,
    sync::Arc,
};

use rspc_procedure::freshness::CursorStepper;
use serde_json::{Value, json};
use specta::{
    Types as SpectaTypes,
    datatype::{DataType, Field, Fields, NamedReference, NamedReferenceType, Reference},
};
use specta_serde::Phase;

use crate::{manifest::canonical_datatype_value, serde_format::resolve_serde_types};

const INPUT_MARK: &str = "rspc:cursor:input";
const NEXT_MARK: &str = "rspc:cursor:next";
const PREV_MARK: &str = "rspc:cursor:previous";

/// How the client represents the initial (first-page) cursor value on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorInitial {
    Null,
    Omit,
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
    pub field: String,
    pub next: Vec<String>,
    pub previous: Option<Vec<String>>,
    pub initial: CursorInitial,
    pub next_optional: bool,
}

impl ResolvedCursor {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "field": self.field,
            "next": self.next,
            "initial": self.initial.as_str(),
            "nextOptional": self.next_optional,
        });
        if let Some(prev) = &self.previous {
            obj["previous"] = json!(prev);
        }
        obj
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
pub struct CursorBuilder(String);

impl CursorBuilder {
    /// Specify the output wire field (or nested path like `["pageInfo", "endCursor"]`) for the next cursor.
    pub fn next(self, path: impl CursorPath) -> Cursor {
        Cursor {
            field: self.0,
            next: path.into_segments(),
            previous: None,
        }
    }
}

/// Wire-name cursor descriptor for `.paginated(...)`, validated during `Router::compile()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    field: String,
    next: Vec<String>,
    previous: Option<Vec<String>>,
}

impl Cursor {
    pub fn field(name: impl Into<String>) -> CursorBuilder {
        CursorBuilder(name.into())
    }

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
        _: for<'a> fn(&'a I) -> &'a Option<C>,
        _: for<'a> fn(&'a O) -> &'a Option<C>,
        _: Option<for<'a> fn(&'a O) -> &'a Option<C>>,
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

/// Compile-time-verified cursor descriptor for `.cursor(...)` with automatic Serde rename resolution.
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

pub(crate) fn resolve_cursor(
    pending: &PendingCursor,
    raw_input: &DataType,
    raw_output: &DataType,
    types: &SpectaTypes,
) -> Result<ResolvedCursor, String> {
    let mut working = types.clone();
    let mut de_input = raw_input.clone();
    let mut ser_output = raw_output.clone();

    if let PendingCursor::RustFields {
        input,
        next,
        previous,
    } = pending
    {
        for (dt, name, mark, label) in [
            (&mut de_input, *input, INPUT_MARK, "input cursor"),
            (&mut ser_output, *next, NEXT_MARK, "output cursor"),
        ] {
            if !mark_rust_field(dt, &mut working, name, mark) {
                return Err(format!(
                    "{label} field '{name}' was not found as a named struct field (use Cursor::field(...) or .next_page(...) for flattened/custom inputs)"
                ));
            }
        }
        if let Some(prev) = previous
            && !mark_rust_field(&mut ser_output, &mut working, prev, PREV_MARK)
        {
            return Err(format!(
                "output previous-cursor field '{prev}' was not found as a named struct field"
            ));
        }
    } else if let PendingCursor::WirePaths {
        field,
        next,
        previous,
    } = pending
        && (field.is_empty()
            || std::iter::once(next)
                .chain(previous.iter())
                .any(|p| p.is_empty() || p.iter().any(String::is_empty)))
    {
        return Err("cursor input field and output path segments must not be empty".into());
    }

    let resolved = resolve_serde_types(working, |visit| {
        visit(&mut de_input, Phase::Deserialize);
        visit(&mut ser_output, Phase::Serialize);
    })
    .map_err(|e| format!("failed to resolve directional Serde shapes for cursor: {e}"))?;

    let in_fields = collect_object_fields(&de_input, &resolved).ok_or_else(|| {
        "declarative pagination requires a struct/object input; use .next_page(...) for custom inputs".to_owned()
    })?;

    let (input_wire, input_field, next_wire, next_field, prev_resolved) = match pending {
        PendingCursor::RustFields {
            input,
            next,
            previous,
        } => {
            let out_fields = collect_object_fields(&ser_output, &resolved).ok_or_else(|| {
                "declarative pagination requires a struct/object output; use .next_page(...) for custom outputs".to_owned()
            })?;
            let (in_w, in_f) = find_marked_field(&in_fields, INPUT_MARK).ok_or_else(|| {
                format!("input cursor field '{input}' is not deserialized on the wire")
            })?;
            let (nx_w, nx_f) = find_marked_field(&out_fields, NEXT_MARK).ok_or_else(|| {
                format!("output cursor field '{next}' is not serialized on the wire")
            })?;
            let pr = previous
                .map(|p| {
                    find_marked_field(&out_fields, PREV_MARK)
                        .map(|(w, f)| (vec![w], f))
                        .ok_or_else(|| {
                            format!(
                                "output previous-cursor field '{p}' is not serialized on the wire"
                            )
                        })
                })
                .transpose()?;
            (in_w, in_f, vec![nx_w], nx_f, pr)
        }
        PendingCursor::WirePaths {
            field,
            next,
            previous,
        } => {
            let in_f = in_fields
                .get(field)
                .ok_or_else(|| missing_field_error("input", field, &in_fields))?;
            let nx_f = lookup_output_path(&ser_output, next, &resolved, "next")?;
            let pr = previous
                .as_ref()
                .map(|p| {
                    Ok::<_, String>((
                        p.clone(),
                        lookup_output_path(&ser_output, p, &resolved, "previous")?,
                    ))
                })
                .transpose()?;
            (field.clone(), *in_f, next.clone(), nx_f, pr)
        }
    };

    let input_ty = input_field
        .ty
        .as_ref()
        .ok_or_else(|| format!("input cursor field '{input_wire}' is skipped on the wire"))?;
    let input_canon = canonical_datatype_value(unwrap_nullable(input_ty), &resolved);

    for (label, wire, field) in std::iter::once(("output", next_wire.as_slice(), next_field)).chain(
        prev_resolved
            .as_ref()
            .map(|(w, f)| ("output previous", w.as_slice(), *f)),
    ) {
        validate_output_cursor(label, wire, field, &input_canon, &input_wire, &resolved)?;
    }
    let previous = prev_resolved.map(|(w, _)| w);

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

fn validate_output_cursor(
    label: &str,
    wire: &[String],
    field: &Field,
    input_canon: &Value,
    input_wire: &str,
    types: &SpectaTypes,
) -> Result<(), String> {
    let joined = wire.join(".");
    let ty = field
        .ty
        .as_ref()
        .ok_or_else(|| format!("{label} cursor field '{joined}' is skipped on the wire"))?;
    if !matches!(ty, DataType::Nullable(_)) && !field.optional {
        return Err(format!(
            "{label} cursor field '{joined}' must be nullable (Option<T>) or optional so pagination can terminate"
        ));
    }
    if canonical_datatype_value(unwrap_nullable(ty), types) != *input_canon {
        return Err(format!(
            "cursor type mismatch between input field '{input_wire}' and {label} field '{joined}'"
        ));
    }
    Ok(())
}

fn unwrap_nullable(dt: &DataType) -> &DataType {
    match dt {
        DataType::Nullable(inner) => inner,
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
        DataType::Struct(s) => match &mut s.fields {
            Fields::Named(n) => n
                .fields
                .iter_mut()
                .find(|(k, f)| k == target && f.ty.is_some())
                .is_some_and(|(_, f)| {
                    f.attributes.insert(marker, true);
                    true
                }),
            _ => false,
        },
        DataType::Reference(Reference::Named(r)) => match &mut r.inner {
            NamedReferenceType::Inline { dt: inner, .. } => {
                mark_rust_field(inner, types, target, marker)
            }
            NamedReferenceType::Reference { .. } => {
                let key = r.with_generics(Vec::new());
                let Some(mut cloned) = types.get(&key).and_then(|n| n.ty.clone()) else {
                    return false;
                };
                if !mark_rust_field(&mut cloned, types, target, marker) {
                    return false;
                }
                if let Some(ndt) = types.get_mut(&key) {
                    ndt.ty = Some(cloned);
                }
                true
            }
            NamedReferenceType::Recursive(_) => false,
        },
        _ => false,
    }
}

fn find_marked_field<'a>(
    fields: &BTreeMap<String, &'a Field>,
    marker: &str,
) -> Option<(String, &'a Field)> {
    let mut matches = fields
        .iter()
        .filter(|(_, f)| f.attributes.get_as::<bool>(marker) == Some(&true));
    let (name, field) = matches.next()?;
    matches.next().is_none().then(|| (name.clone(), *field))
}

fn collect_object_fields<'a>(
    dt: &'a DataType,
    types: &'a SpectaTypes,
) -> Option<BTreeMap<String, &'a Field>> {
    let mut out = BTreeMap::new();
    let mut visiting = HashSet::new();
    collect_fields(dt, types, &mut visiting, &mut out).then_some(out)
}

fn collect_fields<'a>(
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
                if field.attributes.get_as::<bool>("serde:field:flatten") == Some(&true) {
                    if !collect_fields(ty, types, visiting, out) {
                        return false;
                    }
                } else {
                    out.insert(name.as_ref().to_owned(), field);
                }
            }
            true
        }
        DataType::Intersection(parts) => {
            !parts.is_empty()
                && parts
                    .iter()
                    .all(|p| collect_fields(p, types, visiting, out))
        }
        DataType::Reference(Reference::Named(r)) => match &r.inner {
            NamedReferenceType::Inline { dt: inner, .. } => {
                collect_fields(inner, types, visiting, out)
            }
            NamedReferenceType::Reference { .. } => {
                let key = r.with_generics(Vec::new());
                if !visiting.insert(key.clone()) {
                    return false;
                }
                let ok = types
                    .get(&key)
                    .and_then(|n| n.ty.as_ref())
                    .is_some_and(|inner| collect_fields(inner, types, visiting, out));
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
    let mut cur = root;
    for (idx, seg) in path.iter().enumerate() {
        let obj = if idx > 0 { unwrap_nullable(cur) } else { cur };
        let fields = collect_object_fields(obj, types).ok_or_else(|| {
            if idx == 0 {
                "declarative pagination requires a struct/object output; use .next_page(...) for custom outputs".to_owned()
            } else {
                format!(
                    "output {role} cursor path '{}' could not descend into '{}'",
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
        cur = field.ty.as_ref().ok_or_else(|| {
            format!("output {role} cursor segment '{seg}' is skipped on the wire")
        })?;
    }
    Err(format!("empty output {role} cursor path"))
}

fn missing_field_error(side: &str, req: &str, available: &BTreeMap<String, &Field>) -> String {
    let norm = |s: &str| {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect::<String>()
    };
    let names: Vec<&str> = available.keys().map(String::as_str).collect();
    let req_norm = norm(req);
    let hint = names
        .iter()
        .find(|c| norm(c) == req_norm)
        .map(|s| format!("; did you mean '{s}'?"))
        .unwrap_or_default();
    format!(
        "no {side} wire field '{req}'{hint} (available wire fields: [{}])",
        names.join(", ")
    )
}

/// Build a JSON-level cursor stepper for 1-RTT infinite SFM (no reverse serde traits required).
pub(crate) fn build_json_cursor_stepper(resolved: &ResolvedCursor) -> CursorStepper {
    let (field, next, next_optional) = (
        resolved.field.clone(),
        resolved.next.clone(),
        resolved.next_optional,
    );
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
            let Some(obj) = cur.as_object() else {
                return if idx > 0 && cur.is_null() {
                    Ok(None)
                } else {
                    Err(format!(
                        "cursor output path '{}' is not a JSON object",
                        next[..idx].join(".")
                    ))
                };
            };
            match obj.get(seg) {
                Some(v) => cur = v,
                None if (idx + 1 == next.len() && next_optional) || idx > 0 => return Ok(None),
                None => return Err(format!("missing cursor output field '{}'", next.join("."))),
            }
        }
        if cur.is_null() {
            return Ok(None);
        }
        if input_obj
            .get(&field)
            .is_some_and(|prev| !prev.is_null() && prev == cur)
        {
            return Err(format!("pagination cursor '{field}' did not advance"));
        }
        input_obj.insert(field.clone(), cur.clone());
        serde_json::to_string(&input_val)
            .map(Some)
            .map_err(|e| format!("failed to serialize next page input: {e}"))
    })
}
