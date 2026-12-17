use std::{borrow::Cow, sync::Arc};

use crate::{ProcedureKind, State};

#[derive(Debug, Clone)]
pub struct ProcedureMeta {
    name: Cow<'static, str>,
    kind: ProcedureKind,
    state: Arc<State>,
    pub(crate) invalidations: Option<rspc_procedure::Invalidations>,
    pub(crate) deps: Option<rspc_procedure::freshness::Deps>,
}

impl ProcedureMeta {
    pub(crate) fn new(name: Cow<'static, str>, kind: ProcedureKind, state: Arc<State>) -> Self {
        Self {
            name,
            kind,
            state,
            invalidations: None,
            deps: None,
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

    /// Access the request-scoped freshness [`crate::Deps`] collector from middleware or handlers,
    /// or `None` if freshness is not active on this call.
    pub fn deps(&self) -> Option<crate::Deps> {
        self.deps.clone().map(crate::Deps::from_raw)
    }

    pub(crate) fn deps_or_detached(&self) -> crate::Deps {
        self.deps().unwrap_or_else(crate::Deps::detached)
    }
}
