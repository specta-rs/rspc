//! A procedure holds a single operation that can be executed by the server.
//!
//! A procedure is built up from:
//!  - any number of middleware
//!  - a single resolver function (of type `query`, `mutation` or `subscription`)
//!
//! Features:
//!  - Input types (Serde-compatible or custom)
//!  - Result types (Serde-compatible or custom)
//!  - [`Future`](#todo) or [`Stream`](#todo) results
//!  - Typesafe error handling
//!
//! TODO: Request flow overview
//! TODO: Explain, what a procedure is, return type/struct, middleware, execution order, etc
//!

mod builder;
mod erased;
mod meta;
mod resolver_input;
mod resolver_output;

pub use builder::ProcedureBuilder;
pub use erased::ErasedProcedure;
pub use meta::ProcedureMeta;
pub use resolver_input::ResolverInput;
pub use resolver_output::ResolverOutput;

use std::{marker::PhantomData, panic::Location, sync::Arc, time::Duration};

use futures_util::{FutureExt, StreamExt, TryStreamExt};

use specta::{datatype::DataType, Type};

use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, ContextHeaderSpec, ProcedurePolicy};

use crate::{Error, Extension, ProcedureKind, State};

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

/// Represents a single operations on the server that can be executed.
///
/// A [`Procedure`] is built from a [`ProcedureBuilder`] and holds the type information along with the logic to execute the operation.
///
pub struct Procedure<
    TCtx,
    TInput,
    TResult,
    E = std::convert::Infallible,
    K = crate::reference::QueryKind,
> {
    pub(crate) build: Box<dyn FnOnce(Vec<SetupHook>) -> ErasedProcedure<TCtx>>,
    pub(crate) phantom: PhantomData<(TInput, TResult, E, K)>,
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
                                        .map_ok(|output| {
                                            let guards = output.guards;
                                            output.value.into_stream().map(move |item| {
                                                let _ = &guards;
                                                item
                                            })
                                        })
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

fn check_timeout(duration: Option<Duration>) {
    assert!(
        duration != Some(Duration::ZERO),
        "procedure timeout must be greater than zero"
    );
}

fn mutation_limit(limit: Option<usize>) -> ConcurrencyLimit {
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
    pub fn with(self, mw: Extension<TCtx, TInput, TOutput>) -> Self {
        Procedure {
            build: Box::new(move |setups| {
                let mut all_setups = mw.setup;
                all_setups.extend(setups);
                (self.build)(all_setups)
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
        check_timeout(duration);
        self.with_policy(move |policy| policy.timeout = Some(duration))
    }

    /// Override the router's single-flight policy for this procedure.
    pub fn single_flight(self, enabled: bool) -> Self {
        self.with_policy(move |policy| policy.single_flight = Some(enabled))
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
        self.with_policy(move |policy| policy.response_limit = Some(bytes))
    }

    /// Configure whether this mutation continues running to completion in a supervised task if the
    /// client disconnects before the response is sent (`PROTOCOL.md` CANCEL-01, LIM-04).
    ///
    /// Overrides router-level and endpoint-level settings.
    pub fn supervise_mutations(self, enabled: bool) -> Self {
        self.with_policy(move |policy| policy.supervise_mutations = Some(enabled))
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
        let concurrency_limit = mutation_limit(limit);
        self.with_policy(move |policy| policy.max_concurrent_mutations = concurrency_limit)
    }

    fn with_policy(self, update: impl FnOnce(&mut ProcedurePolicy) + 'static) -> Self {
        Procedure {
            build: Box::new(move |setups| {
                let mut erased = (self.build)(setups);
                update(&mut erased.policy);
                erased
            }),
            phantom: PhantomData,
        }
    }
}

impl<C, I, O, E, K> From<Procedure<C, I, O, E, K>> for ErasedProcedure<C> {
    fn from(procedure: Procedure<C, I, O, E, K>) -> Self {
        (procedure.build)(Default::default())
    }
}

impl<C: 'static, I, O, E> crate::Mutation<C, I, O, E> {
    /// Invalidate every input of a named query on success. Chain for more targets.
    /// The router resolves and validates the factory after nesting and merging.
    /// Use [`crate::Invalidator`] for conditional or exact-input hints.
    ///
    /// ```compile_fail
    /// fn edit() -> rspc::Mutation<(), (), (), String> { todo!() }
    /// let _ = edit().invalidates_all(edit);
    /// ```
    #[track_caller]
    pub fn invalidates_all<Q, A, B, F>(
        self,
        query: impl crate::ProcedureExt<Procedure = crate::Query<Q, A, B, F>>,
    ) -> Self {
        let target = query.reference();
        let declaration = (target.id, target.name, *Location::caller());
        Self {
            build: Box::new(move |setups| {
                let mut erased = (self.build)(setups);
                erased.invalidates = true;
                erased.families.push(declaration);
                erased
            }),
            phantom: PhantomData,
        }
    }
}
