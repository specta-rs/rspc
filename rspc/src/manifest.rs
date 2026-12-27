use std::{
    collections::{BTreeMap, HashMap},
    hash::{Hash, Hasher},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use specta::{
    FormatError, Types as SpectaTypes,
    datatype::{
        Attributes, DataType, Field, Fields, NamedReference, NamedReferenceType, Reference,
    },
};

use crate::{
    ProcedureInfo, ProcedureKind, Types, procedure::ProcedureType, types::visit_procedures,
};

/// How an HTTP plan sends one [`crate::CallContext`] key. Attached by `rspc-http` on export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpContextBinding {
    /// Lowercase header name.
    pub header: String,
    /// `"bearer"`, `"api-key"` or `"header"`.
    pub scheme: &'static str,
    /// Mirrors [`crate::CallContext::SENSITIVE`].
    pub sensitive: bool,
}

impl HttpContextBinding {
    /// Client metadata of the key.
    fn describe(&self, entry: &mut Value) {
        entry["http"] = json!(self.header);
        if self.scheme == "bearer" {
            entry["bearer"] = json!(true);
        }
    }

    pub(crate) fn metadata(&self) -> Value {
        let mut entry = json!({ "secret": self.sensitive });
        self.describe(&mut entry);
        entry.sort_all_objects();
        entry
    }
}

/// Every context key an HTTP plan maps, by name.
pub type HttpContextBindings = BTreeMap<String, HttpContextBinding>;

/// Digest (`"http-v1-<24 lowercase hex>"`) of how one HTTP plan serves a router.
///
/// [`OperationManifest::contract_hash`] stays transport-neutral: a router has the same contract over
/// HTTP and IPC. This digest covers what only HTTP adds: the methods and context keys of each
/// procedure, the header, scheme and sensitivity of each key, and which keys only file routes use.
/// Compare both to find out whether two builds can talk to each other over HTTP.
pub(crate) fn http_plan_hash(types: &Types, http: &HttpContextBindings) -> String {
    let mut procedures = Vec::new();
    visit_procedures(&types.procedures, &mut Vec::new(), &mut |path, op| {
        let methods: &[&str] = match op.kind {
            ProcedureKind::Query | ProcedureKind::Subscription => &["GET", "POST"],
            ProcedureKind::Mutation => &["POST"],
        };
        let mut keys: Vec<_> = op.context.iter().map(|c| (c.key, c.required)).collect();
        keys.sort_unstable();
        procedures.push(json!([path, methods, keys]).to_string());
    });
    procedures.sort_unstable();
    let route_only: Vec<_> = route_context(types, http).map(|(key, _)| key).collect();
    let mut hash = Sha256::new();
    hash.update(b"rspc-http-plan-v1");
    for procedure in procedures {
        hash.update(
            b"
",
        );
        hash.update(procedure.as_bytes());
    }
    for (key, b) in http {
        let route_only = route_only.contains(&key.as_str());
        let row = json!({ "key": [key, b.header, b.scheme, b.sensitive, route_only] });
        hash.update(
            b"
",
        );
        hash.update(row.to_string().as_bytes());
    }
    format!("http-v1-{}", &hex_encode(&hash.finalize())[..24])
}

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
    pub const SCHEMA_VERSION: u32 = 3;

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
    pub fn canonical_contract(&self) -> String {
        self.snapshot(None)
    }

    /// Used by `rspc_http::HttpContract` to attach transport metadata outside the hashed rows.
    #[doc(hidden)]
    pub fn canonical_contract_with_http_context(
        &self,
        http: &HttpContextBindings,
        routes: &BTreeMap<&str, bool>,
    ) -> String {
        let declared = self.0.context_specs();
        let mut metadata = json!({ "http": {} });
        for (key, binding) in http {
            metadata["http"][key] = json!({
                "header": binding.header,
                "scheme": binding.scheme,
                "sensitive": binding.sensitive,
                "route_only": !declared.iter().any(|spec| spec.key == key),
                "route_required": routes.get(key.as_str()),
            });
        }
        metadata.sort_all_objects();
        self.snapshot(Some(metadata))
    }

    fn snapshot(&self, metadata: Option<Value>) -> String {
        let mut snapshot = vec![
            json!(CONTRACT_VERSION),
            json!(canonical_operations_of(&self.0)),
        ];
        snapshot.extend(metadata);
        serde_json::to_string_pretty(&snapshot)
            .expect("canonical contract is always serializable JSON")
    }

    /// Structural SHA-256 Merkle digest (`"v1-<24 lowercase hex>"`) of the directional wire contract.
    ///
    /// Changes whenever an operation path, kind, input/output/error wire shape, context requirement,
    /// or declarative pagination cursor changes; ignores doc comments, source locations, Rust type
    /// names, generic parameter names, struct field declaration order, registration order,
    /// runtime freshness tuning knobs (`reads`, `maxAgeMs`, `singleFlight`), and how a transport
    /// carries call context. [`Self::http_plan_hash`] covers the last one.
    pub fn contract_hash(&self) -> String {
        contract_hash_of(&self.0)
    }

    /// Digest (`"http-v1-<24 lowercase hex>"`) of how an HTTP plan serves this contract. Use
    /// `rspc_http::HttpContract::http_plan_hash`.
    #[doc(hidden)]
    pub fn http_plan_hash(&self, http: &HttpContextBindings) -> String {
        http_plan_hash(&self.0, http)
    }

    /// Small, deterministic client projection. The type graph and source locations stay in tooling.
    pub fn runtime(&self) -> Value {
        self.runtime_with_http_context(None)
    }

    /// Like [`Self::runtime`], enriching declared context entries with HTTP header/bearer bindings
    /// resolved by an `rspc-http` plan.
    #[doc(hidden)]
    pub fn runtime_with_http_context(&self, http_context: Option<&HttpContextBindings>) -> Value {
        let mut operations = Vec::new();
        visit_procedures(&self.0.procedures, &mut Vec::new(), &mut |path, op| {
            let mut descriptor = json!({ "path": path, "kind": kind_str(op.kind) });
            if !op.context.is_empty() {
                descriptor["context"] = op
                    .context
                    .iter()
                    .map(|spec| {
                        let mut entry = json!({
                            "key": spec.key,
                            "required": spec.required,
                            "secret": spec.sensitive,
                        });
                        if let Some(binding) = http_context.and_then(|m| m.get(spec.key)) {
                            binding.describe(&mut entry);
                        }
                        entry
                    })
                    .collect();
            }
            if op.single_flight {
                descriptor["singleFlight"] = true.into();
            }
            if op.kind == ProcedureKind::Mutation {
                descriptor["invalidates"] = op.invalidates.into();
            }
            if op.kind == ProcedureKind::Subscription && op.resumable {
                descriptor["resumable"] = true.into();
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
            "features": { "freshness": self.0.freshness_enabled },
            "operations": operations,
        });
        if let Some(http) = http_context {
            runtime["httpPlanHash"] = json!(http_plan_hash(&self.0, http));
            let routes: Vec<Value> = route_context(&self.0, http)
                .map(|(key, binding)| {
                    let mut entry = binding.metadata();
                    entry["key"] = json!(key);
                    entry
                })
                .collect();
            if !routes.is_empty() {
                runtime["routeContext"] = json!(routes);
            }
        }
        // serde_json's preserve_order feature can be enabled by other workspace crates.
        runtime.sort_all_objects();
        runtime
    }
}

/// Keys of an HTTP plan that no procedure declares: only its file routes use them.
pub(crate) fn route_context<'a>(
    types: &Types,
    http: &'a HttpContextBindings,
) -> impl Iterator<Item = (&'a str, &'a HttpContextBinding)> + use<'a> {
    let declared: Vec<_> = types.context_specs().iter().map(|spec| spec.key).collect();
    http.iter()
        .map(|(key, binding)| (key.as_str(), binding))
        .filter(move |(key, _)| !declared.contains(key))
}

const fn kind_str(kind: ProcedureKind) -> &'static str {
    match kind {
        ProcedureKind::Query => "query",
        ProcedureKind::Mutation => "mutation",
        ProcedureKind::Subscription => "subscription",
    }
}

/// Compute the structural contract hash directly from resolved directional [`Types`].
pub(crate) fn contract_hash_of(types: &Types) -> String {
    contract_root(
        canonical_operations_of(types)
            .into_iter()
            .map(|(path, digest, _)| (path, digest)),
    )
}

pub(crate) const CONTRACT_VERSION: &str = "rspc-contract-v1";

pub(crate) fn contract_root(rows: impl IntoIterator<Item = (Vec<String>, String)>) -> String {
    let mut root = Sha256::new();
    root.update(CONTRACT_VERSION);
    root.update(b"\n");
    for (path, op_digest) in rows {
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
        let op_digest = operation_digest(&canonical);
        out.push((owned_path, op_digest, canonical));
    });
    out
}

pub(crate) fn operation_digest(canonical: &Value) -> String {
    let bytes = serde_json::to_vec(canonical).expect("canonical operation is valid JSON");
    hex_encode(&Sha256::digest(&bytes))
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
    let empty = HashMap::new();
    let (input, output, error) = (
        ctx.visit(&op.input, &empty),
        ctx.visit(&op.output, &empty),
        ctx.visit(&op.error, &empty),
    );

    // Canonicalize middleware errors as a sorted, deduplicated set.
    let mw: BTreeMap<String, Value> = op
        .middleware_errors
        .iter()
        .map(|dt| {
            let v = ctx.visit(dt, &empty);
            (serde_json::to_string(&v).expect("valid JSON"), v)
        })
        .collect();
    let middleware_errors: Vec<Value> = mw.into_values().collect();

    let ctx_map: BTreeMap<&str, (bool, bool)> = op
        .context
        .iter()
        .map(|s| (s.key, (s.required, s.sensitive)))
        .collect();
    let context: Vec<Value> = ctx_map
        .into_iter()
        .map(|(k, (req, sens))| json!([k, req, sens]))
        .collect();

    let cursor = op.cursor.as_ref().map(|c| {
        json!([
            "cursor",
            c.field,
            c.next,
            c.previous,
            c.initial.as_str(),
            c.next_optional
        ])
    });

    let mut canonical = json!([
        "op",
        path,
        kind_str(op.kind),
        input,
        output,
        error,
        middleware_errors,
        context,
        cursor,
        ctx.defs,
    ]);
    // Appended only when set, so the hash of every non-resumable operation is unchanged.
    if op.resumable
        && let Value::Array(fields) = &mut canonical
    {
        fields.push("resumable".into());
    }
    canonical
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
            DataType::Primitive(p) => json!(["prim", format!("{p:?}")]),
            DataType::Nullable(inner) => json!(["null", self.visit(inner, generics)]),
            DataType::List(list) => json!([
                "list",
                self.visit(&list.ty, generics),
                list.length.map(|n| n as u64),
                list.unique
            ]),
            DataType::Map(m) => json!([
                "map",
                self.visit(m.key_ty(), generics),
                self.visit(m.value_ty(), generics)
            ]),
            DataType::Tuple(t) => json!([
                "tuple",
                t.elements
                    .iter()
                    .map(|e| self.visit(e, generics))
                    .collect::<Vec<_>>()
            ]),
            DataType::Intersection(parts) => json!([
                "intersection",
                parts
                    .iter()
                    .map(|p| self.visit(p, generics))
                    .collect::<Vec<_>>()
            ]),
            DataType::Struct(s) => json!([
                "struct",
                canonical_attributes(&s.attributes),
                self.visit_fields(&s.fields, generics)
            ]),
            DataType::Enum(e) => {
                // Preserve variant declaration order (significant for untagged enums).
                let variants: Vec<Value> = e
                    .variants
                    .iter()
                    .map(|(name, v)| {
                        json!([
                            name.as_ref(),
                            v.skip,
                            canonical_attributes(&v.attributes),
                            self.visit_fields(&v.fields, generics)
                        ])
                    })
                    .collect();
                json!(["enum", canonical_attributes(&e.attributes), variants])
            }
            DataType::Generic(g) => match generics.get(g.name().as_ref()) {
                Some(&idx) => json!(["generic", idx as u64]),
                None => json!(["generic-unbound", g.name().as_ref()]),
            },
            DataType::Reference(Reference::Opaque(opaque)) => {
                let mut hasher = Sha256Hasher(Sha256::new());
                opaque.hash(&mut hasher);
                json!([
                    "opaque",
                    opaque.type_name(),
                    hex_encode(&hasher.0.finalize())
                ])
            }
            DataType::Reference(Reference::Named(r)) => match &r.inner {
                NamedReferenceType::Inline { dt: inner, .. } => self.visit(inner, generics),
                NamedReferenceType::Reference { generics: args, .. } => {
                    let (idx, ordered) = self.visit_named(r, args, generics);
                    json!(["ref", idx as u64, ordered])
                }
                NamedReferenceType::Recursive(cycle) => {
                    let (idx, ordered) = self.visit_named(r, cycle.generics(), generics);
                    json!(["rec", idx as u64, ordered])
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
        let ordered_args = match ndt {
            Some(ndt) => ndt
                .generics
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
                .collect(),
            None => args
                .iter()
                .map(|(_, ty)| self.visit(ty, caller_generics))
                .collect(),
        };

        if let Some(&existing) = self.seen.get(&key) {
            return (existing, ordered_args);
        }

        let def_idx = self.defs.len();
        self.defs.push(Value::Null);
        self.seen.insert(key, def_idx);

        self.defs[def_idx] = match ndt {
            Some(ndt) => {
                let inner_generics: HashMap<String, usize> = ndt
                    .generics
                    .iter()
                    .enumerate()
                    .map(|(i, g)| (g.name.as_ref().to_owned(), i))
                    .collect();
                let body = ndt
                    .ty
                    .as_ref()
                    .map(|ty| self.visit(ty, &inner_generics))
                    .unwrap_or(Value::Null);
                serde_json::json!([ndt.generics.len() as u64, body])
            }
            None => Value::Null,
        };
        (def_idx, ordered_args)
    }

    fn visit_fields(&mut self, fields: &Fields, generics: &HashMap<String, usize>) -> Value {
        match fields {
            Fields::Unit => json!(["unit"]),
            Fields::Unnamed(u) => json!([
                "unnamed",
                u.fields
                    .iter()
                    .map(|f| self.visit_field(f, generics))
                    .collect::<Vec<_>>()
            ]),
            Fields::Named(n) => {
                // Sort named fields by wire name so declaration order never busts hashes.
                let sorted: BTreeMap<&str, &Field> =
                    n.fields.iter().map(|(k, f)| (k.as_ref(), f)).collect();
                let entries: Vec<Value> = sorted
                    .into_iter()
                    .map(|(name, f)| json!([name, self.visit_field(f, generics)]))
                    .collect();
                json!(["named", entries])
            }
        }
    }

    fn visit_field(&mut self, field: &Field, generics: &HashMap<String, usize>) -> Value {
        let ty = field
            .ty
            .as_ref()
            .map(|dt| self.visit(dt, generics))
            .unwrap_or_else(|| json!("skipped"));
        json!([field.optional, canonical_attributes(&field.attributes), ty])
    }
}

fn canonical_attributes(attrs: &Attributes) -> Value {
    let rspc_keys: Vec<String> = attrs
        .iter()
        .filter(|(k, _)| k.starts_with("rspc:"))
        .map(|(k, _)| k.to_owned())
        .collect();
    if rspc_keys.is_empty() {
        return if attrs.is_empty() {
            json!([])
        } else {
            json!(format!("{attrs:?}"))
        };
    }
    let mut cleaned = attrs.clone();
    for key in rspc_keys {
        cleaned.remove(&key);
    }
    if cleaned.is_empty() {
        json!([])
    } else {
        json!(format!("{cleaned:?}"))
    }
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
