use std::{borrow::Cow, collections::HashMap, fmt, ops::Deref, sync::Arc};

use crate::{Procedure, State};

pub struct Procedures<TCtx> {
    // TODO: Probally `Arc` around map and share that with `State`?
    procedures: HashMap<Cow<'static, str>, Procedure<TCtx>>,
    state: Arc<State>,
    freshness: Option<crate::freshness::FreshnessRuntime>,
    scope_extractor: Option<crate::freshness::ScopeExtractor<TCtx>>,
}

impl<TCtx> Procedures<TCtx> {
    // TODO: Work out this API. I'm concerned how `rspc_devtools` and `rspc_tracing` fit into this.
    // TODO: Also accept `Into` maybe?
    pub fn new(procedures: HashMap<Cow<'static, str>, Procedure<TCtx>>, state: Arc<State>) -> Self {
        Self {
            procedures,
            state,
            freshness: None,
            scope_extractor: None,
        }
    }

    pub fn with_freshness(mut self, freshness: Option<crate::freshness::FreshnessRuntime>) -> Self {
        self.freshness = freshness;
        self
    }

    pub fn freshness(&self) -> Option<&crate::freshness::FreshnessRuntime> {
        self.freshness.as_ref()
    }

    /// Attach the router-level freshness scope extractor so transport helpers (such as
    /// `rspc_axum::ChangeFeed::for_procedures`) reuse the exact same scope logic as procedures.
    pub fn with_scope_extractor(
        mut self,
        scope_extractor: Option<crate::freshness::ScopeExtractor<TCtx>>,
    ) -> Self {
        self.scope_extractor = scope_extractor;
        self
    }

    pub fn scope_extractor(&self) -> Option<&crate::freshness::ScopeExtractor<TCtx>> {
        self.scope_extractor.as_ref()
    }

    /// Extract the router-level freshness scope for `ctx`, if configured.
    pub fn extract_scope(&self, ctx: &TCtx) -> Option<String> {
        self.scope_extractor.as_ref().and_then(|f| f(ctx))
    }

    /// Add a transport or tooling procedure without replacing a typed registration.
    /// Returns false if the key already exists.
    pub fn insert(&mut self, key: Cow<'static, str>, procedure: Procedure<TCtx>) -> bool {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.procedures.entry(key) {
            slot.insert(procedure);
            true
        } else {
            false
        }
    }

    pub fn state(&self) -> &Arc<State> {
        &self.state
    }
}

impl<TCtx> Clone for Procedures<TCtx> {
    fn clone(&self) -> Self {
        Self {
            procedures: self.procedures.clone(),
            state: self.state.clone(),
            freshness: self.freshness.clone(),
            scope_extractor: self.scope_extractor.clone(),
        }
    }
}

impl<TCtx> From<&Procedures<TCtx>> for Procedures<TCtx> {
    fn from(val: &Procedures<TCtx>) -> Self {
        val.clone()
    }
}

impl<TCtx> fmt::Debug for Procedures<TCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.procedures.iter()).finish()
    }
}

impl<TCtx> IntoIterator for Procedures<TCtx> {
    type Item = (Cow<'static, str>, Procedure<TCtx>);
    type IntoIter = std::collections::hash_map::IntoIter<Cow<'static, str>, Procedure<TCtx>>;

    fn into_iter(self) -> Self::IntoIter {
        self.procedures.into_iter()
    }
}

impl<TCtx> Deref for Procedures<TCtx> {
    type Target = HashMap<Cow<'static, str>, Procedure<TCtx>>;

    fn deref(&self) -> &Self::Target {
        &self.procedures
    }
}
