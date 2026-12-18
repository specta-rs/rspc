use std::{
    collections::{BTreeMap, HashMap},
    hash::{Hash, Hasher},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use specta::{
    FormatError, Types as SpectaTypes,
    datatype::{
        Attributes, DataType, Field, Fields, NamedReference, NamedReferenceType, Primitive,
        Reference,
    },
};

use crate::{
    ProcedureInfo, ProcedureKind, Types, procedure::ProcedureType, types::visit_procedures,
};

/// Directional operation signatures and the single registry that resolves their references.
/// Construct with [Types::operation_manifest]. Explicit Specta overrides need separate
/// tests against the actual Serde implementation.
#[derive(Debug)]
pub struct OperationManifest(pub(crate) Types);

impl Types {
    /// Resolve the public Serde contract once, before any language-specific rewrites.
    pub fn operation_manifest(&self) -> Result<OperationManifest, FormatError> {
        self.serde_wire_types().map(OperationManifest)
    }
}

impl OperationManifest {
    /// Artifact schema version, independent of the transport protocol.
    pub const SCHEMA_VERSION: u32 = 2;

    /// Inputs use Deserialize. Outputs, domain errors and middleware errors use Serialize.
    /// Operations are ordered lexicographically by path segments.
    pub fn operations(&self) -> Vec<ProcedureInfo> {
        self.0.procedures()
    }

    /// Whether the compiled router enables server-side freshness metadata / change tracking.
    pub fn freshness_enabled(&self) -> bool {
        self.0.freshness_enabled
    }

    /// Resolve named references in [Self::operations] without expanding recursive types.
    pub fn specta_types(&self) -> &SpectaTypes {
        self.0.specta_types()
    }

    /// Deterministic, doc-free, name-free canonical JSON representation of the wire contract.
    ///
    /// Useful for debugging why [`Self::contract_hash`] changed across builds.
    pub fn canonical_contract(&self) -> String {
        let ops = self.canonical_operations();
        let rows: Vec<Value> = ops
            .into_iter()
            .map(|(path, digest, canonical)| {
                Value::Array(vec![
                    Value::Array(path.into_iter().map(Value::String).collect()),
                    Value::String(digest),
                    canonical,
                ])
            })
            .collect();
        serde_json::to_string_pretty(&Value::Array(vec![
            Value::String("rspc-contract-v1".into()),
            Value::Array(rows),
        ]))
        .expect("canonical contract is always serializable JSON")
    }

    /// Structural SHA-256 Merkle digest (`"v1-<24 lowercase hex>"`) of the directional wire contract.
    ///
    /// Changes whenever an operation path, kind, input/output/error wire shape, context requirement,
    /// or declarative pagination cursor changes; ignores doc comments, source locations, Rust type
    /// names, generic parameter names, struct field declaration order, registration order, and
    /// runtime freshness tuning knobs (`reads`, `maxAgeMs`, `singleFlight`).
    pub fn contract_hash(&self) -> String {
        contract_hash_of(&self.0)
    }

    fn canonical_operations(&self) -> Vec<(Vec<String>, String, Value)> {
        canonical_operations_of(&self.0)
    }

    /// Small, deterministic client projection. The type graph and source locations stay in tooling.
    pub fn runtime(&self) -> Value {
        let mut operations = Vec::new();
        visit_procedures(&self.0.procedures, &mut Vec::new(), &mut |path, op| {
            let kind = match op.kind {
                ProcedureKind::Query => "query",
                ProcedureKind::Mutation => "mutation",
                ProcedureKind::Subscription => "subscription",
            };
            let mut descriptor = json!({ "path": path, "kind": kind });
            if !op.context_headers.is_empty() {
                descriptor["context"] = op
                    .context_headers
                    .iter()
                    .map(|spec| {
                        json!({
                            "key": spec.key,
                            "header": spec.header,
                            "required": spec.required,
                        })
                    })
                    .collect();
            }
            if op.single_flight {
                descriptor["singleFlight"] = true.into();
            }
            if op.kind == ProcedureKind::Mutation {
                descriptor["invalidates"] = op.invalidates.into();
                if !op.invalidates_all.is_empty() {
                    descriptor["invalidatesAll"] = json!(op.invalidates_all);
                }
            }
            if op.kind == ProcedureKind::Query {
                if !op.freshness_reads.is_empty() {
                    descriptor["reads"] = json!(op.freshness_reads);
                }
                if op.paginated {
                    descriptor["paginated"] = true.into();
                }
                if let Some(cursor) = &op.cursor {
                    descriptor["cursor"] = cursor.to_json();
                }
                if let Some(ms) = op.max_age_ms {
                    descriptor["maxAgeMs"] = json!(ms);
                }
            }
            operations.push(descriptor);
        });
        let mut runtime = json!({
            "schemaVersion": Self::SCHEMA_VERSION,
            "contractHash": self.contract_hash(),
            "features": {
                "freshness": self.0.freshness_enabled,
            },
        });
        runtime["operations"] = Value::Array(operations);
        // serde_json's preserve_order feature can be enabled by other workspace crates.
        runtime.sort_all_objects();
        runtime
    }
}

/// Compute the structural contract hash directly from resolved directional [`Types`].
pub(crate) fn contract_hash_of(types: &Types) -> String {
    let mut root = Sha256::new();
    root.update(b"rspc-contract-v1\n");
    for (path, op_digest, _) in canonical_operations_of(types) {
        let path_json = serde_json::to_string(&path).expect("path segments are JSON strings");
        root.update(path_json.as_bytes());
        root.update(b" ");
        root.update(op_digest.as_bytes());
        root.update(b"\n");
    }
    let hex = hex_encode(&root.finalize());
    format!("v1-{}", &hex[..24])
}

fn canonical_operations_of(types: &Types) -> Vec<(Vec<String>, String, Value)> {
    let mut out = Vec::new();
    visit_procedures(&types.procedures, &mut Vec::new(), &mut |path, op| {
        let owned_path: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
        let canonical = canonical_operation(&owned_path, op, types.specta_types());
        let bytes = serde_json::to_vec(&canonical).expect("canonical operation is valid JSON");
        let op_digest = hex_encode(&Sha256::digest(&bytes));
        out.push((owned_path, op_digest, canonical));
    });
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Canonicalize a single [`DataType`] into a deterministic name-free, doc-free JSON array value.
pub(crate) fn canonical_datatype_value(dt: &DataType, types: &SpectaTypes) -> Value {
    let mut ctx = TypeCanonicalizer::new(types);
    let root = ctx.visit(dt, &HashMap::new());
    Value::Array(vec![root, Value::Array(ctx.defs)])
}

fn canonical_operation(path: &[String], op: &ProcedureType, types: &SpectaTypes) -> Value {
    let mut ctx = TypeCanonicalizer::new(types);
    let empty_generics = HashMap::new();

    let kind = match op.kind {
        ProcedureKind::Query => "query",
        ProcedureKind::Mutation => "mutation",
        ProcedureKind::Subscription => "subscription",
    };

    let input = ctx.visit(&op.input, &empty_generics);
    let output = ctx.visit(&op.output, &empty_generics);
    let error = ctx.visit(&op.error, &empty_generics);

    // Canonicalize middleware errors as a sorted, deduplicated set.
    let mut mw_pairs: Vec<(String, Value)> = op
        .middleware_errors
        .iter()
        .map(|dt| {
            let val = ctx.visit(dt, &empty_generics);
            let key = serde_json::to_string(&val).expect("canonical value is valid JSON");
            (key, val)
        })
        .collect();
    mw_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    mw_pairs.dedup_by(|a, b| a.0 == b.0);
    let middleware_errors = Value::Array(mw_pairs.into_iter().map(|(_, v)| v).collect());

    let mut context_entries: Vec<(String, bool)> = op
        .context_headers
        .iter()
        .map(|spec| (spec.key.to_owned(), spec.required))
        .collect();
    context_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let context = Value::Array(
        context_entries
            .into_iter()
            .map(|(k, req)| Value::Array(vec![Value::String(k), Value::Bool(req)]))
            .collect(),
    );

    let cursor = match &op.cursor {
        Some(c) => Value::Array(vec![
            Value::String("cursor".into()),
            Value::String(c.field.clone()),
            Value::Array(c.next.iter().cloned().map(Value::String).collect()),
            match &c.previous {
                Some(prev) => Value::Array(prev.iter().cloned().map(Value::String).collect()),
                None => Value::Null,
            },
            Value::String(c.initial.as_str().to_owned()),
            Value::Bool(c.next_optional),
        ]),
        None => Value::Null,
    };

    Value::Array(vec![
        Value::String("op".into()),
        Value::Array(path.iter().cloned().map(Value::String).collect()),
        Value::String(kind.into()),
        input,
        output,
        error,
        middleware_errors,
        context,
        cursor,
        Value::Array(ctx.defs),
    ])
}

struct TypeCanonicalizer<'a> {
    types: &'a SpectaTypes,
    seen: HashMap<NamedReference, usize>,
    defs: Vec<Value>,
}

impl<'a> TypeCanonicalizer<'a> {
    fn new(types: &'a SpectaTypes) -> Self {
        Self {
            types,
            seen: HashMap::new(),
            defs: Vec::new(),
        }
    }

    fn visit(&mut self, dt: &DataType, generics: &HashMap<String, usize>) -> Value {
        match dt {
            DataType::Primitive(p) => Value::Array(vec![
                Value::String("prim".into()),
                Value::String(primitive_name(p).into()),
            ]),
            DataType::Nullable(inner) => Value::Array(vec![
                Value::String("null".into()),
                self.visit(inner, generics),
            ]),
            DataType::List(list) => Value::Array(vec![
                Value::String("list".into()),
                self.visit(&list.ty, generics),
                list.length
                    .map(|len| Value::Number((len as u64).into()))
                    .unwrap_or(Value::Null),
                Value::Bool(list.unique),
            ]),
            DataType::Map(map) => Value::Array(vec![
                Value::String("map".into()),
                self.visit(map.key_ty(), generics),
                self.visit(map.value_ty(), generics),
            ]),
            DataType::Tuple(tuple) => Value::Array(vec![
                Value::String("tuple".into()),
                Value::Array(
                    tuple
                        .elements
                        .iter()
                        .map(|el| self.visit(el, generics))
                        .collect(),
                ),
            ]),
            DataType::Intersection(parts) => Value::Array(vec![
                Value::String("intersection".into()),
                Value::Array(parts.iter().map(|p| self.visit(p, generics)).collect()),
            ]),
            DataType::Struct(s) => Value::Array(vec![
                Value::String("struct".into()),
                canonical_attributes(&s.attributes),
                self.visit_fields(&s.fields, generics),
            ]),
            DataType::Enum(e) => {
                // Preserve variant declaration order (significant for untagged enums).
                let variants = e
                    .variants
                    .iter()
                    .map(|(name, variant)| {
                        Value::Array(vec![
                            Value::String(name.as_ref().to_owned()),
                            Value::Bool(variant.skip),
                            canonical_attributes(&variant.attributes),
                            self.visit_fields(&variant.fields, generics),
                        ])
                    })
                    .collect();
                Value::Array(vec![
                    Value::String("enum".into()),
                    canonical_attributes(&e.attributes),
                    Value::Array(variants),
                ])
            }
            DataType::Generic(g) => {
                let name = g.name().as_ref();
                match generics.get(name) {
                    Some(&idx) => Value::Array(vec![
                        Value::String("generic".into()),
                        Value::Number((idx as u64).into()),
                    ]),
                    None => Value::Array(vec![
                        Value::String("generic-unbound".into()),
                        Value::String(name.to_owned()),
                    ]),
                }
            }
            DataType::Reference(Reference::Opaque(opaque)) => {
                let mut hasher = Sha256Hasher(Sha256::new());
                opaque.hash(&mut hasher);
                let digest = hex_encode(&hasher.0.finalize());
                Value::Array(vec![
                    Value::String("opaque".into()),
                    Value::String(opaque.type_name().to_owned()),
                    Value::String(digest),
                ])
            }
            DataType::Reference(Reference::Named(r)) => match &r.inner {
                NamedReferenceType::Inline { dt: inner, .. } => self.visit(inner, generics),
                NamedReferenceType::Reference { generics: args, .. } => {
                    let (def_idx, ordered_args) = self.visit_named(r, args, generics);
                    Value::Array(vec![
                        Value::String("ref".into()),
                        Value::Number((def_idx as u64).into()),
                        Value::Array(ordered_args),
                    ])
                }
                NamedReferenceType::Recursive(cycle) => {
                    let (def_idx, ordered_args) = self.visit_named(r, cycle.generics(), generics);
                    Value::Array(vec![
                        Value::String("rec".into()),
                        Value::Number((def_idx as u64).into()),
                        Value::Array(ordered_args),
                    ])
                }
            },
        }
    }

    fn visit_named(
        &mut self,
        r: &NamedReference,
        args: &[(specta::datatype::Generic, DataType)],
        caller_generics: &HashMap<String, usize>,
    ) -> (usize, Vec<Value>) {
        let key = r.with_generics(Vec::new());
        let ndt = self.types.get(&key);

        let ordered_args = if let Some(ndt) = ndt {
            ndt.generics
                .iter()
                .map(|gdef| {
                    args.iter()
                        .find(|(g, _)| g.name() == &gdef.name)
                        .map(|(_, ty)| self.visit(ty, caller_generics))
                        .or_else(|| {
                            gdef.default
                                .as_ref()
                                .map(|ty| self.visit(ty, caller_generics))
                        })
                        .unwrap_or(Value::Null)
                })
                .collect()
        } else {
            args.iter()
                .map(|(_, ty)| self.visit(ty, caller_generics))
                .collect()
        };

        if let Some(&existing) = self.seen.get(&key) {
            return (existing, ordered_args);
        }

        let def_idx = self.defs.len();
        self.defs.push(Value::Null);
        self.seen.insert(key, def_idx);

        let def_value = if let Some(ndt) = ndt {
            let mut inner_generics = HashMap::with_capacity(ndt.generics.len());
            for (idx, gdef) in ndt.generics.iter().enumerate() {
                inner_generics.insert(gdef.name.as_ref().to_owned(), idx);
            }
            let body = ndt
                .ty
                .as_ref()
                .map(|ty| self.visit(ty, &inner_generics))
                .unwrap_or(Value::Null);
            Value::Array(vec![
                Value::Number((ndt.generics.len() as u64).into()),
                body,
            ])
        } else {
            Value::Null
        };
        self.defs[def_idx] = def_value;
        (def_idx, ordered_args)
    }

    fn visit_fields(&mut self, fields: &Fields, generics: &HashMap<String, usize>) -> Value {
        match fields {
            Fields::Unit => Value::Array(vec![Value::String("unit".into())]),
            Fields::Unnamed(u) => Value::Array(vec![
                Value::String("unnamed".into()),
                Value::Array(
                    u.fields
                        .iter()
                        .map(|f| self.visit_field(f, generics))
                        .collect(),
                ),
            ]),
            Fields::Named(n) => {
                // Sort named struct fields by wire name so field declaration order does not bust caches.
                let mut sorted: BTreeMap<&str, &Field> = BTreeMap::new();
                for (name, field) in &n.fields {
                    sorted.insert(name.as_ref(), field);
                }
                Value::Array(vec![
                    Value::String("named".into()),
                    Value::Array(
                        sorted
                            .into_iter()
                            .map(|(name, field)| {
                                Value::Array(vec![
                                    Value::String(name.to_owned()),
                                    self.visit_field(field, generics),
                                ])
                            })
                            .collect(),
                    ),
                ])
            }
        }
    }

    fn visit_field(&mut self, field: &Field, generics: &HashMap<String, usize>) -> Value {
        let ty = match &field.ty {
            Some(dt) => self.visit(dt, generics),
            None => Value::String("skipped".into()),
        };
        Value::Array(vec![
            Value::Bool(field.optional),
            canonical_attributes(&field.attributes),
            ty,
        ])
    }
}

fn canonical_attributes(attrs: &Attributes) -> Value {
    if attrs.is_empty() {
        return Value::Array(Vec::new());
    }
    // Clone and strip any temporary internal `rspc:` markers before deterministic Debug formatting.
    let has_internal = attrs.iter().any(|(k, _)| k.starts_with("rspc:"));
    if has_internal {
        let mut cleaned = attrs.clone();
        let keys: Vec<String> = attrs
            .iter()
            .filter(|(k, _)| k.starts_with("rspc:"))
            .map(|(k, _)| k.to_owned())
            .collect();
        for key in keys {
            cleaned.remove(&key);
        }
        if cleaned.is_empty() {
            return Value::Array(Vec::new());
        }
        return Value::String(format!("{cleaned:?}"));
    }
    Value::String(format!("{attrs:?}"))
}

struct Sha256Hasher(Sha256);

impl Hasher for Sha256Hasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        0
    }
}

fn primitive_name(p: &Primitive) -> &'static str {
    match p {
        Primitive::i8 => "i8",
        Primitive::i16 => "i16",
        Primitive::i32 => "i32",
        Primitive::i64 => "i64",
        Primitive::i128 => "i128",
        Primitive::isize => "isize",
        Primitive::u8 => "u8",
        Primitive::u16 => "u16",
        Primitive::u32 => "u32",
        Primitive::u64 => "u64",
        Primitive::u128 => "u128",
        Primitive::usize => "usize",
        Primitive::f16 => "f16",
        Primitive::f32 => "f32",
        Primitive::f64 => "f64",
        Primitive::f128 => "f128",
        Primitive::bool => "bool",
        Primitive::char => "char",
        Primitive::str => "str",
    }
}
