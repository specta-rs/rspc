use std::{fmt, future::Future, marker::PhantomData, time::Duration};

use crate::{
    Failure, Procedure,
    middleware::{Chain, IntoMiddleware, LayerMeta},
};

use super::{ErasedProcedure, ProcedureKind, ProcedureMeta, ResolverOutput};

use futures_util::{FutureExt, Stream};
use rspc_procedure::State;

type Build<BaseCtx, C, I, O> =
    Box<dyn FnOnce(ProcedureKind, LayerMeta, Chain<C, I, O>) -> ErasedProcedure<BaseCtx>>;

/// Each layer can change the context, input and result seen by the next layer.
/// The base types stay fixed for dispatch and generated bindings.
pub struct ProcedureBuilder<E, BaseCtx, C, BaseInput, I, BaseOutput, O> {
    pub(crate) policy: rspc_procedure::ProcedurePolicy,
    pub(crate) build: Build<BaseCtx, C, I, O>,
    pub(crate) phantom: PhantomData<(BaseInput, BaseOutput, E)>,
}

impl<BaseCtx, E, C, BaseInput, I, BaseOutput, O> fmt::Debug
    for ProcedureBuilder<E, BaseCtx, C, BaseInput, I, BaseOutput, O>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Procedure").finish()
    }
}

impl<BaseCtx, C, E, BaseInput, I, BaseOutput, O>
    ProcedureBuilder<E, BaseCtx, C, BaseInput, I, BaseOutput, O>
where
    E: Failure,
    BaseCtx: 'static,
    C: 'static,
    I: 'static,
    BaseInput: 'static,
    O: 'static,
    BaseOutput: 'static,
{
    pub fn with<M: IntoMiddleware<C, BaseInput, I, BaseOutput, O> + 'static>(
        self,
        mw: M,
    ) -> ProcedureBuilder<E, BaseCtx, M::TNextCtx, BaseInput, M::I, BaseOutput, M::R> {
        ProcedureBuilder {
            policy: self.policy,
            build: Box::new(move |kind, mut meta, next| {
                let handler = mw.wrap(&mut meta, next);
                (self.build)(kind, meta, handler)
            }),
            phantom: PhantomData,
        }
    }

    /// Register a hook that runs during [`crate::RouterPlan::bind`] or [`crate::Router::build`].
    ///
    /// It runs after every router-level setup hook (see [`crate::Router::setup`]) and receives a
    /// [`ProcedureMeta`] containing the procedure's full flattened key, e.g. `"users.get"` for a
    /// procedure nested under `"users"`. Procedure-level hooks run in sorted key order.
    ///
    /// *Note:* [`ProcedureMeta::state`] returns a fresh, empty [`State`] which is not the state
    /// populated by the router's setup hooks.
    pub fn setup(self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        self.with(crate::Extension::new().setup(func))
    }

    /// Set the [procedure timeout](Procedure::timeout).
    pub fn timeout(mut self, duration: Option<Duration>) -> Self {
        super::check_timeout(duration);
        self.policy.timeout = Some(duration);
        self
    }

    /// Set the [response size limit](Procedure::response_limit).
    pub fn response_limit(mut self, bytes: Option<usize>) -> Self {
        super::check_response_limit(bytes);
        self.policy.response_limit = Some(bytes);
        self
    }

    /// Set the [disconnect policy](Procedure::supervise_mutations).
    pub fn supervise_mutations(mut self, enabled: bool) -> Self {
        self.policy.supervise_mutations = Some(enabled);
        self
    }

    /// Set the [mutation concurrency limit](Procedure::max_concurrent_mutations).
    pub fn max_concurrent_mutations(mut self, limit: Option<usize>) -> Self {
        self.policy.max_concurrent_mutations = super::mutation_limit(limit);
        self
    }

    pub fn query<F: Future<Output = Result<O, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I) -> F + Send + Sync + 'static,
    ) -> crate::Query<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Single>,
    {
        self.finish(ProcedureKind::Query, false, move |ctx, input, _| {
            handler(ctx, input)
        })
    }

    /// Build a query that receives a request-scoped freshness [`crate::Deps`] collector.
    pub fn query_with_deps<F: Future<Output = Result<O, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I, crate::Deps) -> F + Send + Sync + 'static,
    ) -> crate::Query<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Single>,
    {
        self.finish(ProcedureKind::Query, true, move |ctx, input, meta| {
            handler(ctx, input, meta.deps_or_detached())
        })
    }

    pub fn mutation<F: Future<Output = Result<O, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I) -> F + Send + Sync + 'static,
    ) -> crate::Mutation<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Single>,
    {
        self.finish(ProcedureKind::Mutation, false, move |ctx, input, _| {
            handler(ctx, input)
        })
    }

    /// Build a mutation that receives a request-scoped freshness [`crate::Deps`] collector.
    pub fn mutation_with_deps<F: Future<Output = Result<O, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I, crate::Deps) -> F + Send + Sync + 'static,
    ) -> crate::Mutation<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Single>,
    {
        self.finish(ProcedureKind::Mutation, true, move |ctx, input, meta| {
            handler(ctx, input, meta.deps_or_detached())
        })
    }

    fn finish<K, F: Future<Output = Result<O, E>> + Send + 'static>(
        self,
        kind: ProcedureKind,
        has_deps: bool,
        handler: impl Fn(C, I, ProcedureMeta) -> F + Send + Sync + 'static,
    ) -> Procedure<BaseCtx, BaseInput, BaseOutput::T, E, K>
    where
        BaseOutput: ResolverOutput<E>,
    {
        let mut erased = (self.build)(kind, LayerMeta::default(), super::call_handler(handler));
        erased.policy = self.policy;
        erased.freshness.has_deps = has_deps;
        Procedure {
            erased,
            phantom: PhantomData,
        }
    }
}

impl<BaseCtx, C, E, BaseInput, I, BaseOutput, O, S>
    ProcedureBuilder<E, BaseCtx, C, BaseInput, I, BaseOutput, crate::Stream<S>>
where
    E: Failure,
    BaseCtx: 'static,
    C: 'static,
    I: 'static,
    BaseInput: 'static,
    O: 'static,
    BaseOutput: 'static,
    S: Stream<Item = O> + 'static,
{
    pub fn subscription<F: Future<Output = Result<S, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I) -> F + Send + Sync + 'static,
    ) -> crate::Subscription<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Many>,
    {
        self.finish(ProcedureKind::Subscription, false, move |ctx, input, _| {
            handler(ctx, input).map(|r| r.map(crate::Stream))
        })
    }
}

impl<BaseCtx, C, E, BaseInput, I, BaseOutput, T, S>
    ProcedureBuilder<E, BaseCtx, C, BaseInput, I, BaseOutput, crate::Stream<S>>
where
    E: Failure,
    BaseCtx: 'static,
    C: 'static,
    I: 'static,
    BaseInput: 'static,
    T: 'static,
    BaseOutput: 'static,
    S: Stream<Item = Result<crate::Tracked<T>, E>> + 'static,
{
    /// Build a resumable subscription that receives the client's [`crate::LastEventId`].
    pub fn subscription_with_last_event_id<F: Future<Output = Result<S, E>> + Send + 'static>(
        self,
        handler: impl Fn(C, I, crate::LastEventId) -> F + Send + Sync + 'static,
    ) -> crate::Subscription<BaseCtx, BaseInput, BaseOutput::T, E>
    where
        BaseOutput: ResolverOutput<E, Cardinality = crate::Many>,
    {
        self.finish(
            ProcedureKind::Subscription,
            false,
            move |ctx, input, meta| {
                handler(ctx, input, meta.resume()).map(|r| r.map(crate::Stream))
            },
        )
    }
}
