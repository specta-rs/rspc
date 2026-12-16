//! Shared Draft 2020-12 lowering for resolved rspc procedure signatures.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Map as JsonMap, Value};
use specta::{
    datatype::{
        DataType, Enum, Fields, Generic, NamedReference, NamedReferenceType, Primitive, Reference,
    },
    Types as SpectaTypes,
};

type Bindings = Vec<(Generic, Value)>;
type Specialization = (NamedReference, Bindings);

/// Converts a group of procedure roots against one registry and definition namespace.
pub struct SchemaConverter<'a> {
    ref_prefix: &'static str,
    unsupported: Option<&'static str>,
    // Generic bodies stay inline until a recursive edge needs a named definition.
    active: Vec<Specialization>,
    types: &'a SpectaTypes,
    is_formatted: bool,
    defs: BTreeMap<String, Value>,
    decl_names: HashMap<Specialization, String>,
    used_names: BTreeSet<String>,
}

impl<'a> SchemaConverter<'a> {
    /// Set `is_formatted` for Serde wire types and supply the JSON Pointer prefix for definitions.
    pub fn new(types: &'a SpectaTypes, is_formatted: bool, ref_prefix: &'static str) -> Self {
        Self {
            ref_prefix,
            unsupported: None,
            active: Vec::new(),
            types,
            is_formatted,
            defs: BTreeMap::new(),
            decl_names: HashMap::new(),
            used_names: BTreeSet::new(),
        }
    }

    /// Convert one root. Devtools accepts best-effort schemas. Strict exporters must
    /// check [`Self::unsupported`] before publishing any part of the graph.
    pub fn schema(&mut self, ty: &DataType) -> Value {
        self.convert(ty, &Bindings::new())
    }

    /// Combine possibly overlapping typed errors, skipping uninhabited alternatives.
    pub fn alternatives(&mut self, types: &[DataType]) -> Option<Value> {
        let mut schemas = Vec::new();
        for ty in types {
            let schema = self.schema(ty);
            if schema != false && !schemas.contains(&schema) {
                schemas.push(schema);
            }
        }
        match schemas.len() {
            0 => None,
            1 => schemas.pop(),
            _ => Some(json!({ "anyOf": schemas })),
        }
    }

    /// The first approximation made while converting this graph, including nested fields.
    pub fn unsupported(&self) -> Option<&'static str> {
        self.unsupported
    }

    /// The transitive definitions referenced by all converted roots.
    pub fn into_defs(self) -> BTreeMap<String, Value> {
        self.defs
    }

    fn fallback(&mut self, reason: &'static str) -> Value {
        self.unsupported.get_or_insert(reason);
        json!({})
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
                if !matches!(map.key_ty(), DataType::Primitive(Primitive::str)) {
                    self.unsupported.get_or_insert("non-string map key");
                }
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
                .unwrap_or_else(|| self.fallback("unbound generic")),
            DataType::Reference(Reference::Named(named)) => self.convert_named_ref(named, generics),
            DataType::Reference(Reference::Opaque(_)) => self.fallback("opaque type"),
        }
    }

    fn convert_named_ref(&mut self, named: &NamedReference, outer_generics: &Bindings) -> Value {
        match &named.inner {
            NamedReferenceType::Inline { dt, .. } => self.convert(dt, outer_generics),
            NamedReferenceType::Recursive(_) => self.fallback("unresolved inline recursion"),
            NamedReferenceType::Reference { generics, .. } => {
                let decl_key = named.with_generics(Vec::new());
                let Some(ndt) = self.types.get(&decl_key) else {
                    return self.fallback("missing declaration");
                };

                // Resolve composite arguments in the caller's scope before rebinding names.
                let args: Bindings = generics
                    .iter()
                    .map(|(g, ty)| (g.clone(), self.convert(ty, outer_generics)))
                    .collect();
                let key = (decl_key, args);
                if let Some(name) = self.decl_names.get(&key) {
                    return json!({ "$ref": format!("{}{name}", self.ref_prefix) });
                }

                // Ordinary declarations always have a name. Keep generic bodies inline
                // unless a back edge needs a name for this exact specialization.
                if key.1.is_empty() || self.active.contains(&key) {
                    let name = self.alloc_def_name(&ndt.name);
                    self.decl_names.insert(key.clone(), name.clone());
                    if !key.1.is_empty() {
                        return json!({ "$ref": format!("{}{name}", self.ref_prefix) });
                    }
                } else {
                    // A changing specialization (T -> Vec<T> -> ...) may never repeat.
                    if self.active.len() >= 32 && self.active.iter().any(|(decl, _)| decl == &key.0)
                    {
                        return self.fallback("unbounded generic recursion");
                    }
                    self.active.push(key.clone());
                }
                let mut schema = ndt
                    .ty
                    .as_ref()
                    .map(|ty| self.convert(ty, &key.1))
                    .unwrap_or_else(|| self.fallback("missing declaration body"));
                if !key.1.is_empty() {
                    self.active.pop();
                }
                let Some(def_name) = self.decl_names.get(&key) else {
                    return schema;
                };

                describe(&mut schema, &ndt.docs);
                self.defs.insert(def_name.clone(), schema);
                json!({ "$ref": format!("{}{def_name}", self.ref_prefix) })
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
