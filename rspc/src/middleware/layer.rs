use std::{
    any::{Any, TypeId},
    convert::Infallible,
    fmt,
    future::Future,
    marker::PhantomData,
    sync::Arc,
};

use futures_util::future::BoxFuture;
use rspc_procedure::{
    DynInput, ParsedContext, PrepareError, ProcedureError, ProcedureKind, ResolverError, State,
};
use specta::{Type, Types as SpectaTypes, datatype::DataType};

use crate::{
    ContextArg, Error, Failure, Fault, FreshnessScope, Internal, ProcedureMeta, ResolverInput,
};

type CallFuture<T = Opaque> = BoxFuture<'static, Result<LayerOutput<T>, DownstreamError>>;
pub(crate) type CallHandler<C, I, R> =
    Arc<dyn Fn(C, I, ProcedureMeta) -> CallFuture<R> + Send + Sync>;

pub(crate) type MiddlewareErrorTypeFn = fn(&mut SpectaTypes) -> Option<DataType>;

/// A context-only layer can forward a result without knowing its concrete type.
pub struct Opaque(Box<dyn Any + Send>);

/// A resolver result and resources held until its response stream is dropped.
/// Transform the value with [Self::map] to preserve downstream guards and observers.
pub struct LayerOutput<T = Opaque> {
    pub(super) value: T,
    pub(super) guards: Vec<Box<dyn Send>>,
    pub(super) observers: super::observe::Observers,
}

impl<T> LayerOutput<T> {
    /// Short-circuit a typed layer, for example on a cache hit.
    pub fn new(value: T) -> Self {
        Self {
            value,
            guards: Vec::new(),
            observers: Default::default(),
        }
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn map<R>(self, f: impl FnOnce(T) -> R) -> LayerOutput<R> {
        LayerOutput {
            value: f(self.value),
            guards: self.guards,
            observers: self.observers,
        }
    }

    /// Keep a resource alive across subscription setup, polling and cancellation.
    /// On unary EOF, guards drop after finish observers and before freshness is finalized.
    pub fn hold(mut self, guard: impl Send + 'static) -> Self {
        self.guards.push(Box::new(guard));
        self
    }
}

impl fmt::Debug for LayerOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LayerOutput(..)")
    }
}

/// Which layer produced a [`DownstreamError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownstreamErrorKind {
    /// The input failed typed deserialization.
    BadInput,
    /// Framework setup failed, for example when reading the change log.
    Internal,
    /// Produced by the procedure resolver (`error` envelope).
    Domain,
    /// Produced by an inner middleware [`Layer`] (`middleware_error` envelope).
    Middleware,
}

/// Opaque error returned by [`LayerNext::exec`] inside [`Layer::around`].
///
/// Intentionally does NOT implement [`crate::Error`] and has no public constructor: an outer
/// layer can observe [`DownstreamError::kind`] / [`DownstreamError::status`] and pass it on
/// unchanged via `?`, or replace it with its own `TErr`, but cannot forge another layer's or
/// procedure's error type.
pub struct DownstreamError {
    pub(crate) inner: ProcedureError,
    kind: DownstreamErrorKind,
    status: u16,
}

impl DownstreamError {
    fn setup(inner: ProcedureError) -> Self {
        let (kind, status) = match inner {
            ProcedureError::Deserialize(_) => (DownstreamErrorKind::BadInput, 400),
            _ => (DownstreamErrorKind::Internal, 500),
        };
        Self {
            inner,
            kind,
            status,
        }
    }

    pub(crate) fn domain<E: Failure>(err: E) -> Self {
        let inner = err.into().into_procedure_error();
        let status = match &inner {
            ProcedureError::Resolver(e) | ProcedureError::Middleware(e) if e.status() < 500 => 422,
            _ => 500,
        };
        Self {
            kind: DownstreamErrorKind::Domain,
            status,
            inner,
        }
    }
    fn internal(msg: &'static str) -> Self {
        Self {
            kind: DownstreamErrorKind::Internal,
            status: 500,
            inner: ProcedureError::Preparation(PrepareError::Internal(msg)),
        }
    }
    fn own<E: Failure>(err: E) -> Self {
        Self::middleware(into_middleware_resolver_error(err))
    }
    fn middleware(err: ResolverError) -> Self {
        Self {
            kind: DownstreamErrorKind::Middleware,
            status: err.status(),
            inner: ProcedureError::Middleware(err),
        }
    }

    /// Which layer produced this downstream error.
    pub fn kind(&self) -> DownstreamErrorKind {
        self.kind
    }

    /// HTTP status code associated with this downstream error.
    pub fn status(&self) -> u16 {
        self.status
    }
}

impl fmt::Debug for DownstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownstreamError")
            .field("kind", &self.kind)
            .field("status", &self.status)
            .finish()
    }
}

/// Error returned by [`Layer::around`]: either this layer's own typed error `E`, or an opaque
/// [`DownstreamError`] from further inside the chain.
///
/// Use `?` for both your own error and [`DownstreamError`]. In an around layer
/// returning [`Fault<E>`], use `.map_err(Fault::Public)?` for public errors and
/// `.map_err(rspc::internal)?` for private sources.
#[derive(Debug)]
pub enum LayerError<E> {
    Own(E),
    Downstream(DownstreamError),
}

impl<E: Failure> From<E> for LayerError<E> {
    fn from(err: E) -> Self {
        Self::Own(err)
    }
}

impl<E: Error> From<Internal> for LayerError<Fault<E>> {
    fn from(err: Internal) -> Self {
        Self::Own(err.into())
    }
}

impl<E: Failure> From<DownstreamError> for LayerError<E> {
    fn from(err: DownstreamError) -> Self {
        Self::Downstream(err)
    }
}

/// Continuation passed to [`Layer::around`].
pub struct LayerNext<TNextCtx> {
    next: Continuation<TNextCtx>,
    parsed: ParsedContext,
}

impl<TNextCtx> fmt::Debug for LayerNext<TNextCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LayerNext(..)")
    }
}

impl<TNextCtx> LayerNext<TNextCtx> {
    /// Invoke the remainder of the procedure chain with `ctx`.
    pub async fn exec(self, ctx: TNextCtx) -> Result<LayerOutput, DownstreamError> {
        (self.next)(ctx, self.parsed).await
    }
}

pub(crate) type ScopeResolver<C> = Arc<dyn Fn(&C) -> Option<FreshnessScope> + Send + Sync>;

#[doc(hidden)]
pub enum LayerRun<C, N> {
    Context(ContextLayer<C, N>),
    Scope {
        extract: ScopeResolver<C>,
        identity: fn(C) -> N,
    },
}

impl<C: Send + 'static, N: Send + 'static> LayerRun<C, N> {
    pub(crate) fn to_context_layer(&self) -> ContextLayer<C, N> {
        match self {
            Self::Context(run) => Arc::clone(run),
            Self::Scope { extract, identity } => {
                let extract = Arc::clone(extract);
                let identity = *identity;
                Arc::new(move |ctx, meta, parsed, next| {
                    if let Some(deps) = &meta.deps
                        && let Some(scope) = extract(&ctx)
                    {
                        rspc_procedure::freshness::__private::bind_scope(deps, scope);
                    }
                    next(identity(ctx), parsed)
                })
            }
        }
    }
}

#[doc(hidden)]
pub struct LayerExec<C, N, H, E> {
    marker: PhantomData<fn(H) -> E>,
    pub(crate) run: LayerRun<C, N>,
}

impl<C, N, H, E> LayerExec<C, N, H, E> {
    pub(crate) fn binds_scope(&self) -> bool {
        matches!(self.run, LayerRun::Scope { .. })
    }
}

type Signature<C, N, H, E> = fn(C, H) -> Result<N, E>;

/// Typed, procedure-error-independent middleware layer with optional [`crate::CallContext`]
/// extraction and its own typed middleware error `TErr`.
///
/// A [`Layer`] has a concrete return type independent
/// of procedure input, output, or domain error types: write `pub fn authed() -> Layer<Ctx,
/// AuthedCtx, AuthToken, AuthError>` once and attach it to any query, mutation, or subscription
/// via [`crate::ProcedureBuilder::with`].
pub struct Layer<C, N = C, H = (), E = Infallible, F = LayerExec<C, N, H, E>> {
    pub(crate) setup: Vec<crate::procedure::SetupHook>,
    pub(crate) exec: F,
    pub(crate) phantom: PhantomData<Signature<C, N, H, E>>,
}

impl<C, N, H, E, F> fmt::Debug for Layer<C, N, H, E, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Layer(..)")
    }
}

impl<C, N, H, E, F> Layer<C, N, H, E, F> {
    /// Register a setup hook for [`crate::RouterPlan::bind`] or [`crate::Router::build`].
    /// Multiple calls chain in order.
    pub fn setup(mut self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        self.setup.push(Box::new(func));
        self
    }
}

impl<TCtx, TNextCtx, TContext, TErr> Layer<TCtx, TNextCtx, TContext, TErr>
where
    TCtx: Send + 'static,
    TNextCtx: Send + 'static,
    TContext: ContextArg,
    TErr: Failure + Send + 'static,
{
    fn context(run: LayerRun<TCtx, TNextCtx>) -> Self {
        Self {
            setup: Vec::new(),
            exec: LayerExec {
                run,
                marker: PhantomData,
            },
            phantom: PhantomData,
        }
    }

    /// Common form: transform `(ctx, call_context)` into `Result<TNextCtx, TErr>`.
    ///
    /// Public errors short-circuit with a typed `middleware_error` envelope.
    /// A private [`Fault`] produces a fixed `Internal` failure.
    pub fn map<F, Fut>(func: F) -> Self
    where
        F: Fn(TCtx, TContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TNextCtx, TErr>> + Send + 'static,
    {
        Self::around(move |ctx, call_ctx, _, next| {
            let mapped = func(ctx, call_ctx);
            async move {
                let ctx = mapped.await?;
                Ok(next.exec(ctx).await?)
            }
        })
    }

    /// Full wrapping form: observe `ProcedureMeta`, call `next.exec(next_ctx).await`, and pass
    /// through downstream errors via `?` or return `TErr`.
    pub fn around<F, Fut>(func: F) -> Self
    where
        F: Fn(TCtx, TContext, ProcedureMeta, LayerNext<TNextCtx>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LayerOutput, LayerError<TErr>>> + Send + 'static,
    {
        let func = Arc::new(func);
        Self::context(LayerRun::Context(Arc::new(
            move |ctx, meta, mut parsed, next| {
                let func = func.clone();
                Box::pin(async move {
                    let call_ctx =
                        TContext::extract(&mut parsed).map_err(DownstreamError::internal)?;
                    func(ctx, call_ctx, meta, LayerNext { next, parsed })
                        .await
                        .map_err(LayerError::erase)
                })
            },
        )))
    }
}

impl<E: Failure> LayerError<E> {
    pub(crate) fn erase(self) -> DownstreamError {
        match self {
            Self::Own(e) => DownstreamError::own(e),
            Self::Downstream(e) => e,
        }
    }
}

pub(crate) fn error_type<E: Failure>(types: &mut SpectaTypes) -> Option<DataType> {
    (TypeId::of::<E::Public>() != TypeId::of::<Infallible>()).then(|| E::Public::definition(types))
}

type Continuation<C> = Box<dyn FnOnce(C, ParsedContext) -> CallFuture + Send>;
pub(crate) type ContextLayer<C, N> =
    Arc<dyn Fn(C, ProcedureMeta, ParsedContext, Continuation<N>) -> CallFuture + Send + Sync>;

type Deferred<C> =
    Box<dyn FnOnce(ProcedureMeta, ParsedContext, Continuation<C>) -> CallFuture + Send>;

/// Router and procedure context layers share a single continuation. Only the
/// innermost continuation receives the input and starts the typed chain.
pub enum Root<C> {
    Direct(C),
    Wrapped(Deferred<C>),
}

impl<C: Send + 'static> Root<C> {
    pub(crate) fn map<N: Send + 'static>(self, f: fn(C) -> N) -> Root<N> {
        match self {
            Self::Direct(ctx) => Root::Direct(f(ctx)),
            Self::Wrapped(start) => Root::Wrapped(Box::new(move |meta, parsed, next| {
                start(
                    meta,
                    parsed,
                    Box::new(move |ctx, parsed| next(f(ctx), parsed)),
                )
            })),
        }
    }

    pub(crate) fn wrap<N: Send + 'static>(self, layer: ContextLayer<C, N>) -> Root<N> {
        Root::Wrapped(Box::new(move |meta, parsed, next| match self {
            Self::Direct(ctx) => layer(ctx, meta, parsed, next),
            Self::Wrapped(start) => start(
                meta.clone(),
                parsed,
                Box::new(move |ctx, parsed| layer(ctx, meta, parsed, next)),
            ),
        }))
    }
}

// Layers compose inside out. A typed transform cannot wrap a context layer:
// it would have to deserialize untrusted input before that layer could reject it.
pub enum Chain<C, I, R> {
    Typed(CallHandler<C, I, R>),
    Context(Box<ContextHandler<C, R>>),
    InvalidOrder,
}

type ContextHandler<C, R> = dyn Fn(Root<C>, DynInput, ProcedureMeta, ParsedContext) -> Result<CallFuture<R>, ProcedureError>
    + Send
    + Sync;

impl<C: Send + 'static, I: ResolverInput, R: Send + 'static> Chain<C, I, R> {
    pub(crate) fn call(
        &self,
        root: Root<C>,
        input: DynInput,
        meta: ProcedureMeta,
        parsed: ParsedContext,
    ) -> Result<CallFuture<R>, ProcedureError> {
        let handler = match self {
            Self::Typed(handler) => handler,
            Self::Context(start) => return start(root, input, meta, parsed),
            Self::InvalidOrder => unreachable!("invalid middleware order rejected during compile"),
        };
        let start = match root {
            // Keep BadInput as a setup error across plain and layered procedures without boxing on success.
            Root::Direct(ctx) => {
                return Ok(match I::from_input(input) {
                    Ok(input) => handler(ctx, input, meta),
                    Err(err) => Box::pin(std::future::ready(Err(DownstreamError::setup(err)))),
                });
            }
            Root::Wrapped(start) => start,
        };
        let handler = handler.clone();
        let fut = start(
            meta.clone(),
            parsed,
            Box::new(move |ctx, _| {
                Box::pin(async move {
                    let input = I::from_input(input).map_err(DownstreamError::setup)?;
                    // Only context layers can bind a partition. Capture its watermark
                    // before even constructing a typed transform or resolver future.
                    if meta.kind() == ProcedureKind::Query
                        && let Some(deps) = &meta.deps
                        && let Some(head) = rspc_procedure::freshness::__private::capture_head(deps)
                    {
                        head.await.map_err(|err| {
                            DownstreamError::setup(ResolverError::internal(err).into())
                        })?;
                    }
                    let output = handler(ctx, input, meta).await?;
                    Ok(output.map(|v| Opaque(Box::new(v))))
                })
            }),
        );
        Ok(Box::pin(async move {
            let LayerOutput {
                value,
                guards,
                observers,
            } = fut.await?;
            let value = value.0.downcast::<R>().map_err(|_| {
                DownstreamError::middleware(
                    ResolverError::from_value("layer output type mismatch").with_status(500),
                )
            })?;
            Ok(LayerOutput {
                value: *value,
                guards,
                observers,
            })
        }))
    }
}

/// Convert a typed middleware or route-authenticator error into the wire [`ProcedureError`]
/// produced by [`Layer::map`] (`middleware_error` for public errors, `Internal` for private faults).
#[doc(hidden)]
pub fn rejection<E: Failure>(err: E) -> ProcedureError {
    ProcedureError::Middleware(into_middleware_resolver_error(err))
}

fn into_middleware_resolver_error<E: Failure>(err: E) -> ResolverError {
    let err = match err.into() {
        Fault::Public(err) => err,
        Fault::Internal(err) => return err.0,
    };
    let status = err.http_status();
    match err.into_procedure_error() {
        ProcedureError::Resolver(res) | ProcedureError::Middleware(res) if res.status() >= 500 => {
            res
        }
        ProcedureError::Resolver(res) | ProcedureError::Middleware(res) => res.with_status(status),
        other => ResolverError::from_value(other.message().into_owned()).with_status(500),
    }
}

impl<C: Send + 'static> Layer<C> {
    /// Bind the freshness scope from the current context, after authentication.
    ///
    /// When multiple `freshness_scope` layers apply to a procedure, the innermost one wins
    /// (resolved at build time so outer extractors do not run). Returning `None` explicitly
    /// leaves this call unscoped and suppresses any outer inherited scope.
    pub fn freshness_scope(
        extract: impl Fn(&C) -> Option<FreshnessScope> + Send + Sync + 'static,
    ) -> Self {
        Self::context(LayerRun::Scope {
            extract: Arc::new(extract),
            identity: std::convert::identity,
        })
    }
}
