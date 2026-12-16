use std::{borrow::Cow, collections::BTreeMap, fmt, panic::Location};

use rspc_procedure::ContextHeaderSpec;
use specta::{datatype::DataType, Types as SpectaTypes};

use crate::{procedure::ProcedureType, ProcedureKind};

#[derive(Clone)]
pub(crate) enum TypesOrType {
    Type(ProcedureType),
    Types(BTreeMap<Cow<'static, str>, TypesOrType>),
}

/// Introspection metadata for a single procedure in a compiled [`crate::Router`].
#[derive(Clone, Debug)]
pub struct ProcedureInfo {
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
    /// Context headers required or accepted by this procedure's middleware chain.
    pub context_headers: Vec<ContextHeaderSpec>,
    /// Specta [`DataType`]s for every typed middleware error that this procedure's layers can return.
    pub middleware_errors: Vec<DataType>,
    /// Rust source location where the procedure builder was constructed (`#[track_caller]`).
    pub location: Location<'static>,
}

/// Compiled procedure signatures and named types, available before setup via
/// [`crate::RouterPlan::contract`]. Exporters apply their own formatting and validation.
pub struct Types {
    pub(crate) types: SpectaTypes,
    pub(crate) procedures: BTreeMap<Cow<'static, str>, TypesOrType>,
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

    /// Return introspection metadata for every procedure in sorted dot-joined key order.
    pub fn procedures(&self) -> Vec<ProcedureInfo> {
        let mut out = Vec::new();
        collect_procedure_info(&self.procedures, None, &mut out);
        out
    }
}

fn collect_procedure_info(
    tree: &BTreeMap<Cow<'static, str>, TypesOrType>,
    prefix: Option<&str>,
    out: &mut Vec<ProcedureInfo>,
) {
    for (segment, node) in tree {
        let full_key: Cow<'static, str> = match prefix {
            None => segment.clone(),
            Some(p) => Cow::Owned(format!("{p}.{segment}")),
        };
        match node {
            TypesOrType::Type(ty) => out.push(ProcedureInfo {
                key: full_key,
                kind: ty.kind,
                input: ty.input.clone(),
                output: ty.output.clone(),
                error: ty.error.clone(),
                context_headers: ty.context_headers.clone(),
                middleware_errors: ty.middleware_errors.clone(),
                location: ty.location,
            }),
            TypesOrType::Types(children) => {
                collect_procedure_info(children, Some(full_key.as_ref()), out);
            }
        }
    }
}
