use std::{fmt, future::Future, marker::PhantomData, sync::Arc, time::Duration};

use crate::{
    middleware::{IntoMiddleware, MiddlewareHandler},
    Error, Procedure,
};

use super::{ErasedProcedure, ProcedureKind, ProcedureMeta};

use futures_util::{FutureExt, Stream};
use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, State};

// TODO: Document the generics like `Middleware`. What order should they be in?
pub struct ProcedureBuilder<TError, TBaseCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult> {
    pub(crate) build: Box<
        dyn FnOnce(
            ProcedureKind,
            Vec<Box<dyn FnOnce(&mut State, ProcedureMeta) + 'static>>,
            MiddlewareHandler<TError, TCtx, TInput, TResult>,
        ) -> ErasedProcedure<TBaseCtx>,
    >,
    pub(crate) phantom: PhantomData<(TBaseInput, TBaseResult)>,
}

impl<TBaseCtx, TError, TCtx, TBaseInput, TInput, TBaseResult, TResult> fmt::Debug
    for ProcedureBuilder<TError, TBaseCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Procedure").finish()
    }
}

impl<TRootCtx, TCtx, TError, TBaseInput, TInput, TBaseResult, TResult>
    ProcedureBuilder<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult>
where
    TError: Error,
    TRootCtx: 'static,
    TCtx: 'static,
    TInput: 'static,
    TBaseInput: 'static,
    TResult: 'static,
    TBaseResult: 'static,
{
    pub fn with<
        M: IntoMiddleware<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, TResult>,
    >(
        self,
        mw: M,
    ) -> ProcedureBuilder<TError, TRootCtx, M::TNextCtx, TBaseInput, M::I, TBaseResult, M::R>
// where
    //     TNextCtx: 'static,
    //     I: 'static,
    //     R: 'static,
    {
        mw.build(self)
    }

    /// Registers a hook which is run when the router is built, before this procedure is called.
    ///
    /// It runs after every router-level setup hook (see [`crate::Router::setup`]) and receives a
    /// [`ProcedureMeta`] containing the procedure's full flattened key, e.g. `"users.get"` for a
    /// procedure nested under `"users"`. Procedure-level hooks run in sorted key order.
    ///
    /// *Note:* [`ProcedureMeta::state`] returns a fresh, empty [`State`] which is not the state
    /// populated by the router's setup hooks.
    pub fn setup(self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        Self {
            build: Box::new(|ty, setups, handler| {
                let mut all_setups: Vec<Box<dyn FnOnce(&mut State, ProcedureMeta) + 'static>> =
                    Vec::with_capacity(setups.len() + 1);
                all_setups.push(Box::new(func));
                all_setups.extend(setups);
                (self.build)(ty, all_setups, handler)
            }),
            phantom: PhantomData,
        }
    }

    /// Configure a per-procedure execution timeout for unary calls (`query` and `mutation`).
    ///
    /// Overrides router-level and endpoint-level timeouts. Pass `None` to explicitly disable
    /// timeouts for this procedure even when an outer router or endpoint sets one.
    ///
    /// # Panics
    ///
    /// Panics if `duration` is `Some(Duration::ZERO)`.
    pub fn timeout(self, duration: Option<Duration>) -> Self {
        if let Some(dur) = duration {
            assert!(
                !dur.is_zero(),
                "procedure timeout must be greater than zero"
            );
        }
        Self {
            build: Box::new(move |ty, setups, handler| {
                let mut erased = (self.build)(ty, setups, handler);
                erased.policy.timeout = Some(duration);
                erased
            }),
            phantom: PhantomData,
        }
    }

    /// Configure a per-procedure maximum serialized response or SSE frame payload size in bytes
    /// (`PROTOCOL.md` LIM-02).
    ///
    /// Overrides router-level and endpoint-level limits. Pass `None` to explicitly disable the
    /// limit for this procedure.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is `Some(0)`.
    pub fn response_limit(self, bytes: Option<usize>) -> Self {
        if let Some(limit) = bytes {
            assert!(limit > 0, "response_limit must be greater than zero");
        }
        Self {
            build: Box::new(move |ty, setups, handler| {
                let mut erased = (self.build)(ty, setups, handler);
                erased.policy.response_limit = Some(bytes);
                erased
            }),
            phantom: PhantomData,
        }
    }

    /// Configure whether this mutation continues running to completion in a supervised task if the
    /// client disconnects before the response is sent (`PROTOCOL.md` CANCEL-01, LIM-04).
    ///
    /// Overrides router-level and endpoint-level settings.
    pub fn supervise_mutations(self, enabled: bool) -> Self {
        Self {
            build: Box::new(move |ty, setups, handler| {
                let mut erased = (self.build)(ty, setups, handler);
                erased.policy.supervise_mutations = Some(enabled);
                erased
            }),
            phantom: PhantomData,
        }
    }

    /// Configure a per-procedure maximum number of concurrent executions for this mutation
    /// (`PROTOCOL.md` LIM-03).
    ///
    /// Overrides router-level and endpoint-level limits. Pass `None` to explicitly disable the
    /// concurrency cap for this procedure.
    ///
    /// # Panics
    ///
    /// Panics if `limit` is `Some(0)`.
    pub fn max_concurrent_mutations(self, limit: Option<usize>) -> Self {
        let concurrency_limit = match limit {
            Some(cap) => {
                assert!(
                    cap > 0,
                    "max_concurrent_mutations must be greater than zero"
                );
                ConcurrencyLimit::Limited(Arc::new(ConcurrencyLimiter::new(cap)))
            }
            None => ConcurrencyLimit::Unlimited,
        };
        Self {
            build: Box::new(move |ty, setups, handler| {
                let mut erased = (self.build)(ty, setups, handler);
                erased.policy.max_concurrent_mutations = concurrency_limit;
                erased
            }),
            phantom: PhantomData,
        }
    }

    pub fn query<F: Future<Output = Result<TResult, TError>> + Send + 'static>(
        self,
        handler: impl Fn(TCtx, TInput) -> F + Send + Sync + 'static,
    ) -> Procedure<TRootCtx, TBaseInput, TBaseResult> {
        Procedure {
            build: Box::new(move |setups| {
                (self.build)(
                    ProcedureKind::Query,
                    setups,
                    Arc::new(move |ctx, input, _| Box::pin(handler(ctx, input))),
                )
            }),
            phantom: PhantomData,
        }
    }

    pub fn mutation<F: Future<Output = Result<TResult, TError>> + Send + 'static>(
        self,
        handler: impl Fn(TCtx, TInput) -> F + Send + Sync + 'static,
    ) -> Procedure<TRootCtx, TBaseInput, TBaseResult> {
        Procedure {
            build: Box::new(move |setups| {
                (self.build)(
                    ProcedureKind::Mutation,
                    setups,
                    Arc::new(move |ctx, input, _| Box::pin(handler(ctx, input))),
                )
            }),
            phantom: PhantomData,
        }
    }
}

impl<TRootCtx, TCtx, TError, TBaseInput, TInput, TBaseResult, TResult, S>
    ProcedureBuilder<TError, TRootCtx, TCtx, TBaseInput, TInput, TBaseResult, crate::Stream<S>>
where
    TError: Error,
    TRootCtx: 'static,
    TCtx: 'static,
    TInput: 'static,
    TBaseInput: 'static,
    TResult: 'static,
    TBaseResult: 'static,
    S: Stream<Item = TResult> + 'static,
{
    pub fn subscription<F: Future<Output = Result<S, TError>> + Send + 'static>(
        self,
        handler: impl Fn(TCtx, TInput) -> F + Send + Sync + 'static,
    ) -> Procedure<TRootCtx, TBaseInput, crate::Stream<S>> {
        Procedure {
            build: Box::new(move |setups| {
                (self.build)(
                    ProcedureKind::Subscription,
                    setups,
                    Arc::new(move |ctx, input, _| {
                        Box::pin(handler(ctx, input).map(|f| f.map(|s| crate::Stream(s))))
                    }),
                )
            }),
            phantom: PhantomData,
        }
    }
}
