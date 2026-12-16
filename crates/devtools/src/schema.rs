use std::collections::{BTreeMap, BTreeSet, HashMap};

use rspc::{ProcedureInfo, Types};
use rspc_procedure::{ConcurrencyLimit, ProcedurePolicy, Procedures};
use serde_json::{json, Map as JsonMap, Value};
use specta::{
    datatype::{
        DataType, Enum, Fields, Generic, NamedReference, NamedReferenceType, Primitive, Reference,
    },
    Types as SpectaTypes,
};

use crate::types::{
    kind_str, ContextHeaderMetadata, DevtoolsSchema, PolicyMetadata, ProcedureSchema,
    SourceLocation,
};

/// Build a machine-readable Draft 2020-12 JSON Schema catalog for every procedure in `types`.
///
/// Uses `specta_serde::PhasesFormat` so procedure inputs reflect the `Deserialize` wire shape
/// (for example, `#[serde(default)]` fields are optional) and outputs/errors reflect the
/// `Serialize` wire shape, matching `rspc::Typescript`.
pub fn build_schema<TCtx>(procedures: &Procedures<TCtx>, types: &Types) -> DevtoolsSchema {
    let resolved = types.serde_wire_types().ok();
    let types = resolved.as_ref().unwrap_or(types);
    let mut converter = SchemaConverter::new(types.specta_types(), resolved.is_some());
    let mut proc_schemas = Vec::new();

    for info in types.procedures() {
        let policy = procedures
            .get(info.key.as_ref())
            .map(|p| policy_to_metadata(p.policy()))
            .unwrap_or_default();
        proc_schemas.push(convert_procedure(&mut converter, &info, policy));
    }

    DevtoolsSchema {
        protocol: format!("rspc-v{}", rspc_protocol::VERSION),
        procedure_count: proc_schemas.len(),
        procedures: proc_schemas,
        defs: converter.defs,
    }
}

/// Extract a compact schema object for a single procedure along with only the transitive `$defs`
/// it references, minimizing agent token usage.
pub fn procedure_schema_bundle(schema: &DevtoolsSchema, key: &str) -> Option<Value> {
    let proc = schema.procedures.iter().find(|p| p.key == key)?;
    let mut needed = BTreeSet::new();
    collect_refs(&proc.input_schema, &mut needed);
    collect_refs(&proc.output_schema, &mut needed);
    collect_refs(&proc.error_schema, &mut needed);
    if let Some(mw_err) = &proc.middleware_error_schema {
        collect_refs(mw_err, &mut needed);
    }

    // Fixed-point expansion for transitive `$ref` dependencies in `$defs`.
    let mut defs = BTreeMap::new();
    while let Some(name) = needed.pop_first() {
        if let Some(def) = schema.defs.get(name) {
            if defs.insert(name, def).is_none() {
                collect_refs(def, &mut needed);
            }
        }
    }

    Some(json!({
        "protocol": schema.protocol,
        "procedure": proc,
        "$defs": defs,
    }))
}

fn collect_refs<'a>(value: &'a Value, out: &mut BTreeSet<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref") {
                if let Some(name) = r.strip_prefix("#/$defs/") {
                    out.insert(name);
                }
            }
            for v in map.values() {
                collect_refs(v, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

fn convert_procedure(
    converter: &mut SchemaConverter<'_>,
    info: &ProcedureInfo,
    policy: PolicyMetadata,
) -> ProcedureSchema {
    let empty_generics = Bindings::new();
    let mut convert = |dt: &DataType| converter.convert(dt, &empty_generics);

    let mut mw_schemas = Vec::new();
    for dt in &info.middleware_errors {
        let schema = convert(dt);
        if schema != Value::Bool(false) && !mw_schemas.contains(&schema) {
            mw_schemas.push(schema);
        }
    }
    let middleware_error_schema = match mw_schemas.len() {
        0 => None,
        1 => mw_schemas.pop(),
        _ => Some(json!({ "anyOf": mw_schemas })),
    };

    let context_header = info
        .context_headers
        .iter()
        .map(|spec| ContextHeaderMetadata {
            key: spec.key.to_string(),
            header: spec.header.to_string(),
            required: spec.required,
        })
        .collect();

    ProcedureSchema {
        key: info.key.to_string(),
        kind: kind_str(info.kind).to_string(),
        source: SourceLocation {
            file: info.location.file().to_string(),
            line: info.location.line(),
            column: info.location.column(),
        },
        policy,
        input_schema: convert(&info.input),
        output_schema: convert(&info.output),
        error_schema: convert(&info.error),
        context_header,
        middleware_error_schema,
    }
}

fn policy_to_metadata(policy: &ProcedurePolicy) -> PolicyMetadata {
    let (max_concurrent_mutations, max_concurrent_mutations_unlimited) =
        match &policy.max_concurrent_mutations {
            ConcurrencyLimit::Inherit => (None, false),
            ConcurrencyLimit::Unlimited => (None, true),
            ConcurrencyLimit::Limited(lim) => (Some(lim.limit()), false),
        };

    PolicyMetadata {
        timeout_ms: policy
            .timeout
            .flatten()
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
        timeout_disabled: policy.timeout == Some(None),
        response_limit_bytes: policy.response_limit.flatten(),
        response_limit_disabled: policy.response_limit == Some(None),
        supervise_mutations: policy.supervise_mutations,
        max_concurrent_mutations,
        max_concurrent_mutations_unlimited,
    }
}

type Bindings = Vec<(Generic, Value)>;
type Specialization = (NamedReference, Bindings);

struct SchemaConverter<'a> {
    // Generic bodies stay inline until a recursive edge needs a named definition.
    active: Vec<Specialization>,
    types: &'a SpectaTypes,
    is_formatted: bool,
    defs: BTreeMap<String, Value>,
    decl_names: HashMap<Specialization, String>,
    used_names: BTreeSet<String>,
}

impl<'a> SchemaConverter<'a> {
    fn new(types: &'a SpectaTypes, is_formatted: bool) -> Self {
        Self {
            active: Vec::new(),
            types,
            is_formatted,
            defs: BTreeMap::new(),
            decl_names: HashMap::new(),
            used_names: BTreeSet::new(),
        }
    }

    fn alloc_def_name(&mut self, base: &str) -> String {
        let mut name = base.to_owned();
        let mut suffix = 2;
        while !self.used_names.insert(name.clone()) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        name
    }

    fn convert(&mut self, dt: &DataType, generics: &Bindings) -> Value {
        match dt {
            DataType::Primitive(p) => convert_primitive(p),
            DataType::Nullable(inner) => {
                let inner_schema = self.convert(inner, generics);
                json!({ "anyOf": [inner_schema, { "type": "null" }] })
            }
            DataType::List(list) => {
                let mut schema = json!({ "type": "array" });
                schema["items"] = self.convert(&list.ty, generics);
                if let Some(len) = list.length {
                    schema["minItems"] = len.into();
                    schema["maxItems"] = len.into();
                }
                if list.unique {
                    schema["uniqueItems"] = true.into();
                }
                schema
            }
            DataType::Tuple(tuple) => self.tuple(tuple.elements.iter(), generics),
            DataType::Map(map) => {
                let value_schema = self.convert(map.value_ty(), generics);
                json!({
                    "type": "object",
                    "additionalProperties": value_schema,
                })
            }
            DataType::Struct(s) => self.convert_fields(&s.fields, generics),
            DataType::Enum(e) => self.convert_enum(e, generics),
            DataType::Intersection(parts) => {
                let all: Vec<Value> = parts.iter().map(|p| self.convert(p, generics)).collect();
                json!({ "allOf": all })
            }
            DataType::Generic(g) => generics
                .iter()
                .find(|(param, _)| param == g)
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| json!({})),
            DataType::Reference(Reference::Named(named)) => self.convert_named_ref(named, generics),
            DataType::Reference(Reference::Opaque(_)) => json!({}),
        }
    }

    fn convert_named_ref(&mut self, named: &NamedReference, outer_generics: &Bindings) -> Value {
        match &named.inner {
            NamedReferenceType::Inline { dt, .. } => self.convert(dt, outer_generics),
            NamedReferenceType::Recursive(_) => json!({}),
            NamedReferenceType::Reference { generics, .. } => {
                let decl_key = named.with_generics(Vec::new());
                let Some(ndt) = self.types.get(&decl_key) else {
                    return json!({});
                };

                // Resolve composite arguments in the caller's scope before rebinding names.
                let args: Bindings = generics
                    .iter()
                    .map(|(g, ty)| (g.clone(), self.convert(ty, outer_generics)))
                    .collect();
                let key = (decl_key, args);
                if let Some(name) = self.decl_names.get(&key) {
                    return json!({ "$ref": format!("#/$defs/{name}") });
                }

                // Ordinary declarations always have a name. Keep generic bodies inline
                // unless a back edge needs a name for this exact specialization.
                if key.1.is_empty() || self.active.contains(&key) {
                    let name = self.alloc_def_name(&ndt.name);
                    self.decl_names.insert(key.clone(), name.clone());
                    if !key.1.is_empty() {
                        return json!({ "$ref": format!("#/$defs/{name}") });
                    }
                } else {
                    // A changing specialization (T -> Vec<T> -> ...) may never repeat.
                    if self.active.len() >= 32 && self.active.iter().any(|(decl, _)| decl == &key.0)
                    {
                        return json!({});
                    }
                    self.active.push(key.clone());
                }
                let mut schema = ndt
                    .ty
                    .as_ref()
                    .map(|ty| self.convert(ty, &key.1))
                    .unwrap_or_else(|| json!({}));
                if !key.1.is_empty() {
                    self.active.pop();
                }
                let Some(def_name) = self.decl_names.get(&key) else {
                    return schema;
                };

                describe(&mut schema, &ndt.docs);
                self.defs.insert(def_name.clone(), schema);
                json!({ "$ref": format!("#/$defs/{def_name}") })
            }
        }
    }

    fn tuple<'t>(
        &mut self,
        fields: impl Iterator<Item = &'t DataType>,
        generics: &Bindings,
    ) -> Value {
        let items: Vec<_> = fields.map(|ty| self.convert(ty, generics)).collect();
        match items.len() {
            0 => json!({ "type": "null" }),
            len => {
                json!({ "type": "array", "prefixItems": items, "minItems": len, "maxItems": len })
            }
        }
    }

    fn convert_fields(&mut self, fields: &Fields, generics: &Bindings) -> Value {
        match fields {
            Fields::Unit => json!({ "type": "null" }),
            Fields::Unnamed(u) => {
                let fields: Vec<_> = u.fields.iter().filter_map(|f| f.ty.as_ref()).collect();
                match fields.as_slice() {
                    [single] => self.convert(single, generics),
                    _ => self.tuple(fields.into_iter(), generics),
                }
            }
            Fields::Named(n) => {
                let mut properties = JsonMap::new();
                let mut required = Vec::new();
                for (name, field) in &n.fields {
                    let Some(ty) = &field.ty else {
                        continue;
                    };
                    let mut prop_schema = self.convert(ty, generics);
                    describe(&mut prop_schema, &field.docs);
                    properties.insert(name.to_string(), prop_schema);
                    if !field.optional {
                        required.push(Value::String(name.to_string()));
                    }
                }
                let mut schema = json!({ "type": "object" });
                schema["properties"] = Value::Object(properties);
                if !required.is_empty() {
                    schema["required"] = Value::Array(required);
                }
                schema
            }
        }
    }

    fn convert_enum(&mut self, e: &Enum, generics: &Bindings) -> Value {
        let mut untagged = e.attributes.contains_key("serde:container:untagged");
        let mut variants = Vec::new();
        for (name, variant) in &e.variants {
            if variant.skip {
                continue;
            }
            untagged |= variant.attributes.contains_key("serde:variant:untagged");
            variants.push(match &variant.fields {
                Fields::Unit => json!({ "const": name }),
                // PhasesFormat has already applied Serde's enum representation.
                fields if self.is_formatted => self.convert_fields(fields, generics),
                // Unsupported codecs fall back to raw Specta with external tags.
                fields => json!({
                    "type": "object",
                    "properties": { name.as_ref(): self.convert_fields(fields, generics) },
                    "required": [name],
                }),
            });
        }
        collapse_enum_variants(variants, self.is_formatted && untagged)
    }
}

fn describe(schema: &mut Value, docs: &str) {
    if let Value::Object(map) = schema {
        if !docs.is_empty() {
            map.entry("description")
                .or_insert_with(|| Value::String(docs.trim().to_owned()));
        }
    }
}

fn collapse_enum_variants(mut variants: Vec<Value>, untagged: bool) -> Value {
    if variants.is_empty() {
        return json!(false);
    }
    if variants.len() == 1 {
        return variants.pop().unwrap_or(Value::Bool(false));
    }
    let all_string_consts: Option<Vec<_>> = variants
        .iter()
        .map(|v| {
            let obj = v.as_object()?;
            (obj.len() == 1).then_some(obj.get("const")?.as_str()?)
        })
        .collect();
    if let Some(enum_vals) = all_string_consts {
        return json!({ "type": "string", "enum": enum_vals });
    }
    // Untagged alternatives may overlap, including two integer widths.
    if untagged {
        json!({ "anyOf": variants })
    } else {
        json!({ "oneOf": variants })
    }
}

fn convert_primitive(p: &Primitive) -> Value {
    match p {
        Primitive::i8
        | Primitive::i16
        | Primitive::i32
        | Primitive::i64
        | Primitive::i128
        | Primitive::isize => json!({ "type": "integer" }),
        Primitive::u8
        | Primitive::u16
        | Primitive::u32
        | Primitive::u64
        | Primitive::u128
        | Primitive::usize => json!({ "type": "integer", "minimum": 0 }),
        Primitive::f16 | Primitive::f32 | Primitive::f64 | Primitive::f128 => {
            json!({ "type": "number" })
        }
        Primitive::bool => json!({ "type": "boolean" }),
        Primitive::char | Primitive::str => json!({ "type": "string" }),
    }
}
