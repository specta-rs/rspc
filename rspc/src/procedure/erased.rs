use std::{borrow::Cow, panic::Location, sync::Arc};

use rspc_procedure::RegisteredContextHeader;
use specta::Types as SpectaTypes;

use crate::{
    context_header::FromContextHeader,
    middleware::{error_type, Layer, Root},
    procedure::ProcedureType,
    Error, ProcedureKind, State,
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

pub struct ErasedProcedure<TCtx> {
    pub(crate) factory: Option<(std::any::TypeId, Location<'static>)>,
    pub(crate) invalidates: bool,
    pub(crate) families: Vec<(std::any::TypeId, &'static str, Location<'static>)>,
    pub(crate) setup: Vec<super::SetupHook>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) context_headers: Vec<RegisteredContextHeader>,
    pub(crate) inner: Box<
        dyn FnOnce(
            Cow<'static, str>,
            Arc<State>,
            &mut SpectaTypes,
            Option<Vec<rspc_procedure::Invalidation>>,
            &[RegisteredContextHeader],
        ) -> (Handler<TCtx>, ProcedureType),
    >,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`

impl<C: Send + 'static> ErasedProcedure<C> {
    pub(crate) fn wrap<B: Send + 'static, H: FromContextHeader, E: Error + Send>(
        mut self,
        mut layer: Layer<B, C, H, E>,
    ) -> ErasedProcedure<B> {
        if let Some(header) = H::registration() {
            self.context_headers.insert(0, header);
        }
        let mut setup = std::mem::take(&mut layer.setup);
        setup.extend(self.setup);
        let layer = layer.compile();
        ErasedProcedure {
            factory: self.factory,
            invalidates: self.invalidates,
            families: self.families,
            setup,
            location: self.location,
            kind: self.kind,
            policy: self.policy,
            context_headers: self.context_headers,
            inner: Box::new(move |key, state, types, changes, headers| {
                let error = error_type::<E>(types);
                let (handler, mut ty) = (self.inner)(key, state, types, changes, headers);
                if let Some(error) = error {
                    ty.middleware_errors.insert(0, error);
                }
                (
                    Arc::new(move |ctx, input, parsed| {
                        handler(ctx.wrap(layer.clone()), input, parsed)
                    }),
                    ty,
                )
            }),
        }
    }
}
