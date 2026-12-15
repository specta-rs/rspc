//! Typed procedures, resolver conversion and middleware assembly.

mod builder;
mod erased;
mod meta;
mod resolver_input;
mod resolver_output;

pub use builder::ProcedureBuilder;
pub use erased::ErasedProcedure;
pub use meta::ProcedureMeta;
pub use resolver_input::ResolverInput;
pub use resolver_output::{Many, ResolverOutput, Single};

use std::{future::Future, marker::PhantomData, panic::Location, sync::Arc, time::Duration};

use futures_util::{FutureExt, TryStreamExt};

use specta::{datatype::DataType, Type};

use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, ContextHeaderSpec, ProcedurePolicy};

use crate::{
    middleware::{CallHandler, DownstreamError, LayerOutput},
    Error, Extension, ProcedureKind, State,
};

// Builder resolvers and registered async functions share the same response path.
pub(crate) fn call_handler<C, I, O, E: Error, F: Future<Output = Result<O, E>> + Send + 'static>(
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
    #[cfg(feature = "typescript")]
    pub(crate) invalidates: bool,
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
        TError: Error,
        // Only the first layer (middleware or the procedure) needs to be a valid input/output type
        TInput: ResolverInput,
        TOutput: ResolverOutput<TError>,
    {
        let location = *Location::caller();
        ProcedureBuilder {
            policy: ProcedurePolicy::default(),
            build: Box::new(move |kind, layers, handler| {
                let mw_error_fns = layers.errors;
                ErasedProcedure {
                    kind,
                    factory: None,
                    invalidates: false,
                    families: Vec::new(),
                    setup: layers.setup,
                    location,
                    policy: ProcedurePolicy::default(),
                    context_headers: layers.headers,
                    inner: Box::new(move |key, state, types, invalidates, context_headers| {
                        #[cfg(feature = "typescript")]
                        let has_hints = invalidates.is_some();
                        let specs = context_headers.iter().map(|c| c.spec.clone()).collect();
                        let meta = ProcedureMeta::new(key, kind, state);
                        let middleware_errors: Vec<DataType> =
                            mw_error_fns.into_iter().filter_map(|f| f(types)).collect();

                        (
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
                                TOutput::into_procedure_stream(
                                    ctx.call(&handler, input, call_meta, parsed_context_headers)
                                        .into_stream()
                                        .map_ok(|output| output.into_stream::<TError>())
                                        .map_err(|err| err.inner)
                                        .try_flatten()
                                        .into_stream(),
                                )
                                .with_invalidations(changes)
                            }),
                            ProcedureType {
                                single_flight: false,
                                #[cfg(feature = "typescript")]
                                invalidates: has_hints,
                                kind,
                                location,
                                input: TInput::data_type(types),
                                output: TOutput::data_type(types),
                                error: <TError as Type>::definition(types),
                                context_headers: specs,
                                middleware_errors,
                            },
                        )
                    }),
                }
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

impl<C: 'static, I, O, E> crate::Mutation<C, I, O, E> {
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
