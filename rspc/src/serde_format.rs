//! Shared directional Serde resolution for schema exporters.
use crate::{types::TypesOrType, Types};
use specta::{
    datatype::{
        Attributes, DataType, Field, Fields, NamedDataType, NamedReference, NamedReferenceType,
        Primitive, Reference,
    },
    Format, FormatError, Types as SpectaTypes,
};
use specta_serde::{select_phase_datatype, Phase, PhasesFormat};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
};

/// Internal module path for temporary probe declarations used during phased resolution.
const PHASE_PROBE_MODULE: &str = "__rspc_internal_phase_probe";

pub(crate) type ProcedureTree = BTreeMap<Cow<'static, str>, TypesOrType>;

impl Types {
    /// Resolve Serde wire shapes for introspection. Inputs use Deserialize, results and
    /// errors use Serialize. The returned registry belongs to these resolved signatures.
    pub fn serde_wire_types(&self) -> Result<Self, FormatError> {
        resolve(&self.types, &self.procedures)
    }
}

fn resolve(types: &SpectaTypes, procedures: &ProcedureTree) -> Result<Types, FormatError> {
    let mut working = types.clone();
    let mut selected_tree = procedures.clone();
    // Work around `specta-serde`'s `has_local_phase_difference` not descending into
    // `NamedReferenceType::Inline { dt }`, which would otherwise rewrite inlined directional
    // structs in `Unified` mode and drop `skip_serializing`/`skip_deserializing` fields.
    visit_declarations(&mut working, unwrap_inline_references);
    declare_procedure_probes(&mut selected_tree, &mut working);

    let mut resolved = PhasesFormat.map_types(&working)?.into_owned();

    // Extract every procedure's phase-formatted input (Deserialize), output (Serialize), and
    // error (Serialize) from the synthetic probes.
    visit_signature_types(&mut selected_tree, &mut |ty, phase| {
        let selected = select_phase_datatype(ty, &resolved, phase);
        *ty = match &selected {
            DataType::Reference(Reference::Named(target)) => resolved
                .get(target)
                .and_then(|ndt| ndt.ty.clone())
                .unwrap_or(selected),
            _ => selected,
        };
    });

    // Collapse any split pair whose Serialize and Deserialize halves ended up identical.
    let merged = merge_identical_halves(&mut resolved);

    // Collect the roots of the reachable declarations, including all middleware errors.
    let mut queue = Vec::new();
    visit_signature_types(&mut selected_tree, &mut |ty, _| {
        if !merged.is_empty() {
            redirect_datatype(ty, &merged);
        }
        collect_named_references(ty, &mut queue);
    });
    let mut reached = HashSet::new();
    while let Some(r) = queue.pop() {
        let key = bare_ref(&r);
        if !reached.insert(key.clone()) {
            continue;
        }
        if let Some(ty) = resolved.get_mut(&key).and_then(|ndt| ndt.ty.as_mut()) {
            collect_named_references(ty, &mut queue);
        }
    }

    // Usage-aware naming for split pairs:
    // - Both halves reached -> keep `PhasesFormat`'s names (`Name_Serialize` / `Name_Deserialize`
    //   or explicit per-phase `#[serde(rename(serialize = ..., deserialize = ...))]`).
    // - Only one half reached -> drop the auto-added `_Serialize` / `_Deserialize` suffix so
    //   single-direction types keep their clean original name.
    let mut renames: HashMap<NamedReference, String> = HashMap::new();
    for (_, ndt) in resolved.iter_references() {
        let Some((ser_ref, de_ref)) = split_wrapper_halves(ndt) else {
            continue;
        };
        let ser = bare_ref(&ser_ref);
        let de = bare_ref(&de_ref);
        let (key, suffix) = match (reached.contains(&ser), reached.contains(&de)) {
            (true, false) => (ser, "Serialize"),
            (true, true) if ser == de => (ser, "Serialize"),
            (false, true) => (de, "Deserialize"),
            _ => continue,
        };
        if resolved
            .get(&key)
            .is_some_and(|half| half.name == format!("{}_{suffix}", ndt.name))
        {
            renames.insert(key, ndt.name.to_string());
        }
    }

    let all_refs: Vec<_> = resolved
        .iter_references()
        .map(|(r, _)| bare_ref(&r))
        .collect();
    for key in all_refs {
        if let Some(ndt) = resolved.get_mut(&key) {
            if !reached.contains(&key) {
                ndt.ty = None;
            } else if let Some(new_name) = renames.remove(&key) {
                ndt.name = Cow::Owned(new_name);
            }
        }
    }

    Ok(Types {
        types: resolved,
        procedures: selected_tree,
    })
}

fn bare_ref(r: &NamedReference) -> NamedReference {
    r.with_generics(Vec::new())
}

pub(crate) fn visit_declarations(types: &mut SpectaTypes, mut f: impl FnMut(&mut DataType)) {
    types.for_each_named_mut(|ndt| {
        if let Some(ty) = &mut ndt.ty {
            f(ty);
        }
    });
}

fn unwrap_inline_references(dt: &mut DataType) {
    visit_datatype(dt, &mut |node| {
        while let DataType::Reference(Reference::Named(r)) = node {
            if let NamedReferenceType::Inline { dt: inner, .. } = &mut r.inner {
                let replacement =
                    std::mem::replace(inner.as_mut(), DataType::Primitive(Primitive::bool));
                *node = replacement;
            } else {
                break;
            }
        }
        true
    });
}

pub(crate) fn visit_signature_types(
    tree: &mut ProcedureTree,
    f: &mut impl FnMut(&mut DataType, Phase),
) {
    for node in tree.values_mut() {
        match node {
            TypesOrType::Types(children) => visit_signature_types(children, f),
            TypesOrType::Type(p) => {
                f(&mut p.input, Phase::Deserialize);
                f(&mut p.output, Phase::Serialize);
                f(&mut p.error, Phase::Serialize);
                for ty in &mut p.middleware_errors {
                    f(ty, Phase::Serialize);
                }
            }
        }
    }
}

// Keep each probe reference in its own signature slot until PhasesFormat has run.
// This avoids a parallel tree of handles and a second pass in exactly the same order.
fn declare_procedure_probes(tree: &mut ProcedureTree, types: &mut SpectaTypes) {
    let mut idx = 0;
    visit_signature_types(tree, &mut |ty, phase| {
        let mut probe = NamedDataType::new(format!("__rspc_probe_{idx}"));
        probe.module_path = Cow::Borrowed(PHASE_PROBE_MODULE);
        // PhasesFormat's local difference check stops at named references, even
        // when a generic argument is an inline directional struct. Force the
        // signature's phase explicitly, leaving a trivial unused half. Opaque
        // roots may already be Phased overrides and must not be wrapped twice.
        unwrap_inline_references(ty);
        let unused = DataType::Primitive(Primitive::bool);
        let signature = std::mem::replace(ty, unused.clone());
        probe.ty = Some(match (&signature, phase) {
            (DataType::Primitive(_) | DataType::Reference(Reference::Opaque(_)), _) => signature,
            (_, Phase::Serialize) => specta_serde::phased(signature, unused),
            (_, Phase::Deserialize) => specta_serde::phased(unused, signature),
        });
        *ty = DataType::Reference(Reference::Named(types.declare(probe)));
        idx += 1;
    });
}

fn split_wrapper_halves(ndt: &NamedDataType) -> Option<(NamedReference, NamedReference)> {
    let DataType::Enum(e) = ndt.ty.as_ref()? else {
        return None;
    };
    if e.attributes
        .get("specta:phase_wrapper")
        .and_then(|v| v.downcast_ref::<bool>())
        != Some(&true)
    {
        return None;
    }
    let find_half = |variant: &str| {
        let (_, v) = e.variants.iter().find(|(name, _)| name == variant)?;
        let Fields::Unnamed(fields) = &v.fields else {
            return None;
        };
        let [field] = fields.fields.as_slice() else {
            return None;
        };
        match field.ty.as_ref()? {
            DataType::Reference(Reference::Named(r)) => Some(r.clone()),
            _ => None,
        }
    };
    Some((find_half("Serialize")?, find_half("Deserialize")?))
}

/// Collapse split pairs whose `Serialize` and `Deserialize` halves have structurally identical
/// wire shapes (for example, a `serialize_with` field whose `#[specta(type = ...)]` already fixes
/// the shape in both directions). Returns `bare_deserialize_ref -> bare_serialize_ref`.
fn merge_identical_halves(types: &mut SpectaTypes) -> HashMap<NamedReference, NamedReference> {
    // Explicit per-phase renames must remain distinct even for identical bodies.
    let mut identical: HashMap<_, _> = types
        .iter_references()
        .filter(|(_, ndt)| ndt.module_path != PHASE_PROBE_MODULE)
        .filter_map(|(_, ndt)| {
            let (s, d) = split_wrapper_halves(ndt)?;
            let (s, d) = (bare_ref(&s), bare_ref(&d));
            (types.get(&s)?.name == format!("{}_Serialize", ndt.name)
                && types.get(&d)?.name == format!("{}_Deserialize", ndt.name))
            .then_some((d, s))
        })
        .collect();

    // Start with all candidate pairs unified. Removing a pair can reveal a
    // difference in a parent, so compare again until the mapping stabilizes.
    while !identical.is_empty() {
        let previous = identical.clone();
        let shape = |key: &NamedReference| {
            let mut ty = types.get(key)?.ty.clone()?;
            redirect_datatype(&mut ty, &previous);
            strip_non_wire_metadata(&mut ty);
            Some(ty)
        };
        identical.retain(|d, s| shape(d) == shape(s));
        if identical.len() == previous.len() {
            break;
        }
    }

    if !identical.is_empty() {
        visit_declarations(types, |ty| redirect_datatype(ty, &identical));
    }

    identical
}

// All targets were resolved in merge_identical_halves and are still registered.
fn redirect_datatype(dt: &mut DataType, merged: &HashMap<NamedReference, NamedReference>) {
    visit_datatype(dt, &mut |node| {
        if let DataType::Reference(Reference::Named(r)) = node {
            if let NamedReferenceType::Reference { generics, .. } = &r.inner {
                if let Some(target) = merged.get(&bare_ref(r)) {
                    *r = target.with_generics(generics.clone());
                }
            }
        }
        true
    });
}

fn for_each_field(fields: &mut Fields, mut f: impl FnMut(&mut Field)) {
    match fields {
        Fields::Unit => {}
        Fields::Unnamed(u) => u.fields.iter_mut().for_each(f),
        Fields::Named(n) => n.fields.iter_mut().for_each(|(_, field)| f(field)),
    }
}

fn strip_non_wire_metadata(dt: &mut DataType) {
    fn clean_fields(fields: &mut Fields) {
        for_each_field(fields, |field| {
            field.attributes = Attributes::default();
            field.docs = Cow::Borrowed("");
            field.deprecated = None;
        });
    }

    visit_datatype(dt, &mut |node| {
        match node {
            DataType::Struct(s) => {
                s.attributes = Attributes::default();
                clean_fields(&mut s.fields);
            }
            DataType::Enum(e) => {
                e.attributes = Attributes::default();
                for (_, variant) in &mut e.variants {
                    variant.attributes = Attributes::default();
                    variant.docs = Cow::Borrowed("");
                    variant.deprecated = None;
                    clean_fields(&mut variant.fields);
                }
            }
            _ => {}
        }
        true
    });
}

fn collect_named_references(dt: &mut DataType, out: &mut Vec<NamedReference>) {
    visit_datatype(dt, &mut |node| {
        if let DataType::Reference(Reference::Named(r)) = node {
            if !matches!(r.inner, NamedReferenceType::Inline { .. }) {
                out.push(r.clone());
            }
        }
        true
    });
}

pub(crate) fn visit_datatype(dt: &mut DataType, f: &mut impl FnMut(&mut DataType) -> bool) {
    if !f(dt) {
        return;
    }
    match dt {
        DataType::List(l) => visit_datatype(&mut l.ty, f),
        DataType::Map(m) => {
            visit_datatype(m.key_ty_mut(), f);
            visit_datatype(m.value_ty_mut(), f);
        }
        DataType::Struct(s) => visit_fields(&mut s.fields, f),
        DataType::Enum(e) => {
            for (_, variant) in &mut e.variants {
                visit_fields(&mut variant.fields, f);
            }
        }
        DataType::Tuple(t) => {
            for elem in &mut t.elements {
                visit_datatype(elem, f);
            }
        }
        DataType::Nullable(inner) => visit_datatype(inner, f),
        DataType::Intersection(parts) => {
            for part in parts {
                visit_datatype(part, f);
            }
        }
        DataType::Reference(Reference::Named(r)) => match &mut r.inner {
            NamedReferenceType::Inline { dt, .. } => visit_datatype(dt, f),
            NamedReferenceType::Reference { generics, .. } => {
                for (_, arg) in generics {
                    visit_datatype(arg, f);
                }
            }
            NamedReferenceType::Recursive(_) => {}
        },
        DataType::Primitive(_) | DataType::Generic(_) | DataType::Reference(_) => {}
    }
}

fn visit_fields(fields: &mut Fields, f: &mut impl FnMut(&mut DataType) -> bool) {
    for_each_field(fields, |field| {
        if let Some(ty) = &mut field.ty {
            visit_datatype(ty, f);
        }
    });
}
