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

use std::{borrow::Cow, marker::PhantomData, panic::Location, sync::Arc, time::Duration};

use futures_util::{FutureExt, TryStreamExt};

use specta::{datatype::DataType, Type};

use rspc_procedure::{ConcurrencyLimit, ConcurrencyLimiter, ContextHeaderSpec, ProcedurePolicy};

use crate::{Error, Extension, ProcedureKind, State};

#[derive(Clone)]
pub(crate) struct ProcedureType {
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
pub struct Procedure<TCtx, TInput, TResult> {
    pub(crate) build:
        Box<dyn FnOnce(Vec<Box<dyn FnOnce(&mut State, ProcedureMeta)>>) -> ErasedProcedure<TCtx>>,
    pub(crate) phantom: PhantomData<(TInput, TResult)>,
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
            build: Box::new(move |kind, setup, context_headers, mw_error_fns, handler| {
                let specs: Vec<ContextHeaderSpec> =
                    context_headers.iter().map(|c| c.spec.clone()).collect();
                let specs_for_type = specs.clone();
                ErasedProcedure {
                    kind,
                    setup: setup
                        .into_iter()
                        .map(|setup| {
                            let v: erased::ProcedureSetupFn =
                                Box::new(move |state: &mut State, key: Cow<'static, str>| {
                                    let meta =
                                        ProcedureMeta::new(key, kind, Arc::new(State::default()));
                                    setup(state, meta);
                                });
                            v
                        })
                        .collect::<Vec<_>>(),
                    location,
                    policy: ProcedurePolicy::default(),
                    context_headers: specs,
                    inner: Box::new(move |key, state, types| {
                        let meta = ProcedureMeta::new(key, kind, state);
                        let middleware_errors: Vec<DataType> =
                            mw_error_fns.into_iter().filter_map(|f| f(types)).collect();

                        (
                            rspc_procedure::Procedure::new_with_context_headers(
                                kind,
                                context_headers,
                                move |ctx, input, parsed_context_headers| {
                                    let input = match TInput::from_input(input) {
                                        Ok(input) => input,
                                        Err(err) => return err.into(),
                                    };
                                    TOutput::into_procedure_stream(
                                        handler(ctx, input, meta.clone(), parsed_context_headers)
                                            .into_stream()
                                            .map_ok(|v| v.into_stream())
                                            .map_err(|err| err.into_procedure_error())
                                            .try_flatten()
                                            .into_stream(),
                                    )
                                },
                            ),
                            ProcedureType {
                                kind,
                                location,
                                input: TInput::data_type(types),
                                output: TOutput::data_type(types),
                                error: <TError as Type>::definition(types),
                                context_headers: specs_for_type,
                                middleware_errors,
                            },
                        )
                    }),
                }
            }),
            phantom: PhantomData,
        }
    }

    pub fn with(self, mw: Extension<TCtx, TInput, TOutput>) -> Self
    where
        TCtx: 'static,
    {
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
    pub fn timeout(self, duration: Option<Duration>) -> Self
    where
        TCtx: 'static,
    {
        if let Some(dur) = duration {
            assert!(
                !dur.is_zero(),
                "procedure timeout must be greater than zero"
            );
        }
        self.with_policy(move |policy| policy.timeout = Some(duration))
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
    pub fn response_limit(self, bytes: Option<usize>) -> Self
    where
        TCtx: 'static,
    {
        if let Some(limit) = bytes {
            assert!(limit > 0, "response_limit must be greater than zero");
        }
        self.with_policy(move |policy| policy.response_limit = Some(bytes))
    }

    /// Configure whether this mutation continues running to completion in a supervised task if the
    /// client disconnects before the response is sent (`PROTOCOL.md` CANCEL-01, LIM-04).
    ///
    /// Overrides router-level and endpoint-level settings.
    pub fn supervise_mutations(self, enabled: bool) -> Self
    where
        TCtx: 'static,
    {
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
    pub fn max_concurrent_mutations(self, limit: Option<usize>) -> Self
    where
        TCtx: 'static,
    {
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
        self.with_policy(move |policy| policy.max_concurrent_mutations = concurrency_limit)
    }

    fn with_policy(self, update: impl FnOnce(&mut ProcedurePolicy) + 'static) -> Self
    where
        TCtx: 'static,
    {
        Procedure {
            build: Box::new(move |setups| {
                let mut erased = (self.build)(setups);
                update(&mut erased.policy);
                erased
            }),
            phantom: PhantomData,
        }
    }

    // TODO: Expose all fields

    // TODO: Make `pub`
    // pub(crate) fn kind(&self) -> ProcedureKind2 {
    //     self.kind
    // }

    // /// Export the [Specta](https://docs.rs/specta) types for this procedure.
    // ///
    // /// TODO - Use this with `rspc::typescript`
    // ///
    // /// # Usage
    // ///
    // /// ```rust
    // /// todo!(); # TODO: Example
    // /// ```
    // pub fn ty(&self) -> &ProcedureTypeDefinition {
    //     &self.ty
    // }

    // /// Execute a procedure with the given context and input.
    // ///
    // /// This will return a [`ProcedureStream`] which can be used to stream the result of the procedure.
    // ///
    // /// # Usage
    // ///
    // /// ```rust
    // /// use serde_json::Value;
    // ///
    // /// fn run_procedure(procedure: Procedure) -> Vec<Value> {
    // ///     procedure
    // ///         .exec((), Value::Null)
    // ///         .collect::<Vec<_>>()
    // ///         .await
    // ///         .into_iter()
    // ///         .map(|result| result.serialize(serde_json::value::Serializer).unwrap())
    // ///         .collect::<Vec<_>>()
    // /// }
    // /// ```
    // pub fn exec<'de, T: ProcedureInput<'de>>(
    //     &self,
    //     ctx: TCtx,
    //     input: T,
    // ) -> Result<ProcedureStream, InternalError> {
    //     match input.into_deserializer() {
    //         Ok(deserializer) => {
    //             let mut input = <dyn erased_serde::Deserializer>::erase(deserializer);
    //             (self.handler)(ctx, &mut input)
    //         }
    //         Err(input) => (self.handler)(ctx, &mut AnyInput(Some(input.into_value()))),
    //     }
    // }
}

impl<TCtx, TInput, TResult> Into<ErasedProcedure<TCtx>> for Procedure<TCtx, TInput, TResult> {
    fn into(self) -> ErasedProcedure<TCtx> {
        (self.build)(Default::default())
    }
}
