use std::{borrow::Cow, panic::Location, sync::Arc};

use rspc_procedure::RegisteredContextHeader;
use specta::Types as SpectaTypes;

use crate::{procedure::ProcedureType, ProcedureKind, State};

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
            Vec<RegisteredContextHeader>,
        ) -> (rspc_procedure::Procedure<TCtx>, ProcedureType),
    >,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`
