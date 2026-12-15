use std::fmt;

use rspc_procedure::Invalidation;
use serde::Serialize;

use crate::{ProcedureMeta, ProcedureRef, ProcedureTarget, QueryKind};

/// A mutation-local collection of typed invalidation hints for the calling client.
pub struct Invalidator {
    meta: ProcedureMeta,
}

#[derive(Debug)]
pub enum InvalidationError {
    Unregistered(&'static str),
    Input(serde_json::Error),
}

impl fmt::Display for InvalidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unregistered(name) => write!(
                f,
                "unregistered query {name}, use Router::query for a handler or Router::register for a factory"
            ),
            Self::Input(err) => write!(f, "cannot serialize query input: {err}"),
        }
    }
}

impl std::error::Error for InvalidationError {}

impl Invalidator {
    pub(crate) fn new(meta: ProcedureMeta) -> Self {
        Self { meta }
    }

    /// Invalidate one exact query input. Its serialized form must match the client's input.
    ///
    /// If propagating errors, queue the hint before committing the write. Only
    /// successful mutations send hints to the calling client.
    ///
    /// ```compile_fail
    /// async fn get(_: (), id: u32) -> Result<u32, String> { Ok(id) }
    /// fn wrong(changes: rspc::Invalidator) { let _ = changes.invalidate(get, "1"); }
    /// ```
    pub fn invalidate<Q: ProcedureTarget<QueryKind, M>, M>(
        &self,
        query: Q,
        input: Q::Input,
    ) -> Result<(), InvalidationError>
    where
        Q::Input: Serialize,
    {
        let input = serde_json::to_value(input).map_err(InvalidationError::Input)?;
        self.push(query.into_ref(), Some(input))
    }

    /// Invalidate every cached input for a query.
    pub fn invalidate_all<Q: ProcedureTarget<QueryKind, M>, M>(
        &self,
        query: Q,
    ) -> Result<(), InvalidationError> {
        self.push(query.into_ref(), None)
    }

    fn push<I, O, E>(
        &self,
        query: ProcedureRef<QueryKind, I, O, E>,
        input: Option<serde_json::Value>,
    ) -> Result<(), InvalidationError> {
        let target = query
            .target(self.meta.state())
            .ok_or(InvalidationError::Unregistered(query.name))?;
        self.meta
            .invalidations
            .as_ref()
            .expect("invalidating handler has a request queue")
            .push(Invalidation {
                path: target.path.clone(),
                input,
            });
        Ok(())
    }
}
