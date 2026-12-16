use std::{
    any::{Any, TypeId},
    convert::Infallible,
    fmt,
    future::Future,
    marker::PhantomData,
    sync::Arc,
};

use futures_util::future::BoxFuture;
use rspc_procedure::{ParsedContextHeaders, ProcedureError, ResolverError, State};
use specta::{datatype::DataType, Types as SpectaTypes};

use crate::{
    context_header::{ContextHeaderError, FromContextHeader},
    Error, ProcedureMeta,
};

type CallFuture<T = Opaque> = BoxFuture<'static, Result<LayerOutput<T>, DownstreamError>>;
pub(crate) type CallHandler<C, I, R> =
    Arc<dyn Fn(C, I, ProcedureMeta, ParsedContextHeaders) -> CallFuture<R> + Send + Sync>;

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
    /// Produced by the procedure resolver (`error` envelope).
    Domain,
    /// Produced by an inner middleware [`Layer`] (`middleware_error` envelope).
    Middleware,
    /// Produced by missing/invalid context header extraction.
    ContextHeader,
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
    pub(crate) fn domain<E: Error>(err: E) -> Self {
        let inner = err.into_procedure_error();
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
    fn header(err: ContextHeaderError) -> Self {
        let error = ResolverError::from_value(err.message().to_string()).with_status(err.status());
        Self {
            kind: DownstreamErrorKind::ContextHeader,
            ..Self::middleware(error)
        }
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
/// Because [`DownstreamError`] does not implement [`crate::Error`], both `From<E>` and
/// `From<DownstreamError>` are disjoint, allowing `?` on both in the same closure body.
#[derive(Debug)]
pub enum LayerError<E> {
    Own(E),
    Downstream(DownstreamError),
}

impl<E: Error> From<E> for LayerError<E> {
    fn from(err: E) -> Self {
        Self::Own(err)
    }
}

impl<E: Error> From<DownstreamError> for LayerError<E> {
    fn from(err: DownstreamError) -> Self {
        Self::Downstream(err)
    }
}

/// Continuation passed to [`Layer::around`].
pub struct LayerNext<TNextCtx> {
    exec_fn: Box<dyn FnOnce(TNextCtx) -> CallFuture + Send>,
}

impl<TNextCtx> fmt::Debug for LayerNext<TNextCtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LayerNext(..)")
    }
}

impl<TNextCtx> LayerNext<TNextCtx> {
    /// Invoke the remainder of the procedure chain with `ctx`.
    pub async fn exec(self, ctx: TNextCtx) -> Result<LayerOutput, DownstreamError> {
        (self.exec_fn)(ctx).await
    }
}

type LayerFuture<E> = BoxFuture<'static, Result<LayerOutput, LayerError<E>>>;
type LayerExecFn<C, N, H, E> =
    Arc<dyn Fn(C, H, ProcedureMeta, LayerNext<N>) -> LayerFuture<E> + Send + Sync>;

type Signature<C, N, H, E> = fn(C, H) -> Result<N, E>;

/// Typed, procedure-error-independent middleware layer with optional [`crate::ContextHeader`]
/// extraction and its own typed middleware error `TErr`.
///
/// A [`Layer`] has a concrete return type independent
/// of procedure input, output, or domain error types — write `pub fn authed() -> Layer<Ctx,
/// AuthedCtx, AuthToken, AuthError>` once and attach it to any query, mutation, or subscription
/// via [`crate::ProcedureBuilder::with`].
pub struct Layer<C, N = C, H = (), E = Infallible, F = LayerExecFn<C, N, H, E>> {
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
    /// Register a setup hook that runs when the router is built. Multiple calls chain in order.
    pub fn setup(mut self, func: impl FnOnce(&mut State, ProcedureMeta) + 'static) -> Self {
        self.setup.push(Box::new(func));
        self
    }
}

impl<TCtx, TNextCtx, THeader, TErr> Layer<TCtx, TNextCtx, THeader, TErr>
where
    TCtx: Send + 'static,
    TNextCtx: Send + 'static,
    THeader: FromContextHeader,
    TErr: Error + Send + 'static,
{
    /// Common form: transform `(ctx, context_header)` into `Result<TNextCtx, TErr>`.
    ///
    /// Returning `Err(err)` short-circuits the procedure with a typed `middleware_error` envelope.
    pub fn map<F, Fut>(func: F) -> Self
    where
        F: Fn(TCtx, THeader) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<TNextCtx, TErr>> + Send + 'static,
    {
        Self::around(move |ctx, header, _, next| {
            let mapped = func(ctx, header);
            async move { Ok(next.exec(mapped.await?).await?) }
        })
    }

    /// Full wrapping form: observe `ProcedureMeta`, call `next.exec(next_ctx).await`, and pass
    /// through downstream errors via `?` or return `TErr`.
    pub fn around<F, Fut>(func: F) -> Self
    where
        F: Fn(TCtx, THeader, ProcedureMeta, LayerNext<TNextCtx>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<LayerOutput, LayerError<TErr>>> + Send + 'static,
    {
        Self {
            setup: Vec::new(),
            exec: Arc::new(move |ctx, client, meta, next| Box::pin(func(ctx, client, meta, next))),
            phantom: PhantomData,
        }
    }

    pub(crate) fn compile(self) -> ContextLayer<TCtx, TNextCtx> {
        Arc::new(move |ctx, meta, mut parsed, next| {
            let exec = self.exec.clone();
            Box::pin(async move {
                let header = THeader::extract(&mut parsed).map_err(DownstreamError::header)?;
                let next = LayerNext {
                    exec_fn: Box::new(move |ctx| next(ctx, parsed)),
                };
                exec(ctx, header, meta, next)
                    .await
                    .map_err(LayerError::erase)
            })
        })
    }
}

impl<E: Error> LayerError<E> {
    pub(crate) fn erase(self) -> DownstreamError {
        match self {
            Self::Own(e) => DownstreamError::middleware(into_middleware_resolver_error(e)),
            Self::Downstream(e) => e,
        }
    }
}

pub(crate) fn error_type<E: Error>(types: &mut SpectaTypes) -> Option<DataType> {
    (TypeId::of::<E>() != TypeId::of::<Infallible>()).then(|| E::definition(types))
}

type Continuation<C> = Box<dyn FnOnce(C, ParsedContextHeaders) -> CallFuture + Send>;
pub(crate) type ContextLayer<C, N> = Arc<
    dyn Fn(C, ProcedureMeta, ParsedContextHeaders, Continuation<N>) -> CallFuture + Send + Sync,
>;

type Deferred<C> =
    Box<dyn FnOnce(ProcedureMeta, ParsedContextHeaders, Continuation<C>) -> CallFuture + Send>;

/// Delay router layers until the borrowed input has been decoded. The direct
/// path needs neither an erased context nor a boxed continuation.
pub(crate) enum Root<C> {
    Direct(C),
    Wrapped(Deferred<C>),
}

impl<C: Send + 'static> Root<C> {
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

    pub(crate) fn call<I: Send + 'static, R: Send + 'static>(
        self,
        handler: &CallHandler<C, I, R>,
        input: I,
        meta: ProcedureMeta,
        parsed: ParsedContextHeaders,
    ) -> CallFuture<R> {
        let start = match self {
            Self::Direct(ctx) => return handler(ctx, input, meta, parsed),
            Self::Wrapped(start) => start,
        };
        let handler = handler.clone();
        let fut = start(
            meta.clone(),
            parsed,
            Box::new(move |ctx, parsed| {
                Box::pin(async move {
                    let output = handler(ctx, input, meta, parsed).await?;
                    Ok(output.map(|v| Opaque(Box::new(v))))
                })
            }),
        );
        Box::pin(async move {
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
        })
    }
}

fn into_middleware_resolver_error<E: Error>(err: E) -> ResolverError {
    let status = err.http_status();
    match err.into_procedure_error() {
        ProcedureError::Resolver(res) | ProcedureError::Middleware(res) if res.status() >= 500 => {
            res
        }
        ProcedureError::Resolver(res) | ProcedureError::Middleware(res) => res.with_status(status),
        other => ResolverError::from_value(other.message().into_owned()).with_status(500),
    }
}
