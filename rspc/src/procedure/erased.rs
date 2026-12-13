use std::{borrow::Cow, panic::Location, sync::Arc};

use rspc_procedure::ContextHeaderSpec;
use specta::Types as SpectaTypes;

use crate::{procedure::ProcedureType, ProcedureKind, State};

pub type ProcedureSetupFn = Box<dyn FnOnce(&mut State, Cow<'static, str>) + 'static>;

pub struct ErasedProcedure<TCtx> {
    pub(crate) setup: Vec<ProcedureSetupFn>,
    pub(crate) location: Location<'static>,
    pub(crate) kind: ProcedureKind,
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) context_headers: Vec<ContextHeaderSpec>,
    pub(crate) inner: Box<
        dyn FnOnce(
            Cow<'static, str>,
            Arc<State>,
            &mut SpectaTypes,
        ) -> (rspc_procedure::Procedure<TCtx>, ProcedureType),
    >,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`
