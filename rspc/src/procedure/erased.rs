use std::{panic::Location, sync::Arc};

use rspc_procedure::RegisteredContextHeader;
use specta::{datatype::DataType, Types as SpectaTypes};

use crate::{
    context_header::FromContextHeader,
    middleware::{error_type, ContextLayer, MiddlewareErrorTypeFn, Root},
    Failure, ProcedureKind, ProcedureMeta,
};

pub(crate) type Handler<C> = Arc<
    dyn Fn(
            Root<C>,
            rspc_procedure::DynInput,
            rspc_procedure::ParsedContextHeaders,
        ) -> rspc_procedure::ProcedureStream
        + Send
        + Sync,
>;

pub(crate) type BindHandler<C> =
    Box<dyn FnOnce(ProcedureMeta, Option<Vec<rspc_procedure::Invalidation>>) -> Handler<C>>;

pub struct ErasedProcedure<TCtx> {
    pub(crate) factory: Option<(std::any::TypeId, Location<'static>)>,
    pub(crate) invalidates: bool,
    pub(crate) events: Vec<crate::invalidation::EventRegistration>,
    pub(crate) created_detail: Option<crate::invalidation::CreatedDetail>,
    pub(crate) families: Vec<(std::any::TypeId, &'static str, Location<'static>)>,
    pub(crate) setup: Vec<super::SetupHook>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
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
            events: self.events,
            created_detail: self.created_detail,
            families: self.families,
            setup,
            location: self.location,
            kind: self.kind,
            policy: self.policy,
            context_headers: self.context_headers,
            middleware_errors: self.middleware_errors,
            signature: self.signature,
            bind: Box::new(move |meta, changes| {
                let handler = (self.bind)(meta, changes);
                Arc::new(move |ctx, input, parsed| handler(ctx.wrap(layer.clone()), input, parsed))
            }),
        }
    }
}
