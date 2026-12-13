use std::collections::{BTreeMap, BTreeSet, HashMap};

use rspc::{ProcedureInfo, Types};
use rspc_procedure::{ConcurrencyLimit, ProcedurePolicy, Procedures};
use serde_json::{json, Map as JsonMap, Value};
use specta::{
    datatype::{
        DataType, Enum, Fields, Generic, NamedReference, NamedReferenceType, Primitive, Reference,
        Struct,
    },
    Format, Types as SpectaTypes,
};
use specta_serde::{select_phase_datatype, Phase, PhasesFormat};

use crate::types::{
    kind_str, ContextHeaderMetadata, DevtoolsSchema, PolicyMetadata, ProcedureSchema,
    SourceLocation,
};

const PROTOCOL_VERSION: &str = "rspc-http-v1";

/// Build a machine-readable Draft 2020-12 JSON Schema catalog for every procedure in `types`.
///
/// Uses `specta_serde::PhasesFormat` so procedure inputs reflect the `Deserialize` wire shape
/// (for example, `#[serde(default)]` fields are optional) and outputs/errors reflect the
/// `Serialize` wire shape, matching `rspc::Typescript`.
pub fn build_schema<TCtx>(procedures: &Procedures<TCtx>, types: &Types) -> DevtoolsSchema {
    let raw_specta = types.specta_types();
    let formatted_cow = PhasesFormat.map_types(raw_specta).ok();
    let is_formatted = formatted_cow.is_some();
    let specta_types: &SpectaTypes = formatted_cow.as_deref().unwrap_or(raw_specta);

    let mut converter = SchemaConverter::new(specta_types, is_formatted);
    let mut proc_schemas = Vec::new();

    for info in types.procedures() {
        let policy = procedures
            .get(info.key.as_ref())
            .map(|p| policy_to_metadata(p.policy()))
            .unwrap_or_default();
        proc_schemas.push(convert_procedure(&mut converter, &info, policy));
    }

    let mut defs = converter.defs;
    normalize_single_direction_defs(&mut proc_schemas, &mut defs);

    DevtoolsSchema {
        protocol: PROTOCOL_VERSION.to_string(),
        procedure_count: proc_schemas.len(),
        procedures: proc_schemas,
        defs,
    }
}

/// If `PhasesFormat` split a type into `Foo_Serialize` / `Foo_Deserialize`, but only one direction
/// is actually referenced by the router's procedures, restore the clean base name `Foo` (matching
/// `rspc::Typescript`). When both directions are referenced, keep both suffixed names distinct.
fn normalize_single_direction_defs(
    procedures: &mut [ProcedureSchema],
    defs: &mut BTreeMap<String, Value>,
) {
    let mut renames: HashMap<String, String> = HashMap::new();
    let existing: BTreeSet<String> = defs.keys().cloned().collect();

    for name in &existing {
        let (base, twin) = if let Some(b) = name.strip_suffix("_Serialize") {
            (b, format!("{b}_Deserialize"))
        } else if let Some(b) = name.strip_suffix("_Deserialize") {
            (b, format!("{b}_Serialize"))
        } else {
            continue;
        };
        if !base.is_empty() && !existing.contains(&twin) && !existing.contains(base) {
            renames.insert(name.clone(), base.to_string());
        }
    }

    if renames.is_empty() {
        return;
    }

    let old_defs = std::mem::take(defs);
    for (name, mut schema) in old_defs {
        rewrite_refs(&mut schema, &renames);
        let new_name = renames.get(&name).cloned().unwrap_or(name);
        defs.insert(new_name, schema);
    }

    for proc in procedures {
        rewrite_refs(&mut proc.input_schema, &renames);
        rewrite_refs(&mut proc.output_schema, &renames);
        rewrite_refs(&mut proc.error_schema, &renames);
        if let Some(mw_err) = &mut proc.middleware_error_schema {
            rewrite_refs(mw_err, &renames);
        }
    }
}

fn rewrite_refs(value: &mut Value, renames: &HashMap<String, String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get_mut("$ref") {
                if let Some(old_name) = r.strip_prefix("#/$defs/") {
                    if let Some(new_name) = renames.get(old_name) {
                        *r = format!("#/$defs/{new_name}");
                    }
                }
            }
            for v in map.values_mut() {
                rewrite_refs(v, renames);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_refs(item, renames);
            }
        }
        _ => {}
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
    let mut expanded = BTreeSet::new();
    while let Some(name) = needed.pop_first() {
        if !expanded.insert(name.clone()) {
            continue;
        }
        if let Some(def) = schema.defs.get(&name) {
            let mut inner = BTreeSet::new();
            collect_refs(def, &mut inner);
            for next in inner {
                if !expanded.contains(&next) {
                    needed.insert(next);
                }
            }
        }
    }

    let mut defs = JsonMap::new();
    for name in expanded {
        if let Some(def) = schema.defs.get(&name) {
            defs.insert(name, def.clone());
        }
    }

    Some(json!({
        "protocol": schema.protocol,
        "procedure": proc,
        "$defs": defs,
    }))
}

fn collect_refs(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref") {
                if let Some(name) = r.strip_prefix("#/$defs/") {
                    out.insert(name.to_string());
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
    let empty_generics = HashMap::new();
    let (input_dt, output_dt, error_dt) = if converter.is_formatted {
        (
            select_phase_datatype(&info.input, converter.types, Phase::Deserialize),
            select_phase_datatype(&info.output, converter.types, Phase::Serialize),
            select_phase_datatype(&info.error, converter.types, Phase::Serialize),
        )
    } else {
        (info.input.clone(), info.output.clone(), info.error.clone())
    };

    let mut mw_schemas: Vec<Value> = Vec::new();
    for dt in &info.middleware_errors {
        let resolved = if converter.is_formatted {
            select_phase_datatype(dt, converter.types, Phase::Serialize)
        } else {
            dt.clone()
        };
        let schema = converter.convert(&resolved, &empty_generics);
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
        input_schema: converter.convert(&input_dt, &empty_generics),
        output_schema: converter.convert(&output_dt, &empty_generics),
        error_schema: converter.convert(&error_dt, &empty_generics),
        context_header,
        middleware_error_schema,
    }
}

fn policy_to_metadata(policy: &ProcedurePolicy) -> PolicyMetadata {
    let (timeout_ms, timeout_disabled) = match policy.timeout {
        None => (None, false),
        Some(Some(d)) => (
            Some(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            false,
        ),
        Some(None) => (None, true),
    };
    let (response_limit_bytes, response_limit_disabled) = match policy.response_limit {
        None => (None, false),
        Some(Some(n)) => (Some(n), false),
        Some(None) => (None, true),
    };
    let (max_concurrent_mutations, max_concurrent_mutations_unlimited) =
        match &policy.max_concurrent_mutations {
            ConcurrencyLimit::Inherit => (None, false),
            ConcurrencyLimit::Unlimited => (None, true),
            ConcurrencyLimit::Limited(lim) => (Some(lim.limit()), false),
        };

    PolicyMetadata {
        timeout_ms,
        timeout_disabled,
        response_limit_bytes,
        response_limit_disabled,
        supervise_mutations: policy.supervise_mutations,
        max_concurrent_mutations,
        max_concurrent_mutations_unlimited,
    }
}

struct SchemaConverter<'a> {
    types: &'a SpectaTypes,
    is_formatted: bool,
    defs: BTreeMap<String, Value>,
    visiting: BTreeSet<String>,
    decl_names: HashMap<NamedReference, String>,
    used_names: BTreeSet<String>,
}

impl<'a> SchemaConverter<'a> {
    fn new(types: &'a SpectaTypes, is_formatted: bool) -> Self {
        Self {
            types,
            is_formatted,
            defs: BTreeMap::new(),
            visiting: BTreeSet::new(),
            decl_names: HashMap::new(),
            used_names: BTreeSet::new(),
        }
    }

    fn alloc_def_name(&mut self, decl_key: &NamedReference, base: &str) -> String {
        if let Some(existing) = self.decl_names.get(decl_key) {
            return existing.clone();
        }
        let candidate = if self.used_names.insert(base.to_string()) {
            base.to_string()
        } else {
            let mut suffix = 2u32;
            loop {
                let name = format!("{base}_{suffix}");
                if self.used_names.insert(name.clone()) {
                    break name;
                }
                suffix = suffix.saturating_add(1);
            }
        };
        self.decl_names.insert(decl_key.clone(), candidate.clone());
        candidate
    }

    fn convert(&mut self, dt: &DataType, generics: &HashMap<Generic, DataType>) -> Value {
        match dt {
            DataType::Primitive(p) => convert_primitive(p),
            DataType::Nullable(inner) => {
                let inner_schema = self.convert(inner, generics);
                json!({ "anyOf": [inner_schema, { "type": "null" }] })
            }
            DataType::List(list) => {
                let mut obj = JsonMap::new();
                obj.insert("type".to_string(), Value::String("array".to_string()));
                obj.insert("items".to_string(), self.convert(&list.ty, generics));
                if let Some(len) = list.length {
                    obj.insert("minItems".to_string(), json!(len));
                    obj.insert("maxItems".to_string(), json!(len));
                }
                if list.unique {
                    obj.insert("uniqueItems".to_string(), Value::Bool(true));
                }
                Value::Object(obj)
            }
            DataType::Tuple(tuple) => {
                if tuple.elements.is_empty() {
                    json!({ "type": "null" })
                } else {
                    let prefix: Vec<Value> = tuple
                        .elements
                        .iter()
                        .map(|el| self.convert(el, generics))
                        .collect();
                    let len = prefix.len();
                    json!({
                        "type": "array",
                        "prefixItems": prefix,
                        "minItems": len,
                        "maxItems": len,
                    })
                }
            }
            DataType::Map(map) => {
                let value_schema = self.convert(map.value_ty(), generics);
                json!({
                    "type": "object",
                    "additionalProperties": value_schema,
                })
            }
            DataType::Struct(s) => self.convert_struct(s, generics),
            DataType::Enum(e) => self.convert_enum(e, generics),
            DataType::Intersection(parts) => {
                let all: Vec<Value> = parts.iter().map(|p| self.convert(p, generics)).collect();
                json!({ "allOf": all })
            }
            DataType::Generic(g) => generics
                .get(g)
                .cloned()
                .map(|concrete| self.convert(&concrete, generics))
                .unwrap_or_else(|| json!({})),
            DataType::Reference(Reference::Named(named)) => self.convert_named_ref(named, generics),
            DataType::Reference(Reference::Opaque(_)) => json!({}),
        }
    }

    fn convert_named_ref(
        &mut self,
        named: &NamedReference,
        outer_generics: &HashMap<Generic, DataType>,
    ) -> Value {
        match &named.inner {
            NamedReferenceType::Inline { dt, .. } => self.convert(dt, outer_generics),
            NamedReferenceType::Recursive(_) => json!({}),
            NamedReferenceType::Reference { generics, .. } => {
                let decl_key = named.with_generics(Vec::new());
                let Some(ndt) = self.types.get(&decl_key) else {
                    return json!({});
                };

                if !generics.is_empty() {
                    let mut bound = outer_generics.clone();
                    for (g, arg) in generics {
                        let resolved_arg = substitute_generics(arg, outer_generics);
                        bound.insert(g.clone(), resolved_arg);
                    }
                    return ndt
                        .ty
                        .as_ref()
                        .map(|ty| self.convert(ty, &bound))
                        .unwrap_or_else(|| json!({}));
                }

                let def_name = self.alloc_def_name(&decl_key, ndt.name.as_ref());
                let ref_val = json!({ "$ref": format!("#/$defs/{def_name}") });

                if self.defs.contains_key(&def_name) || !self.visiting.insert(def_name.clone()) {
                    return ref_val;
                }

                let mut schema = ndt
                    .ty
                    .as_ref()
                    .map(|ty| self.convert(ty, &HashMap::new()))
                    .unwrap_or_else(|| json!({}));

                if !ndt.docs.is_empty() {
                    if let Value::Object(map) = &mut schema {
                        map.entry("description".to_string())
                            .or_insert_with(|| Value::String(ndt.docs.trim().to_string()));
                    }
                }

                self.visiting.remove(&def_name);
                self.defs.insert(def_name, schema);
                ref_val
            }
        }
    }

    fn convert_struct(&mut self, s: &Struct, generics: &HashMap<Generic, DataType>) -> Value {
        self.convert_fields(&s.fields, generics)
    }

    fn convert_fields(&mut self, fields: &Fields, generics: &HashMap<Generic, DataType>) -> Value {
        match fields {
            Fields::Unit => json!({ "type": "null" }),
            Fields::Unnamed(u) => {
                let active: Vec<&DataType> =
                    u.fields.iter().filter_map(|f| f.ty.as_ref()).collect();
                match active.as_slice() {
                    [] => json!({ "type": "null" }),
                    [single] => self.convert(single, generics),
                    many => {
                        let prefix: Vec<Value> =
                            many.iter().map(|ty| self.convert(ty, generics)).collect();
                        let len = prefix.len();
                        json!({
                            "type": "array",
                            "prefixItems": prefix,
                            "minItems": len,
                            "maxItems": len,
                        })
                    }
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
                    if !field.docs.is_empty() {
                        if let Value::Object(map) = &mut prop_schema {
                            map.entry("description".to_string())
                                .or_insert_with(|| Value::String(field.docs.trim().to_string()));
                        }
                    }
                    properties.insert(name.to_string(), prop_schema);
                    if !field.optional {
                        required.push(Value::String(name.to_string()));
                    }
                }
                let mut obj = JsonMap::new();
                obj.insert("type".to_string(), Value::String("object".to_string()));
                obj.insert("properties".to_string(), Value::Object(properties));
                if !required.is_empty() {
                    obj.insert("required".to_string(), Value::Array(required));
                }
                Value::Object(obj)
            }
        }
    }

    fn convert_enum(&mut self, e: &Enum, generics: &HashMap<Generic, DataType>) -> Value {
        let active: Vec<(&str, &specta::datatype::Variant)> = e
            .variants
            .iter()
            .filter(|(_, v)| !v.skip)
            .map(|(name, v)| (name.as_ref(), v))
            .collect();

        if active.is_empty() {
            return json!(false);
        }

        // When `specta_serde` formatting ran, serde's enum representations (external, internal,
        // adjacent, untagged, renames, flatten) have already been lowered into structural variants:
        // unit variants are string literals, named variants are JSON objects, and unnamed variants
        // are bare newtypes or tuples.
        if self.is_formatted {
            let mut variants = Vec::with_capacity(active.len());
            for (name, v) in active {
                let schema = match &v.fields {
                    Fields::Unit => json!({ "const": name }),
                    Fields::Named(_) | Fields::Unnamed(_) => {
                        self.convert_fields(&v.fields, generics)
                    }
                };
                variants.push(schema);
            }
            return collapse_enum_variants(variants);
        }

        // Unformatted fallback (if a router uses an unsupported serde codec and `PhasesFormat`
        // fell back to raw Specta types): treat variants as externally tagged.
        let mut variants = Vec::with_capacity(active.len());
        for (name, v) in active {
            let schema = match &v.fields {
                Fields::Unit => json!({ "const": name }),
                _ => {
                    let inner = self.convert_fields(&v.fields, generics);
                    json!({
                        "type": "object",
                        "properties": { name: inner },
                        "required": [name],
                    })
                }
            };
            variants.push(schema);
        }
        collapse_enum_variants(variants)
    }
}

fn collapse_enum_variants(mut variants: Vec<Value>) -> Value {
    if variants.is_empty() {
        return json!(false);
    }
    if variants.len() == 1 {
        return variants.pop().unwrap_or(Value::Bool(false));
    }
    let all_string_consts: Option<Vec<Value>> = variants
        .iter()
        .map(|v| {
            let obj = v.as_object()?;
            if obj.len() == 1 {
                obj.get("const").filter(|c| c.is_string()).cloned()
            } else {
                None
            }
        })
        .collect();
    if let Some(enum_vals) = all_string_consts {
        return json!({ "type": "string", "enum": enum_vals });
    }
    json!({ "oneOf": variants })
}

fn substitute_generics(dt: &DataType, map: &HashMap<Generic, DataType>) -> DataType {
    match dt {
        DataType::Generic(g) => map.get(g).cloned().unwrap_or_else(|| dt.clone()),
        other => other.clone(),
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
