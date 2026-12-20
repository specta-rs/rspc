use std::{borrow::Cow, sync::Arc};

use crate::{ProcedureKind, State};

#[derive(Debug, Clone)]
pub struct ProcedureMeta {
    name: Cow<'static, str>,
    kind: ProcedureKind,
    state: Arc<State>,
    pub(crate) deps: Option<rspc_procedure::freshness::Deps>,
    pub(crate) last_event_id: Option<Arc<str>>,
}

impl ProcedureMeta {
    pub(crate) fn new(name: Cow<'static, str>, kind: ProcedureKind, state: Arc<State>) -> Self {
        Self {
            name,
            kind,
            state,
            deps: None,
            last_event_id: None,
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

    /// The validated `Last-Event-ID` sent by a reconnecting client on a resumable subscription,
    /// or `None` for fresh subscriptions and unary calls.
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_event_id.as_deref()
    }

    pub(crate) fn resume(&self) -> crate::LastEventId {
        crate::LastEventId(self.last_event_id.clone())
    }

    pub(crate) fn deps_or_detached(&self) -> crate::Deps {
        self.deps().unwrap_or_else(crate::Deps::detached)
    }
}
