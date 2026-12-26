use std::{borrow::Cow, collections::BTreeMap, fmt, panic::Location};

use rspc_procedure::ContextSpec;
use specta::{Types as SpectaTypes, datatype::DataType};

use crate::{ProcedureKind, procedure::ProcedureType};

#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum TypesOrType {
    Type(ProcedureType),
    Types(BTreeMap<Cow<'static, str>, TypesOrType>),
}

/// Introspection metadata for a single procedure in a compiled [`crate::Router`].
#[derive(Clone, Debug)]
pub struct ProcedureInfo {
    /// Original path segments, including literal dots within a segment.
    pub path: Vec<String>,
    /// Full dot-joined procedure key (e.g. `"users.get"`).
    pub key: Cow<'static, str>,
    /// Procedure kind (`Query`, `Mutation`, or `Subscription`).
    pub kind: ProcedureKind,
    /// Specta [`DataType`] describing the procedure input.
    pub input: DataType,
    /// Specta [`DataType`] describing the procedure output.
    pub output: DataType,
    /// Specta [`DataType`] describing the procedure domain error.
    pub error: DataType,
    /// Call context values required or accepted by this procedure's middleware chain.
    pub context: Vec<ContextSpec>,
    /// Specta [`DataType`]s for every typed middleware error that this procedure's layers can return.
    pub middleware_errors: Vec<DataType>,
    /// Whether this query or invalidating mutation is eligible for inline refresh.
    pub single_flight: bool,
    /// Whether this procedure can emit freshness metadata or a change receipt.
    pub freshness_enabled: bool,
    /// Whether this mutation declares freshness writes/evictions (or takes [`crate::Deps`]).
    pub invalidates: bool,
    /// Whether this subscription yields [`crate::Tracked`] items and accepts `Last-Event-ID`.
    pub resumable: bool,
    /// Static freshness read tags declared on this query.
    pub freshness_reads: Vec<String>,
    /// Whether this query declares a server-side cursor stepper for 1-RTT infinite SFM.
    pub paginated: bool,
    /// Declarative pagination cursor contract resolved against directional Serde wire shapes.
    pub cursor: Option<crate::ResolvedCursor>,
    /// Optional static max-age in milliseconds for time-dependent queries.
    pub max_age_ms: Option<u64>,
    /// Rust source location where the procedure builder was constructed (`#[track_caller]`).
    pub location: Location<'static>,
}

/// Compiled procedure signatures and named types, available before setup via
/// [`crate::RouterPlan::contract`]. Exporters apply their own formatting and validation.
pub struct Types {
    pub(crate) types: SpectaTypes,
    pub(crate) procedures: BTreeMap<Cow<'static, str>, TypesOrType>,
    pub(crate) freshness_enabled: bool,
}

impl fmt::Debug for Types {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Types")
            .field("procedure_count", &self.procedures().len())
            .finish()
    }
}

impl Types {
    /// Access the collected Specta named-type registry referenced by procedure signatures.
    pub fn specta_types(&self) -> &SpectaTypes {
        &self.types
    }

    /// Whether the compiled router enables server-side freshness metadata or change tracking.
    pub fn freshness_enabled(&self) -> bool {
        self.freshness_enabled
    }

    /// Return unique [`ContextSpec`] declarations across all procedures in deterministic key order.
    /// `required` is `true` if at least one procedure requires the key.
    pub fn context_specs(&self) -> Vec<ContextSpec> {
        let mut by_key: BTreeMap<&'static str, ContextSpec> = BTreeMap::new();
        visit_procedures(&self.procedures, &mut Vec::new(), &mut |_, ty| {
            for &spec in &ty.context {
                by_key
                    .entry(spec.key)
                    .and_modify(|existing| existing.required |= spec.required)
                    .or_insert(spec);
            }
        });
        by_key.into_values().collect()
    }

    /// Return introspection metadata for every procedure in lexicographic path segment order.
    pub fn procedures(&self) -> Vec<ProcedureInfo> {
        let mut out = Vec::new();
        visit_procedures(&self.procedures, &mut Vec::new(), &mut |path, ty| {
            out.push(ProcedureInfo {
                path: path.iter().map(|s| (*s).to_owned()).collect(),
                key: Cow::Owned(path.join(".")),
                single_flight: ty.single_flight,
                freshness_enabled: ty.freshness_enabled,
                invalidates: ty.invalidates,
                resumable: ty.resumable,
                freshness_reads: ty.freshness_reads.clone(),
                paginated: ty.paginated,
                cursor: ty.cursor.clone(),
                max_age_ms: ty.max_age_ms,
                kind: ty.kind,
                input: ty.input.clone(),
                output: ty.output.clone(),
                error: ty.error.clone(),
                context: ty.context.clone(),
                middleware_errors: ty.middleware_errors.clone(),
                location: ty.location,
            });
        });
        out
    }
}

/// Share segment ordering across introspection and both runtime projections.
pub(crate) fn visit_procedures<'a>(
    tree: &'a BTreeMap<Cow<'static, str>, TypesOrType>,
    path: &mut Vec<&'a str>,
    visit: &mut impl FnMut(&[&'a str], &'a ProcedureType),
) {
    for (segment, node) in tree {
        path.push(segment);
        match node {
            TypesOrType::Type(ty) => visit(path, ty),
            TypesOrType::Types(children) => visit_procedures(children, path, visit),
        }
        path.pop();
    }
}
