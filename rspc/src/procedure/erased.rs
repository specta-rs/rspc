use std::{panic::Location, sync::Arc, time::Duration};

use rspc_procedure::{
    RegisteredContextHeader,
    freshness::{CursorStepper, FreshnessRuntime},
};
use specta::{Types as SpectaTypes, datatype::DataType};

use crate::{
    Failure, ProcedureKind, ProcedureMeta,
    context_header::FromContextHeader,
    middleware::{ContextLayer, MiddlewareErrorTypeFn, Root, error_type},
};

pub(crate) type Handler<C> = Arc<
    dyn Fn(
            Root<C>,
            rspc_procedure::DynInput,
            rspc_procedure::ParsedContextHeaders,
            Option<String>,
        ) -> rspc_procedure::ProcedureStream
        + Send
        + Sync,
>;

#[derive(Default, Clone)]
pub(crate) struct ErasedFreshness {
    pub(crate) static_reads: Vec<String>,
    pub(crate) static_writes: Vec<String>,
    pub(crate) static_evicts: Vec<String>,
    pub(crate) has_deps: bool,
    pub(crate) cursor: Option<(crate::cursor::PendingCursor, Location<'static>)>,
    pub(crate) cursor_stepper: Option<CursorStepper>,
    pub(crate) next_page_location: Option<Location<'static>>,
    pub(crate) pagination_conflict: Option<Location<'static>>,
    pub(crate) max_age: Option<Duration>,
    pub(crate) unversioned: bool,
}

impl ErasedFreshness {
    pub(crate) fn is_configured(&self) -> bool {
        !self.static_reads.is_empty()
            || !self.static_writes.is_empty()
            || !self.static_evicts.is_empty()
            || self.has_deps
            || self.max_age.is_some()
            || self.unversioned
    }

    pub(crate) fn has_writes(&self) -> bool {
        !self.static_writes.is_empty() || !self.static_evicts.is_empty() || self.has_deps
    }
}

#[derive(Clone)]
pub(crate) struct BoundFreshness {
    pub(crate) runtime: Option<FreshnessRuntime>,
    pub(crate) static_reads: Vec<String>,
    pub(crate) static_writes: Vec<String>,
    pub(crate) static_evicts: Vec<String>,
    pub(crate) max_age: Option<Duration>,
    pub(crate) unversioned: bool,
}

pub(crate) type BindHandler<C> = Box<
    dyn FnOnce(
        ProcedureMeta,
        Option<Vec<rspc_procedure::Invalidation>>,
        Option<BoundFreshness>,
    ) -> Handler<C>,
>;

pub struct ErasedProcedure<TCtx> {
    pub(crate) factory: Option<(std::any::TypeId, Location<'static>)>,
    pub(crate) invalidates: bool,
    pub(crate) families: Vec<(std::any::TypeId, &'static str, Location<'static>)>,
    pub(crate) setup: Vec<super::SetupHook>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) freshness: ErasedFreshness,
    pub(crate) context_headers: Vec<RegisteredContextHeader>,
    pub(crate) middleware_errors: Vec<MiddlewareErrorTypeFn>,
    pub(crate) signature: fn(&mut SpectaTypes) -> (DataType, DataType, DataType),
    pub(crate) bind: BindHandler<TCtx>,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`

impl<C: Send + 'static> ErasedProcedure<C> {
    pub(crate) fn wrap<B: Send + 'static, H: FromContextHeader, E: Failure + Send>(
        mut self,
        layer: ContextLayer<B, C>,
        mut setup: Vec<super::SetupHook>,
    ) -> ErasedProcedure<B> {
        if let Some(header) = H::registration() {
            self.context_headers.insert(0, header);
        }
        self.middleware_errors.insert(0, error_type::<E>);
        setup.extend(self.setup);
        ErasedProcedure {
            factory: self.factory,
            invalidates: self.invalidates,
            families: self.families,
            setup,
            location: self.location,
            kind: self.kind,
            policy: self.policy,
            freshness: self.freshness,
            context_headers: self.context_headers,
            middleware_errors: self.middleware_errors,
            signature: self.signature,
            bind: Box::new(move |meta, changes, freshness| {
                let handler = (self.bind)(meta, changes, freshness);
                Arc::new(move |ctx, input, parsed, scope| {
                    handler(ctx.wrap(layer.clone()), input, parsed, scope)
                })
            }),
        }
    }
}
