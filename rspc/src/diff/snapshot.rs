//! Decode v1 once. Keep array indices and spelling of the canonical tags out of the rules.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::manifest::{CONTRACT_VERSION, contract_root, operation_digest};

pub(super) struct Snapshot<'a> {
    pub hash: String,
    pub operations: BTreeMap<Vec<String>, Operation<'a>>,
    pub http: Option<BTreeMap<String, Binding>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    http: BTreeMap<String, Binding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub header: String,
    pub scheme: String,
    pub sensitive: bool,
    pub route_only: bool,
    pub route_required: Option<bool>,
}

#[derive(PartialEq)]
pub(super) struct Operation<'a> {
    pub kind: &'a str,
    pub input: Ty<'a>,
    pub output: Ty<'a>,
    pub error: Ty<'a>,
    pub middleware: Vec<Ty<'a>>,
    pub context: BTreeMap<&'a str, (bool, bool)>,
    pub cursor: Option<Cursor>,
    pub defs: Vec<Ty<'a>>,
    pub resumable: bool,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct Cursor {
    marker: String,
    pub field: String,
    pub next: Vec<String>,
    pub previous: Option<Vec<String>>,
    pub initial: String,
    pub next_optional: bool,
}

#[derive(PartialEq)]
pub(super) enum Ty<'a> {
    Prim(&'a str),
    Null(Box<Self>),
    List(Box<Self>, Option<u64>, bool),
    Map(Box<Self>, Box<Self>),
    Tuple(Vec<Self>),
    Intersection(Vec<Self>),
    Struct(&'a str, Fields<'a>),
    Enum(&'a str, Vec<Variant<'a>>),
    Ref(usize, Vec<Self>),
    Generic(usize),
    Opaque(&'a str, &'a str),
    Unresolved(&'a str),
    Skipped,
}

#[derive(PartialEq)]
pub(super) struct Variant<'a> {
    pub name: &'a str,
    pub skip: bool,
    pub attrs: &'a str,
    pub fields: Fields<'a>,
}

#[derive(PartialEq)]
pub(super) enum Fields<'a> {
    Unit,
    Unnamed(Vec<Field<'a>>),
    Named(BTreeMap<&'a str, Field<'a>>),
}

#[derive(PartialEq)]
pub(super) struct Field<'a> {
    pub optional: bool,
    pub attrs: &'a str,
    pub ty: Ty<'a>,
}

type Result<T> = std::result::Result<T, String>;

fn array(value: &Value) -> Result<&[Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "expected an array".into())
}

fn record<'a, const N: usize>(value: &'a Value, name: &str) -> Result<&'a [Value; N]> {
    array(value)?
        .try_into()
        .map_err(|_| format!("invalid {name}"))
}

fn items<'a, T>(value: &'a Value, parse: impl Fn(&'a Value) -> Result<T>) -> Result<Vec<T>> {
    array(value)?.iter().map(parse).collect()
}

fn attrs(value: &Value) -> Result<&str> {
    if value.as_array().is_some_and(Vec::is_empty) {
        Ok("")
    } else {
        decode(value)
    }
}

fn decode<'a, T: Deserialize<'a>>(value: &'a Value) -> Result<T> {
    T::deserialize(value).map_err(|e| e.to_string())
}

pub(super) fn parse(value: &Value) -> Result<Snapshot<'_>> {
    let (rows, http) = match array(value)? {
        [version, rows] if version == CONTRACT_VERSION => (rows, None),
        [version, rows, meta] if version == CONTRACT_VERSION => {
            (rows, Some(decode::<Metadata>(meta)?.http))
        }
        _ => return Err(format!("expected a {CONTRACT_VERSION} snapshot")),
    };
    let mut operations = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    for row in array(rows)? {
        let [path, digest, body] = record(row, "[path, digest, operation]")?;
        let key: Vec<String> = decode(path)?;
        if key.is_empty() || !digest.is_string() || operations.contains_key(&key) {
            return Err(format!("invalid or duplicate operation row for {path}"));
        }
        let op = operation(path, body).map_err(|e| format!("operation {path}: {e}"))?;
        // Never skip comparison or report a stale hash based on a supplied digest.
        hashes.insert(key.clone(), operation_digest(body));
        operations.insert(key, op);
    }
    if let Some(bindings) = &http {
        for key in operations.values().flat_map(|op| op.context.keys()) {
            if !bindings.contains_key(*key) {
                return Err(format!("missing HTTP binding for {key}"));
            }
        }
        for (key, b) in bindings {
            if b.header.is_empty() || !matches!(b.scheme.as_str(), "header" | "bearer" | "api-key")
            {
                return Err(format!("invalid HTTP binding for {key}"));
            }
        }
    }
    Ok(Snapshot {
        hash: contract_root(hashes),
        operations,
        http,
    })
}

fn operation<'a>(path: &Value, value: &'a Value) -> Result<Operation<'a>> {
    let [
        tag,
        inner,
        kind,
        input,
        output,
        error,
        middleware,
        context,
        cursor,
        defs,
        tail @ ..,
    ] = array(value)?
    else {
        return Err("incomplete operation".into());
    };
    let kind: &str = decode(kind)?;
    if tag != "op" || inner != path || !matches!(kind, "query" | "subscription" | "mutation") {
        return Err("invalid operation tag, path or kind".into());
    }
    let resumable = match tail {
        [] => false,
        [flag] if flag == "resumable" && kind == "subscription" => true,
        _ => return Err("invalid operation flags".into()),
    };
    let mut keys = BTreeMap::new();
    for entry in array(context)? {
        let (key, required, sensitive) = decode(entry)?;
        if keys.insert(key, (required, sensitive)).is_some() {
            return Err(format!("duplicate context key {key}"));
        }
    }
    let cursor: Option<Cursor> = decode(cursor)?;
    if let Some(c) = &cursor
        && (kind != "query"
            || c.marker != "cursor"
            || c.next.is_empty()
            || c.previous.as_ref().is_some_and(Vec::is_empty)
            || !matches!(c.initial.as_str(), "null" | "omit" | "required"))
    {
        return Err("invalid cursor".into());
    }

    let defs = array(defs)?;
    let parser = Parser { defs };
    Ok(Operation {
        kind,
        resumable,
        context: keys,
        cursor,
        input: parser.ty(input)?,
        output: parser.ty(output)?,
        error: parser.ty(error)?,
        middleware: items(middleware, |ty| parser.ty(ty))?,
        defs: defs
            .iter()
            .map(|def| {
                if def.is_null() {
                    return Ok(Ty::Unresolved("definition"));
                }
                let [count, body] = record(def, "definition")?;
                decode::<usize>(count)?;
                parser.optional_ty(body, "definition")
            })
            .collect::<Result<_>>()?,
    })
}

struct Parser<'a> {
    defs: &'a [Value],
}

impl<'a> Parser<'a> {
    fn optional_ty(&self, value: &'a Value, missing: &'static str) -> Result<Ty<'a>> {
        if value.is_null() {
            Ok(Ty::Unresolved(missing))
        } else {
            self.ty(value)
        }
    }

    fn ty(&self, value: &'a Value) -> Result<Ty<'a>> {
        let Some((tag, args)) = array(value)?.split_first() else {
            return Err("empty type".into());
        };
        Ok(match (decode::<&str>(tag)?, args) {
            ("prim", [name]) => Ty::Prim(decode(name)?),
            ("null", [inner]) => Ty::Null(Box::new(self.ty(inner)?)),
            ("list", [inner, len, unique]) => {
                Ty::List(Box::new(self.ty(inner)?), decode(len)?, decode(unique)?)
            }
            ("map", [key, val]) => Ty::Map(Box::new(self.ty(key)?), Box::new(self.ty(val)?)),
            ("tuple", [types]) => Ty::Tuple(items(types, |ty| self.ty(ty))?),
            ("intersection", [types]) => Ty::Intersection(items(types, |ty| self.ty(ty))?),
            ("struct", [a, fields]) => Ty::Struct(attrs(a)?, self.fields(fields)?),
            ("enum", [a, variants]) => {
                let variants = items(variants, |v| {
                    let [name, skip, attrs_value, fields] = record(v, "variant")?;
                    Ok(Variant {
                        name: decode(name)?,
                        skip: decode(skip)?,
                        attrs: attrs(attrs_value)?,
                        fields: self.fields(fields)?,
                    })
                })?;
                Ty::Enum(attrs(a)?, variants)
            }
            ("ref" | "rec", [index, args]) => {
                let index: usize = decode(index)?;
                let def = self
                    .defs
                    .get(index)
                    .ok_or_else(|| format!("unknown definition {index}"))?;
                if !def.is_null() && def[0].as_u64() != Some(array(args)?.len() as u64) {
                    return Err(format!("invalid arguments for definition {index}"));
                }
                Ty::Ref(index, items(args, |v| self.optional_ty(v, "argument"))?)
            }
            ("generic", [index]) => Ty::Generic(decode(index)?),
            ("generic-unbound", [name]) => Ty::Unresolved(decode(name)?),
            ("opaque", [name, hash]) => Ty::Opaque(decode(name)?, decode(hash)?),
            _ => return Err(format!("unknown or malformed type {tag}")),
        })
    }

    fn fields(&self, value: &'a Value) -> Result<Fields<'a>> {
        match array(value)? {
            [tag] if tag == "unit" => Ok(Fields::Unit),
            [tag, fields] if tag == "unnamed" => {
                Ok(Fields::Unnamed(items(fields, |v| self.field(v))?))
            }
            [tag, fields] if tag == "named" => {
                let mut parsed = BTreeMap::new();
                for entry in array(fields)? {
                    let [name, field] = record(entry, "named field")?;
                    if parsed.insert(decode(name)?, self.field(field)?).is_some() {
                        return Err(format!("duplicate field {name}"));
                    }
                }
                Ok(Fields::Named(parsed))
            }
            _ => Err("invalid fields".into()),
        }
    }

    fn field(&self, value: &'a Value) -> Result<Field<'a>> {
        let [optional, a, ty] = record(value, "field")?;
        Ok(Field {
            optional: decode(optional)?,
            attrs: attrs(a)?,
            ty: if ty == "skipped" {
                Ty::Skipped
            } else {
                self.ty(ty)?
            },
        })
    }
}
