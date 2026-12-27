use std::{collections::BTreeMap, rc::Rc};

use super::{
    Findings,
    Severity::{self, Breaking, Safe, Warning},
    pairs,
    snapshot::{Field, Fields, Operation, Ty, Variant},
};

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Input,
    Output,
}

impl Direction {
    // Inputs may accept more, outputs may promise more.
    fn change(self, widens: bool) -> Severity {
        if widens == (self == Self::Input) {
            Safe
        } else {
            Breaking
        }
    }
}

pub(super) fn compare(out: &mut Findings<'_>, old: &Operation<'_>, new: &Operation<'_>) {
    let mut shapes = Shapes {
        out,
        direction: Direction::Input,
        old: &old.defs,
        new: &new.defs,
        active: Vec::new(),
    };
    shapes.root("input", &old.input, &new.input);
    shapes.direction = Direction::Output;
    shapes.root("output", &old.output, &new.output);
    shapes.root("error", &old.error, &new.error);
    shapes.middleware(&old.middleware, &new.middleware);
}

// Arguments are bound in the caller's scope. Definition numbers and generic names have
// no cross-snapshot meaning. Look up a generic only when the definition actually uses it.
#[derive(Clone, PartialEq)]
struct Node<'a> {
    ty: &'a Ty<'a>,
    args: Rc<[Self]>,
}

impl<'a> Node<'a> {
    fn bind(ty: &'a Ty<'a>, args: Rc<[Self]>) -> Self {
        // Transparent generic newtypes can resolve to the parameter itself.
        if let Ty::Generic(i) = ty
            && let Some(bound) = args.get(*i)
        {
            return bound.clone();
        }
        Self { ty, args }
    }

    fn child(&self, ty: &'a Ty<'a>) -> Self {
        Self::bind(ty, self.args.clone())
    }

    fn expand(self, defs: &'a [Ty<'a>]) -> Self {
        let Ty::Ref(index, args) = self.ty else {
            return self;
        };
        Self::bind(
            &defs[*index],
            args.iter().map(|arg| self.child(arg)).collect(),
        )
    }
}

struct Shapes<'a, 'b, 'c> {
    out: &'b mut Findings<'c>,
    direction: Direction,
    old: &'a [Ty<'a>],
    new: &'a [Ty<'a>],
    // Scoped to the current direction and branch. A reused definition may occur at
    // different paths, with different arguments, or on both sides of the RPC.
    active: Vec<(Node<'a>, Node<'a>)>,
}

impl<'a> Shapes<'a, '_, '_> {
    fn root(&mut self, path: &str, a: &'a Ty<'a>, b: &'a Ty<'a>) {
        let root = |ty| Node::bind(ty, Rc::default());
        self.visit(path, root(a), root(b));
    }

    fn middleware(&mut self, old: &'a [Ty<'a>], new: &'a [Ty<'a>]) {
        // This is a set. Match equal shapes before inferring an edit. A sorted ref
        // index is not an identity, especially after inserting another definition.
        let mut removed = Vec::new();
        let mut added: Vec<_> = new.iter().enumerate().collect();
        for (i, a) in old.iter().enumerate() {
            if let Some(j) = added.iter().position(|(_, b)| {
                let start = self.out.list.len();
                self.root("middleware_errors", a, b);
                let equal = self.out.list.len() == start;
                self.out.list.truncate(start);
                equal
            }) {
                added.remove(j);
            } else {
                removed.push((i, a));
            }
        }
        if let ([(i, a)], [(_, b)]) = (&removed[..], &added[..]) {
            return self.root(&format!("middleware_errors[{i}]"), a, b);
        }
        for (i, _) in removed {
            let path = format!("middleware_errors[{i}]");
            let message = "middleware error removed";
            self.out
                .push(Safe, "MiddlewareErrorRemoved", &path, message);
        }
        for (i, _) in added {
            let path = format!("middleware_errors[{i}]");
            let message = "clients may not handle this middleware error";
            self.out
                .push(Warning, "MiddlewareErrorAdded", &path, message);
        }
    }

    fn visit(&mut self, path: &str, a: Node<'a>, b: Node<'a>) {
        use Ty::*;
        let direction = self.direction;
        let mut warn = |code, message: &str| self.out.push(Warning, code, path, message);
        match (a.ty, b.ty) {
            (Ref(..), _) | (_, Ref(..)) => {
                let pair = (a.expand(self.old), b.expand(self.new));
                if self.active.contains(&pair) {
                    return;
                }
                // Ref chains are not bounded by the JSON parser's nesting limit.
                if self.active.len() >= 128 {
                    return warn(
                        "UnresolvedType",
                        "type expansion exceeds the comparison limit",
                    );
                }
                self.active.push(pair.clone());
                self.visit(path, pair.0, pair.1);
                self.active.pop();
            }
            (Null(x), Null(y)) => self.visit(path, a.child(x), b.child(y)),
            (Null(x), _) => {
                let severity = direction.change(false);
                self.out
                    .push(severity, "NullableRemoved", path, "null no longer allowed");
                self.visit(path, a.child(x), b);
            }
            (_, Null(y)) => {
                let severity = direction.change(true);
                self.out
                    .push(severity, "NullableAdded", path, "null now allowed");
                self.visit(path, a, b.child(y));
            }
            // Only leaves can be compared directly. Nested references use local definitions.
            (Prim(_) | Opaque(..) | Unresolved(_) | Generic(_) | Skipped, _) if a.ty == b.ty => {}
            (Opaque(..), _) | (_, Opaque(..)) => warn(
                "OpaqueCodecChanged",
                "custom codec changed, wire compatibility cannot be verified",
            ),
            (Unresolved(_) | Generic(_), _) | (_, Unresolved(_) | Generic(_)) => {
                warn("UnresolvedType", "unresolved type changed")
            }
            (Prim(x), Prim(y)) => {
                let (severity, code) = primitive(direction, x, y);
                self.out.push(severity, code, path, format!("{x} to {y}"));
            }
            (List(x, len, unique), List(y, new_len, new_unique)) => {
                if len != new_len {
                    let severity = if len.is_some() && new_len.is_some() {
                        Breaking
                    } else {
                        direction.change(new_len.is_none())
                    };
                    let length =
                        |n: &Option<u64>| n.map_or_else(|| "variable".into(), |n| n.to_string());
                    let message = format!("length {} to {}", length(len), length(new_len));
                    self.out.push(severity, "ListLengthChanged", path, message);
                }
                if unique != new_unique {
                    let severity = direction.change(!new_unique);
                    let message = format!("unique changed to {new_unique}");
                    self.out
                        .push(severity, "ListUniquenessChanged", path, message);
                }
                self.visit(&format!("{path}[]"), a.child(x), b.child(y));
            }
            (Map(k, v), Map(new_k, new_v)) => {
                self.visit(&format!("{path}.key"), a.child(k), b.child(new_k));
                self.visit(&format!("{path}.value"), a.child(v), b.child(new_v));
            }
            (Tuple(x), Tuple(y)) | (Intersection(x), Intersection(y)) => {
                if matches!(a.ty, Tuple(_)) {
                    self.arity(path, x.len(), y.len());
                } else if x.len() != y.len() {
                    warn("IntersectionChanged", "intersection members changed");
                }
                for (i, (x, y)) in x.iter().zip(y).enumerate() {
                    self.visit(&format!("{path}[{i}]"), a.child(x), b.child(y));
                }
            }
            (Struct(old, x), Struct(new, y)) => {
                self.attributes(path, old, new);
                self.fields(path, (&a, x), (&b, y), strict(new));
            }
            (Enum(old, x), Enum(new, y)) => {
                self.attributes(path, old, new);
                if new.contains("untagged") && reordered(x, y) {
                    let message = "untagged variants are tried in order";
                    self.out.push(Warning, "VariantOrderChanged", path, message);
                }
                self.variants(path, (&a, x), (&b, y), strict(new));
            }
            _ => self
                .out
                .push(Breaking, "TypeChanged", path, "wire type changed"),
        }
    }

    fn arity(&mut self, path: &str, old: usize, new: usize) {
        if old != new {
            let message = format!("{old} to {new} elements");
            self.out.push(Breaking, "TupleArityChanged", path, message);
        }
    }

    fn variants(
        &mut self,
        path: &str,
        (a, old): (&Node<'a>, &'a [Variant<'a>]),
        (b, new): (&Node<'a>, &'a [Variant<'a>]),
        closed: bool,
    ) {
        // Specta also emits unions with multiple anonymous branches. Keep each
        // occurrence instead of silently overwriting all but the last one.
        let index = |vs: &'a [Variant<'a>]| {
            let mut seen = BTreeMap::new();
            let mut entries = BTreeMap::new();
            for v in vs {
                let n = seen.entry(v.name).or_insert(0);
                entries.insert((v.name, *n), v);
                *n += 1;
            }
            entries
        };
        let (old, new) = (index(old), index(new));
        for ((name, i), x, y) in pairs(&old, &new) {
            let path = if name.is_empty() || *i > 0 {
                format!("{path}::{name}[{i}]")
            } else {
                format!("{path}::{name}")
            };
            let (severity, code, message) = match (x, y) {
                (Some(x), Some(y)) => {
                    if x.skip != y.skip {
                        let message = "variant skip flag changed";
                        self.out
                            .push(Breaking, "VariantSkipChanged", &path, message);
                    }
                    self.attributes(&path, x.attrs, y.attrs);
                    if representation(x) != representation(y) {
                        let message = "wire tag or content key changed";
                        self.out
                            .push(Breaking, "EnumRepresentationChanged", &path, message);
                    }
                    let closed = closed || strict(y.attrs);
                    self.fields(&path, (a, &x.fields), (b, &y.fields), closed);
                    continue;
                }
                (Some(_), None) => (
                    self.direction.change(false),
                    "VariantRemoved",
                    "variant removed",
                ),
                _ if self.direction == Direction::Input => {
                    (Safe, "VariantAdded", "input variant added")
                }
                _ => (
                    Warning,
                    "OutputEnumWidened",
                    "new variant may break exhaustive clients",
                ),
            };
            self.out.push(severity, code, &path, message);
        }
    }

    fn fields(
        &mut self,
        path: &str,
        (a, old): (&Node<'a>, &'a Fields<'a>),
        (b, new): (&Node<'a>, &'a Fields<'a>),
        closed: bool,
    ) {
        match (old, new) {
            (Fields::Unit, Fields::Unit) => {}
            (Fields::Unnamed(x), Fields::Unnamed(y)) => {
                self.arity(path, x.len(), y.len());
                for (i, (x, y)) in x.iter().zip(y).enumerate() {
                    self.field(&format!("{path}[{i}]"), (a, x), (b, y));
                }
            }
            (Fields::Named(x), Fields::Named(y)) => {
                for (key, old, new) in pairs(x, y) {
                    let path = format!("{path}.{key}");
                    let visible = |field: &&Field<'_>| field.ty != Ty::Skipped;
                    match (old.filter(visible), new.filter(visible)) {
                        (Some(x), Some(y)) => self.field(&path, (a, x), (b, y)),
                        (Some(_), None) => {
                            let (severity, message) = match self.direction {
                                Direction::Input if closed => {
                                    (Breaking, "removed field now rejected as unknown")
                                }
                                Direction::Input => (Safe, "removed field ignored by deserializer"),
                                Direction::Output => (Breaking, "output field removed"),
                            };
                            self.out.push(severity, "FieldRemoved", &path, message);
                        }
                        (None, Some(field)) => {
                            let (severity, message) =
                                if self.direction == Direction::Input && !field.optional {
                                    (Breaking, "required input field added")
                                } else {
                                    (Safe, "field added")
                                };
                            self.out.push(severity, "FieldAdded", &path, message);
                        }
                        _ => {}
                    }
                }
            }
            _ => self.out.push(
                Breaking,
                "TypeChanged",
                path,
                "unit, tuple or object representation changed",
            ),
        }
    }

    fn field(
        &mut self,
        path: &str,
        (a, x): (&Node<'a>, &'a Field<'a>),
        (b, y): (&Node<'a>, &'a Field<'a>),
    ) {
        if x.optional != y.optional {
            let (code, message) = if y.optional {
                ("FieldOptional", "field became optional")
            } else {
                ("FieldRequired", "field became required")
            };
            self.out
                .push(self.direction.change(y.optional), code, path, message);
        }
        self.attributes(path, x.attrs, y.attrs);
        self.visit(path, a.child(&x.ty), b.child(&y.ty));
    }

    fn attributes(&mut self, path: &str, old: &str, new: &str) {
        if old == new {
            return;
        }
        // v1 stores Specta's Debug representation. Remove only known markers already
        // represented by the optional bit or type node. Preserve unfamiliar attributes.
        let representation = [
            "serde:container:untagged",
            "serde:variant:untagged",
            "serde:container:tag",
            "serde:container:content",
            "specta_serde:enum_repr_rewritten",
            "specta_serde:variant_payload_key",
        ];
        let changed_repr = match (wire_attrs(old), wire_attrs(new)) {
            (Some(a), Some(b)) if a == b => return,
            (Some(a), Some(b)) => representation.iter().any(|key| a.get(*key) != b.get(*key)),
            _ => representation
                .iter()
                .any(|key| old.contains(key) != new.contains(key)),
        };
        if changed_repr {
            let message = "enum representation changed";
            self.out
                .push(Breaking, "EnumRepresentationChanged", path, message);
        } else {
            let message = "wire attributes changed, check the Serde implementation";
            self.out.push(Warning, "AttributesChanged", path, message);
        }
    }
}

// Compare only names present on both sides. Adding a variant is a separate rule.
fn reordered<'a>(old: &'a [Variant<'a>], new: &'a [Variant<'a>]) -> bool {
    let common = |variants: &'a [Variant<'a>], other: &'a [Variant<'a>]| {
        variants
            .iter()
            .map(|v| v.name)
            .filter(move |name| other.iter().any(|v| v.name == *name))
    };
    common(old, new).ne(common(new, old))
}

fn wire_attrs(attrs: &str) -> Option<BTreeMap<String, serde_json::Value>> {
    if attrs.is_empty() {
        return Some(BTreeMap::new());
    }
    let mut attrs = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(attrs).ok()?;
    for key in [
        "specta:nullable",
        "serde:field:default",
        "specta_serde:serialize_omission",
    ] {
        if attrs.get(key).is_some_and(|v| v == true) {
            attrs.remove(key);
        }
    }
    Some(attrs)
}

fn strict(attrs: &str) -> bool {
    attrs.contains("deny_unknown_fields") || attrs.contains("strict_object")
}

// Specta lowers tagged enums to literal discriminant fields and marks payload keys.
// Renaming a tag is a representation break even when an input accepts unknown keys.
fn representation<'a>(variant: &'a Variant<'a>) -> Vec<&'a str> {
    let Fields::Named(fields) = &variant.fields else {
        return Vec::new();
    };
    fields.iter().filter_map(|(&name, field)| {
        let tag = match &field.ty {
            Ty::Enum(_, variants) => matches!(&variants[..], [v] if v.name == variant.name && v.fields == Fields::Unit),
            _ => false,
        };
        (tag || field.attrs.contains("variant_payload_key")).then_some(name)
    }).collect()
}

fn primitive(direction: Direction, old: &str, new: &str) -> (Severity, &'static str) {
    // Test set inclusion. Signed integers need one more bit to contain an unsigned range.
    let numeric = |s: &str| {
        let (&kind, _) = s.as_bytes().split_first()?;
        let bits = s.get(1..)?.parse::<u16>().ok()?;
        matches!(kind, b'i' | b'u' | b'f').then_some((kind, bits))
    };
    let platform = |s: &str| matches!(s, "isize" | "usize");
    let integer = |s| platform(s) || matches!(numeric(s), Some((b'i' | b'u', _)));
    let (source, target) = match direction {
        Direction::Input => (old, new),
        Direction::Output => (new, old),
    };
    let severity = match (numeric(source), numeric(target)) {
        (Some((a, x)), Some((b, y))) if a == b || (a == b'u' && b == b'i') => {
            if x < y || (a == b && x == y) {
                Safe
            } else if direction == Direction::Output && a != b'f' && x > 53 && y <= 53 {
                return (Breaking, "IntegerPrecision");
            } else {
                Breaking
            }
        }
        _ if source == "char" && target == "str" => Safe,
        _ if (platform(source) && integer(target)) || (platform(target) && integer(source)) => {
            Warning
        }
        _ => Breaking,
    };
    (severity, "PrimitiveChanged")
}
