use std::marker::PhantomData;

use rspc_procedure::State;

use crate::ProcedureMeta;

// TODO: `TError`?
// TODO: Explain executor order and why to use over `Middleware`?
pub struct Extension<TCtx, TInput, TResult> {
    pub(crate) setup: Vec<Box<dyn FnOnce(&mut State, ProcedureMeta) + 'static>>,
    pub(crate) phantom: PhantomData<fn() -> (TCtx, TInput, TResult)>,
}

impl<TCtx, TInput, TResult> Default for Extension<TCtx, TInput, TResult> {
    fn default() -> Self {
        Self::new()
    }
}

impl<TCtx, TInput, TResult> Extension<TCtx, TInput, TResult> {
    pub fn new() -> Self {
        Self {
            setup: Vec::new(),
            phantom: PhantomData,
        }
    }

    /// Register a setup hook for [`crate::RouterPlan::bind`] or [`crate::Router::build`].
    /// Multiple calls chain in registration order.
    pub fn setup(mut self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        self.setup.push(Box::new(func));
        self
    }
}
