//! Typed procedures, resolver conversion and middleware assembly.

mod builder;
mod erased;
mod meta;
mod resolver_input;
mod resolver_output;

pub use builder::ProcedureBuilder;
pub(crate) use erased::BindHandler;
pub use erased::ErasedProcedure;
pub use meta::ProcedureMeta;
pub use resolver_input::ResolverInput;
pub use resolver_output::{Many, ResolverOutput, Single};

use std::{future::Future, marker::PhantomData, panic::Location, sync::Arc, time::Duration};

use futures_util::{FutureExt, TryFutureExt, TryStreamExt};

use specta::{datatype::DataType, Type};

use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, ContextHeaderSpec, ProcedurePolicy};

use crate::{
    middleware::{CallHandler, DownstreamError, LayerOutput},
    Extension, Failure, ProcedureKind, State,
};

// Builder resolvers and registered async functions share the same response path.
pub(crate) fn call_handler<
    C,
    I,
    O,
    E: Failure,
    F: Future<Output = Result<O, E>> + Send + 'static,
>(
    handler: impl Fn(C, I, ProcedureMeta) -> F + Send + Sync + 'static,
) -> CallHandler<C, I, O> {
    Arc::new(move |ctx, input, meta, _| {
        Box::pin(handler(ctx, input, meta).map(|result| {
            result
                .map(LayerOutput::new)
                .map_err(DownstreamError::domain)
        }))
    })
}

pub(crate) type SetupHook = Box<dyn FnOnce(&mut State, ProcedureMeta)>;

#[derive(Clone)]
pub(crate) struct ProcedureType {
    pub(crate) single_flight: bool,
    pub(crate) created_detail: Option<Vec<String>>,
    pub(crate) invalidates: bool,
    pub(crate) invalidates_all: Vec<Vec<String>>,
    pub(crate) kind: ProcedureKind,
    pub(crate) input: DataType,
    pub(crate) output: DataType,
    pub(crate) error: DataType,
    pub(crate) context_headers: Vec<ContextHeaderSpec>,
    pub(crate) middleware_errors: Vec<DataType>,
    pub(crate) location: Location<'static>,
}

/// A completed operation with a typed context, input, output, error and kind.
pub struct Procedure<
    TCtx,
    TInput,
    TResult,
    E = std::convert::Infallible,
    K = crate::reference::QueryKind,
> {
    erased: ErasedProcedure<TCtx>,
    phantom: PhantomData<(TInput, TResult, E, K)>,
}

// TODO: `Debug`, `PartialEq`, `Eq`, `Hash`

impl<TCtx, TInput, TOutput> Procedure<TCtx, TInput, TOutput> {
    /// Construct a new procedure using [`ProcedureBuilder`].
    #[track_caller]
    pub fn builder<TError>(
    ) -> ProcedureBuilder<TError, TCtx, TCtx, TInput, TInput, TOutput, TOutput>
    where
        TCtx: Send + 'static,
        TError: Failure,
        // Only the first layer (middleware or the procedure) needs to be a valid input/output type
        TInput: ResolverInput,
        TOutput: ResolverOutput<TError>,
    {
        let location = *Location::caller();
        ProcedureBuilder {
            policy: ProcedurePolicy::default(),
            build: Box::new(move |kind, layers, handler| ErasedProcedure {
                kind,
                factory: None,
                invalidates: false,
                events: Vec::new(),
                created_detail: None,
                families: Vec::new(),
                setup: layers.setup,
                location,
                policy: ProcedurePolicy::default(),
                context_headers: layers.headers,
                middleware_errors: layers.errors,
                signature: |types| {
                    (
                        TInput::data_type(types),
                        TOutput::data_type(types),
                        TError::Public::definition(types),
                    )
                },
                bind: Box::new(move |meta, invalidates| {
                    Arc::new(move |ctx, input, parsed_context_headers| {
                        let input = match TInput::from_input(input) {
                            Ok(input) => input,
                            Err(err) => return err.into(),
                        };
                        let mut call_meta = meta.clone();
                        let changes = invalidates.as_ref().map(|families| {
                            let hints = rspc_procedure::Invalidations::default();
                            for hint in families {
                                hints.push(hint.clone());
                            }
                            hints
                        });
                        call_meta.invalidations = changes.clone();
                        let setup = ctx
                            .call(&handler, input, call_meta, parsed_context_headers)
                            .map_ok(|output| output.into_stream::<TError>())
                            .map_err(|err| err.inner);
                        if kind == ProcedureKind::Subscription {
                            rspc_procedure::ProcedureStream::from_setup(
                                setup.map_ok(TOutput::into_procedure_stream),
                            )
                        } else {
                            TOutput::into_procedure_stream(
                                setup.into_stream().try_flatten().into_stream(),
                            )
                        }
                        .with_invalidations(changes)
                    })
                }),
            }),
            phantom: PhantomData,
        }
    }
}

pub(crate) fn check_timeout(duration: Option<Duration>) {
    assert!(
        duration != Some(Duration::ZERO),
        "procedure timeout must be greater than zero"
    );
}

pub(crate) fn check_response_limit(limit: Option<usize>) {
    assert!(limit != Some(0), "response_limit must be greater than zero");
}

pub(crate) fn mutation_limit(limit: Option<usize>) -> ConcurrencyLimit {
    let Some(cap) = limit else {
        return ConcurrencyLimit::Unlimited;
    };
    assert!(
        cap > 0,
        "max_concurrent_mutations must be greater than zero"
    );
    ConcurrencyLimit::Limited(Arc::new(ConcurrencyLimiter::new(cap)))
}

impl<TCtx: 'static, TInput, TOutput, E, K> Procedure<TCtx, TInput, TOutput, E, K> {
    pub fn with(mut self, extension: Extension<TCtx, TInput, TOutput>) -> Self {
        self.erased.setup.extend(extension.setup);
        self
    }

    /// Override the unary timeout. `None` disables it. A zero duration panics.
    pub fn timeout(mut self, duration: Option<Duration>) -> Self {
        check_timeout(duration);
        self.erased.policy.timeout = Some(duration);
        self
    }

    /// Override the router's single-flight policy.
    pub fn single_flight(mut self, enabled: bool) -> Self {
        self.erased.policy.single_flight = Some(enabled);
        self
    }

    /// Limit serialized response or frame bytes. `None` disables the limit. Zero panics.
    pub fn response_limit(mut self, bytes: Option<usize>) -> Self {
        check_response_limit(bytes);
        self.erased.policy.response_limit = Some(bytes);
        self
    }

    /// Set whether the mutation continues after a client disconnect.
    pub fn supervise_mutations(mut self, enabled: bool) -> Self {
        self.erased.policy.supervise_mutations = Some(enabled);
        self
    }

    /// Limit concurrent mutations. `None` disables the limit. Zero panics.
    pub fn max_concurrent_mutations(mut self, limit: Option<usize>) -> Self {
        self.erased.policy.max_concurrent_mutations = mutation_limit(limit);
        self
    }
}

impl<C, I, O, E, K> From<Procedure<C, I, O, E, K>> for ErasedProcedure<C> {
    fn from(procedure: Procedure<C, I, O, E, K>) -> Self {
        procedure.erased
    }
}

impl<C, I, O, E> crate::Query<C, I, O, E> {
    /// Like [crate::Route::invalidated_by], using the input before middleware transforms.
    pub fn invalidated_by<Event: 'static>(
        mut self,
        map: impl Fn(&Event) -> crate::Affected<I> + Send + Sync + 'static,
    ) -> Self
    where
        I: serde::Serialize,
    {
        self.erased.events.push(crate::invalidation::subscribe(map));
        self
    }

    /// Like [crate::Route::invalidated_by_all], without requiring serializable inputs.
    pub fn invalidated_by_all<Event: 'static>(mut self) -> Self {
        self.erased
            .events
            .push(crate::invalidation::subscribe_all::<Event>());
        self
    }
}

impl<C: 'static, I, O, E> crate::Mutation<C, I, O, E> {
    /// Offer a typed read after creation. See [crate::Route::created_detail].
    #[track_caller]
    pub fn created_detail<Q: crate::ProcedureTarget<crate::QueryKind, M>, M>(
        mut self,
        query: Q,
        input: impl Fn(&O) -> Q::Input + Send + Sync + 'static,
    ) -> Self
    where
        O: serde::de::DeserializeOwned,
        Q::Input: serde::Serialize,
    {
        self.erased.created_detail = Some(crate::invalidation::CreatedDetail::new(query, input));
        self
    }

    /// Invalidate every input of a named query on success. Chain for more targets.
    /// The router resolves and validates the target after nesting and merging.
    /// Use [`crate::Invalidator`] for conditional or exact-input hints.
    ///
    /// ```compile_fail
    /// fn edit() -> rspc::Mutation<(), (), (), String> { todo!() }
    /// let _ = edit().invalidates_all(edit);
    /// ```
    #[track_caller]
    pub fn invalidates_all<Q: crate::ProcedureTarget<crate::QueryKind, M>, M>(
        mut self,
        query: Q,
    ) -> Self {
        let target = query.into_ref();
        self.erased.invalidates = true;
        self.erased
            .families
            .push((target.id, target.name, *Location::caller()));
        self
    }
}
