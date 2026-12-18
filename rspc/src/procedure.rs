//! Typed procedures, resolver conversion and middleware assembly.

mod builder;
mod erased;
mod meta;
mod resolver_input;
mod resolver_output;

pub use builder::ProcedureBuilder;
pub use erased::ErasedProcedure;
pub(crate) use erased::{BindHandler, BoundFreshness, ErasedFreshness};
pub use meta::ProcedureMeta;
pub use resolver_input::ResolverInput;
pub use resolver_output::{Many, ResolverOutput, Single};

use std::{future::Future, marker::PhantomData, panic::Location, sync::Arc, time::Duration};

use futures_util::{FutureExt, TryFutureExt, TryStreamExt};

use specta::{Type, datatype::DataType};

use rspc_procedure::{
    ConcurrencyLimit, ConcurrencyLimiter, ContextHeaderSpec, ProcedurePolicy, StreamFreshness,
};

use crate::{
    Extension, Failure, ProcedureKind, State,
    middleware::{CallHandler, DownstreamError, LayerOutput},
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
    pub(crate) invalidates: bool,
    pub(crate) invalidates_all: Vec<Vec<String>>,
    pub(crate) freshness_reads: Vec<String>,
    pub(crate) paginated: bool,
    pub(crate) cursor: Option<crate::ResolvedCursor>,
    pub(crate) max_age_ms: Option<u64>,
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
    pub fn builder<TError>()
    -> ProcedureBuilder<TError, TCtx, TCtx, TInput, TInput, TOutput, TOutput>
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
                families: Vec::new(),
                setup: layers.setup,
                location,
                policy: ProcedurePolicy::default(),
                freshness: ErasedFreshness::default(),
                context_headers: layers.headers,
                middleware_errors: layers.errors,
                signature: |types| {
                    (
                        TInput::data_type(types),
                        TOutput::data_type(types),
                        TError::Public::definition(types),
                    )
                },
                bind: Box::new(move |meta, invalidates, bound_freshness| {
                    Arc::new(move |ctx, input, parsed_context_headers, scope| {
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
                        let stream_freshness = bound_freshness.as_ref().and_then(|bf| {
                            if kind == ProcedureKind::Subscription {
                                return None;
                            }
                            let max_tags = bf
                                .runtime
                                .as_ref()
                                .map_or(rspc_procedure::freshness::DEFAULT_MAX_TAGS, |r| {
                                    r.max_tags
                                });
                            let changelog = bf.runtime.as_ref().and_then(|r| r.changelog.clone());
                            let deps = rspc_procedure::freshness::Deps::with_context(
                                scope.clone(),
                                max_tags,
                                changelog,
                            );
                            if kind == ProcedureKind::Query {
                                for tag in &bf.static_reads {
                                    rspc_procedure::freshness::__private::push_static_read(
                                        &deps,
                                        tag.clone(),
                                    );
                                }
                            } else if kind == ProcedureKind::Mutation {
                                for tag in &bf.static_writes {
                                    rspc_procedure::freshness::__private::push_static_write(
                                        &deps,
                                        tag.clone(),
                                    );
                                }
                                for tag in &bf.static_evicts {
                                    rspc_procedure::freshness::__private::push_static_evict(
                                        &deps,
                                        tag.clone(),
                                    );
                                }
                            }
                            call_meta.deps = Some(deps.clone());
                            Some(StreamFreshness {
                                deps,
                                runtime: bf.runtime.clone(),
                                scope,
                                rev: None,
                                unversioned: bf.unversioned,
                                max_age: bf.max_age,
                            })
                        });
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
                        .with_freshness(stream_freshness)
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

macro_rules! impl_query_freshness_methods {
    ($($field:ident).+, $input:ty, $output:ty) => {
        /// Declare static freshness read tags for this query (enum [`crate::Tag`]s only).
        pub fn reads<T: crate::Tag>(mut self, tags: impl IntoIterator<Item = T>) -> Self {
            self.$($field).+
                .static_reads
                .extend(tags.into_iter().map(|t| t.canonical_key()));
            self
        }

        /// Declare a maximum age for time-dependent queries (e.g. `WHERE due_at < NOW()`).
        pub fn max_age(mut self, duration: Duration) -> Self {
            self.$($field).+.max_age = Some(match self.$($field).+.max_age {
                Some(prev) => prev.min(duration),
                None => duration,
            });
            self
        }

        /// Mark this query as unversioned (e.g. read from a lagging replica) so `rev` is omitted.
        pub fn unversioned(mut self) -> Self {
            self.$($field).+.unversioned = true;
            self
        }

        /// Declare cursor pagination using [`crate::cursor!`] with compile-time Rust field and
        /// cursor-type verification plus automatic Serde rename resolution during [`crate::Router::compile`].
        ///
        /// Automatically installs the server-side JSON cursor stepper for 1-RTT infinite single-flight
        /// refreshes and emits TypeScript cursor metadata so `infiniteQueryOptions` infers
        /// `initialPageParam` and `getNextPageParam` automatically.
        ///
        /// Mutually exclusive with [`Self::paginated`] and [`Self::next_page`].
        #[track_caller]
        pub fn cursor<TCursor>(
            mut self,
            cursor: crate::TypedCursor<$input, $output, TCursor>,
        ) -> Self {
            let loc = *std::panic::Location::caller();
            if self.$($field).+.cursor.is_some() || self.$($field).+.cursor_stepper.is_some() {
                self.$($field).+.pagination_conflict.get_or_insert(loc);
            } else {
                self.$($field).+.cursor = Some((cursor.into_pending(), loc));
            }
            self
        }

        /// Declare wire-path cursor pagination using [`crate::Cursor::field`] (supporting nested
        /// output paths like `["pageInfo", "endCursor"]`, flattened inputs, and bidirectional
        /// `previous` cursors).
        ///
        /// Validated during [`crate::Router::compile`] / [`crate::Router::build`]. Automatically
        /// installs the server-side JSON cursor stepper and emits TypeScript cursor metadata.
        ///
        /// Mutually exclusive with [`Self::cursor`] and [`Self::next_page`].
        #[track_caller]
        pub fn paginated(mut self, cursor: crate::Cursor) -> Self {
            let loc = *std::panic::Location::caller();
            if self.$($field).+.cursor.is_some() || self.$($field).+.cursor_stepper.is_some() {
                self.$($field).+.pagination_conflict.get_or_insert(loc);
            } else {
                self.$($field).+.cursor = Some((cursor.into_pending(), loc));
            }
            self
        }

        /// Enable 1-RTT server-side cursor-chained infinite SFM for this paginated query.
        ///
        /// Given `(&current_input, &page_output)`, return `Some(next_input)` to fetch the next
        /// page or `None` when pagination has reached the end.
        ///
        /// Escape hatch for non-declarative pagination logic; mutually exclusive with [`Self::paginated`].
        #[track_caller]
        pub fn next_page(
            mut self,
            step: impl Fn(&$input, &$output) -> Option<$input> + Send + Sync + 'static,
        ) -> Self
        where
            $input: serde::Serialize + serde::de::DeserializeOwned + 'static,
            $output: serde::de::DeserializeOwned + 'static,
        {
            let loc = *std::panic::Location::caller();
            if self.$($field).+.cursor.is_some() || self.$($field).+.cursor_stepper.is_some() {
                self.$($field).+.pagination_conflict.get_or_insert(loc);
            } else {
                self.$($field).+.next_page_location = Some(loc);
                self.$($field).+.cursor_stepper = Some(std::sync::Arc::new(move |input_json, output_json| {
                    let input: $input = serde_json::from_str(input_json).map_err(|e| e.to_string())?;
                    let output: $output =
                        serde_json::from_str(output_json).map_err(|e| e.to_string())?;
                    match step(&input, &output) {
                        Some(next) => serde_json::to_string(&next)
                            .map(Some)
                            .map_err(|e| e.to_string()),
                        None => Ok(None),
                    }
                }));
            }
            self
        }
    };
}

macro_rules! impl_mutation_freshness_methods {
    ($($field:ident).+) => {
        /// Declare static freshness write tags released when this mutation succeeds (enum [`crate::Tag`]s only).
        pub fn writes<T: crate::Tag>(mut self, tags: impl IntoIterator<Item = T>) -> Self {
            self.$($field).+
                .static_writes
                .extend(tags.into_iter().map(|t| t.canonical_key()));
            self
        }

        /// Declare static cache eviction tags (e.g. deleting a resource) released on success.
        pub fn evicts<T: crate::Tag>(mut self, tags: impl IntoIterator<Item = T>) -> Self {
            self.$($field).+
                .static_evicts
                .extend(tags.into_iter().map(|t| t.canonical_key()));
            self
        }
    };
}

pub(crate) use {impl_mutation_freshness_methods, impl_query_freshness_methods};

impl<C: 'static, I, O, E> crate::Query<C, I, O, E> {
    impl_query_freshness_methods!(erased.freshness, I, O);
}

impl<C: 'static, I, O, E> crate::Mutation<C, I, O, E> {
    impl_mutation_freshness_methods!(erased.freshness);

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
