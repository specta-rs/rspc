use std::{fmt, marker::PhantomData};

use rspc_procedure::Invalidation;
use serde::Serialize;

use crate::{Call, ProcedureMeta, ProcedureRef, Query};

/// A mutation-local collection of typed invalidation hints for the calling client.
pub struct Invalidator<C> {
    meta: ProcedureMeta,
    marker: PhantomData<fn(C) -> C>,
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
                "unregistered query {name}, mount the factory with Router::register"
            ),
            Self::Input(err) => write!(f, "cannot serialize query input: {err}"),
        }
    }
}

impl std::error::Error for InvalidationError {}

impl<C> Invalidator<C> {
    pub(crate) fn new(meta: ProcedureMeta) -> Self {
        Self {
            meta,
            marker: PhantomData,
        }
    }

    /// Invalidate one exact query input. Its serialized form must match the client's input.
    pub fn invalidate<Q, I: Serialize, O, E>(
        &self,
        call: Call<Query<Q, I, O, E>>,
    ) -> Result<(), InvalidationError> {
        let input = serde_json::to_value(call.input).map_err(InvalidationError::Input)?;
        self.push(call.procedure, Some(input))
    }

    /// Invalidate all inputs of one query, including paginated lists.
    pub fn invalidate_all<Q, I, O, E>(
        &self,
        query: ProcedureRef<Query<Q, I, O, E>>,
    ) -> Result<(), InvalidationError> {
        self.push(query, None)
    }

    fn push<P>(
        &self,
        query: ProcedureRef<P>,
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
