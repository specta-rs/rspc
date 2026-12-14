use std::{borrow::Cow, sync::Arc};

use crate::{ProcedureKind, State};

#[derive(Debug, Clone)]
pub struct ProcedureMeta {
    name: Cow<'static, str>,
    kind: ProcedureKind,
    state: Arc<State>,
    pub(crate) invalidations: Option<rspc_procedure::Invalidations>,
}

impl ProcedureMeta {
    pub(crate) fn new(name: Cow<'static, str>, kind: ProcedureKind, state: Arc<State>) -> Self {
        Self {
            name,
            kind,
            state,
            invalidations: None,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> ProcedureKind {
        self.kind
    }

    pub fn state(&self) -> &Arc<State> {
        &self.state
    }
}
